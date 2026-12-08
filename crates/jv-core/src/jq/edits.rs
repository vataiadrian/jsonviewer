//! The parent side of an element-wise mutation (ARCHITECTURE.md §16.7): finds the array the
//! filter works on, reads the worker's edits file and turns it into [`Op`]s for one
//! [`EditedSource::edit_many`] batch, after checking that every record still is where the
//! worker saw it.
//!
//! Edits file: `JVEDITS2`, then per changed record `[u64 ordinal][u64 offset][u32 n]` and `n`
//! edits `[u8 kind]…` (paths `[u32 len][u64…]`, texts `[u64 len][bytes]`), all little-endian.

use super::elementwise::Edit;
use super::layout::{HEAD, Layout};
use super::proto::{EditsSpec, MAX_SPLICE, TransformSpec};
use crate::bytes::ByteSource;
use crate::config::{Format, IndexConfig};
use crate::edit::EditedSource;
use crate::edit::ops::{MAX_BATCH, MAX_BATCH_BYTES, Op};
use crate::index::Skeleton;
use crate::nav::{Doc, NodeRef};
use crate::text::decode_string;
use crate::window::Kind;
use std::io::{self, Read, Write};

pub const MAGIC: &[u8; 8] = b"JVEDITS2";

const K_REPLACE: u8 = 1;
const K_DELETE: u8 = 2;
const K_INSERT: u8 = 3;
const K_REPLACE_MANY: u8 = 4;
const K_INSERT_MANY: u8 = 5;

/// The edits of one record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordEdits {
    /// The record's position among the array's elements (NDJSON: among the lines).
    pub ordinal: u64,
    /// Its logical offset, as the worker read it.
    pub offset: u64,
    pub edits: Vec<Edit>,
}

impl RecordEdits {
    /// Ops of the batch: one per edit.
    pub fn op_count(&self) -> usize {
        self.edits.len()
    }

    /// Bytes of new text.
    pub fn text_len(&self) -> usize {
        self.edits
            .iter()
            .map(|e| match e {
                Edit::Replace { text, .. } | Edit::Insert { text, .. } => text.len(),
                Edit::ReplaceMany { texts, .. } => texts.iter().map(String::len).sum(),
                Edit::InsertMany { items, .. } => items
                    .iter()
                    .map(|(k, v)| k.as_ref().map_or(0, String::len) + v.len())
                    .sum(),
                Edit::Delete { .. } => 0,
            })
            .sum()
    }
}

// ---------------- file format ----------------

fn path(w: &mut Vec<u8>, p: &[u64]) {
    w.extend_from_slice(&(p.len() as u32).to_le_bytes());
    for x in p {
        w.extend_from_slice(&x.to_le_bytes());
    }
}

fn text(w: &mut Vec<u8>, t: &str) {
    w.extend_from_slice(&(t.len() as u64).to_le_bytes());
    w.extend_from_slice(t.as_bytes());
}

/// One record's edits as bytes of the edits file.
pub fn encode(r: &RecordEdits) -> Vec<u8> {
    let mut w = Vec::new();
    w.extend_from_slice(&r.ordinal.to_le_bytes());
    w.extend_from_slice(&r.offset.to_le_bytes());
    w.extend_from_slice(&(r.edits.len() as u32).to_le_bytes());
    for e in &r.edits {
        match e {
            Edit::Replace { path: p, text: t } => {
                w.push(K_REPLACE);
                path(&mut w, p);
                text(&mut w, t);
            }
            Edit::Delete { path: p } => {
                w.push(K_DELETE);
                path(&mut w, p);
            }
            Edit::Insert {
                parent,
                at,
                key,
                text: t,
            } => {
                w.push(K_INSERT);
                path(&mut w, parent);
                w.extend_from_slice(&at.to_le_bytes());
                match key {
                    Some(k) => {
                        w.push(1);
                        text(&mut w, k);
                    }
                    None => w.push(0),
                }
                text(&mut w, t);
            }
            Edit::ReplaceMany { path: p, texts } => {
                w.push(K_REPLACE_MANY);
                path(&mut w, p);
                w.extend_from_slice(&(texts.len() as u32).to_le_bytes());
                for t in texts {
                    text(&mut w, t);
                }
            }
            Edit::InsertMany { parent, at, items } => {
                w.push(K_INSERT_MANY);
                path(&mut w, parent);
                w.extend_from_slice(&at.to_le_bytes());
                w.extend_from_slice(&(items.len() as u32).to_le_bytes());
                for (k, t) in items {
                    match k {
                        Some(k) => {
                            w.push(1);
                            text(&mut w, k);
                        }
                        None => w.push(0),
                    }
                    text(&mut w, t);
                }
            }
        }
    }
    w
}

fn bad(what: &str) -> String {
    format!("the edits file is damaged ({what})")
}

struct R<'a, T: Read>(&'a mut T, usize);

impl<T: Read> R<'_, T> {
    fn bytes(&mut self, n: usize) -> Result<Vec<u8>, String> {
        let mut v = Vec::new();
        (&mut *self.0)
            .take(n as u64)
            .read_to_end(&mut v)
            .map_err(|e| format!("cannot read the edits: {e}"))?;
        if v.len() != n {
            return Err(bad("cut short"));
        }
        Ok(v)
    }
    fn arr<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let mut a = [0u8; N];
        self.0.read_exact(&mut a).map_err(|_| bad("cut short"))?;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.arr::<1>()?[0])
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.arr()?))
    }
    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.arr()?))
    }
    fn path(&mut self) -> Result<Vec<u64>, String> {
        let n = self.u32()? as usize;
        if n > 4096 {
            return Err(bad("path"));
        }
        (0..n).map(|_| self.u64()).collect()
    }
    fn text(&mut self) -> Result<String, String> {
        let n = usize::try_from(self.u64()?).map_err(|_| bad("length"))?;
        // The total of new text is capped like a batch: never allocate past it.
        self.1 = self.1.saturating_add(n);
        if self.1 > MAX_BATCH_BYTES {
            return Err(format!(
                "the changes add more than {} MiB of text — use Transformed export…",
                MAX_BATCH_BYTES >> 20
            ));
        }
        String::from_utf8(self.bytes(n)?).map_err(|_| bad("text"))
    }
}

/// Reads an edits file; refuses more than [`MAX_BATCH`] edits or [`MAX_BATCH_BYTES`] of text.
pub fn decode(mut input: impl Read) -> Result<Vec<RecordEdits>, String> {
    let mut magic = [0u8; 8];
    input.read_exact(&mut magic).map_err(|_| bad("no header"))?;
    if &magic != MAGIC {
        return Err(bad("header"));
    }
    let mut r = R(&mut input, 0);
    let mut out = Vec::new();
    let mut total = 0usize;
    loop {
        let mut first = [0u8; 1];
        match r.0.read(&mut first) {
            Ok(0) => return Ok(out),
            Ok(_) => {}
            Err(e) => return Err(format!("cannot read the edits: {e}")),
        }
        let rest: [u8; 7] = r.arr()?;
        let mut o = [0u8; 8];
        o[0] = first[0];
        o[1..].copy_from_slice(&rest);
        let ordinal = u64::from_le_bytes(o);
        let offset = r.u64()?;
        let n = r.u32()? as usize;
        total = total.saturating_add(n);
        if total > MAX_BATCH {
            return Err(too_many());
        }
        let mut edits = Vec::with_capacity(n);
        for _ in 0..n {
            edits.push(match r.u8()? {
                K_REPLACE => Edit::Replace {
                    path: r.path()?,
                    text: r.text()?,
                },
                K_DELETE => Edit::Delete { path: r.path()? },
                K_INSERT => {
                    let parent = r.path()?;
                    let at = r.u64()?;
                    let key = match r.u8()? {
                        0 => None,
                        _ => Some(r.text()?),
                    };
                    Edit::Insert {
                        parent,
                        at,
                        key,
                        text: r.text()?,
                    }
                }
                K_REPLACE_MANY => {
                    let path = r.path()?;
                    let m = r.u32()? as usize;
                    if m > MAX_BATCH {
                        return Err(bad("values"));
                    }
                    Edit::ReplaceMany {
                        path,
                        texts: (0..m).map(|_| r.text()).collect::<Result<_, _>>()?,
                    }
                }
                K_INSERT_MANY => {
                    let parent = r.path()?;
                    let at = r.u64()?;
                    let m = r.u32()? as usize;
                    if m > MAX_BATCH {
                        return Err(bad("values"));
                    }
                    let mut items = Vec::with_capacity(m.min(1024));
                    for _ in 0..m {
                        let key = match r.u8()? {
                            0 => None,
                            _ => Some(r.text()?),
                        };
                        items.push((key, r.text()?));
                    }
                    Edit::InsertMany { parent, at, items }
                }
                _ => return Err(bad("kind")),
            });
        }
        out.push(RecordEdits {
            ordinal,
            offset,
            edits,
        });
    }
}

/// The message for a mutation with too many edits.
pub fn too_many() -> String {
    format!(
        "more than {MAX_BATCH} edits — too many for one undo step; use Transformed export… \
         to write the result to a new file"
    )
}

/// Writes the header of an edits file.
pub fn write_header(w: &mut impl Write) -> io::Result<()> {
    w.write_all(MAGIC)
}

// ---------------- the target and the ops ----------------

/// The array (JSON) or the lines (NDJSON) a mutation runs over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// Ordinal path of the array (`[]`: the NDJSON root).
    pub path: Vec<u64>,
    /// Its logical byte range (NDJSON: the whole document).
    pub start: u64,
    pub end: u64,
}

/// The target of a whole-document mutation ([`super::lazy`]): the top-level value is record 0
/// of the virtual root.
pub fn document_target(src: &EditedSource) -> Target {
    Target {
        path: Vec::new(),
        start: 0,
        end: src.len(),
    }
}

/// The sink of a transformed export of a mutation over `target` (ARCHITECTURE.md §16.10):
/// NDJSON lines with the document's line breaks; JSON: the document before and after the
/// array (at most [`MAX_SPLICE`] together) around its elements in the array's layout.
pub fn transform_spec(
    src: &EditedSource,
    target: &Target,
    keys: &[String],
) -> Result<TransformSpec, String> {
    let edits = spec(src, target, keys);
    Ok(if target.path.is_empty() {
        // NDJSON: every record a line, with the document's line breaks.
        let crlf = memchr::memchr(b'\n', &edits.doc_head)
            .is_some_and(|i| i > 0 && edits.doc_head.get(i - 1) == Some(&b'\r'));
        TransformSpec {
            edits,
            term: if crlf {
                b"\r\n".to_vec()
            } else {
                b"\n".to_vec()
            },
            ..Default::default()
        }
    } else {
        let around = target.start + (src.len() - target.end);
        if around > MAX_SPLICE as u64 {
            return Err(format!(
                "the document has {} MiB besides the array — Transformed export… copies at most \
                 {} MiB",
                around.div_ceil(1 << 20),
                MAX_SPLICE >> 20
            ));
        }
        // `[` ends the head, `]` starts the tail.
        let head = src.read_range(0, target.start + 1).into_owned();
        let tail = src.read_range(target.end - 1, src.len()).into_owned();
        let l = Layout::of_range(src, target.start, target.end);
        let (lead, close) = match &l.unit {
            Some(unit) => {
                let mut indent = l.base.clone();
                indent.extend_from_slice(unit);
                // The elements' own indentation, when they have one deeper than the base.
                if edits.prefix.len() > l.base.len() {
                    indent = edits.prefix.clone();
                }
                let mut lead = l.newline();
                lead.truncate(lead.len() - l.base.len());
                lead.extend_from_slice(&indent);
                (lead, l.newline())
            }
            None => (Vec::new(), Vec::new()),
        };
        TransformSpec {
            edits,
            head,
            lead,
            sep: b",".to_vec(),
            term: Vec::new(),
            close,
            tail,
        }
    })
}

/// Finds the array at the object keys `keys` (JSON), or the root of an NDJSON document.
pub fn target(
    src: &EditedSource,
    skel: &Skeleton,
    cfg: &IndexConfig,
    keys: &[String],
) -> Result<Target, String> {
    if cfg.format == Format::Ndjson {
        return Ok(Target {
            path: Vec::new(),
            start: 0,
            end: src.len(),
        });
    }
    if !skel.complete {
        return Err("wait for indexing to finish".into());
    }
    let doc = Doc::with_index(src, src.index(skel), cfg);
    let mut info = doc.child(doc.root(), 0).ok_or("the document is empty")?;
    let mut path = vec![0u64];
    let mut shown = String::new();
    for k in keys {
        shown.push_str(&format!(".{k:?}"));
        let node = match (info.kind, info.node_ref()) {
            (Kind::Object, Some(n)) => n,
            _ => return Err(format!("`{shown}`: its parent is not an object")),
        };
        let count = doc.child_count(node);
        let mut found = None;
        for c in doc.children(node, 0, usize::try_from(count).unwrap_or(usize::MAX)) {
            let Some(kpos) = c.key else { continue };
            let w = doc.src.window(kpos, k.len() + 64 * 1024);
            let (name, cut) = decode_string(w.bytes(), kpos, k.len() + 1);
            if !cut && name == *k {
                if found.is_some() {
                    return Err(format!("`{shown}` appears twice in its object"));
                }
                found = Some(c);
            }
        }
        info = found.ok_or_else(|| format!("`{shown}` does not exist"))?;
        path.push(info.ordinal);
    }
    let shown = if shown.is_empty() { ".".into() } else { shown };
    if info.kind != Kind::Array {
        return Err(format!(
            "`{shown}` is not an array — element-wise mutations work on arrays"
        ));
    }
    Ok(Target {
        path,
        start: info.value,
        end: doc.value_end(&info),
    })
}

/// How the worker lays out the records of `target` (`keys`: the array's object keys): the
/// indentation of the line its first record starts on and the document's first bytes.
pub fn spec(src: &EditedSource, target: &Target, keys: &[String]) -> EditsSpec {
    let doc_head = src.read_range(0, src.len().min(HEAD)).into_owned();
    let mut prefix = Vec::new();
    if !target.path.is_empty() {
        let head = src.read_range(target.start, target.end.min(target.start + HEAD));
        let first = head
            .iter()
            .skip(1)
            .position(|c| !c.is_ascii_whitespace())
            .map_or(target.start, |i| target.start + 1 + i as u64);
        let before = src.read_range(first.saturating_sub(HEAD), first);
        let line = match memchr::memrchr(b'\n', &before) {
            Some(i) => before.get(i + 1..).unwrap_or(&[]),
            None => &before,
        };
        prefix = line
            .iter()
            .take_while(|&&c| c == b' ' || c == b'\t')
            .copied()
            .collect();
    }
    EditsSpec {
        keys: keys.to_vec(),
        prefix,
        doc_head,
    }
}

fn joined(base: &[u64], ordinal: u64, rest: &[u64]) -> Vec<u64> {
    let mut p = Vec::with_capacity(base.len() + 1 + rest.len());
    p.extend_from_slice(base);
    p.push(ordinal);
    p.extend_from_slice(rest);
    p
}

/// The batch for the records' edits.
pub fn to_ops(target: &Target, records: &[RecordEdits]) -> Vec<Op> {
    let mut ops = Vec::new();
    for r in records {
        for e in &r.edits {
            ops.push(match e {
                Edit::Replace { path, text } => Op::Replace {
                    path: joined(&target.path, r.ordinal, path),
                    value: text.clone(),
                },
                Edit::Delete { path } => Op::Delete {
                    path: joined(&target.path, r.ordinal, path),
                },
                Edit::Insert {
                    parent,
                    at,
                    key,
                    text,
                } => Op::Insert {
                    parent: joined(&target.path, r.ordinal, parent),
                    at: *at,
                    key: key.clone(),
                    value: text.clone(),
                },
                Edit::ReplaceMany { path, texts } => Op::ReplaceMany {
                    path: joined(&target.path, r.ordinal, path),
                    values: texts.clone(),
                },
                Edit::InsertMany { parent, at, items } => Op::InsertMany {
                    parent: joined(&target.path, r.ordinal, parent),
                    at: *at,
                    items: items.clone(),
                },
            });
        }
    }
    ops
}

/// Reads the worker's edits file at `file` and turns it into the ops of one batch, after
/// [`verify`]ing that every record still is where the worker saw it.
pub fn load(
    src: &EditedSource,
    skel: &Skeleton,
    cfg: &IndexConfig,
    target: &Target,
    file: &std::path::Path,
) -> Result<Vec<Op>, String> {
    let f = std::fs::File::open(file).map_err(|e| format!("cannot read the edits: {e}"))?;
    let records = decode(io::BufReader::with_capacity(1 << 20, f))?;
    verify(src, skel, cfg, target, &records)?;
    Ok(to_ops(target, &records))
}

/// Checks that every record starts where the worker read it (records in ordinal order: the
/// lookups ascend, so one pass over the array).
pub fn verify(
    src: &EditedSource,
    skel: &Skeleton,
    cfg: &IndexConfig,
    target: &Target,
    records: &[RecordEdits],
) -> Result<(), String> {
    let doc = Doc::with_index(src, src.index(skel), cfg);
    let node = if target.path.is_empty() {
        doc.root()
    } else {
        let chain = doc.resolve(&target.path).ok_or("the array is gone")?;
        chain
            .last()
            .and_then(|c| c.node_ref())
            .unwrap_or(NodeRef::Small(target.start))
    };
    let mut last = None;
    for r in records {
        if last.is_some_and(|l| r.ordinal <= l) {
            return Err("the edits are out of order".into());
        }
        last = Some(r.ordinal);
        match doc.child(node, r.ordinal) {
            Some(c) if c.start == r.offset => {}
            _ => {
                return Err(format!(
                    "element {} is not where the query saw it — the document changed",
                    r.ordinal
                ));
            }
        }
    }
    Ok(())
}
