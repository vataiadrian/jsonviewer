//! One record of an element-wise mutation (ARCHITECTURE.md §16.7): runs the filter on the
//! record (an array element wrapped as `{P: [e]}`, or an NDJSON line as it is) and turns the
//! result into edits of that record.
//!
//! - 0 results: the record is deleted; 2+ results: it is replaced by all of them (what jaq's
//!   `|=` does to an array element, and what `jq -c` prints for a line).
//! - 1 result: a structural diff against the original. Equal subtrees (jq equality: `1.10` =
//!   `1.1`, key order ignored) keep their bytes; objects are matched by key, so the file's key
//!   order stays; a changed scalar, a type change or an array of another length is replaced;
//!   one new key is inserted at the end (more than one, or a duplicate key in the original:
//!   the object is replaced). More than [`MAX_ELEMENT_EDITS`] edits: the whole record is
//!   replaced.
//!
//! New text follows the layout of what it replaces ([`Layout::detect`]).

use super::engine::{Program, RunEnd};
use super::layout::Layout;
use super::{prefilter, val, write};
use crate::edit::ops::{MAX_BATCH, MAX_DRAFT};
use jaq_json::{Map, Rc, Val};

/// Leaf edits per record before the record is replaced as a whole.
pub const MAX_ELEMENT_EDITS: usize = 16;

/// An edit of one record; paths are ordinal paths inside the record (`[]`: the record).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Edit {
    Replace {
        path: Vec<u64>,
        text: String,
    },
    Delete {
        path: Vec<u64>,
    },
    Insert {
        parent: Vec<u64>,
        at: u64,
        key: Option<String>,
        text: String,
    },
    /// The value at `path` (an array element) replaced by two or more values.
    ReplaceMany {
        path: Vec<u64>,
        texts: Vec<String>,
    },
    /// Children `at..` of `parent`, inserted in one splice (keys for an object).
    InsertMany {
        parent: Vec<u64>,
        at: u64,
        items: Vec<(Option<String>, String)>,
    },
}

impl Edit {
    /// The edit with `prefix` before its path.
    pub fn under(self, prefix: &[u64]) -> Self {
        let join = |p: Vec<u64>| {
            let mut v = prefix.to_vec();
            v.extend(p);
            v
        };
        match self {
            Self::Replace { path, text } => Self::Replace {
                path: join(path),
                text,
            },
            Self::Delete { path } => Self::Delete { path: join(path) },
            Self::Insert {
                parent,
                at,
                key,
                text,
            } => Self::Insert {
                parent: join(parent),
                at,
                key,
                text,
            },
            Self::ReplaceMany { path, texts } => Self::ReplaceMany {
                path: join(path),
                texts,
            },
            Self::InsertMany { parent, at, items } => Self::InsertMany {
                parent: join(parent),
                at,
                items,
            },
        }
    }
}

/// Where the records come from.
pub struct Shape<'a> {
    /// `Some(P)`: every record is an element of the array at the object keys `P`, and the
    /// filter runs on `{P: [record]}`. `None`: a record is an NDJSON line, the filter's input.
    pub keys: Option<&'a [String]>,
    /// The indentation of the line a record starts on.
    pub prefix: &'a [u8],
    /// The document's first bytes ([`Layout::detect`]).
    pub doc_head: &'a [u8],
    /// Nesting limit of the parser.
    pub depth: usize,
}

/// Runs `program` on `record` and returns its edits (none if nothing changed).
pub fn mutate(program: &Program, record: &[u8], shape: &Shape<'_>) -> Result<Vec<Edit>, String> {
    let (orig, results) = results(program, record, shape)?;
    edits_of(record, shape, &orig, &results)
}

/// What a record becomes in a transformed export of a mutation: `None` when it stays as it is
/// (its bytes are copied), else the texts of its results in its own layout — none (the record
/// is left out), one, or several records in its place.
pub fn transform(
    program: &Program,
    record: &[u8],
    shape: &Shape<'_>,
) -> Result<Option<Vec<String>>, String> {
    let (orig, results) = results(program, record, shape)?;
    let end = trim_end(record);
    let mut d = Differ {
        b: record,
        shape,
        edits: Vec::new(),
        ranges: Vec::new(),
        overflow: false,
    };
    if let [one] = results.as_slice() {
        d.diff(&orig, one, 0, end, &mut Vec::new())?;
        if d.edits.is_empty() && !d.overflow {
            return Ok(None);
        }
        // Only values replaced: they go into the record's own bytes, the rest stays as it is.
        if !d.overflow && d.edits.iter().all(|e| matches!(e, Edit::Replace { .. })) {
            let mut spans: Vec<_> = d.ranges.iter().zip(&d.edits).collect();
            spans.sort_by_key(|((s, _), _)| *s);
            let mut out = Vec::with_capacity(end + 64);
            let mut at = 0;
            for (&(s, e), edit) in spans {
                if let Edit::Replace { text, .. } = edit {
                    out.extend_from_slice(record.get(at..s).unwrap_or(&[]));
                    out.extend_from_slice(text.as_bytes());
                    at = e;
                }
            }
            out.extend_from_slice(record.get(at..end).unwrap_or(&[]));
            return Ok(Some(vec![String::from_utf8_lossy(&out).into_owned()]));
        }
    }
    results
        .iter()
        .map(|v| d.text(v, 0, end))
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

/// Runs `program` on `record`: the record parsed and the values that replace it.
fn results(program: &Program, record: &[u8], shape: &Shape<'_>) -> Result<(Val, Vec<Val>), String> {
    let orig = val::parse(record, shape.depth)
        .map_err(|e| format!("not valid JSON: {} at byte {}", e.msg, e.offset))?;
    let input = match shape.keys {
        Some(keys) => wrap(keys, orig.clone()),
        None => orig.clone(),
    };
    let mut outs: Vec<Val> = Vec::new();
    let end = program.run(input, |o| {
        outs.push(o);
        outs.len() <= MAX_BATCH
    });
    match end {
        RunEnd::Finished => {}
        RunEnd::Stopped => {
            return Err(format!("the filter produced more than {MAX_BATCH} results"));
        }
        RunEnd::Error(e) => return Err(e),
        RunEnd::Halted(c) => return Err(format!("the filter stopped with halt ({c})")),
    }
    let results = match shape.keys {
        Some(keys) => {
            if outs.len() != 1 {
                return Err(format!(
                    "the filter produced {} results for the document — a mutation needs \
                     exactly one",
                    outs.len()
                ));
            }
            unwrap(keys, outs.pop().unwrap_or_default())?
        }
        None => outs,
    };
    Ok((orig, results))
}

/// The edits turning `record` (parsed: `orig`) into `results`.
fn edits_of(
    record: &[u8],
    shape: &Shape<'_>,
    orig: &Val,
    results: &[Val],
) -> Result<Vec<Edit>, String> {
    let end = trim_end(record);
    let mut d = Differ {
        b: record,
        shape,
        edits: Vec::new(),
        ranges: Vec::new(),
        overflow: false,
    };
    match results {
        [] => Ok(vec![Edit::Delete { path: Vec::new() }]),
        [one] => {
            d.diff(orig, one, 0, end, &mut Vec::new())?;
            if d.overflow {
                let text = d.text(one, 0, end)?;
                return Ok(vec![Edit::Replace {
                    path: Vec::new(),
                    text,
                }]);
            }
            Ok(d.edits)
        }
        many => {
            let texts = many
                .iter()
                .map(|v| d.text(v, 0, end))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(vec![Edit::ReplaceMany {
                path: Vec::new(),
                texts,
            }])
        }
    }
}

/// The edits turning the value `b` (parsed: `orig`) into `new`, paths relative to it, new text
/// laid out like what it replaces (`prefix`: the bytes before `b` on its line). More than
/// [`MAX_ELEMENT_EDITS`] edits: the value is replaced as a whole.
pub fn diff_value(
    b: &[u8],
    orig: &Val,
    new: &Val,
    prefix: &[u8],
    doc_head: &[u8],
) -> Result<Vec<Edit>, String> {
    let shape = Shape {
        keys: None,
        prefix,
        doc_head,
        depth: 0,
    };
    let end = trim_end(b);
    let mut d = Differ {
        b,
        shape: &shape,
        edits: Vec::new(),
        ranges: Vec::new(),
        overflow: false,
    };
    d.diff(orig, new, 0, end, &mut Vec::new())?;
    if d.overflow {
        let text = d.text(new, 0, end)?;
        return Ok(vec![Edit::Replace {
            path: Vec::new(),
            text,
        }]);
    }
    Ok(d.edits)
}

/// `v` as text laid out like the value `b` (its first bytes are enough; `prefix`: the bytes
/// before it on its line).
pub fn text_like(v: &Val, b: &[u8], prefix: &[u8], doc_head: &[u8]) -> Result<String, String> {
    let shape = Shape {
        keys: None,
        prefix,
        doc_head,
        depth: 0,
    };
    let d = Differ {
        b,
        shape: &shape,
        edits: Vec::new(),
        ranges: Vec::new(),
        overflow: false,
    };
    d.text(v, 0, b.len())
}

fn key_val(k: &str) -> Val {
    Val::utf8_str(k.as_bytes().to_vec())
}

/// `{k1: {k2: [e]}}`.
fn wrap(keys: &[String], e: Val) -> Val {
    let mut v = Val::Arr(Rc::new(vec![e]));
    for k in keys.iter().rev() {
        let mut m = Map::default();
        m.insert(key_val(k), v);
        v = Val::obj(m);
    }
    v
}

/// The array back out of `{k1: {k2: [...]}}`; anything else means the filter changed the
/// document outside the array.
fn unwrap(keys: &[String], mut v: Val) -> Result<Vec<Val>, String> {
    let outside = || {
        let p: String = keys.iter().map(|k| format!(".{k:?}")).collect();
        format!(
            "the filter changed the document outside `{}[]` — it cannot run element by element",
            if p.is_empty() { "." } else { p.as_str() }
        )
    };
    for k in keys {
        v = match &v {
            Val::Obj(m) if m.len() == 1 => m.get(&key_val(k)).cloned().ok_or_else(outside)?,
            _ => return Err(outside()),
        };
    }
    match v {
        Val::Arr(a) => Ok(a.as_ref().clone()),
        _ => Err(outside()),
    }
}

fn is_ws(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\r' | b'\n')
}

fn trim_end(b: &[u8]) -> usize {
    b.iter().rposition(|&c| !is_ws(c)).map_or(0, |i| i + 1)
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while b.get(i).copied().is_some_and(is_ws) {
        i += 1;
    }
    i
}

/// End of the string starting at the quote `i`.
fn string_end(b: &[u8], i: usize) -> usize {
    let mut j = i + 1;
    while let Some(&c) = b.get(j) {
        match c {
            b'\\' => j += 2,
            b'"' => return j + 1,
            _ => j += 1,
        }
    }
    b.len()
}

/// End of the (valid) value starting at `i`.
fn value_end(b: &[u8], i: usize) -> usize {
    match b.get(i) {
        Some(b'"') => string_end(b, i),
        Some(b'{' | b'[') => {
            let mut depth = 0usize;
            let mut j = i;
            while let Some(&c) = b.get(j) {
                match c {
                    b'"' => {
                        j = string_end(b, j);
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return j + 1;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            b.len()
        }
        _ => {
            let mut j = i;
            while b
                .get(j)
                .is_some_and(|&c| !is_ws(c) && !matches!(c, b',' | b']' | b'}'))
            {
                j += 1;
            }
            j
        }
    }
}

/// A child of a container: (decoded key, value start, value end).
type Child = (Option<Vec<u8>>, usize, usize);

/// The children of the container at `s`.
fn children(b: &[u8], s: usize) -> Option<Vec<Child>> {
    let obj = b.get(s) == Some(&b'{');
    let mut out = Vec::new();
    let mut i = s + 1;
    let mut scratch = Vec::new();
    loop {
        i = skip_ws(b, i);
        match b.get(i) {
            Some(b'}' | b']') | None => return Some(out),
            _ => {}
        }
        let key = if obj {
            let ke = string_end(b, i);
            let raw = b.get(i + 1..ke.saturating_sub(1))?;
            if !prefilter::unescape_into(raw, &mut scratch) {
                return None;
            }
            i = skip_ws(b, ke);
            if b.get(i) != Some(&b':') {
                return None;
            }
            i = skip_ws(b, i + 1);
            Some(scratch.clone())
        } else {
            None
        };
        let ve = value_end(b, i);
        out.push((key, i, ve));
        i = skip_ws(b, ve);
        if b.get(i) == Some(&b',') {
            i += 1;
        }
    }
}

struct Differ<'a, 'b> {
    b: &'a [u8],
    shape: &'a Shape<'b>,
    edits: Vec<Edit>,
    /// The byte range of every edit in `edits` (an insert's: where it would go).
    ranges: Vec<(usize, usize)>,
    overflow: bool,
}

impl Differ<'_, '_> {
    /// The bytes before `s` back to the start of its line.
    fn line_prefix(&self, s: usize) -> Vec<u8> {
        let before = self.b.get(..s).unwrap_or(&[]);
        match memchr::memrchr(b'\n', before) {
            Some(nl) => before.get(nl + 1..).unwrap_or(&[]).to_vec(),
            None => {
                let mut p = self.shape.prefix.to_vec();
                p.extend_from_slice(before);
                p
            }
        }
    }

    /// `v` written in the layout of the original value at `[s, e)`.
    fn text(&self, v: &Val, s: usize, e: usize) -> Result<String, String> {
        let layout = Layout::detect(
            self.b.get(s..e).unwrap_or(&[]),
            &self.line_prefix(s),
            self.shape.doc_head,
        );
        let mut out = Vec::new();
        if !write::write_layout(v, &layout, MAX_DRAFT + 1, &mut out) || out.len() > MAX_DRAFT {
            return Err(format!(
                "a changed value is larger than {} MiB",
                MAX_DRAFT >> 20
            ));
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    fn push(&mut self, e: Edit, range: (usize, usize)) {
        if self.edits.len() >= MAX_ELEMENT_EDITS {
            self.overflow = true;
        } else {
            self.edits.push(e);
            self.ranges.push(range);
        }
    }

    fn replace(&mut self, new: &Val, s: usize, e: usize, path: &[u64]) -> Result<(), String> {
        let text = self.text(new, s, e)?;
        self.push(
            Edit::Replace {
                path: path.to_vec(),
                text,
            },
            (s, e),
        );
        Ok(())
    }

    fn diff(
        &mut self,
        orig: &Val,
        new: &Val,
        s: usize,
        e: usize,
        path: &mut Vec<u64>,
    ) -> Result<(), String> {
        // Identical, not merely jq-equal: `"\ud800"` / `"\udfff"` or `-0` / `-0.0` moved between
        // records must not keep the other record's text.
        if self.overflow || super::val::identical(orig, new) {
            return Ok(());
        }
        match (orig, new) {
            (Val::Obj(o), Val::Obj(n)) => {
                let Some(kids) = children(self.b, s) else {
                    return self.replace(new, s, e, path);
                };
                let added: Vec<(&Val, &Val)> =
                    n.iter().filter(|(k, _)| !o.contains_key(*k)).collect();
                let mut seen = std::collections::HashSet::new();
                let dup = kids.iter().any(|(k, _, _)| !seen.insert(k.clone()));
                let new_key = match added.as_slice() {
                    [] => None,
                    [(Val::TStr(k), v)] => match std::str::from_utf8(k) {
                        Ok(k) => Some((k.to_owned(), *v)),
                        Err(_) => return self.replace(new, s, e, path),
                    },
                    _ => return self.replace(new, s, e, path),
                };
                if dup || kids.len() != o.len() {
                    return self.replace(new, s, e, path);
                }
                for (i, (key, cs, ce)) in kids.iter().enumerate() {
                    let k = Val::utf8_str(key.clone().unwrap_or_default());
                    path.push(i as u64);
                    match (o.get(&k), n.get(&k)) {
                        (Some(ov), Some(nv)) => self.diff(ov, nv, *cs, *ce, path)?,
                        _ => self.push(Edit::Delete { path: path.clone() }, (*cs, *ce)),
                    }
                    path.pop();
                }
                if let Some((key, v)) = new_key {
                    // Laid out like the last member's value (or the object itself, if empty).
                    let (ls, le) = kids.last().map_or((s, e), |&(_, a, b)| (a, b));
                    let text = self.text(v, ls, le)?;
                    self.push(
                        Edit::Insert {
                            parent: path.clone(),
                            at: kids.len() as u64,
                            key: Some(key),
                            text,
                        },
                        (le, le),
                    );
                }
                Ok(())
            }
            (Val::Arr(o), Val::Arr(n)) if o.len() == n.len() => {
                let Some(kids) = children(self.b, s).filter(|k| k.len() == o.len()) else {
                    return self.replace(new, s, e, path);
                };
                for (i, ((ov, nv), (_, cs, ce))) in o.iter().zip(n.iter()).zip(&kids).enumerate() {
                    path.push(i as u64);
                    self.diff(ov, nv, *cs, *ce, path)?;
                    path.pop();
                }
                Ok(())
            }
            _ => self.replace(new, s, e, path),
        }
    }
}
