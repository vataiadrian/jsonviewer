//! `jaq_json::Val` → JSON text, iteratively (jaq's own writer recurses per level), always valid
//! JSON: NaN → `null`, ±Infinity → ±1.7976931348623157e+308 (as jq), byte strings and invalid
//! UTF-8 → lossy UTF-8, non-string object keys → their JSON text as a string.

use super::layout::Layout;
use jaq_json::Val;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Style {
    /// `None`: compact; `Some(n)`: pretty with `n` spaces per level.
    pub indent: Option<usize>,
}

impl Style {
    pub const COMPACT: Self = Self { indent: None };
    pub const PRETTY: Self = Self { indent: Some(2) };
}

enum Item<'a> {
    Val(&'a Val),
    Arr(std::slice::Iter<'a, Val>, bool),
    Obj(indexmap::map::Iter<'a, Val, Val>, bool),
}

/// How line breaks and indentation are written.
struct Fmt<'a> {
    /// One level; `None`: compact.
    unit: Option<&'a [u8]>,
    base: &'a [u8],
    crlf: bool,
}

const SPACES: &[u8; 16] = b"                ";

impl<'a> Fmt<'a> {
    fn of_style(style: Style) -> Self {
        Self {
            unit: style
                .indent
                .map(|n| SPACES.get(..n).unwrap_or(SPACES.as_slice())),
            base: b"",
            crlf: false,
        }
    }

    fn of_layout(l: &'a Layout) -> Self {
        Self {
            unit: l.unit.as_deref(),
            base: &l.base,
            crlf: l.crlf,
        }
    }

    fn newline(&self, out: &mut Vec<u8>, level: usize) {
        if let Some(u) = self.unit {
            if self.crlf {
                out.push(b'\r');
            }
            out.push(b'\n');
            out.extend_from_slice(self.base);
            for _ in 0..level {
                out.extend_from_slice(u);
            }
        }
    }
}

fn string(out: &mut Vec<u8>, s: &[u8]) {
    out.push(b'"');
    // Lone surrogates (WTF-8, see `val`) go back out as their escapes; the parts between them
    // as UTF-8.
    let mut rest = s;
    while let Some(i) =
        (0..rest.len()).find(|&i| super::val::surrogate_at(rest.get(i..).unwrap_or(&[])).is_some())
    {
        let cp = super::val::surrogate_at(rest.get(i..).unwrap_or(&[])).unwrap_or(0xFFFD);
        utf8_part(out, rest.get(..i).unwrap_or(&[]));
        let _ = std::io::Write::write_fmt(out, format_args!("\\u{cp:04x}"));
        rest = rest.get(i + 3..).unwrap_or(&[]);
    }
    utf8_part(out, rest);
    out.push(b'"');
}

fn utf8_part(out: &mut Vec<u8>, s: &[u8]) {
    for chunk in s.utf8_chunks() {
        for &c in chunk.valid().as_bytes() {
            match c {
                b'"' => out.extend_from_slice(b"\\\""),
                b'\\' => out.extend_from_slice(b"\\\\"),
                b'\n' => out.extend_from_slice(b"\\n"),
                b'\r' => out.extend_from_slice(b"\\r"),
                b'\t' => out.extend_from_slice(b"\\t"),
                0x08 => out.extend_from_slice(b"\\b"),
                0x0c => out.extend_from_slice(b"\\f"),
                0x00..=0x1f | 0x7f => {
                    let hex = |n: u8| if n < 10 { b'0' + n } else { b'a' + n - 10 };
                    out.extend_from_slice(b"\\u00");
                    out.push(hex(c >> 4));
                    out.push(hex(c & 15));
                }
                _ => out.push(c),
            }
        }
        if !chunk.invalid().is_empty() {
            out.extend_from_slice("\u{FFFD}".as_bytes());
        }
    }
}

fn scalar(out: &mut Vec<u8>, v: &Val) {
    use std::io::Write;
    match v {
        Val::Null => out.extend_from_slice(b"null"),
        Val::Bool(true) => out.extend_from_slice(b"true"),
        Val::Bool(false) => out.extend_from_slice(b"false"),
        Val::Num(jaq_json::Num::Float(f)) if f.is_nan() => out.extend_from_slice(b"null"),
        Val::Num(jaq_json::Num::Float(f)) if f.is_infinite() => {
            if *f < 0.0 {
                out.push(b'-');
            }
            out.extend_from_slice(b"1.7976931348623157e+308");
        }
        Val::Num(n) => {
            let _ = write!(out, "{n}");
        }
        Val::TStr(s) | Val::BStr(s) => string(out, s),
        Val::Arr(_) | Val::Obj(_) => {}
    }
}

fn key(out: &mut Vec<u8>, k: &Val) {
    match k {
        Val::TStr(s) | Val::BStr(s) => string(out, s),
        other => {
            let mut text = Vec::new();
            write(other, Style::COMPACT, usize::MAX, &mut text);
            string(out, &text);
        }
    }
}

/// Appends `v` to `out`; stops once `out` holds `limit` bytes or more and returns `false`
/// (truncated, cut back to a UTF-8 boundary at or below `limit`), `true` if complete.
pub fn write(v: &Val, style: Style, limit: usize, out: &mut Vec<u8>) -> bool {
    write_fmt(v, &Fmt::of_style(style), limit, out)
}

/// [`write`] with a [`Layout`]: the indentation unit, the base indentation after every line
/// break and the line breaks of the document the text goes into.
pub fn write_layout(v: &Val, layout: &Layout, limit: usize, out: &mut Vec<u8>) -> bool {
    write_fmt(v, &Fmt::of_layout(layout), limit, out)
}

fn write_fmt(v: &Val, fmt: &Fmt<'_>, limit: usize, out: &mut Vec<u8>) -> bool {
    let mut stack = vec![Item::Val(v)];
    while let Some(level) = stack.len().checked_sub(1) {
        if out.len() >= limit {
            let mut cut = limit.min(out.len());
            while cut > 0 && out.get(cut).is_some_and(|&b| b & 0xC0 == 0x80) {
                cut -= 1;
            }
            out.truncate(cut);
            return false;
        }
        let Some(top) = stack.last_mut() else {
            break;
        };
        match top {
            Item::Val(v) => {
                let v: &Val = v;
                stack.pop();
                match v {
                    Val::Arr(a) if !a.is_empty() => {
                        out.push(b'[');
                        stack.push(Item::Arr(a.iter(), true));
                    }
                    Val::Arr(_) => out.extend_from_slice(b"[]"),
                    Val::Obj(o) if !o.is_empty() => {
                        out.push(b'{');
                        stack.push(Item::Obj(o.iter(), true));
                    }
                    Val::Obj(_) => out.extend_from_slice(b"{}"),
                    scalar_val => scalar(out, scalar_val),
                }
            }
            Item::Arr(it, first) => match it.next() {
                Some(x) => {
                    if !*first {
                        out.push(b',');
                    }
                    *first = false;
                    fmt.newline(out, level + 1);
                    stack.push(Item::Val(x));
                }
                None => {
                    stack.pop();
                    fmt.newline(out, level);
                    out.push(b']');
                }
            },
            Item::Obj(it, first) => match it.next() {
                Some((k, x)) => {
                    if !*first {
                        out.push(b',');
                    }
                    *first = false;
                    fmt.newline(out, level + 1);
                    key(out, k);
                    out.push(b':');
                    if fmt.unit.is_some() {
                        out.push(b' ');
                    }
                    stack.push(Item::Val(x));
                }
                None => {
                    stack.pop();
                    fmt.newline(out, level);
                    out.push(b'}');
                }
            },
        }
    }
    if out.len() > limit {
        let mut cut = limit;
        while cut > 0 && out.get(cut).is_some_and(|&b| b & 0xC0 == 0x80) {
            cut -= 1;
        }
        out.truncate(cut);
        return false;
    }
    true
}
