//! [`Lv`]: a `jaq_json::Val`, or a big container of the document read on access, possibly
//! patched by updates.
//!
//! Plain values delegate to `Val`. Updates of a plain value (`map_values`, `map_index`,
//! `map_range`) run `Val`'s own code; the filter's results are converted on the way, and an
//! exception is kept aside and returned after it (`Stash`).
//!
//! A node's patch: arrays map an original ordinal to the values that replace it (none:
//! deleted, several: inserted after it) plus a tail of appended values; objects map an
//! original ordinal to its new value (`None`: deleted) plus the added members. Logical
//! positions are computed over the patch, so the jq semantics of successive updates (index
//! shifts after a delete) hold. The file's key order is kept: a deleted member is gone, a new
//! one comes last.

use super::{Budget, Ctx, KeyIndex, live_add, need_ctx, poison, poisoned, too_many};
use crate::bytes::ByteSource;
use crate::jq::val;
use crate::nav::{ChildInfo, NodeRef};
use crate::text::decode_string;
use jaq_core::Exn;
use jaq_core::box_iter::{BoxIter, box_once};
use jaq_core::path::Opt;
use jaq_json::{Map, Num, Val};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::rc::Rc;

pub type Error = jaq_core::Error<Lv>;
pub type ValR = jaq_core::ValR<Lv>;
pub type ValX<'a> = jaq_core::ValX<'a, Lv>;

/// Longest object key read.
const KEY_MAX: usize = 1 << 20;
/// Children read per window.
const CHUNK: usize = 512;
/// A node smaller than this is printed in full by `Display` (error messages).
const SHOW_MAX: u64 = 4 << 10;

#[derive(Clone)]
pub enum Lv {
    V(Val),
    N(Rc<Node>),
}

/// A big container of the document (identity: its start), with the updates made to it.
pub struct Node {
    pub(super) idx: u32,
    pub(super) start: u64,
    pub(super) end: u64,
    pub(super) count: u64,
    pub(super) obj: bool,
    pub(super) patch: Patch,
}

#[derive(Clone, Default)]
pub(super) enum Patch {
    #[default]
    None,
    Arr {
        edits: BTreeMap<u64, Vec<Lv>>,
        tail: Vec<Lv>,
    },
    Obj {
        set: Members,
        added: Vec<(Val, Lv)>,
    },
}

impl Patch {
    fn entries(&self) -> usize {
        match self {
            Self::None => 0,
            Self::Arr { edits, tail } => edits.len() + tail.len(),
            Self::Obj { set, added } => set.len() + added.len(),
        }
    }
}

impl Clone for Node {
    fn clone(&self) -> Self {
        // A copy counts as entries of its own until it is dropped.
        let _ = live_add(self.patch.entries() as isize);
        Self {
            idx: self.idx,
            start: self.start,
            end: self.end,
            count: self.count,
            obj: self.obj,
            patch: self.patch.clone(),
        }
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let n = self.patch.entries();
        if n > 0 {
            let _ = live_add(-(n as isize));
        }
    }
}

/// Where a logical array position is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Loc {
    Orig(u64),
    Edit(u64, usize),
    Tail(usize),
}

fn err(msg: impl ToString) -> Error {
    Error::str(msg)
}

fn exn<'a>(msg: impl ToString) -> Exn<'a, Lv> {
    Exn::from(err(msg))
}

/// A `Val` error as an `Lv` one (the same value for `catch`).
fn conv_err(e: jaq_core::Error<Val>) -> Error {
    Error::new(Lv::V(e.into_val()))
}

fn conv(r: jaq_core::ValR<Val>) -> ValR {
    r.map(Lv::V).map_err(conv_err)
}

/// Unwraps an `Rc` or clones its content (`Rc::unwrap_or_clone`).
fn unrc<T: Clone>(a: Rc<T>) -> T {
    Rc::try_unwrap(a).unwrap_or_else(|a| (*a).clone())
}

// ---------------- reading the document ----------------

impl Node {
    pub(super) fn from_info(ctx: &Ctx, idx: u32) -> Result<Self, String> {
        let c = ctx
            .skel
            .container(idx)
            .ok_or("the index does not match the document")?;
        Ok(Self {
            idx,
            start: c.start,
            end: c.end.min(ctx.src.len()),
            count: c.child_count,
            obj: c.kind == crate::index::ContainerKind::Object,
            patch: Patch::None,
        })
    }

    pub(super) fn is_plain(&self) -> bool {
        matches!(self.patch, Patch::None)
    }

    /// Logical child count.
    pub(super) fn len(&self) -> u64 {
        match &self.patch {
            Patch::None => self.count,
            Patch::Arr { edits, tail } => {
                let grown: u64 = edits.values().map(|v| v.len() as u64).sum();
                self.count + grown - edits.len() as u64 + tail.len() as u64
            }
            Patch::Obj { set, added } => {
                self.count - set.values().filter(|v| v.is_none()).count() as u64
                    + added.len() as u64
            }
        }
    }

    pub(super) fn describe(&self) -> String {
        let (open, close, what) = if self.obj {
            ('{', '}', "members")
        } else {
            ('[', ']', "elements")
        };
        format!(
            "{open}… {} {what} at byte {}{close}",
            self.len(),
            self.start
        )
    }

    /// The logical position `i` of an array.
    pub(super) fn locate(&self, i: u64) -> Option<Loc> {
        let empty = BTreeMap::new();
        let (edits, tail): (&BTreeMap<u64, Vec<Lv>>, &[Lv]) = match &self.patch {
            Patch::Arr { edits, tail } => (edits, tail),
            _ => (&empty, &[]),
        };
        // logical = original + shift for the originals between edited slots
        let mut shift: i128 = 0;
        let i = i128::from(i);
        for (&ord, vs) in edits {
            let slot = i128::from(ord) + shift;
            if i < slot {
                return Some(Loc::Orig((i - shift) as u64));
            }
            if i < slot + vs.len() as i128 {
                return Some(Loc::Edit(ord, (i - slot) as usize));
            }
            shift += vs.len() as i128 - 1;
        }
        let o = i - shift;
        if o < i128::from(self.count) {
            return Some(Loc::Orig(o as u64));
        }
        let j = usize::try_from(o - i128::from(self.count)).ok()?;
        (j < tail.len()).then_some(Loc::Tail(j))
    }
}

/// Reads the children of a node in windows, in ascending order.
pub(super) struct Reader {
    idx: u32,
    buf: VecDeque<ChildInfo>,
}

impl Reader {
    pub fn new(idx: u32) -> Self {
        Self {
            idx,
            buf: VecDeque::new(),
        }
    }

    pub fn info(&mut self, ctx: &Ctx, ord: u64) -> Result<ChildInfo, String> {
        while self.buf.front().is_some_and(|c| c.ordinal < ord) {
            self.buf.pop_front();
        }
        if self.buf.front().is_none_or(|c| c.ordinal != ord) {
            self.buf = ctx
                .doc()
                .children(NodeRef::Big(self.idx), ord, CHUNK)
                .into();
        }
        match self.buf.pop_front() {
            Some(c) if c.ordinal == ord => Ok(c),
            _ => Err(format!(
                "cannot read child {ord} of the container #{} — the document changed?",
                self.idx
            )),
        }
    }
}

pub(super) fn child_info(ctx: &Ctx, idx: u32, ord: u64) -> Result<ChildInfo, String> {
    Reader::new(idx).info(ctx, ord)
}

/// The value of a child: a node if it is big, else parsed.
pub(super) fn child_lv(ctx: &Ctx, info: &ChildInfo) -> Result<Lv, String> {
    if let Some(b) = info.big
        && info.kind.is_container()
    {
        return Ok(Lv::N(Rc::new(Node::from_info(ctx, b)?)));
    }
    let end = ctx.doc().value_end(info);
    let len = end.saturating_sub(info.value);
    if len > ctx.limit {
        return Err(format!(
            "the value at byte {} is {len} bytes, more than the {} MiB a value may have",
            info.value,
            ctx.limit >> 20
        ));
    }
    let bytes = ctx.src.read_range(info.value, end);
    val::parse(&bytes, ctx.depth).map(Lv::V).map_err(|e| {
        format!(
            "not valid JSON at byte {}: {}",
            info.value + e.offset as u64,
            e.msg
        )
    })
}

/// The decoded key of an object member.
pub(super) fn key_bytes(ctx: &Ctx, info: &ChildInfo) -> Result<Vec<u8>, String> {
    let k = info.key.ok_or("an object member without a key")?;
    let w = ctx.src.window(k, KEY_MAX + 64);
    let (s, cut) = decode_string(w.bytes(), k, KEY_MAX);
    if cut {
        return Err(format!("the key at byte {k} is longer than 1 MiB"));
    }
    Ok(s.into_bytes())
}

pub(super) fn key_val(ctx: &Ctx, info: &ChildInfo) -> Result<Val, String> {
    key_bytes(ctx, info).map(Val::utf8_str)
}

/// key → ordinal of a big object; a key twice is an error (which value would jq see?).
fn key_index(ctx: &Ctx, n: &Node) -> Result<Rc<KeyIndex>, String> {
    if let Some(m) = super::key_cache(n.idx) {
        return Ok(m);
    }
    let mut m = HashMap::new();
    let mut rd = Reader::new(n.idx);
    for ord in 0..n.count {
        if ord % 4096 == 0
            && let Some(p) = poisoned()
        {
            return Err(p);
        }
        let info = rd.info(ctx, ord)?;
        let k = key_bytes(ctx, &info)?;
        if m.insert(k, ord).is_some() {
            return Err(format!(
                "the object at byte {} has the key {:?} twice — it cannot be updated by key",
                n.start,
                String::from_utf8_lossy(&key_bytes(ctx, &info)?)
            ));
        }
    }
    let m = Rc::new(m);
    super::cache_keys(n.idx, n.count, m.clone());
    Ok(m)
}

/// The changed original members of an object node: ordinal → new value, or deleted.
pub(super) type Members = BTreeMap<u64, Option<Lv>>;

/// A member of an object node.
enum Found {
    Orig(u64),
    Added(usize),
    Missing,
}

fn find(ctx: &Ctx, n: &Node, key: &Val) -> Result<Found, String> {
    let (set, added): (Option<&Members>, &[(Val, Lv)]) = match &n.patch {
        Patch::Obj { set, added } => (Some(set), added),
        _ => (None, &[]),
    };
    if let Val::TStr(k) = key {
        let ix = key_index(ctx, n)?;
        if let Some(&ord) = ix.get(k.as_ref() as &[u8])
            && !set.is_some_and(|s| matches!(s.get(&ord), Some(None)))
        {
            return Ok(Found::Orig(ord));
        }
    }
    Ok(added
        .iter()
        .position(|(k, _)| k == key)
        .map_or(Found::Missing, Found::Added))
}

/// The current value of an original member / element.
fn current(ctx: &Ctx, n: &Node, ord: u64) -> Result<Lv, String> {
    if let Patch::Obj { set, .. } = &n.patch
        && let Some(Some(v)) = set.get(&ord)
    {
        return Ok(v.clone());
    }
    child_lv(ctx, &child_info(ctx, n.idx, ord)?)
}

/// The logical children of a node, from a position, with their keys if wanted.
pub(super) struct Kids {
    ctx: Rc<Ctx>,
    node: Rc<Node>,
    rd: Reader,
    ord: u64,
    queue: VecDeque<Lv>,
    tail: usize,
    keys: bool,
    done: bool,
}

impl Kids {
    pub fn new(ctx: Rc<Ctx>, node: Rc<Node>, keys: bool) -> Self {
        Self {
            rd: Reader::new(node.idx),
            ctx,
            node,
            ord: 0,
            queue: VecDeque::new(),
            tail: 0,
            keys,
            done: false,
        }
    }

    /// From the logical array position `i`.
    pub fn at(ctx: Rc<Ctx>, node: Rc<Node>, i: u64) -> Self {
        let loc = node.locate(i);
        let mut k = Self::new(ctx, node, false);
        match loc {
            None => k.done = true,
            Some(Loc::Orig(o)) => k.ord = o,
            Some(Loc::Edit(o, j)) => {
                if let Patch::Arr { edits, .. } = &k.node.patch {
                    k.queue = edits
                        .get(&o)
                        .map(|v| v.iter().skip(j).cloned().collect())
                        .unwrap_or_default();
                }
                k.ord = o + 1;
            }
            Some(Loc::Tail(j)) => {
                k.ord = k.node.count;
                k.tail = j;
            }
        }
        k
    }

    fn step(&mut self) -> Result<Option<(Option<Val>, Lv)>, String> {
        loop {
            if let Some(v) = self.queue.pop_front() {
                return Ok(Some((None, v)));
            }
            if self.done {
                return Ok(None);
            }
            if self.ord.is_multiple_of(1024)
                && let Some(p) = poisoned()
            {
                return Err(p);
            }
            let ctx = self.ctx.clone();
            if self.ord < self.node.count {
                let ord = self.ord;
                self.ord += 1;
                match &self.node.patch {
                    Patch::Arr { edits, .. } if edits.contains_key(&ord) => {
                        self.queue = edits.get(&ord).cloned().unwrap_or_default().into();
                    }
                    Patch::Obj { set, .. } if set.contains_key(&ord) => {
                        if let Some(Some(v)) = set.get(&ord) {
                            let v = v.clone();
                            let k = if self.keys {
                                let info = self.rd.info(&ctx, ord)?;
                                Some(key_val(&ctx, &info)?)
                            } else {
                                None
                            };
                            return Ok(Some((k, v)));
                        }
                    }
                    _ => {
                        let info = self.rd.info(&ctx, ord)?;
                        let k = if self.keys && self.node.obj {
                            Some(key_val(&ctx, &info)?)
                        } else {
                            None
                        };
                        return Ok(Some((k, child_lv(&ctx, &info)?)));
                    }
                }
                continue;
            }
            let j = self.tail;
            self.tail += 1;
            match &self.node.patch {
                Patch::Arr { tail, .. } if j < tail.len() => {
                    return Ok(tail.get(j).map(|v| (None, v.clone())));
                }
                Patch::Obj { added, .. } if j < added.len() => {
                    return Ok(added.get(j).map(|(k, v)| (Some(k.clone()), v.clone())));
                }
                _ => {
                    self.done = true;
                    return Ok(None);
                }
            }
        }
    }
}

impl Iterator for Kids {
    type Item = Result<(Option<Val>, Lv), String>;
    fn next(&mut self) -> Option<Self::Item> {
        match self.step() {
            Ok(x) => x.map(Ok),
            Err(e) => {
                self.done = true;
                self.queue.clear();
                Some(Err(e))
            }
        }
    }
}

// ---------------- materializing ----------------

/// Approximate JSON size of `v`, counted up to `cap`.
pub(super) fn approx(v: &Val, cap: u64) -> u64 {
    let mut n = 0u64;
    let mut stack = vec![v];
    while let Some(v) = stack.pop() {
        n += match v {
            Val::Null | Val::Bool(_) => 5,
            Val::Num(_) => 8,
            Val::BStr(b) | Val::TStr(b) => b.len() as u64 + 2,
            Val::Arr(a) => {
                stack.extend(a.iter());
                2 + a.len() as u64
            }
            Val::Obj(o) => {
                for (k, v) in o.iter() {
                    stack.push(k);
                    stack.push(v);
                }
                2 + 2 * o.len() as u64
            }
        };
        if n > cap {
            break;
        }
    }
    n
}

impl Budget {
    /// `lv` as a plain value, charging its size.
    pub fn val(&mut self, lv: Lv) -> Result<Val, String> {
        match lv {
            Lv::V(v) => {
                self.take(approx(&v, self.left().saturating_add(1)))?;
                Ok(v)
            }
            Lv::N(n) => self.node(&n),
        }
    }

    /// Charges the size of `lv` without converting it.
    pub fn charge(&mut self, lv: &Lv) -> Result<(), String> {
        match lv {
            Lv::V(v) => self.take(approx(v, self.left().saturating_add(1))),
            Lv::N(n) => self.take(n.end.saturating_sub(n.start)),
        }
    }

    pub fn node(&mut self, n: &Rc<Node>) -> Result<Val, String> {
        let ctx = need_ctx()?;
        if n.is_plain() {
            self.take(n.end.saturating_sub(n.start))?;
            let bytes = ctx.src.read_range(n.start, n.end);
            return val::parse(&bytes, ctx.depth).map_err(|e| {
                format!(
                    "not valid JSON at byte {}: {}",
                    n.start + e.offset as u64,
                    e.msg
                )
            });
        }
        self.take(2)?;
        let kids = Kids::new(ctx, n.clone(), n.obj);
        if n.obj {
            let mut m = Map::default();
            for kv in kids {
                let (k, v) = kv?;
                let k = k.unwrap_or_default();
                self.take(approx(&k, self.left().saturating_add(1)) + 1)?;
                let v = self.val(v)?;
                m.insert(k, v);
            }
            Ok(Val::obj(m))
        } else {
            let mut a = Vec::new();
            for kv in kids {
                let v = self.val(kv?.1)?;
                self.take(1)?;
                a.push(v);
            }
            Ok(Val::Arr(jaq_json::Rc::new(a)))
        }
    }
}

/// `lv` as a plain value within one budget; `Err` with the message.
pub(super) fn materialize(lv: Lv) -> Result<Val, String> {
    Budget::new().val(lv)
}

fn mat_exn<'a>(lv: Lv) -> Result<Val, Exn<'a, Lv>> {
    materialize(lv).map_err(exn)
}

/// Whether `new` is the original `orig` unchanged (same node, or an equal plain value).
pub(super) fn same(new: &Lv, orig: &Lv) -> bool {
    match (new, orig) {
        (Lv::N(a), Lv::N(b)) => {
            Rc::ptr_eq(a, b) || (a.start == b.start && a.is_plain() && b.is_plain())
        }
        (Lv::V(a), Lv::V(b)) => crate::jq::val::identical(a, b),
        _ => false,
    }
}

// ---------------- updates of a node ----------------

/// Runs `f` on the node (copied if shared) and accounts the change of its patch entries.
fn edit<R>(rc: &mut Rc<Node>, f: impl FnOnce(&mut Node) -> R) -> Result<R, String> {
    let n = Rc::make_mut(rc);
    let before = n.patch.entries();
    let r = f(n);
    let after = n.patch.entries();
    live_add(after as isize - before as isize)?;
    Ok(r)
}

fn arr_patch(n: &mut Node) -> (&mut BTreeMap<u64, Vec<Lv>>, &mut Vec<Lv>) {
    if !matches!(n.patch, Patch::Arr { .. }) {
        n.patch = Patch::Arr {
            edits: BTreeMap::new(),
            tail: Vec::new(),
        };
    }
    match &mut n.patch {
        Patch::Arr { edits, tail } => (edits, tail),
        _ => unreachable!("set above"),
    }
}

fn obj_patch(n: &mut Node) -> (&mut Members, &mut Vec<(Val, Lv)>) {
    if !matches!(n.patch, Patch::Obj { .. }) {
        n.patch = Patch::Obj {
            set: BTreeMap::new(),
            added: Vec::new(),
        };
    }
    match &mut n.patch {
        Patch::Obj { set, added } => (set, added),
        _ => unreachable!("set above"),
    }
}

/// Sets the array position `loc` to `y` (`None`: removes it).
fn arr_set(ctx: &Ctx, rc: &mut Rc<Node>, loc: Loc, y: Option<Lv>) -> Result<(), String> {
    let orig = match loc {
        Loc::Orig(ord) => Some(child_lv(ctx, &child_info(ctx, rc.idx, ord)?)?),
        _ => None,
    };
    if let (Some(o), Some(y)) = (&orig, &y)
        && same(y, o)
    {
        return Ok(());
    }
    edit(rc, |n| {
        let (edits, tail) = arr_patch(n);
        match loc {
            Loc::Orig(ord) => {
                edits.insert(ord, y.into_iter().collect());
            }
            Loc::Edit(ord, j) => {
                if let Some(v) = edits.get_mut(&ord) {
                    match y {
                        Some(y) => {
                            if let Some(slot) = v.get_mut(j) {
                                *slot = y;
                            }
                        }
                        None => {
                            if j < v.len() {
                                v.remove(j);
                            }
                        }
                    }
                }
            }
            Loc::Tail(j) => match y {
                Some(y) => {
                    if let Some(slot) = tail.get_mut(j) {
                        *slot = y;
                    }
                }
                None => {
                    if j < tail.len() {
                        tail.remove(j);
                    }
                }
            },
        }
    })
}

/// Inserts `items` at the logical array position `i`.
fn arr_insert(ctx: &Ctx, rc: &mut Rc<Node>, i: u64, items: Vec<Lv>) -> Result<(), String> {
    if items.is_empty() {
        return Ok(());
    }
    let loc = rc.locate(i);
    let orig = match loc {
        Some(Loc::Orig(ord)) => Some(child_lv(ctx, &child_info(ctx, rc.idx, ord)?)?),
        _ => None,
    };
    edit(rc, |n| {
        let (edits, tail) = arr_patch(n);
        match loc {
            None => tail.extend(items),
            Some(Loc::Orig(ord)) => {
                let mut v = items;
                v.extend(orig);
                edits.insert(ord, v);
            }
            Some(Loc::Edit(ord, j)) => {
                if let Some(v) = edits.get_mut(&ord) {
                    let j = j.min(v.len());
                    v.splice(j..j, items);
                }
            }
            Some(Loc::Tail(j)) => {
                let j = j.min(tail.len());
                tail.splice(j..j, items);
            }
        }
    })
}

/// `PosUsize` of jaq: (non-negative, magnitude) of an integer.
fn pos_usize(v: &Val) -> Option<(bool, usize)> {
    match v {
        Val::Num(n @ (Num::Int(_) | Num::BigInt(_))) => match n.as_isize() {
            Some(i) => Some((i >= 0, i.unsigned_abs())),
            // beyond isize: as far out as it gets
            None => Some((!n.to_string().starts_with('-'), usize::MAX)),
        },
        _ => None,
    }
}

fn wrap((pos, m): (bool, usize), len: usize) -> Option<usize> {
    if pos { Some(m) } else { len.checked_sub(m) }
}

/// The (skip, take) of a slice of `len` (jaq's `skip_take`); `Err`: a bound is not an integer.
fn skip_take(start: Option<&Val>, end: Option<&Val>, len: usize) -> Result<(usize, usize), Error> {
    let bound = |b: Option<&Val>, default: usize| -> Result<usize, Error> {
        match b {
            None | Some(Val::Null) => Ok(default),
            Some(v) => {
                let p = pos_usize(v)
                    .ok_or_else(|| conv_err(jaq_core::Error::typ(v.clone(), "integer")))?;
                Ok(wrap(p, len).unwrap_or(0).min(len))
            }
        }
    };
    let from = bound(start, 0)?;
    let upto = bound(end, len)?;
    Ok((from, upto.saturating_sub(from)))
}

/// `start` / `end` of a range object.
fn range_of(o: &Val) -> (Option<Val>, Option<Val>) {
    match o {
        Val::Obj(m) => (
            m.get(&Val::utf8_str("start")).cloned(),
            m.get(&Val::utf8_str("end")).cloned(),
        ),
        _ => (None, None),
    }
}

fn opt_val(v: Option<&Lv>) -> Result<Option<Val>, String> {
    v.map(|v| materialize(v.clone())).transpose()
}

// ---------------- plain values: Val's code with Lv results ----------------

/// The first exception of a filter run inside `Val`'s update code.
struct Stash<'a>(RefCell<Option<Exn<'a, Lv>>>);

impl<'a> Stash<'a> {
    fn new() -> Self {
        Self(RefCell::new(None))
    }

    fn failed(&self) -> bool {
        self.0.borrow().is_some()
    }

    fn keep(&self, e: Exn<'a, Lv>) {
        let mut s = self.0.borrow_mut();
        if s.is_none() {
            *s = Some(e);
        }
    }

    /// The outputs of `f(x)` as `Val`s; after an exception (kept), nothing more.
    fn run<'s, I: Iterator<Item = ValX<'a>> + 's>(
        &'s self,
        f: &impl Fn(Lv) -> I,
        x: Val,
    ) -> impl Iterator<Item = jaq_core::ValX<'static, Val>> + 's {
        let it = (!self.failed()).then(|| f(Lv::V(x)));
        it.into_iter().flatten().map_while(move |r| {
            if self.failed() {
                return None;
            }
            match r.and_then(mat_exn) {
                Ok(v) => Some(Ok(v)),
                Err(e) => {
                    self.keep(e);
                    None
                }
            }
        })
    }

    fn finish(self, r: jaq_core::ValX<'_, Val>) -> ValX<'a> {
        if let Some(e) = self.0.into_inner() {
            return Err(e);
        }
        match r {
            Ok(v) => Ok(Lv::V(v)),
            // `Val`'s own errors (bad index, wrong type): plain errors
            Err(e) => match e.get_err() {
                Ok(e) => Err(Exn::from(conv_err(e))),
                Err(_) => Err(exn("unexpected control flow")),
            },
        }
    }
}

// ---------------- ValT ----------------

impl From<bool> for Lv {
    fn from(b: bool) -> Self {
        Self::V(Val::from(b))
    }
}

impl From<isize> for Lv {
    fn from(i: isize) -> Self {
        Self::V(Val::from(i))
    }
}

impl From<usize> for Lv {
    fn from(i: usize) -> Self {
        Self::V(Val::from(i))
    }
}

impl From<f64> for Lv {
    fn from(f: f64) -> Self {
        Self::V(Val::from(f))
    }
}

impl From<String> for Lv {
    fn from(s: String) -> Self {
        Self::V(Val::from(s))
    }
}

impl From<jaq_core::val::Range<Lv>> for Lv {
    fn from(r: jaq_core::val::Range<Lv>) -> Self {
        let mut b = Budget::new();
        let mut conv = |v: Option<Lv>| match v.map(|v| b.val(v)).transpose() {
            Ok(v) => v,
            Err(e) => {
                poison(e);
                None
            }
        };
        let (s, e) = (conv(r.start), conv(r.end));
        Self::V(Val::from(s..e))
    }
}

impl FromIterator<Lv> for Lv {
    fn from_iter<T: IntoIterator<Item = Lv>>(iter: T) -> Self {
        let mut b = Budget::new();
        let mut out = Vec::new();
        for x in iter {
            match b.val(x).and_then(|v| b.take(1).map(|()| v)) {
                Ok(v) => out.push(v),
                Err(e) => {
                    poison(e);
                    return Self::V(Val::Arr(jaq_json::Rc::new(Vec::new())));
                }
            }
        }
        Self::V(Val::Arr(jaq_json::Rc::new(out)))
    }
}

fn rank_v(v: &Val) -> u8 {
    match v {
        Val::Null => 0,
        Val::Bool(_) => 1,
        Val::Num(_) => 2,
        Val::BStr(_) | Val::TStr(_) => 3,
        Val::Arr(_) => 4,
        Val::Obj(_) => 5,
    }
}

impl Lv {
    fn rank(&self) -> u8 {
        match self {
            Self::V(v) => rank_v(v),
            Self::N(n) => {
                if n.obj {
                    5
                } else {
                    4
                }
            }
        }
    }

    /// Both as plain values (or the poison error).
    fn both(&self, other: &Self) -> Option<(Val, Val)> {
        match (materialize(self.clone()), materialize(other.clone())) {
            (Ok(a), Ok(b)) => Some((a, b)),
            (Err(e), _) | (_, Err(e)) => {
                poison(e);
                None
            }
        }
    }
}

impl Lv {
    /// Container length (0 for scalars).
    fn clen(&self) -> u64 {
        match self {
            Self::V(Val::Arr(a)) => a.len() as u64,
            Self::V(Val::Obj(o)) => o.len() as u64,
            Self::N(n) => n.len(),
            _ => 0,
        }
    }

    /// The elements of an array, lazily (`None`: poisoned on a read error).
    fn elems(&self) -> Box<dyn Iterator<Item = Option<Lv>>> {
        match self {
            Self::V(Val::Arr(a)) => {
                Box::new(a.as_ref().clone().into_iter().map(|v| Some(Lv::V(v))))
            }
            Self::N(n) => match need_ctx() {
                Ok(ctx) => Box::new(Kids::new(ctx, n.clone(), false).map(|kv| match kv {
                    Ok((_, v)) => Some(v),
                    Err(e) => {
                        poison(e);
                        None
                    }
                })),
                Err(e) => {
                    poison(e);
                    Box::new(std::iter::once(None))
                }
            },
            _ => Box::new(std::iter::empty()),
        }
    }

    /// Arrays element by element (a node is read, not materialized).
    fn cmp_arrays(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        let (mut a, mut b) = (self.elems(), other.elems());
        loop {
            match (a.next(), b.next()) {
                (None, None) => return Ordering::Equal,
                (None, Some(_)) => return Ordering::Less,
                (Some(_), None) => return Ordering::Greater,
                (Some(Some(x)), Some(Some(y))) => match x.cmp(&y) {
                    Ordering::Equal => {}
                    o => return o,
                },
                // a read error: poisoned, the result does not matter
                _ => return Ordering::Equal,
            }
        }
    }
}

impl PartialEq for Lv {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::V(a), Self::V(b)) => a == b,
            _ => {
                if same(self, other) {
                    return true;
                }
                if self.rank() != other.rank() || self.clen() != other.clen() {
                    return false;
                }
                if self.rank() == 4 {
                    return self.cmp_arrays(other) == std::cmp::Ordering::Equal;
                }
                self.both(other).is_some_and(|(a, b)| a == b)
            }
        }
    }
}

impl Eq for Lv {}

impl PartialOrd for Lv {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Lv {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self, other) {
            (Self::V(a), Self::V(b)) => a.cmp(b),
            _ => {
                let (ra, rb) = (self.rank(), other.rank());
                if ra != rb {
                    return ra.cmp(&rb);
                }
                if same(self, other) {
                    return Ordering::Equal;
                }
                if ra == 4 {
                    return self.cmp_arrays(other);
                }
                // objects: an empty one is the least (`isobject` is `. >= {}`)
                let (la, lb) = (self.clen(), other.clen());
                if la == 0 || lb == 0 {
                    return (la > 0).cmp(&(lb > 0));
                }
                self.both(other).map_or(Ordering::Equal, |(a, b)| a.cmp(&b))
            }
        }
    }
}

impl fmt::Display for Lv {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::V(v) => v.fmt(f),
            Self::N(n) => {
                if n.is_plain()
                    && n.end.saturating_sub(n.start) <= SHOW_MAX
                    && let Ok(v) = materialize(self.clone())
                {
                    return v.fmt(f);
                }
                f.write_str(&n.describe())
            }
        }
    }
}

impl fmt::Debug for Lv {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Arithmetic: plain values as `Val` does; a node with an object / array `+` (patched), else
/// materialized (within the limit) when the types fit, else the type error.
fn arith(
    l: Lv,
    r: Lv,
    op: jaq_core::ops::Math,
    fits: fn(u8, u8) -> bool,
    f: fn(Val, Val) -> jaq_core::ValR<Val>,
) -> ValR {
    match (l, r) {
        (Lv::V(a), Lv::V(b)) => conv(f(a, b)),
        (l, r) => {
            if !fits(l.rank(), r.rank()) {
                return Err(Error::math(l, op, r));
            }
            let a = materialize(l).map_err(err)?;
            let b = materialize(r).map_err(err)?;
            conv(f(a, b))
        }
    }
}

impl std::ops::Add for Lv {
    type Output = ValR;
    fn add(self, rhs: Self) -> ValR {
        use jaq_core::ops::Math;
        match (self, rhs) {
            (Lv::V(Val::Null), x) | (x, Lv::V(Val::Null)) => Ok(x),
            (Lv::N(mut n), r) if n.obj && r.rank() == 5 => {
                let ctx = need_ctx().map_err(err)?;
                let members: Vec<(Val, Lv)> = match r {
                    Lv::V(Val::Obj(o)) => unrc(o).into_iter().map(|(k, v)| (k, Lv::V(v))).collect(),
                    Lv::N(m) => Kids::new(ctx.clone(), m, true)
                        .map(|kv| kv.map(|(k, v)| (k.unwrap_or_default(), v)))
                        .collect::<Result<_, _>>()
                        .map_err(err)?,
                    _ => Vec::new(),
                };
                for (k, v) in members {
                    let found = find(&ctx, &n, &k).map_err(err)?;
                    match found {
                        Found::Orig(ord) => {
                            let orig = child_lv(&ctx, &child_info(&ctx, n.idx, ord).map_err(err)?)
                                .map_err(err)?;
                            let unchanged = same(&v, &orig);
                            edit(&mut n, |n| {
                                let (set, _) = obj_patch(n);
                                if unchanged {
                                    set.remove(&ord);
                                } else {
                                    set.insert(ord, Some(v));
                                }
                            })
                            .map_err(err)?;
                        }
                        Found::Added(j) => {
                            edit(&mut n, |n| {
                                if let Some(slot) = obj_patch(n).1.get_mut(j) {
                                    slot.1 = v;
                                }
                            })
                            .map_err(err)?;
                        }
                        Found::Missing => {
                            edit(&mut n, |n| obj_patch(n).1.push((k, v))).map_err(err)?
                        }
                    }
                }
                Ok(Lv::N(n))
            }
            (Lv::N(mut n), r) if !n.obj && r.rank() == 4 => {
                let items: Vec<Lv> = match r {
                    Lv::V(Val::Arr(a)) => unrc(a).into_iter().map(Lv::V).collect(),
                    Lv::N(m) => {
                        let ctx = need_ctx().map_err(err)?;
                        Kids::new(ctx, m, false)
                            .map(|kv| kv.map(|(_, v)| v))
                            .collect::<Result<_, _>>()
                            .map_err(err)?
                    }
                    _ => Vec::new(),
                };
                if live() + items.len() > super::LIVE_LIMIT {
                    return Err(err(too_many()));
                }
                edit(&mut n, |n| arr_patch(n).1.extend(items)).map_err(err)?;
                Ok(Lv::N(n))
            }
            (l, r) => arith(l, r, Math::Add, |a, b| a == b && a >= 3, |a, b| a + b),
        }
    }
}

fn live() -> usize {
    super::live()
}

impl std::ops::Sub for Lv {
    type Output = ValR;
    fn sub(self, rhs: Self) -> ValR {
        arith(
            self,
            rhs,
            jaq_core::ops::Math::Sub,
            |a, b| a == 4 && b == 4,
            |a, b| a - b,
        )
    }
}

impl std::ops::Mul for Lv {
    type Output = ValR;
    fn mul(self, rhs: Self) -> ValR {
        arith(
            self,
            rhs,
            jaq_core::ops::Math::Mul,
            |a, b| a == 5 && b == 5,
            |a, b| a * b,
        )
    }
}

impl std::ops::Div for Lv {
    type Output = ValR;
    fn div(self, rhs: Self) -> ValR {
        arith(
            self,
            rhs,
            jaq_core::ops::Math::Div,
            |_, _| false,
            |a, b| a / b,
        )
    }
}

impl std::ops::Rem for Lv {
    type Output = ValR;
    fn rem(self, rhs: Self) -> ValR {
        arith(
            self,
            rhs,
            jaq_core::ops::Math::Rem,
            |_, _| false,
            |a, b| a % b,
        )
    }
}

impl std::ops::Neg for Lv {
    type Output = ValR;
    fn neg(self) -> ValR {
        match self {
            Lv::V(v) => conv(-v),
            n => Err(Error::typ(n, "number")),
        }
    }
}

impl jaq_core::ValT for Lv {
    fn from_num(n: &str) -> ValR {
        conv(Val::from_num(n))
    }

    fn from_map<I: IntoIterator<Item = (Self, Self)>>(iter: I) -> ValR {
        let mut b = Budget::new();
        let mut m = Map::default();
        for (k, v) in iter {
            let k = b.val(k).map_err(err)?;
            let v = b.val(v).map_err(err)?;
            m.insert(k, v);
        }
        Ok(Lv::V(Val::obj(m)))
    }

    fn key_values(self) -> BoxIter<'static, jaq_core::ValR<(Self, Self), Self>> {
        match self {
            Lv::V(v) => Box::new(
                v.key_values()
                    .map(|r| r.map(|(k, v)| (Lv::V(k), Lv::V(v))).map_err(conv_err)),
            ),
            Lv::N(n) => match need_ctx() {
                Ok(ctx) => {
                    let obj = n.obj;
                    let mut i = 0isize;
                    Box::new(Kids::new(ctx, n, obj).map(move |kv| {
                        let (k, v) = kv.map_err(err)?;
                        let k = match k {
                            Some(k) => Lv::V(k),
                            None => {
                                i += 1;
                                Lv::from(i - 1)
                            }
                        };
                        Ok((k, v))
                    }))
                }
                Err(e) => box_once(Err(err(e))),
            },
        }
    }

    fn values(self) -> Box<dyn Iterator<Item = ValR>> {
        match self {
            Lv::V(v) => Box::new(v.values().map(conv)),
            Lv::N(n) => match need_ctx() {
                Ok(ctx) => {
                    Box::new(Kids::new(ctx, n, false).map(|kv| kv.map(|(_, v)| v).map_err(err)))
                }
                Err(e) => box_once(Err(err(e))),
            },
        }
    }

    fn index(self, index: &Self) -> ValR {
        match self {
            Lv::V(v) => {
                let i = materialize(index.clone()).map_err(err)?;
                conv(v.index(&i))
            }
            Lv::N(n) => {
                let ctx = need_ctx().map_err(err)?;
                if let Some(p) = poisoned() {
                    return Err(err(p));
                }
                let i = match index {
                    Lv::V(i) => i.clone(),
                    other => return Err(Error::index(Lv::N(n), other.clone())),
                };
                if n.obj {
                    return match find(&ctx, &n, &i).map_err(err)? {
                        Found::Orig(ord) => current(&ctx, &n, ord).map_err(err),
                        Found::Added(j) => Ok(match &n.patch {
                            Patch::Obj { added, .. } => added.get(j).map(|kv| kv.1.clone()),
                            _ => None,
                        }
                        .unwrap_or(Lv::V(Val::Null))),
                        Found::Missing => Ok(Lv::V(Val::Null)),
                    };
                }
                match &i {
                    Val::Num(Num::Int(_) | Num::BigInt(_)) => {
                        let len = usize::try_from(n.len()).unwrap_or(usize::MAX);
                        let at = pos_usize(&i)
                            .and_then(|p| wrap(p, len))
                            .filter(|&j| j < len);
                        match at {
                            Some(j) => Kids::at(ctx, n, j as u64)
                                .next()
                                .transpose()
                                .map(|kv| kv.map_or(Lv::V(Val::Null), |kv| kv.1))
                                .map_err(err),
                            None => Ok(Lv::V(Val::Null)),
                        }
                    }
                    Val::Arr(_) | Val::Obj(_) => {
                        let a = materialize(Lv::N(n)).map_err(err)?;
                        conv(a.index(&i))
                    }
                    _ => Err(Error::index(Lv::N(n), index.clone())),
                }
            }
        }
    }

    fn range(self, range: jaq_core::val::Range<&Self>) -> ValR {
        let start = opt_val(range.start).map_err(err)?;
        let end = opt_val(range.end).map_err(err)?;
        match self {
            Lv::V(v) => conv(v.range(start.as_ref()..end.as_ref())),
            Lv::N(n) if !n.obj => {
                let ctx = need_ctx().map_err(err)?;
                let len = usize::try_from(n.len()).unwrap_or(usize::MAX);
                let (skip, take) = skip_take(start.as_ref(), end.as_ref(), len)?;
                let mut b = Budget::new();
                let mut out = Vec::new();
                for kv in Kids::at(ctx, n, skip as u64).take(take) {
                    out.push(b.val(kv.map_err(err)?.1).map_err(err)?);
                }
                Ok(Lv::V(Val::Arr(jaq_json::Rc::new(out))))
            }
            n => Err(Error::typ(n, "rangeable (array or string)")),
        }
    }

    fn map_values<'a, I: Iterator<Item = ValX<'a>>>(
        self,
        opt: Opt,
        f: impl Fn(Self) -> I,
    ) -> ValX<'a> {
        match self {
            Lv::V(v) => {
                let s = Stash::new();
                let r = v.map_values(opt, |x| s.run(&f, x));
                s.finish(r)
            }
            Lv::N(n) => map_values_node(n, f),
        }
    }

    fn map_index<'a, I: Iterator<Item = ValX<'a>>>(
        self,
        index: &Self,
        opt: Opt,
        f: impl Fn(Self) -> I,
    ) -> ValX<'a> {
        match self {
            Lv::V(v) => {
                let i = mat_exn(index.clone())?;
                let s = Stash::new();
                let r = v.map_index(&i, opt, |x| s.run(&f, x));
                s.finish(r)
            }
            Lv::N(n) => map_index_node(n, index, opt, f),
        }
    }

    fn map_range<'a, I: Iterator<Item = ValX<'a>>>(
        self,
        range: jaq_core::val::Range<&Self>,
        opt: Opt,
        f: impl Fn(Self) -> I,
    ) -> ValX<'a> {
        let start = opt_val(range.start).map_err(exn)?;
        let end = opt_val(range.end).map_err(exn)?;
        match self {
            Lv::V(v) => {
                let s = Stash::new();
                let r = v.map_range(start.as_ref()..end.as_ref(), opt, |x| s.run(&f, x));
                s.finish(r)
            }
            Lv::N(n) if !n.obj => map_range_node(n, start, end, f),
            n => opt.fail(n, |v| Exn::from(Error::typ(v, "array"))),
        }
    }

    fn as_bool(&self) -> bool {
        match self {
            Lv::V(v) => v.as_bool(),
            Lv::N(_) => true,
        }
    }

    fn into_string(self) -> Self {
        match self {
            Lv::V(v) => Lv::V(v.into_string()),
            n => match materialize(n) {
                Ok(v) => Lv::V(v.into_string()),
                Err(e) => {
                    poison(e);
                    Lv::V(Val::Null)
                }
            },
        }
    }
}

fn map_values_node<'a, I: Iterator<Item = ValX<'a>>>(n: Rc<Node>, f: impl Fn(Lv) -> I) -> ValX<'a> {
    let ctx = need_ctx().map_err(exn)?;
    if let Some(p) = poisoned() {
        return Err(exn(p));
    }
    let mut rd = Reader::new(n.idx);
    let base = live();
    let over = |entries: usize| base + entries > super::LIVE_LIMIT;
    let patch = if n.obj {
        let (old_set, old_added) = match &n.patch {
            Patch::Obj { set, added } => (set.clone(), added.clone()),
            _ => (BTreeMap::new(), Vec::new()),
        };
        let mut set = BTreeMap::new();
        for ord in 0..n.count {
            if ord % 1024 == 0
                && let Some(p) = poisoned()
            {
                return Err(exn(p));
            }
            match old_set.get(&ord) {
                Some(None) => {
                    set.insert(ord, None);
                }
                Some(Some(v)) => {
                    let y = f(v.clone()).next().transpose()?;
                    set.insert(ord, y);
                }
                None => {
                    let info = rd.info(&ctx, ord).map_err(exn)?;
                    let orig = child_lv(&ctx, &info).map_err(exn)?;
                    match f(orig.clone()).next().transpose()? {
                        Some(y) if same(&y, &orig) => {}
                        y => {
                            set.insert(ord, y);
                        }
                    }
                }
            }
            if over(set.len()) {
                return Err(exn(too_many()));
            }
        }
        let mut added = Vec::new();
        for (k, v) in old_added {
            if let Some(y) = f(v).next().transpose()? {
                added.push((k, y));
            }
        }
        Patch::Obj { set, added }
    } else {
        let (old_edits, old_tail) = match &n.patch {
            Patch::Arr { edits, tail } => (edits.clone(), tail.clone()),
            _ => (BTreeMap::new(), Vec::new()),
        };
        let mut edits = BTreeMap::new();
        for ord in 0..n.count {
            if ord % 1024 == 0
                && let Some(p) = poisoned()
            {
                return Err(exn(p));
            }
            let outs = match old_edits.get(&ord) {
                Some(vs) => {
                    let mut outs = Vec::new();
                    for v in vs {
                        for y in f(v.clone()) {
                            outs.push(y?);
                        }
                    }
                    outs
                }
                None => {
                    let info = rd.info(&ctx, ord).map_err(exn)?;
                    let orig = child_lv(&ctx, &info).map_err(exn)?;
                    let mut outs = Vec::new();
                    for y in f(orig.clone()) {
                        outs.push(y?);
                    }
                    if let [one] = outs.as_slice()
                        && same(one, &orig)
                    {
                        continue;
                    }
                    outs
                }
            };
            edits.insert(ord, outs);
            if over(edits.len()) {
                return Err(exn(too_many()));
            }
        }
        let mut tail = Vec::new();
        for v in old_tail {
            for y in f(v) {
                tail.push(y?);
            }
        }
        Patch::Arr { edits, tail }
    };
    let entries = patch.entries();
    let node = Node {
        idx: n.idx,
        start: n.start,
        end: n.end,
        count: n.count,
        obj: n.obj,
        patch,
    };
    live_add(entries as isize).map_err(exn)?;
    Ok(Lv::N(Rc::new(node)))
}

fn map_index_node<'a, I: Iterator<Item = ValX<'a>>>(
    mut n: Rc<Node>,
    index: &Lv,
    opt: Opt,
    f: impl Fn(Lv) -> I,
) -> ValX<'a> {
    let ctx = need_ctx().map_err(exn)?;
    if let Some(p) = poisoned() {
        return Err(exn(p));
    }
    if n.obj {
        let key = mat_exn(index.clone())?;
        match find(&ctx, &n, &key).map_err(exn)? {
            Found::Orig(ord) => {
                let cur = current(&ctx, &n, ord).map_err(exn)?;
                let y = f(cur.clone()).next().transpose()?;
                let orig =
                    child_lv(&ctx, &child_info(&ctx, n.idx, ord).map_err(exn)?).map_err(exn)?;
                let unchanged = y.as_ref().is_some_and(|y| same(y, &orig));
                edit(&mut n, |n| {
                    let (set, _) = obj_patch(n);
                    if unchanged {
                        set.remove(&ord);
                    } else {
                        set.insert(ord, y);
                    }
                })
                .map_err(exn)?;
            }
            Found::Added(j) => {
                let cur = match &n.patch {
                    Patch::Obj { added, .. } => added.get(j).map(|kv| kv.1.clone()),
                    _ => None,
                }
                .unwrap_or(Lv::V(Val::Null));
                let y = f(cur).next().transpose()?;
                edit(&mut n, |n| {
                    let (_, added) = obj_patch(n);
                    match y {
                        Some(y) => {
                            if let Some(slot) = added.get_mut(j) {
                                slot.1 = y;
                            }
                        }
                        None => {
                            if j < added.len() {
                                added.remove(j);
                            }
                        }
                    }
                })
                .map_err(exn)?;
            }
            Found::Missing => {
                if let Some(y) = f(Lv::V(Val::Null)).next().transpose()? {
                    edit(&mut n, |n| obj_patch(n).1.push((key, y))).map_err(exn)?;
                }
            }
        }
        return Ok(Lv::N(n));
    }
    let i = mat_exn(index.clone())?;
    if let Val::Obj(_) = i {
        let (s, e) = range_of(&i);
        return map_range_node(n, s, e, f);
    }
    let len = usize::try_from(n.len()).unwrap_or(usize::MAX);
    let at = match pos_usize(&i) {
        None => {
            return opt.fail(Lv::N(n), |_| {
                Exn::from(conv_err(jaq_core::Error::typ(i.clone(), "integer")))
            });
        }
        Some(p) => match wrap(p, len).filter(|&j| j < len) {
            Some(j) => j as u64,
            None => {
                return opt.fail(Lv::N(n), |_| exn(format!("index {i} out of bounds")));
            }
        },
    };
    let loc = n.locate(at).ok_or_else(|| exn("index out of bounds"))?;
    let cur = Kids::at(ctx.clone(), n.clone(), at)
        .next()
        .transpose()
        .map_err(exn)?
        .map_or(Lv::V(Val::Null), |kv| kv.1);
    let y = f(cur).next().transpose()?;
    arr_set(&ctx, &mut n, loc, y).map_err(exn)?;
    Ok(Lv::N(n))
}

fn map_range_node<'a, I: Iterator<Item = ValX<'a>>>(
    mut n: Rc<Node>,
    start: Option<Val>,
    end: Option<Val>,
    f: impl Fn(Lv) -> I,
) -> ValX<'a> {
    let ctx = need_ctx().map_err(exn)?;
    let len = usize::try_from(n.len()).unwrap_or(usize::MAX);
    let (skip, take) = skip_take(start.as_ref(), end.as_ref(), len).map_err(Exn::from)?;
    let mut b = Budget::new();
    let mut slice = Vec::new();
    for kv in Kids::at(ctx.clone(), n.clone(), skip as u64).take(take) {
        slice.push(b.val(kv.map_err(exn)?.1).map_err(exn)?);
    }
    let y = f(Lv::V(Val::Arr(jaq_json::Rc::new(slice))))
        .next()
        .transpose()?;
    let items: Vec<Lv> = match y {
        None => Vec::new(),
        Some(Lv::V(Val::Arr(a))) => unrc(a).into_iter().map(Lv::V).collect(),
        Some(Lv::N(m)) if !m.obj => Kids::new(ctx.clone(), m, false)
            .map(|kv| kv.map(|(_, v)| v))
            .collect::<Result<_, _>>()
            .map_err(exn)?,
        Some(other) => return Err(Exn::from(Error::typ(other, "array"))),
    };
    if live() + take + items.len() > super::LIVE_LIMIT {
        return Err(exn(too_many()));
    }
    for _ in 0..take {
        let loc = n
            .locate(skip as u64)
            .ok_or_else(|| exn("index out of bounds"))?;
        arr_set(&ctx, &mut n, loc, None).map_err(exn)?;
    }
    arr_insert(&ctx, &mut n, skip as u64, items).map_err(exn)?;
    Ok(Lv::N(n))
}

impl jaq_std::ValT for Lv {
    fn into_seq<S: FromIterator<Self>>(self) -> Result<S, Self> {
        match self {
            Lv::V(Val::Arr(a)) => Ok(a.iter().cloned().map(Lv::V).collect()),
            Lv::N(n) if !n.obj => {
                let Ok(ctx) = need_ctx() else {
                    return Err(Lv::N(n));
                };
                let mut b = Budget::new();
                let mut out = Vec::new();
                for kv in Kids::new(ctx, n.clone(), false) {
                    match kv.and_then(|(_, v)| b.charge(&v).map(|()| v)) {
                        Ok(v) => out.push(v),
                        Err(e) => {
                            poison(e);
                            return Err(Lv::N(n));
                        }
                    }
                }
                Ok(out.into_iter().collect())
            }
            other => Err(other),
        }
    }

    fn is_int(&self) -> bool {
        match self {
            Lv::V(v) => v.is_int(),
            Lv::N(_) => false,
        }
    }

    fn as_isize(&self) -> Option<isize> {
        match self {
            Lv::V(v) => v.as_isize(),
            Lv::N(_) => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Lv::V(v) => v.as_f64(),
            Lv::N(_) => None,
        }
    }

    fn is_utf8_str(&self) -> bool {
        matches!(self, Lv::V(v) if v.is_utf8_str())
    }

    fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Lv::V(v) => v.as_bytes(),
            Lv::N(_) => None,
        }
    }

    fn as_sub_str(&self, sub: &[u8]) -> Self {
        match self {
            Lv::V(v) => Lv::V(v.as_sub_str(sub)),
            Lv::N(_) => Lv::V(Val::Null),
        }
    }

    fn from_utf8_bytes(b: impl AsRef<[u8]> + Send + 'static) -> Self {
        Lv::V(Val::from_utf8_bytes(b))
    }
}

/// `Val`'s `has` / `index` without the `null` default ([`Lv`] natives): `Some` if `index` is
/// defined for `v`.
pub(super) fn has_node(n: &Rc<Node>, index: &Val) -> Result<bool, Error> {
    let ctx = need_ctx().map_err(err)?;
    if n.obj {
        return Ok(!matches!(
            find(&ctx, n, index).map_err(err)?,
            Found::Missing
        ));
    }
    match index {
        Val::Num(Num::Int(_) | Num::BigInt(_)) => {
            let len = usize::try_from(n.len()).unwrap_or(usize::MAX);
            Ok(pos_usize(index)
                .and_then(|p| wrap(p, len))
                .is_some_and(|j| j < len))
        }
        Val::Arr(_) | Val::Obj(_) => Ok(true),
        _ => Err(Error::index(Lv::N(n.clone()), Lv::V(index.clone()))),
    }
}
