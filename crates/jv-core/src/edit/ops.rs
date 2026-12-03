//! Value-level edit productions (ARCHITECTURE.md §10.1). Every operation replaces a whole number of
//! complete values / members with a whole number of complete ones (with their separators), so
//! the lexer state and bracket depth are unchanged after the edit and the Skeleton's
//! checkpoints stay valid. Drafts go through the strict [`super::validate`]; numbers and strings
//! are kept byte-for-byte.

use super::map::{Facts, RowSplice};
use super::patch::{ContainerId, OverlayContainer};
use super::validate::{VKind, encode_key, flatten_newlines, validate_value};
use super::view::EditedSource;
use crate::bytes::ByteSource;
use crate::config::{Format, IndexConfig};
use crate::index::{OPEN_END, Skeleton, index_slice};
use crate::nav::{ChildInfo, Doc, NodeRef};
use crate::text::decode_string;
use crate::window::Kind;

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

struct Plan {
    at: u64,
    remove: u64,
    insert: Vec<u8>,
    facts: Facts,
    rows: RowSplice,
    label: String,
    warning: Option<String>,
    /// Region to promote AFTER the splice: (logical start, length).
    promote: Option<(u64, u64)>,
    select: Vec<u64>,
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

fn plan(doc: &D<'_>, op: &Op, t: u64) -> Result<Plan, String> {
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
            if let Some(id) = p.id {
                // For an object member the key (and with it the child checkpoint) survives; an
                // extra is only needed for an array element / NDJSON line, where the child starts
                // at the replaced value itself. This way every fact lies within its own section or
                // right after it (E2 sorting).
                if c.key.is_none() {
                    facts.extras.push((id, c.start, k));
                }
                if let Some(n) = doc.child(p.node, k + 1) {
                    facts.extras.push((id, shift(n.start, delta), k + 1));
                }
            }
            let promote = promote_region(t, &p, delta, (c.value, text.len() as u64, kind));
            Ok(Plan {
                at: c.value,
                remove: end - c.value,
                insert: text.into_bytes(),
                facts,
                rows: RowSplice {
                    parent: p.path.clone(),
                    at: k,
                    removed: 0,
                    inserted: 0,
                    collapse: c.kind.is_container().then(|| path.clone()),
                },
                label: label(doc, path, "rewritten"),
                warning: None,
                promote,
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
            if let Some(id) = p.id {
                facts.extras.push((id, kpos, k));
                if let Some(n) = doc.child(p.node, k + 1) {
                    facts.extras.push((id, shift(n.start, delta), k + 1));
                }
            }
            let promote = promote_region(t, &p, delta, (0, 0, VKind::Null));
            Ok(Plan {
                at: kpos,
                remove: kend - kpos,
                insert: text.into_bytes(),
                facts,
                rows: RowSplice {
                    parent: p.path.clone(),
                    at: k,
                    ..RowSplice::default()
                },
                label: label(doc, path, "key renamed"),
                warning,
                promote,
                select: path.clone(),
            })
        }
        Op::Insert {
            parent,
            at: k,
            key,
            value,
        } => {
            let p = parent_of(doc, parent)?;
            let k = *k;
            if k > p.count {
                return Err("invalid insert position".into());
            }
            if p.is_root && !ndjson {
                return Err(
                    "cannot insert at the root of a JSON file (it has a single root value)".into(),
                );
            }
            let (text, kind) = check_draft(value, ndjson && p.is_root)?;
            let mut warning = None;
            let key_part = match (p.is_obj, key) {
                (true, Some(key)) => {
                    warning = dup_check(doc, &p, key, None)?;
                    let sep = match doc.child(p.node, k.min(p.count.saturating_sub(1))) {
                        Some(c) if p.count > 0 => key_sep(doc, &c),
                        _ => b": ".to_vec(),
                    };
                    let mut v = encode_key(key).into_bytes();
                    v.extend_from_slice(&sep);
                    v
                }
                (true, None) => return Err("inserting into an object requires a key".into()),
                (false, _) => Vec::new(),
            };
            let mut item = key_part.clone();
            item.extend_from_slice(text.as_bytes());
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
                ins.extend_from_slice(&ws_before(doc, c.start));
                (c.start, ins, c.start)
            } else {
                let last = doc
                    .child(p.node, p.count - 1)
                    .ok_or("last child not found")?;
                let e = doc.value_end(&last);
                ensure_indexed(doc, e)?;
                let mut ins = vec![b','];
                ins.extend_from_slice(&ws_before(doc, last.start));
                let pos = e + ins.len() as u64;
                ins.extend_from_slice(&item);
                (e, ins, pos)
            };
            let delta = insert.len() as i64;
            let mut facts = Facts::default();
            if let Some(id) = p.id {
                facts.deltas.push((id, child_pos, false, 1));
                facts.extras.push((id, child_pos, k));
                if k < p.count {
                    // the old k-th child now follows the new element (and its separator and
                    // indentation)
                    facts.extras.push((id, at + insert.len() as u64, k + 1));
                }
            }
            let value_pos = child_pos + key_part.len() as u64;
            let promote = promote_region(t, &p, delta, (value_pos, text.len() as u64, kind));
            let mut sel = parent.clone();
            sel.push(k);
            Ok(Plan {
                at,
                remove: 0,
                insert,
                facts,
                rows: RowSplice {
                    parent: p.path.clone(),
                    at: k,
                    removed: 0,
                    inserted: 1,
                    collapse: None,
                },
                label: format!("{} inserted", label_child(doc, parent, k)),
                warning,
                promote,
                select: sel,
            })
        }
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
            } else if p.count == 1 {
                (c.start, doc.value_end(&c))
            } else if k + 1 < p.count {
                let n = doc.child(p.node, k + 1).ok_or("next sibling not found")?;
                (c.start, n.start)
            } else {
                let prev = doc
                    .child(p.node, k - 1)
                    .ok_or("previous sibling not found")?;
                (doc.value_end(&prev), doc.value_end(&c))
            };
            ensure_indexed(doc, b)?;
            let delta = -((b - a) as i64);
            let mut facts = Facts::default();
            if let Some(id) = p.id {
                facts.deltas.push((id, a, true, -1));
                if k + 1 < p.count {
                    facts.extras.push((id, a, k));
                }
            }
            let promote = promote_region(t, &p, delta, (0, 0, VKind::Null));
            let mut sel = parent_path.to_vec();
            if p.count > 1 {
                sel.push(k.min(p.count - 2));
            }
            Ok(Plan {
                at: a,
                remove: b - a,
                insert: Vec::new(),
                facts,
                rows: RowSplice {
                    parent: p.path.clone(),
                    at: k,
                    removed: 1,
                    inserted: 0,
                    collapse: None,
                },
                label: lbl,
                warning: None,
                promote,
                select: sel,
            })
        }
    }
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

fn split(path: &[u64]) -> Result<(&[u64], u64), String> {
    match path.split_last() {
        Some((&k, parent)) => Ok((parent, k)),
        None => Err("empty path".into()),
    }
}

/// The region to promote (after the splice): the outermost small ancestor that became ≥ T, or
/// the inserted big container value itself (ARCHITECTURE.md §10.2).
fn promote_region(
    t: u64,
    p: &Parent,
    delta: i64,
    (value_pos, value_len, kind): (u64, u64, VKind),
) -> Option<(u64, u64)> {
    let mut best = None;
    for &(start, span) in &p.smalls {
        let new = shift(span, delta);
        if new >= t {
            best = Some((start, new));
        }
    }
    best.or_else(|| (kind.is_container() && value_len >= t).then_some((value_pos, value_len)))
}

impl EditedSource {
    /// One edit operation: validate, plan, splice, structural facts, promotion.
    pub fn edit(&mut self, skel: &Skeleton, cfg: &IndexConfig, op: &Op) -> Result<Outcome, String> {
        let plan = {
            let doc = Doc::with_index(&*self, self.index(skel), cfg);
            plan(&doc, op, cfg.big_threshold)?
        };
        let piece = self.map.push_add(&plan.insert);
        let insert = if piece.len > 0 {
            vec![piece]
        } else {
            Vec::new()
        };
        let seq = self.map.commit(
            plan.at,
            plan.remove,
            insert,
            &plan.facts,
            plan.rows.clone(),
            plan.label.clone(),
        );
        if let Some((start, len)) = plan.promote {
            let overlays = self.build_overlays(start, len, cfg);
            self.map.attach_overlays(overlays);
        }
        Ok(Outcome {
            seq,
            label: plan.label,
            warning: plan.warning,
            rows: plan.rows,
            select: plan.select,
        })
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

    /// Undo: the inverse of the undone transaction's row splice (applied by the caller).
    pub fn undo(&mut self) -> Option<RowSplice> {
        let t = self.map.undo()?;
        Some(inverse(&t.rows))
    }

    pub fn redo(&mut self) -> Option<RowSplice> {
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
