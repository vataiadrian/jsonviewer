//! The lazy whole-document engine (ARCHITECTURE.md §16.8): runs a jq filter on the whole
//! (edited) document without reading it into memory, and turns the result into edits.
//!
//! - [`Lv`]: the value type. Big containers (in the skeleton) stay [`Lv::N`] nodes: children
//!   are read on access, updates (`|=`, `=`, `del`, object `+`, array `+`) become a patch over
//!   the node. Everything else is a plain `jaq_json::Val` ([`Lv::V`]).
//! - Building or materializing more than [`Ctx::limit`] (8 MiB) of a big container (`map`,
//!   `sort`, `tojson`, `to_entries` on it) fails with a clean error that suggests an update or
//!   Transformed export. More than [`LIVE_LIMIT`] patch entries alive stop the run as well
//!   (`walk(f)` over a huge file).
//! - [`snapshot`]: the parent writes the logical index into a scratch file
//!   ([`crate::edit::IndexView::flatten`]); the worker reads it instead of indexing again.
//! - The 8 `jaq-json` natives are rewritten for [`Lv`] (`funs`), so `jaq_json::defs()` works
//!   unchanged.
//!
//! Single-threaded: the context lives in a thread-local for the duration of [`mutate`].

mod emit;
mod funs;
mod lv;
pub mod snapshot;

#[cfg(test)]
mod tests;

pub use lv::Lv;

/// The engine on lazy values.
pub type LazyProgram = Engine<Lv>;

impl Value for Lv {
    fn natives() -> Vec<jaq_core::native::Fun<jaq_core::data::JustLut<Self>>> {
        funs::funs().collect()
    }

    /// A string error shows as its text (`error("x")`, a converted `Val` error).
    fn error_text(e: jaq_core::Error<Self>) -> String {
        match e.into_val() {
            Lv::V(jaq_json::Val::TStr(s)) => String::from_utf8_lossy(&s).into_owned(),
            other => other.to_string(),
        }
    }
}

use super::edits::RecordEdits;
use super::engine::{Engine, RunEnd, Value};
use crate::config::{Format, IndexConfig};
use crate::edit::EditedSource;
use crate::edit::ops::MAX_BATCH;
use crate::index::Skeleton;
use crate::nav::{Doc, NodeRef};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

/// Patch entries alive (over every node) before the run stops: the edits are capped at
/// [`MAX_BATCH`] anyway; while a node is rebuilt its old and new patch are both alive.
pub const LIVE_LIMIT: usize = 4 * MAX_BATCH;

/// Key → ordinal of a big object's members.
pub(crate) type KeyIndex = HashMap<Vec<u8>, u64>;

/// Keys of a big object kept in a key → ordinal map for lookups.
const KEY_CACHE: u64 = 200_000;

/// What the engine runs on.
pub struct Document {
    /// The logical (edited) document.
    pub src: EditedSource,
    /// Its logical index ([`crate::edit::IndexView::flatten`]).
    pub skel: Skeleton,
    /// The index configuration the skeleton was built with (window budget).
    pub cfg: IndexConfig,
    /// Nesting limit of the parser.
    pub depth: usize,
    /// Most bytes of the document one operation may materialize.
    pub limit: u64,
}

pub(crate) struct Ctx {
    pub src: EditedSource,
    pub skel: Skeleton,
    pub cfg: IndexConfig,
    pub depth: usize,
    pub limit: u64,
    /// Set by an operation that cannot return an error (comparison, `tostring`, `[…]`) when it
    /// would have to materialize too much; the run's result is this error.
    poison: RefCell<Option<String>>,
    live: Cell<usize>,
    keys: RefCell<HashMap<u32, Rc<KeyIndex>>>,
}

impl Ctx {
    pub fn doc(&self) -> Doc<'_, EditedSource> {
        Doc::new(&self.src, &self.skel, &self.cfg)
    }
}

thread_local! {
    static CTX: RefCell<Option<Rc<Ctx>>> = const { RefCell::new(None) };
}

pub(crate) fn ctx() -> Option<Rc<Ctx>> {
    CTX.try_with(|c| c.borrow().clone()).ok().flatten()
}

/// The context, or the error of an operation on a node outside a run.
pub(crate) fn need_ctx() -> Result<Rc<Ctx>, String> {
    ctx().ok_or_else(|| "a lazy value was used outside its run".to_owned())
}

/// Remembers the first error of an infallible operation.
pub(crate) fn poison(msg: String) {
    if let Some(c) = ctx() {
        let mut p = c.poison.borrow_mut();
        if p.is_none() {
            *p = Some(msg);
        }
    }
}

pub(crate) fn poisoned() -> Option<String> {
    ctx().and_then(|c| c.poison.borrow().clone())
}

/// Adds `delta` patch entries; `Err` (and poison) once more than [`LIVE_LIMIT`] are alive.
pub(crate) fn live_add(delta: isize) -> Result<(), String> {
    let Some(c) = ctx() else { return Ok(()) };
    let n = c.live.get().saturating_add_signed(delta);
    c.live.set(n);
    if delta > 0 && n > LIVE_LIMIT {
        let e = too_many();
        poison(e.clone());
        return Err(e);
    }
    Ok(())
}

pub(crate) fn live() -> usize {
    ctx().map_or(0, |c| c.live.get())
}

pub(crate) fn key_cache(idx: u32) -> Option<Rc<KeyIndex>> {
    ctx().and_then(|c| c.keys.borrow().get(&idx).cloned())
}

pub(crate) fn cache_keys(idx: u32, count: u64, m: Rc<KeyIndex>) {
    if count <= KEY_CACHE
        && let Some(c) = ctx()
    {
        c.keys.borrow_mut().insert(idx, m);
    }
}

/// The error of an operation that would materialize more than the limit.
pub(crate) fn too_big(limit: u64) -> String {
    format!(
        "the filter would materialize more than {} of a big container (`map`, `sort`, \
         `tojson`, `to_entries`, `[.[]]`, comparing it…) — update it in place instead \
         (`.[] |= f`, `.a |= f`, `del(…)`), or use Transformed export… to write a new file",
        size_text(limit)
    )
}

/// `n` bytes as the largest whole binary unit: `8 MiB`, `4 KiB`, `100 bytes`.
fn size_text(n: u64) -> String {
    if n >= 1 << 20 && n.is_multiple_of(1 << 20) {
        format!("{} MiB", n >> 20)
    } else if n >= 1 << 10 && n.is_multiple_of(1 << 10) {
        format!("{} KiB", n >> 10)
    } else if n >= 1 << 20 {
        format!("{:.1} MiB", n as f64 / f64::from(1 << 20))
    } else {
        format!("{n} bytes")
    }
}

pub(crate) fn too_many() -> String {
    super::edits::too_many()
}

/// Material bytes an operation may still take.
pub(crate) struct Budget(u64);

impl Budget {
    pub fn new() -> Self {
        Self(ctx().map_or(super::NODE_LIMIT, |c| c.limit))
    }

    pub fn left(&self) -> u64 {
        self.0
    }

    pub fn take(&mut self, n: u64) -> Result<(), String> {
        match self.0.checked_sub(n) {
            Some(r) => {
                self.0 = r;
                Ok(())
            }
            None => Err(too_big(ctx().map_or(super::NODE_LIMIT, |c| c.limit))),
        }
    }
}

/// Clears the context when the run ends, also on a panic.
struct Reset;

impl Drop for Reset {
    fn drop(&mut self) {
        let _ = CTX.try_with(|c| c.borrow_mut().take());
    }
}

/// Runs `program` on the document; its edits as one record of the top-level value (`None`:
/// nothing changed).
pub fn mutate(program: &Engine<Lv>, d: Document) -> Result<Option<RecordEdits>, String> {
    if d.cfg.format != Format::Json {
        return Err("a whole-document mutation needs a JSON document".into());
    }
    if !d.skel.complete {
        return Err("wait for indexing to finish".into());
    }
    let ctx = Rc::new(Ctx {
        src: d.src,
        skel: d.skel,
        cfg: d.cfg,
        depth: d.depth,
        limit: d.limit,
        poison: RefCell::new(None),
        live: Cell::new(0),
        keys: RefCell::new(HashMap::new()),
    });
    CTX.with(|c| *c.borrow_mut() = Some(ctx.clone()));
    let _reset = Reset;
    let doc = ctx.doc();
    let n = doc.child_count(NodeRef::Big(0));
    if n != 1 {
        return Err(format!(
            "the document has {n} top-level values — a whole-document mutation needs exactly one"
        ));
    }
    let top = doc
        .child(NodeRef::Big(0), 0)
        .ok_or("cannot read the document")?;
    drop(doc);
    let input = lv::child_lv(&ctx, &top)?;
    let mut outs: Vec<Lv> = Vec::new();
    let end = program.run(input, |v| {
        outs.push(v);
        outs.len() < 2
    });
    if let Some(p) = poisoned() {
        return Err(p);
    }
    match end {
        RunEnd::Finished => {}
        RunEnd::Stopped => {
            return Err(
                "the filter produced more than one result for the document — a mutation \
                 needs exactly one"
                    .into(),
            );
        }
        RunEnd::Error(e) => return Err(e),
        RunEnd::Halted(c) => return Err(format!("the filter stopped with halt ({c})")),
    }
    let [out] = <[Lv; 1]>::try_from(outs).map_err(|o| {
        format!(
            "the filter produced {} results for the document — a mutation needs exactly one",
            o.len()
        )
    })?;
    let edits = emit::edits(&ctx, &top, &out)?;
    drop(out);
    if let Some(p) = poisoned() {
        return Err(p);
    }
    Ok((!edits.is_empty()).then_some(RecordEdits {
        ordinal: 0,
        offset: top.start,
        edits,
    }))
}
