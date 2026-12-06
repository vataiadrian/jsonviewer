//! Value-level edit productions (ARCHITECTURE.md §10.1). Every operation replaces a whole number of
//! complete values / members with a whole number of complete ones (with their separators), so
//! the lexer state and bracket depth are unchanged after the edit and the Skeleton's
//! checkpoints stay valid. Drafts go through the strict [`super::validate`]; numbers and strings
//! are kept byte-for-byte.

use super::map::{Facts, RowSplice, Step};
use super::patch::{ContainerId, OverlayContainer};
use super::validate::{VKind, encode_key, flatten_newlines, validate_value};
use super::view::EditedSource;
use crate::bytes::ByteSource;
use crate::config::{Format, IndexConfig};
use crate::index::{OPEN_END, Skeleton, index_slice};
use crate::nav::{ChildInfo, Doc, NodeRef};
use crate::text::decode_string;
use crate::window::Kind;
use std::collections::HashMap;

/// Upper limit for a draft (ARCHITECTURE.md §10.6).
pub const MAX_DRAFT: usize = 16 * 1024 * 1024;
/// Duplicate keys are checked synchronously up to this member count.
pub const DUP_CHECK_LIMIT: u64 = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    /// Replace a value with a JSON draft.
    Replace {
        path: Vec<u64>,
        value: String,
    },
    /// Rename an object member's key (plain text; we do the encoding).
    Rename {
        path: Vec<u64>,
        key: String,
    },
    /// New child at position `at` (`0..=child_count`) of container `parent`; with a key for
    /// objects.
    Insert {
        parent: Vec<u64>,
        at: u64,
        key: Option<String>,
        value: String,
    },
    Delete {
        path: Vec<u64>,
    },
    /// An array element or NDJSON line replaced by two or more values in its place (what a
    /// jq `|=` producing several outputs does to an element); one splice, so it cannot collide
    /// with edits of its neighbours.
    ReplaceMany {
        path: Vec<u64>,
        values: Vec<String>,
    },
    /// Two or more new children at position `at` of `parent`, in order, in one splice (each
    /// with a key for objects): several new keys of an object, or elements appended to an
    /// array, cannot be single inserts at one position in one batch.
    InsertMany {
        parent: Vec<u64>,
        at: u64,
        items: Vec<(Option<String>, String)>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub seq: u64,
    pub label: String,
    pub warning: Option<String>,
    pub rows: RowSplice,
    /// Path of the edited / inserted element (for selection); on delete, the element taking its
    /// place, or the parent.
    pub select: Vec<u64>,
}

/// Result of a batch ([`EditedSource::edit_many`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchOutcome {
    pub seq: u64,
    pub label: String,
    /// Distinct warnings of the edits (e.g. duplicate keys not checked).
    pub warnings: Vec<String>,
    /// Row-model adjustments in the order of application.
    pub rows: Vec<RowSplice>,
}

/// Edits planned by [`EditedSource::plan_many`], for [`EditedSource::apply_planned`].
#[derive(Clone)]
pub struct Planned {
    /// `EditMap::version` they were planned on.
    version: u64,
    plans: Vec<Plan>,
    warnings: Vec<String>,
    label: String,
}

impl Planned {
    pub fn len(&self) -> usize {
        self.plans.len()
    }

    pub fn is_empty(&self) -> bool {
        self.plans.is_empty()
    }

    /// The document's length change once applied.
    pub fn delta(&self) -> i64 {
        self.plans
            .iter()
            .map(|p| p.insert.len() as i64 - p.remove as i64)
            .sum()
    }

    /// Distinct warnings of the edits.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }
}

/// The pending state of an [`EditedSource`], to plan a batch on in another thread (the base
/// `Source` itself is not `Send` in pread mode).
pub struct PlanningCopy {
    map: crate::edit::EditMap,
    mode: crate::source::Mode,
    len: u64,
}

impl PlanningCopy {
    /// Opens the base file again: a [`Planned`] made on the result applies to the original
    /// while that does not change.
    pub fn open(self, path: &std::path::Path) -> Result<EditedSource, String> {
        let base = crate::source::Source::open(path, self.mode)
            .map_err(|e| format!("cannot open the file again: {e}"))?;
        if base.len() != self.len {
            return Err("the file changed on disk".into());
        }
        Ok(EditedSource {
            base,
            map: self.map,
        })
    }
}

/// Upper limit of the edits in one batch (one undo step).
pub const MAX_BATCH: usize = 10_000;
/// Upper limit of the new bytes of one batch.
pub const MAX_BATCH_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone)]
struct Plan {
    at: u64,
    remove: u64,
    insert: Vec<u8>,
    /// In coordinates right after this plan's own splice.
    facts: Facts,
    /// Index (into `facts.extras`) of the checkpoint on the NEXT sibling (Replace / Rename): in a
    /// batch it is dropped or moved if that sibling is deleted.
    next_extra: Option<usize>,
    rows: RowSplice,
    label: String,
    warning: Option<String>,
    /// Small (non-big) ancestors, from the parent up: (value start, old length), before the
    /// splice. Promoted after the splice if they reach `T`.
    smalls: Vec<(u64, u64)>,
    /// ≥ `T` container values inserted by this plan: (start, length) after its own splice.
    big_values: Vec<(u64, u64)>,
    /// Parent path and the key this plan adds to it (Insert / Rename into an object).
    parent: Vec<u64>,
    claims: Vec<String>,
    is_delete: bool,
    select: Vec<u64>,
}

/// What a plan must know about the rest of its batch.
#[derive(Default)]
struct BatchCtx {
    /// Deleted ordinals per parent path, sorted.
    deleted: HashMap<Vec<u64>, Vec<u64>>,
}

impl BatchCtx {
    fn new(ops: &[Op]) -> Self {
        let mut deleted: HashMap<Vec<u64>, Vec<u64>> = HashMap::new();
        for op in ops {
            if let Op::Delete { path } = op
                && let Some((&k, parent)) = path.split_last()
            {
                deleted.entry(parent.to_vec()).or_default().push(k);
            }
        }
        for v in deleted.values_mut() {
            v.sort_unstable();
            v.dedup();
        }
        Self { deleted }
    }

    /// Whether every child after `k` (of `count`) is deleted by the batch: then the k-th child is
    /// the last one when its own delete runs (the batch applies back to front).
    fn rest_deleted(&self, parent: &[u64], k: u64, count: u64) -> bool {
        let Some(v) = self.deleted.get(parent) else {
            return k + 1 >= count;
        };
        let lo = v.partition_point(|&x| x <= k);
        let hi = v.partition_point(|&x| x < count).max(lo);
        (hi - lo) as u64 == count.saturating_sub(k + 1)
    }

    /// Whether the batch deletes every child of a non-empty container.
    fn deletes_all(&self, parent: &[u64], count: u64) -> bool {
        count > 0
            && self
                .deleted
                .get(parent)
                .is_some_and(|v| v.first() == Some(&0))
            && self.rest_deleted(parent, 0, count)
    }
}

type D<'a> = Doc<'a, EditedSource>;

/// Validates a draft the way [`Op::Replace`] / [`Op::Insert`] will: size, strict JSON
/// ([`super::validate`]), newlines flattened in an NDJSON line. Returns the value's text without
/// surrounding whitespace.
pub fn check_draft(text: &str, ndjson_line: bool) -> Result<(String, VKind), String> {
    if text.len() > MAX_DRAFT {
        return Err(format!(
            "draft too large ({} MiB > {} MiB)",
            text.len() >> 20,
            MAX_DRAFT >> 20
        ));
    }
    let text = if ndjson_line {
        flatten_newlines(text)
    } else {
        text.to_owned()
    };
    match validate_value(text.as_bytes()) {
        Ok(v) => Ok((text.get(v.start..v.end).unwrap_or("").to_owned(), v.kind)),
        Err(e) => Err(format!("invalid JSON at byte {}: {}", e.at + 1, e.msg)),
    }
}

/// End of the string whose opening quote is at `k` (offset after the closing quote).
fn string_end(doc: &D<'_>, k: u64) -> Option<u64> {
    let mut len = 64 * 1024usize;
    loop {
        let w = doc.src.window(k, len);
        let b = w.bytes();
        let mut i = usize::try_from(k).ok()? + 1;
        while let Some(r) = b
            .range(i..)
            .and_then(|rest| memchr::memchr2(b'"', b'\\', rest))
        {
            i += r;
            if b.get(i) == Some(&b'"') {
                return Some(i as u64 + 1);
            }
            i += 2;
        }
        if b.reaches_eof() || len >= 64 * 1024 * 1024 {
            return None;
        }
        len *= 4;
    }
}

/// The whitespace run before `start`, if preceded by `,` / `[` / `{` (to copy indentation).
fn ws_before(doc: &D<'_>, start: u64) -> Vec<u8> {
    let from = start.saturating_sub(256);
    let raw = doc.src.read_range(from, start);
    let n = raw
        .iter()
        .rev()
        .take_while(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
        .count();
    let cut = raw.len() - n;
    match cut.checked_sub(1).and_then(|i| raw.get(i)) {
        Some(b',' | b'[' | b'{') => raw.get(cut..).unwrap_or(&[]).to_vec(),
        _ => Vec::new(),
    }
}

/// The whitespace a new element of `p` gets after its `,`, copied from child `k` — but the
/// first child's is the bracket's, so the second child's is taken when there is one
/// (`[1, 2]` → `[x, 1, 2]`, not `[x,1, 2]`).
fn element_ws(doc: &D<'_>, p: &Parent, k: u64) -> Result<Vec<u8>, String> {
    let k = if k == 0 && p.count > 1 { 1 } else { k };
    let c = doc.child(p.node, k).ok_or("target not found")?;
    ensure_indexed(doc, c.start)?;
    Ok(ws_before(doc, c.start))
}

/// Start of the NDJSON line: start of the space / tab / CR run before `start` if a `\n` (or the
/// file start) precedes it; otherwise `start` itself. Looks back at most `NDJSON_LINE_CAP`.
fn line_start(doc: &D<'_>, start: u64) -> u64 {
    const STEP: u64 = 64 * 1024;
    let mut pos = start;
    loop {
        let from = pos.saturating_sub(STEP);
        let raw = doc.src.read_range(from, pos);
        let n = raw
            .iter()
            .rev()
            .take_while(|b| matches!(b, b' ' | b'\t' | b'\r'))
            .count() as u64;
        pos -= n;
        let all_ws = n == raw.len() as u64;
        if !all_ws || from == 0 {
            break;
        }
        if start - pos > crate::edit::inplace::NDJSON_LINE_CAP {
            return start;
        }
    }
    let before = pos
        .checked_sub(1)
        .map(|i| doc.src.read_range(i, pos).first().copied());
    match before {
        None | Some(Some(b'\n')) => pos,
        _ => start,
    }
}

/// Separator between a member's key and value (`:`, `: ` …), copying the existing style.
fn key_sep(doc: &D<'_>, c: &ChildInfo) -> Vec<u8> {
    let Some(k) = c.key else { return b":".to_vec() };
    match string_end(doc, k) {
        Some(e) if c.value > e && c.value - e <= 8 => doc.src.read_range(e, c.value).to_vec(),
        _ => b":".to_vec(),
    }
}

fn key_of(doc: &D<'_>, c: &ChildInfo) -> Option<String> {
    let k = c.key?;
    let w = doc.src.window(k, 64 * 1024);
    Some(decode_string(w.bytes(), k, 64 * 1024).0)
}

struct Parent {
    path: Vec<u64>,
    node: NodeRef,
    id: Option<ContainerId>,
    is_obj: bool,
    is_root: bool,
    count: u64,
    /// Small (non-big) ancestors from the parent up to the first big one: (value start, old len).
    smalls: Vec<(u64, u64)>,
}

fn parent_of(doc: &D<'_>, path: &[u64]) -> Result<Parent, String> {
    let chain = doc.resolve(path).ok_or("target not found")?;
    let mut smalls = Vec::new();
    for c in chain.iter().rev() {
        // An overlay frozen by a commit lives only in the session (it never reaches the sidecar): a
        // new edit inside it treats it as small, so it gets reindexed and becomes a pending
        // overlay. Otherwise, after a reopen, the logically big container would look small.
        let frozen = c
            .big
            .and_then(ContainerId::overlay_of)
            .is_some_and(|id| matches!(id, ContainerId::Frozen(_)));
        if c.big.is_some() && !frozen {
            break;
        }
        smalls.push((c.value, doc.value_end(c).saturating_sub(c.value)));
    }
    let (node, is_obj, is_root) = match chain.last() {
        None => (NodeRef::Big(0), false, true),
        Some(c) => {
            let r = c.node_ref().ok_or("target is not a container")?;
            (r, c.kind == Kind::Object, false)
        }
    };
    let id = match node {
        NodeRef::Big(i) => doc.ix.id_of(i),
        NodeRef::Small(_) => None,
    };
    Ok(Parent {
        path: path.to_vec(),
        node,
        id,
        is_obj,
        is_root,
        count: doc.child_count(node),
        smalls,
    })
}

fn ensure_indexed(doc: &D<'_>, l: u64) -> Result<(), String> {
    match doc.ix.orig_of_logical(l) {
        Some(o) if o > doc.ix.skel.indexed_until && !doc.ix.skel.complete => {
            Err("this part is not indexed yet — wait for indexing to finish".into())
        }
        _ => Ok(()),
    }
}

fn dup_check(
    doc: &D<'_>,
    p: &Parent,
    key: &str,
    except: Option<u64>,
) -> Result<Option<String>, String> {
    if p.count > DUP_CHECK_LIMIT {
        return Ok(Some(format!(
            "duplicate keys not checked (> {DUP_CHECK_LIMIT} members)"
        )));
    }
    for c in doc.children(p.node, 0, usize::try_from(p.count).unwrap_or(usize::MAX)) {
        if Some(c.ordinal) != except && key_of(doc, &c).as_deref() == Some(key) {
            return Err(format!("this object already has the key {key:?}"));
        }
    }
    Ok(None)
}

fn label(doc: &D<'_>, path: &[u64], what: &str) -> String {
    match doc.resolve(path) {
        Some(chain) if !chain.is_empty() => format!("{} {what}", doc.json_path(&chain)),
        _ => format!("$ {what}"),
    }
}

fn plan(doc: &D<'_>, op: &Op, t: u64, ctx: &BatchCtx) -> Result<Plan, String> {
    let ndjson = doc.ix.format() == Format::Ndjson;
    match op {
        Op::Replace { path, value } => {
            let (parent_path, k) = split(path)?;
            let p = parent_of(doc, parent_path)?;
            let c = doc.child(p.node, k).ok_or("target not found")?;
            let (text, kind) = check_draft(value, ndjson && p.is_root)?;
            let end = doc.value_end(&c);
            ensure_indexed(doc, end)?;
            let delta = text.len() as i64 - (end - c.value) as i64;
            let mut facts = Facts::default();
            let mut next_extra = None;
            if let Some(id) = p.id {
                // For an object member the key (and with it the child checkpoint) survives; an
                // extra is only needed for an array element / NDJSON line, where the child starts
                // at the replaced value itself. This way every fact lies within its own section or
                // right after it (E2 sorting).
                if c.key.is_none() {
                    facts.extras.push((id, c.start, k));
                }
                if !ctx.rest_deleted(parent_path, k, p.count)
                    && let Some(n) = doc.child(p.node, k + 1)
                {
                    next_extra = Some(facts.extras.len());
                    facts.extras.push((id, shift(n.start, delta), k + 1));
                }
            }
            let big_values: Vec<(u64, u64)> = (kind.is_container() && text.len() as u64 >= t)
                .then_some((c.value, text.len() as u64))
                .into_iter()
                .collect();
            Ok(Plan {
                at: c.value,
                remove: end - c.value,
                insert: text.into_bytes(),
                facts,
                next_extra,
                smalls: p.smalls.clone(),
                big_values,
                parent: p.path.clone(),
                claims: Vec::new(),
                is_delete: false,
                rows: RowSplice {
                    parent: p.path.clone(),
                    at: k,
                    removed: 0,
                    inserted: 0,
                    collapse: c.kind.is_container().then(|| path.clone()),
                },
                label: label(doc, path, "rewritten"),
                warning: None,
                select: path.clone(),
            })
        }
        Op::Rename { path, key } => {
            let (parent_path, k) = split(path)?;
            let p = parent_of(doc, parent_path)?;
            if !p.is_obj {
                return Err("only an object member's key can be renamed".into());
            }
            let c = doc.child(p.node, k).ok_or("target not found")?;
            let kpos = c.key.ok_or("the member has no key")?;
            let kend = string_end(doc, kpos).ok_or("end of key not found")?;
            ensure_indexed(doc, kend)?;
            let warning = dup_check(doc, &p, key, Some(k))?;
            let text = encode_key(key);
            let delta = text.len() as i64 - (kend - kpos) as i64;
            let mut facts = Facts::default();
            let mut next_extra = None;
            if let Some(id) = p.id {
                facts.extras.push((id, kpos, k));
                if !ctx.rest_deleted(parent_path, k, p.count)
                    && let Some(n) = doc.child(p.node, k + 1)
                {
                    next_extra = Some(facts.extras.len());
                    facts.extras.push((id, shift(n.start, delta), k + 1));
                }
            }
            Ok(Plan {
                at: kpos,
                remove: kend - kpos,
                insert: text.into_bytes(),
                facts,
                next_extra,
                smalls: p.smalls.clone(),
                big_values: Vec::new(),
                parent: p.path.clone(),
                claims: vec![key.clone()],
                is_delete: false,
                rows: RowSplice {
                    parent: p.path.clone(),
                    at: k,
                    ..RowSplice::default()
                },
                label: label(doc, path, "key renamed"),
                warning,
                select: path.clone(),
            })
        }
        Op::Insert {
            parent,
            at,
            key,
            value,
        } => plan_insert(doc, parent, *at, &[(key.as_ref(), value)], t, ctx),
        Op::InsertMany { parent, at, items } => {
            let items: Vec<(Option<&String>, &String)> =
                items.iter().map(|(k, v)| (k.as_ref(), v)).collect();
            plan_insert(doc, parent, *at, &items, t, ctx)
        }
        Op::ReplaceMany { path, values } => plan_replace_many(doc, path, values, t, ctx),
        Op::Delete { path } => {
            let (parent_path, k) = split(path)?;
            let p = parent_of(doc, parent_path)?;
            if p.is_root && !ndjson {
                return Err(
                    "the single root value of a JSON file cannot be deleted (only rewritten)"
                        .into(),
                );
            }
            let c = doc.child(p.node, k).ok_or("target not found")?;
            let lbl = label(doc, path, "deleted");
            // In a batch every later sibling may be deleted too: then this child is the last one
            // when its own delete runs (back to front), and it takes the comma before it.
            let count = if ctx.rest_deleted(parent_path, k, p.count) {
                k + 1
            } else {
                p.count
            };
            let (a, b) = if p.is_root {
                let e = doc.value_end(&c);
                let tail = doc.src.read_range(e, e + 4096);
                let skip = tail
                    .iter()
                    .position(|&x| !matches!(x, b' ' | b'\t' | b'\r'))
                    .unwrap_or(tail.len());
                let nl = (tail.get(skip) == Some(&b'\n')).then_some(skip as u64 + 1);
                // Leading whitespace of the line (e.g. filler from an earlier in-place delete) goes
                // with the line; otherwise a later delete / append would leave a whitespace-only
                // line behind.
                (line_start(doc, c.start), e + nl.unwrap_or(0))
            } else if count == 1 {
                (c.start, doc.value_end(&c))
            } else if k + 1 < count {
                let n = doc.child(p.node, k + 1).ok_or("next sibling not found")?;
                (c.start, n.start)
            } else {
                let prev = doc
                    .child(p.node, k - 1)
                    .ok_or("previous sibling not found")?;
                (doc.value_end(&prev), doc.value_end(&c))
            };
            ensure_indexed(doc, b)?;
            let mut facts = Facts::default();
            if let Some(id) = p.id {
                facts.deltas.push((id, a, true, -1));
                if k + 1 < count {
                    facts.extras.push((id, a, k));
                }
            }
            let mut sel = parent_path.to_vec();
            if p.count > 1 {
                sel.push(k.min(p.count - 2));
            }
            Ok(Plan {
                at: a,
                remove: b - a,
                insert: Vec::new(),
                facts,
                next_extra: None,
                smalls: p.smalls.clone(),
                big_values: Vec::new(),
                parent: p.path.clone(),
                claims: Vec::new(),
                is_delete: true,
                rows: RowSplice {
                    parent: p.path.clone(),
                    at: k,
                    removed: 1,
                    inserted: 0,
                    collapse: None,
                },
                label: lbl,
                warning: None,
                select: sel,
            })
        }
    }
}

/// [`Op::ReplaceMany`]: child `k` becomes `values`, separated as its siblings are.
/// [`Op::Insert`] / [`Op::InsertMany`]: the `items` (key for objects, value text) become the
/// children `k..k + n` of `parent`, in one splice.
fn plan_insert(
    doc: &D<'_>,
    parent: &[u64],
    k: u64,
    items: &[(Option<&String>, &String)],
    t: u64,
    ctx: &BatchCtx,
) -> Result<Plan, String> {
    let ndjson = doc.ix.format() == Format::Ndjson;
    let p = parent_of(doc, parent)?;
    let n = items.len() as u64;
    if n == 0 {
        return Err("nothing to insert".into());
    }
    if k > p.count {
        return Err("invalid insert position".into());
    }
    if p.is_root && !ndjson {
        return Err("cannot insert at the root of a JSON file (it has a single root value)".into());
    }
    let sep = if p.is_obj {
        match doc.child(p.node, k.min(p.count.saturating_sub(1))) {
            Some(c) if p.count > 0 => key_sep(doc, &c),
            _ => b": ".to_vec(),
        }
    } else {
        Vec::new()
    };
    // Between two new children: a line break (NDJSON), else a comma and the element whitespace.
    let joiner: Vec<u8> = if p.is_root {
        b"\n".to_vec()
    } else if p.count == 0 {
        b",".to_vec()
    } else {
        let mut j = b",".to_vec();
        if k < p.count {
            j.extend_from_slice(&element_ws(doc, &p, k)?);
        } else {
            let last = doc
                .child(p.node, p.count - 1)
                .ok_or("last child not found")?;
            j.extend_from_slice(&ws_before(doc, last.start));
        }
        j
    };
    let mut warning = None;
    let mut claims: Vec<String> = Vec::new();
    let mut item: Vec<u8> = Vec::new();
    // Per child: start of the child and of its value in `item`, value length, container.
    let mut starts: Vec<(usize, usize, usize, bool)> = Vec::with_capacity(items.len());
    for (j, (key, value)) in items.iter().enumerate() {
        let (text, kind) = check_draft(value, ndjson && p.is_root)?;
        if j > 0 {
            item.extend_from_slice(&joiner);
        }
        let child = item.len();
        match (p.is_obj, key) {
            (true, Some(key)) => {
                if let Some(w) = dup_check(doc, &p, key, None)? {
                    warning = Some(w);
                }
                if claims.iter().any(|c| c == *key) {
                    return Err(format!("the key {key:?} is inserted twice"));
                }
                claims.push((*key).clone());
                item.extend_from_slice(encode_key(key).as_bytes());
                item.extend_from_slice(&sep);
            }
            (true, None) => return Err("inserting into an object requires a key".into()),
            (false, _) => {}
        }
        starts.push((child, item.len(), text.len(), kind.is_container()));
        item.extend_from_slice(text.as_bytes());
    }
    let (at, insert, child_pos) = if p.is_root {
        // NDJSON: one record per line.
        if k < p.count {
            let c = doc.child(p.node, k).ok_or("target not found")?;
            ensure_indexed(doc, c.start)?;
            let mut ins = item.clone();
            ins.push(b'\n');
            (c.start, ins, c.start)
        } else {
            let total = doc.src.len();
            ensure_indexed(doc, total)?;
            if !doc.ix.skel.complete {
                return Err("cannot append to the end of the file while indexing".into());
            }
            let last = total
                .checked_sub(1)
                .map(|i| doc.src.read_range(i, total).first().copied());
            let mut ins = Vec::new();
            if matches!(last, Some(Some(b)) if b != b'\n') {
                ins.push(b'\n');
            }
            let pos = total + ins.len() as u64;
            ins.extend_from_slice(&item);
            ins.push(b'\n');
            (total, ins, pos)
        }
    } else if p.count == 0 {
        let open = match p.node {
            NodeRef::Small(s) => s,
            NodeRef::Big(i) => doc.ix.container(i).ok_or("parent not found")?.start,
        };
        ensure_indexed(doc, open + 1)?;
        (open + 1, item.clone(), open + 1)
    } else if k < p.count {
        let c = doc.child(p.node, k).ok_or("target not found")?;
        ensure_indexed(doc, c.start)?;
        let mut ins = item.clone();
        ins.push(b',');
        ins.extend_from_slice(&element_ws(doc, &p, k)?);
        (c.start, ins, c.start)
    } else {
        let last = doc
            .child(p.node, p.count - 1)
            .ok_or("last child not found")?;
        let e = doc.value_end(&last);
        ensure_indexed(doc, e)?;
        let mut ins = Vec::new();
        // A batch deleting every child leaves only the whitespace before the first one: the new
        // child follows it without a separator, as it would one by one (appended first, then
        // the others deleted with the comma after them).
        if !ctx.deletes_all(parent, p.count) {
            ins.push(b',');
            ins.extend_from_slice(&ws_before(doc, last.start));
        }
        let pos = e + ins.len() as u64;
        ins.extend_from_slice(&item);
        (e, ins, pos)
    };
    let mut facts = Facts::default();
    if let Some(id) = p.id {
        facts.deltas.push((id, child_pos, false, n as i64));
        for (j, &(child, ..)) in starts.iter().enumerate() {
            facts
                .extras
                .push((id, child_pos + child as u64, k + j as u64));
        }
        if k < p.count {
            // the old k-th child now follows the new elements (and their separator and
            // indentation)
            facts.extras.push((id, at + insert.len() as u64, k + n));
        }
    }
    let big_values: Vec<(u64, u64)> = starts
        .iter()
        .filter(|&&(_, _, len, container)| container && len as u64 >= t)
        .map(|&(_, value, len, _)| (child_pos + value as u64, len as u64))
        .collect();
    let mut sel = parent.to_vec();
    sel.push(k);
    let label = if n == 1 {
        format!("{} inserted", label_child(doc, parent, k))
    } else {
        format!("{n} children inserted at {}", label_child(doc, parent, k))
    };
    Ok(Plan {
        at,
        remove: 0,
        insert,
        facts,
        next_extra: None,
        smalls: p.smalls.clone(),
        big_values,
        parent: p.path.clone(),
        claims: if p.is_obj { claims } else { Vec::new() },
        is_delete: false,
        rows: RowSplice {
            parent: p.path.clone(),
            at: k,
            removed: 0,
            inserted: n,
            collapse: None,
        },
        label,
        warning,
        select: sel,
    })
}

fn plan_replace_many(
    doc: &D<'_>,
    path: &[u64],
    values: &[String],
    t: u64,
    ctx: &BatchCtx,
) -> Result<Plan, String> {
    let ndjson = doc.ix.format() == Format::Ndjson;
    if values.len() < 2 {
        return Err("replacing by several values needs at least two".into());
    }
    let (parent_path, k) = split(path)?;
    let p = parent_of(doc, parent_path)?;
    if p.is_obj {
        return Err("only an array element or an NDJSON line can become several values".into());
    }
    if p.is_root && !ndjson {
        return Err("the root of a JSON file is a single value".into());
    }
    let c = doc.child(p.node, k).ok_or("target not found")?;
    let end = doc.value_end(&c);
    ensure_indexed(doc, end)?;
    let joiner: Vec<u8> = if p.is_root {
        b"\n".to_vec()
    } else {
        let mut j = b",".to_vec();
        j.extend_from_slice(&element_ws(doc, &p, k)?);
        j
    };
    let mut text: Vec<u8> = Vec::new();
    let mut starts: Vec<u64> = Vec::with_capacity(values.len());
    let mut big_values = Vec::new();
    for (j, v) in values.iter().enumerate() {
        let (one, kind) = check_draft(v, ndjson && p.is_root)?;
        if j > 0 {
            text.extend_from_slice(&joiner);
        }
        let pos = c.value + text.len() as u64;
        starts.push(pos);
        if kind.is_container() && one.len() as u64 >= t {
            big_values.push((pos, one.len() as u64));
        }
        text.extend_from_slice(one.as_bytes());
    }
    let m = (values.len() - 1) as u64;
    let delta = text.len() as i64 - (end - c.value) as i64;
    let mut facts = Facts::default();
    let mut next_extra = None;
    if let Some(id) = p.id {
        facts.extras.push((id, c.start, k));
        if let Some(&second) = starts.get(1) {
            // Like inserting `m` children at the second value: later siblings move by `m`.
            facts
                .deltas
                .push((id, second, false, i64::try_from(m).unwrap_or(i64::MAX)));
        }
        for (j, &s) in starts.iter().enumerate().skip(1) {
            facts.extras.push((id, s, k + j as u64));
        }
        if !ctx.rest_deleted(parent_path, k, p.count)
            && let Some(n) = doc.child(p.node, k + 1)
        {
            next_extra = Some(facts.extras.len());
            facts.extras.push((id, shift(n.start, delta), k + m + 1));
        }
    }
    Ok(Plan {
        at: c.value,
        remove: end - c.value,
        insert: text,
        facts,
        next_extra,
        smalls: p.smalls.clone(),
        big_values,
        parent: p.path.clone(),
        claims: Vec::new(),
        is_delete: false,
        rows: RowSplice {
            parent: p.path.clone(),
            at: k,
            removed: 1,
            inserted: m + 1,
            collapse: None,
        },
        label: label(doc, path, &format!("replaced by {} values", values.len())),
        warning: None,
        select: path.to_vec(),
    })
}

fn label_child(doc: &D<'_>, parent: &[u64], k: u64) -> String {
    let base = match doc.resolve(parent) {
        Some(chain) if !chain.is_empty() => doc.json_path(&chain),
        _ => "$".into(),
    };
    format!("{base}[{k}]")
}

fn shift(pos: u64, delta: i64) -> u64 {
    u64::try_from(i64::try_from(pos).unwrap_or(i64::MAX) + delta).unwrap_or(0)
}

/// The path an op works at (an insert: its parent plus the position), for ordering lookups.
fn op_path(op: &Op) -> std::borrow::Cow<'_, [u64]> {
    match op {
        Op::Replace { path, .. }
        | Op::Rename { path, .. }
        | Op::Delete { path }
        | Op::ReplaceMany { path, .. } => std::borrow::Cow::Borrowed(path),
        Op::Insert { parent, at, .. } | Op::InsertMany { parent, at, .. } => {
            let mut p = parent.clone();
            p.push(*at);
            std::borrow::Cow::Owned(p)
        }
    }
}

fn split(path: &[u64]) -> Result<(&[u64], u64), String> {
    match path.split_last() {
        Some((&k, parent)) => Ok((parent, k)),
        None => Err("empty path".into()),
    }
}

/// The splices of a transaction in ascending order: maps positions to the coordinates after ALL
/// of them (ARCHITECTURE.md §10.7).
struct Layout {
    at: Vec<u64>,
    end: Vec<u64>,
    ins: Vec<u64>,
    delta: Vec<i64>,
    /// `prefix[i]` = Σ `delta[..i]`.
    prefix: Vec<i64>,
}

/// A mapped position: the final one, or the index of the splice that removes it.
enum Mapped {
    At(u64),
    Dead(usize),
}

impl Layout {
    fn new<'a>(plans: impl Iterator<Item = &'a Plan>) -> Self {
        let mut l = Self {
            at: Vec::new(),
            end: Vec::new(),
            ins: Vec::new(),
            delta: Vec::new(),
            prefix: vec![0],
        };
        let mut acc = 0i64;
        for p in plans {
            let ins = p.insert.len() as u64;
            let d = ins as i64 - p.remove as i64;
            l.at.push(p.at);
            l.end.push(p.at + p.remove);
            l.ins.push(ins);
            l.delta.push(d);
            acc += d;
            l.prefix.push(acc);
        }
        l
    }

    fn get<T: Copy + Default>(v: &[T], i: usize) -> T {
        v.get(i).copied().unwrap_or_default()
    }

    /// Final length of the document of pre-transaction length `len`.
    fn final_len(&self, len: u64) -> u64 {
        shift(len, self.prefix.last().copied().unwrap_or(0))
    }

    /// A pre-transaction position `q` → final. A splice starting at `q` (an insertion there too)
    /// comes after it: `q` maps to its first new byte, as a child start should. `own` (a splice
    /// whose insertion lies before `q`) is never treated so; it is not "removing" either.
    fn map(&self, q: u64, own: Option<usize>) -> Mapped {
        let j = self.end.partition_point(|&e| e <= q);
        if let Some(&a) = self.at.get(j)
            && a < q
            && Some(j) != own
        {
            return Mapped::Dead(j);
        }
        let mut s = Self::get(&self.prefix, j);
        let mut t = j;
        while t > 0 && Self::get(&self.end, t - 1) == q {
            t -= 1;
            if Self::get(&self.at, t) == q && Some(t) != own {
                s -= Self::get(&self.delta, t);
            }
        }
        Mapped::At(shift(q, s))
    }

    /// The pre-transaction BYTE at `q` (it survives) → its final position: after any insertion at
    /// `q`, unlike a child start ([`Self::map`]).
    fn map_byte(&self, q: u64) -> Option<u64> {
        let j = self.end.partition_point(|&e| e <= q);
        match self.at.get(j) {
            Some(&a) if a <= q => None,
            _ => Some(shift(q, Self::get(&self.prefix, j))),
        }
    }

    /// A position in splice `i`'s own coordinates (right after it alone) → final.
    fn map_own(&self, i: usize, p: u64) -> Mapped {
        let (a, n) = (Self::get(&self.at, i), Self::get(&self.ins, i));
        if p >= a && p < a + n {
            return Mapped::At(shift(a, Self::get(&self.prefix, i)) + (p - a));
        }
        if p < a {
            return self.map(p, Some(i));
        }
        self.map(shift(p, -Self::get(&self.delta, i)), Some(i))
    }

    /// Net byte change of the splices inside the container value `[start, start + len)`: strictly
    /// after its opening bracket and before its end (an insertion AT `start` or at `start + len`
    /// lies outside, before / after the value).
    fn delta_within(&self, start: u64, len: u64) -> i64 {
        let lo = self.at.partition_point(|&a| a <= start);
        let hi = self.end.partition_point(|&e| e < start + len).max(lo);
        Self::get(&self.prefix, hi) - Self::get(&self.prefix, lo)
    }
}

impl EditedSource {
    /// One edit operation: validate, plan, splice, structural facts, promotion.
    pub fn edit(&mut self, skel: &Skeleton, cfg: &IndexConfig, op: &Op) -> Result<Outcome, String> {
        let plan = {
            let doc = Doc::with_index(&*self, self.index(skel), cfg);
            plan(&doc, op, cfg.big_threshold, &BatchCtx::default())?
        };
        let out = (
            plan.label.clone(),
            plan.warning.clone(),
            plan.rows.clone(),
            plan.select.clone(),
        );
        let (seq, _) = self.apply_plans(vec![plan], out.0.clone(), cfg)?;
        Ok(Outcome {
            seq,
            label: out.0,
            warning: out.1,
            rows: out.2,
            select: out.3,
        })
    }

    /// Several edits as ONE transaction (one undo step), e.g. the leaf edits of a whole-file `jq`
    /// mutation. Every edit is planned on the document as it is now; they must not overlap (an
    /// edit inside a replaced / deleted value, two edits at one point and two keys added to one
    /// object twice are refused). The result equals applying them one by one back to front:
    /// deleting every child from some ordinal on takes the comma before each, as the last child
    /// would. At most [`MAX_BATCH`] edits and [`MAX_BATCH_BYTES`] new bytes. On error nothing
    /// changes.
    pub fn edit_many(
        &mut self,
        skel: &Skeleton,
        cfg: &IndexConfig,
        ops: &[Op],
        label: &str,
    ) -> Result<BatchOutcome, String> {
        let planned = self.plan_many(skel, cfg, ops, label)?;
        self.apply_planned(cfg, planned)
    }

    /// The read-only half of [`Self::edit_many`]: plans every edit (the expensive part, ~20 µs
    /// per edit in a dense run of one big array, up to ~80 µs when they are spread farther than
    /// `C` apart). It can run on a [`Self::planning_copy`] in another thread; the result applies
    /// only to the state it was planned on.
    pub fn plan_many(
        &self,
        skel: &Skeleton,
        cfg: &IndexConfig,
        ops: &[Op],
        label: &str,
    ) -> Result<Planned, String> {
        if ops.is_empty() {
            return Err("no edits".into());
        }
        if ops.len() > MAX_BATCH {
            return Err(format!(
                "too many edits in one batch ({} > {MAX_BATCH})",
                ops.len()
            ));
        }
        let ctx = BatchCtx::new(ops);
        let doc = Doc::with_index(self, self.index(skel), cfg);
        // Planned in path order: lookups in one big container then ascend, and the `Doc`
        // cursor scans each stretch once (10,000 edits in one array: one pass, not 10,000
        // scans from the nearest checkpoint).
        let mut order: Vec<usize> = (0..ops.len()).collect();
        order.sort_by_cached_key(|&i| ops.get(i).map(|op| op_path(op).into_owned()));
        let mut plans: Vec<Option<Plan>> = (0..ops.len()).map(|_| None).collect();
        for i in order {
            let (Some(op), Some(slot)) = (ops.get(i), plans.get_mut(i)) else {
                continue;
            };
            *slot = Some(
                plan(&doc, op, cfg.big_threshold, &ctx)
                    .map_err(|e| format!("edit {}: {e}", i + 1))?,
            );
        }
        let plans: Vec<Plan> = plans.into_iter().flatten().collect();
        let mut warnings: Vec<String> = Vec::new();
        for w in plans.iter().filter_map(|p| p.warning.clone()) {
            if !warnings.contains(&w) {
                warnings.push(w);
            }
        }
        Ok(Planned {
            version: self.map.version,
            plans,
            warnings,
            label: label.to_owned(),
        })
    }

    /// The writing half of [`Self::edit_many`]: checks, splices and records the planned edits
    /// as one transaction. Refused if the document changed since they were planned.
    pub fn apply_planned(
        &mut self,
        cfg: &IndexConfig,
        planned: Planned,
    ) -> Result<BatchOutcome, String> {
        if planned.version != self.map.version {
            return Err("the document changed while the edits were prepared".into());
        }
        let Planned {
            plans,
            warnings,
            label,
            ..
        } = planned;
        let (seq, rows) = self.apply_plans(plans, label.clone(), cfg)?;
        Ok(BatchOutcome {
            seq,
            label,
            warnings,
            rows,
        })
    }

    /// What another thread needs to plan on this state ([`PlanningCopy::open`]): the pending
    /// edits without the undo history, the base file's mode and length.
    pub fn planning_copy(&self) -> PlanningCopy {
        PlanningCopy {
            map: self.map.planning_copy(),
            mode: self.base.mode(),
            len: self.base.len(),
        }
    }

    /// Checks, splices and records planned edits as one transaction. Returns its sequence number
    /// and the row splices in the order of application.
    fn apply_plans(
        &mut self,
        plans: Vec<Plan>,
        label: String,
        cfg: &IndexConfig,
    ) -> Result<(u64, Vec<RowSplice>), String> {
        let mut plans: Vec<(usize, Plan)> = plans.into_iter().enumerate().collect();
        plans.sort_by_key(|(_, p)| p.at);
        for w in plans.windows(2) {
            if let [(i, lo), (j, hi)] = w
                && (lo.at + lo.remove > hi.at || lo.at == hi.at)
            {
                let (a, b) = ((*i).min(*j) + 1, (*i).max(*j) + 1);
                return Err(format!(
                    "edits {a} and {b} overlap (one is inside the other's value, or both are at \
                     the same place)"
                ));
            }
        }
        let mut claims: HashMap<(&[u64], &str), usize> = HashMap::new();
        for (i, p) in &plans {
            for k in &p.claims {
                if let Some(j) = claims.insert((p.parent.as_slice(), k.as_str()), *i) {
                    return Err(format!(
                        "edits {} and {} add the key {k:?} to the same object",
                        j.min(*i) + 1,
                        j.max(*i) + 1
                    ));
                }
            }
        }
        let new_bytes: usize = plans.iter().map(|(_, p)| p.insert.len()).sum();
        if new_bytes > MAX_BATCH_BYTES {
            return Err(format!(
                "the edits add too much text ({} MiB > {} MiB)",
                new_bytes >> 20,
                MAX_BATCH_BYTES >> 20
            ));
        }
        let lay = Layout::new(plans.iter().map(|(_, p)| p));
        let final_len = lay.final_len(self.len());
        // Facts in final coordinates. An extra checkpoint's ordinal also gets the child-count
        // deltas of the LOWER splices in its container (they come after it back to front).
        let mut lower: HashMap<ContainerId, i64> = HashMap::new();
        let mut per: Vec<Facts> = Vec::with_capacity(plans.len());
        for (i, (_, p)) in plans.iter().enumerate() {
            let mut f = Facts::default();
            for &(c, pos, incl, d) in &p.facts.deltas {
                match lay.map_own(i, pos) {
                    Mapped::At(x) => f.deltas.push((c, x, incl, d)),
                    Mapped::Dead(_) => {
                        return Err("internal error: a child delta was removed".into());
                    }
                }
            }
            for (n, &(c, pos, ord)) in p.facts.extras.iter().enumerate() {
                let at = match lay.map_own(i, pos) {
                    Mapped::At(x) => Some(x),
                    // The next sibling's start inside a deleted sibling (an NDJSON line with
                    // leading whitespace): the next surviving one starts where that delete ends.
                    Mapped::Dead(j) if p.next_extra == Some(n) => plans
                        .get(j)
                        .filter(|(_, d)| d.is_delete && d.parent == p.parent)
                        .and_then(|(_, d)| match lay.map(d.at + d.remove, Some(i)) {
                            Mapped::At(x) => Some(x),
                            Mapped::Dead(_) => None,
                        }),
                    Mapped::Dead(_) => None,
                };
                if let Some(x) = at.filter(|&x| x < final_len) {
                    let base = i64::try_from(ord).unwrap_or(i64::MAX)
                        + lower.get(&c).copied().unwrap_or(0);
                    f.extras.push((c, x, u64::try_from(base).unwrap_or(0)));
                }
            }
            for &(c, _, _, d) in &p.facts.deltas {
                *lower.entry(c).or_default() += d;
            }
            per.push(f);
        }
        // Promotion: small ancestors that reach T, and big inserted values; the outermost wins.
        let t = cfg.big_threshold;
        let mut regions: Vec<(u64, u64)> = Vec::new();
        for (i, (_, p)) in plans.iter().enumerate() {
            for &(start, len) in &p.smalls {
                let new = shift(len, lay.delta_within(start, len));
                if new >= t
                    && let Some(s) = lay.map_byte(start)
                {
                    regions.push((s, new));
                }
            }
            for &(v, n) in &p.big_values {
                if let Mapped::At(s) = lay.map_own(i, v) {
                    regions.push((s, n));
                }
            }
        }
        regions.sort_unstable();
        let mut outer: Vec<(u64, u64)> = Vec::new();
        for r in regions {
            match outer.last() {
                Some(&(s, n)) if r.0 < s + n => {}
                _ => outer.push(r),
            }
        }
        // Back to front, as the one-by-one equivalent would: add-buffer order, facts, rows.
        let mut steps = Vec::with_capacity(plans.len());
        let mut facts = Facts::default();
        let mut rows = Vec::with_capacity(plans.len());
        for ((_, p), f) in plans.into_iter().zip(per).rev() {
            let piece = self.map.push_add(&p.insert);
            steps.push(Step {
                at: p.at,
                remove: p.remove,
                insert: if piece.len > 0 {
                    vec![piece]
                } else {
                    Vec::new()
                },
            });
            facts.deltas.extend(f.deltas);
            facts.extras.extend(f.extras);
            rows.push(p.rows);
        }
        let seq = self.map.commit_batch(steps, &facts, rows.clone(), label);
        let overlays: Vec<OverlayContainer> = outer
            .into_iter()
            .flat_map(|(s, n)| self.build_overlays(s, n, cfg))
            .collect();
        self.map.attach_overlays(overlays);
        Ok((seq, rows))
    }

    /// Mini-index of a logical region (a single container value): overlay containers with anchors.
    fn build_overlays(&self, start: u64, len: u64, cfg: &IndexConfig) -> Vec<OverlayContainer> {
        let bytes = self.read_range(start, start + len);
        let mut c = cfg.clone();
        c.format = Format::Json;
        let Ok(mini) = index_slice(&bytes, &c) else {
            return Vec::new();
        };
        let anchor = |off: u64| self.map.pieces.anchor(start + off);
        mini.containers
            .iter()
            .skip(1)
            .filter(|b| b.end != OPEN_END && b.end > b.start)
            .map(|b| OverlayContainer {
                start: anchor(b.start),
                last: anchor(b.end - 1),
                kind: b.kind,
                child_count: b.child_count,
                checkpoints: b
                    .checkpoints
                    .iter()
                    .map(|ck| (anchor(ck.offset), ck.ordinal))
                    .collect(),
            })
            .collect()
    }

    /// Undo: the inverses of the undone transaction's row splices, in the order to apply them
    /// (by the caller).
    pub fn undo(&mut self) -> Option<Vec<RowSplice>> {
        let t = self.map.undo()?;
        Some(t.rows.iter().rev().map(inverse).collect())
    }

    pub fn redo(&mut self) -> Option<Vec<RowSplice>> {
        self.map.redo().map(|t| t.rows.clone())
    }
}

/// Inverse of a row splice (removes the inserted rows / restores the removed ones).
pub fn inverse(r: &RowSplice) -> RowSplice {
    RowSplice {
        parent: r.parent.clone(),
        at: r.at,
        removed: r.inserted,
        inserted: r.removed,
        collapse: r.collapse.clone(),
    }
}
