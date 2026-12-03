//! Text layout of a jq result written into a document: compact, or pretty with the document's
//! own indentation unit (spaces or tabs), the indentation of the line the value starts on and its
//! line breaks (`\n` / `\r\n`). [`Layout::detect`] reads it from the bytes around the value.

use crate::edit::EditedSource;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Layout {
    /// One indentation level (spaces or tabs); `None`: compact.
    pub unit: Option<Vec<u8>>,
    /// Written after every line break: the indentation of the line the value starts on.
    pub base: Vec<u8>,
    /// Line breaks are `\r\n`.
    pub crlf: bool,
}

/// Indentation unit when the document does not show one.
const DEFAULT_UNIT: &[u8] = b"  ";

fn is_blank(b: u8) -> bool {
    matches!(b, b' ' | b'\t')
}

/// The leading spaces / tabs of `line`.
fn indent_of(line: &[u8]) -> &[u8] {
    let n = line.iter().take_while(|&&b| is_blank(b)).count();
    line.get(..n).unwrap_or(&[])
}

fn skip_ws(b: &[u8]) -> &[u8] {
    let n = b
        .iter()
        .take_while(|&&c| matches!(c, b' ' | b'\t' | b'\n' | b'\r'))
        .count();
    b.get(n..).unwrap_or(&[])
}

/// The unit and the line breaks of a pretty document, from its first bytes: the indentation of
/// the line after the root's opening bracket. `None` for a compact document (NDJSON, minified).
fn document_unit(head: &[u8]) -> Option<(Vec<u8>, bool)> {
    let head = head.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(head);
    let head = skip_ws(head);
    let rest = match head.first() {
        Some(b'{' | b'[') => head.get(1..)?,
        _ => return None,
    };
    let ws_len = rest
        .iter()
        .take_while(|&&c| matches!(c, b' ' | b'\t' | b'\n' | b'\r'))
        .count();
    let ws = rest.get(..ws_len)?;
    let nl = memchr::memrchr(b'\n', ws)?;
    let crlf = nl > 0 && ws.get(nl - 1) == Some(&b'\r');
    let unit = ws.get(nl + 1..)?;
    (!unit.is_empty()).then(|| (unit.to_vec(), crlf))
}

/// `{` / `[` with at least one member or element.
fn non_empty_container(value: &[u8]) -> bool {
    let v = skip_ws(value);
    match v.first() {
        Some(b'{' | b'[') => !matches!(
            skip_ws(v.get(1..).unwrap_or(&[])).first(),
            Some(b'}' | b']')
        ),
        _ => false,
    }
}

impl Layout {
    pub fn compact() -> Self {
        Self::default()
    }

    pub fn pretty(unit: &[u8], base: &[u8], crlf: bool) -> Self {
        Self {
            unit: Some(unit.to_vec()),
            base: base.to_vec(),
            crlf,
        }
    }

    pub fn is_pretty(&self) -> bool {
        self.unit.is_some()
    }

    /// The line break plus the base indentation.
    pub fn newline(&self) -> Vec<u8> {
        let mut v = if self.crlf {
            b"\r\n".to_vec()
        } else {
            b"\n".to_vec()
        };
        v.extend_from_slice(&self.base);
        v
    }

    /// The layout of the elements of a top-level array written with this one: one level deeper,
    /// starting from no indentation (the array is a file of its own).
    pub fn element(&self) -> Self {
        match &self.unit {
            Some(u) => Self::pretty(u, u, self.crlf),
            None => Self::compact(),
        }
    }

    /// For the UI: "compact", "pretty, 2 spaces", "pretty, tabs, CRLF".
    pub fn describe(&self) -> String {
        let Some(u) = &self.unit else {
            return "compact".into();
        };
        let unit = if u.iter().all(|&b| b == b'\t') {
            if u.len() == 1 {
                "tab".to_owned()
            } else {
                format!("{} tabs", u.len())
            }
        } else if u.iter().all(|&b| b == b' ') {
            if u.len() == 1 {
                "1 space".to_owned()
            } else {
                format!("{} spaces", u.len())
            }
        } else {
            "mixed indentation".to_owned()
        };
        format!("pretty, {unit}{}", if self.crlf { ", CRLF" } else { "" })
    }

    /// The layout a new text for `value` should have so that it reads like the original.
    ///
    /// - `value`: the original value (or at least its first bytes, if it is large);
    /// - `line_prefix`: the bytes before it, back to (at least) the start of its line;
    /// - `doc_head`: the first bytes of the document.
    ///
    /// A value spanning lines stays pretty with its own unit (the indentation of its second line
    /// beyond the base) and line breaks; a non-empty container on one line stays compact; a
    /// scalar or an empty container follows the document (pretty if the root's first member is
    /// on its own line).
    pub fn detect(value: &[u8], line_prefix: &[u8], doc_head: &[u8]) -> Self {
        let line = match memchr::memrchr(b'\n', line_prefix) {
            Some(i) => line_prefix.get(i + 1..).unwrap_or(&[]),
            None => line_prefix,
        };
        let base = indent_of(line);
        let doc = document_unit(doc_head);
        if let Some(nl) = memchr::memchr(b'\n', value) {
            let crlf = nl > 0 && value.get(nl - 1) == Some(&b'\r');
            let next = indent_of(value.get(nl + 1..).unwrap_or(&[]));
            let unit = match next.strip_prefix(base) {
                Some(u) if !u.is_empty() => u,
                _ => doc.as_ref().map_or(DEFAULT_UNIT, |(u, _)| u.as_slice()),
            };
            return Self::pretty(unit, base, crlf);
        }
        if non_empty_container(value) {
            return Self::compact();
        }
        match doc {
            Some((unit, crlf)) => Self::pretty(&unit, base, crlf),
            None => Self::compact(),
        }
    }

    /// [`Self::detect`] for the value at `[a, b)` of the (edited) document: reads its first
    /// [`HEAD`] bytes, up to [`HEAD`] bytes before it and the document's first [`HEAD`] bytes.
    pub fn of_range(src: &EditedSource, a: u64, b: u64) -> Self {
        let value = src.read_range(a, b.min(a.saturating_add(HEAD)));
        let prefix = src.read_range(a.saturating_sub(HEAD), a);
        let doc = src.read_range(0, src.len().min(HEAD));
        Self::detect(&value, &prefix, &doc)
    }
}

/// Bytes read around a value by [`Layout::of_range`]: a pretty value's first line break comes
/// right after its opening bracket.
pub const HEAD: u64 = 64 << 10;
