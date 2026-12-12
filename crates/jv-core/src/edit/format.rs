//! Format Document: the logical document re-laid out the way the Formatted view shows it —
//! two-space indent per depth, `"key": value`, one element per line, a closing line for every
//! non-empty container, `{}` / `[]` for empty ones. Keys and scalars keep their exact source
//! bytes; only whitespace outside strings changes. Several top-level values (JSON Lines) stay
//! one per line.
//!
//! Streaming: input from any `Read` (a `PieceReader` over the logical document), output to any
//! `Write`, constant memory. Structural errors (unbalanced brackets, an unterminated string)
//! stop it, so a broken document is never reformatted into something else.

use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormatOptions {
    /// Spaces per depth.
    pub indent: usize,
    /// Line end: `\n` or `\r\n` (the file's own).
    pub crlf: bool,
}

impl Default for FormatOptions {
    fn default() -> Self {
        Self {
            indent: 2,
            crlf: false,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FormatError {
    #[error("the document is not valid JSON at byte {at}: {what}")]
    Invalid { at: u64, what: &'static str },
    #[error("formatting was cancelled")]
    Cancelled,
    #[error("the formatted document would be larger than {0} bytes")]
    TooLarge(u64),
    #[error("{0}")]
    Io(#[from] io::Error),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FormatStats {
    pub read: u64,
    pub written: u64,
    /// The output equals the input (already formatted).
    pub unchanged: bool,
}

/// Formats `input` into `out`. `limit`: stop with [`FormatError::TooLarge`] past this many
/// output bytes. `progress(bytes_read)` about every 4 MiB.
pub fn format(
    mut input: impl Read,
    out: impl Write,
    opts: FormatOptions,
    limit: u64,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64),
) -> Result<FormatStats, FormatError> {
    let mut f = Formatter::new(out, opts, limit);
    let mut buf = vec![0u8; 1 << 20];
    let mut since = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(FormatError::Cancelled);
        }
        let n = match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        f.feed(buf.get(..n).unwrap_or(&[]))?;
        since += n as u64;
        if since >= 4 << 20 {
            since = 0;
            progress(f.read);
        }
    }
    f.finish()
}

/// Formats bytes in memory (small documents, tests).
pub fn format_bytes(input: &[u8], opts: FormatOptions) -> Result<Vec<u8>, FormatError> {
    let mut out = Vec::with_capacity(input.len() + input.len() / 4);
    format(
        input,
        &mut out,
        opts,
        u64::MAX,
        &AtomicBool::new(false),
        |_| {},
    )?;
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum St {
    /// Between tokens.
    Ws,
    /// Inside a string; `esc`: the previous byte was a backslash.
    Str { esc: bool },
    /// Inside a number or literal.
    Scalar,
}

struct Formatter<W: Write> {
    out: io::BufWriter<W>,
    opts: FormatOptions,
    limit: u64,
    st: St,
    /// Open containers (`b'{'` / `b'['`).
    stack: Vec<u8>,
    /// A container was opened and nothing followed yet: written lazily, so an empty one
    /// becomes `{}` / `[]`.
    pending_open: bool,
    /// A complete top-level value was written (the next one starts a new line).
    top_done: bool,
    read: u64,
    written: u64,
    /// The output so far equals the input so far.
    same: bool,
    /// Input bytes kept for the `same` comparison (only while `same` holds and output lags).
    cmp: std::collections::VecDeque<u8>,
    last_in: Option<u8>,
}

impl<W: Write> Formatter<W> {
    fn new(out: W, opts: FormatOptions, limit: u64) -> Self {
        Self {
            out: io::BufWriter::with_capacity(1 << 20, out),
            opts,
            limit,
            st: St::Ws,
            stack: Vec::new(),
            pending_open: false,
            top_done: false,
            read: 0,
            written: 0,
            same: true,
            cmp: std::collections::VecDeque::new(),
            last_in: None,
        }
    }

    fn invalid(&self, what: &'static str) -> FormatError {
        FormatError::Invalid {
            at: self.read,
            what,
        }
    }

    fn emit(&mut self, b: &[u8]) -> Result<(), FormatError> {
        self.written += b.len() as u64;
        if self.written > self.limit {
            return Err(FormatError::TooLarge(self.limit));
        }
        if self.same {
            for &x in b {
                match self.cmp.pop_front() {
                    Some(y) if y == x => {}
                    _ => {
                        self.same = false;
                        self.cmp.clear();
                        break;
                    }
                }
            }
        }
        self.out.write_all(b)?;
        Ok(())
    }

    fn newline(&mut self, depth: usize) -> Result<(), FormatError> {
        let eol: &[u8] = if self.opts.crlf { b"\r\n" } else { b"\n" };
        self.emit(eol)?;
        let n = depth * self.opts.indent;
        const SP: [u8; 64] = [b' '; 64];
        let mut left = n;
        while left > 0 {
            let k = left.min(SP.len());
            self.emit(SP.get(..k).unwrap_or(&[]))?;
            left -= k;
        }
        Ok(())
    }

    /// Before a token that starts a value or a key (or closes a container).
    fn before_token(&mut self, closing: bool) -> Result<(), FormatError> {
        if self.pending_open {
            self.pending_open = false;
            let open = self.stack.last().copied().unwrap_or(b'[');
            self.emit(&[open])?;
            if !closing {
                self.newline(self.stack.len())?;
            }
        } else if self.stack.is_empty() && self.top_done && !closing {
            self.newline(0)?;
        }
        Ok(())
    }

    fn feed(&mut self, chunk: &[u8]) -> Result<(), FormatError> {
        if self.same {
            self.cmp.extend(chunk.iter().copied());
        }
        let mut i = 0;
        while i < chunk.len() {
            match self.st {
                St::Str { mut esc } => {
                    // Copy the run up to the closing quote verbatim.
                    let rest = chunk.get(i..).unwrap_or(&[]);
                    let mut j = 0;
                    let mut closed = false;
                    while j < rest.len() {
                        if esc {
                            esc = false;
                            j += 1;
                            continue;
                        }
                        match memchr::memchr2(b'"', b'\\', rest.get(j..).unwrap_or(&[])) {
                            None => {
                                j = rest.len();
                            }
                            Some(k) => {
                                j += k;
                                if rest.get(j) == Some(&b'\\') {
                                    esc = true;
                                    j += 1;
                                } else {
                                    j += 1;
                                    closed = true;
                                    break;
                                }
                            }
                        }
                    }
                    self.emit(rest.get(..j).unwrap_or(&[]))?;
                    self.read += j as u64;
                    i += j;
                    self.st = if closed { St::Ws } else { St::Str { esc } };
                    if closed && self.stack.is_empty() {
                        self.top_done = true;
                    }
                    continue;
                }
                St::Scalar => {
                    let rest = chunk.get(i..).unwrap_or(&[]);
                    let j = rest.iter().position(|&c| is_delim(c)).unwrap_or(rest.len());
                    self.emit(rest.get(..j).unwrap_or(&[]))?;
                    self.read += j as u64;
                    i += j;
                    if j < rest.len() {
                        self.st = St::Ws;
                        if self.stack.is_empty() {
                            self.top_done = true;
                        }
                    }
                    continue;
                }
                St::Ws => {}
            }
            let Some(&c) = chunk.get(i) else { break };
            self.last_in = Some(c);
            match c {
                b' ' | b'\t' | b'\n' | b'\r' => {}
                b'{' | b'[' => {
                    self.before_token(false)?;
                    self.stack.push(c);
                    self.pending_open = true;
                }
                b'}' | b']' => {
                    let want = if c == b'}' { b'{' } else { b'[' };
                    if self.stack.last() != Some(&want) {
                        return Err(self.invalid("a closing bracket does not match"));
                    }
                    let was_pending = self.pending_open;
                    self.before_token(true)?;
                    self.stack.pop();
                    if !was_pending {
                        self.newline(self.stack.len())?;
                    }
                    self.emit(&[c])?;
                    if self.stack.is_empty() {
                        self.top_done = true;
                    }
                }
                b',' => {
                    if self.stack.is_empty() || self.pending_open {
                        return Err(self.invalid("a comma outside of a container"));
                    }
                    self.emit(b",")?;
                    self.newline(self.stack.len())?;
                }
                b':' => {
                    if self.stack.last() != Some(&b'{') || self.pending_open {
                        return Err(self.invalid("a colon outside of an object"));
                    }
                    self.emit(b": ")?;
                }
                b'"' => {
                    self.before_token(false)?;
                    self.emit(b"\"")?;
                    self.st = St::Str { esc: false };
                }
                _ => {
                    self.before_token(false)?;
                    self.st = St::Scalar;
                    continue; // the scalar run starts at this byte
                }
            }
            self.read += 1;
            i += 1;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<FormatStats, FormatError> {
        if matches!(self.st, St::Str { .. }) {
            return Err(self.invalid("a string is not closed"));
        }
        if !self.stack.is_empty() {
            return Err(self.invalid("a container is not closed"));
        }
        // A final line end stays (in the formatted line-end style).
        if self.last_in == Some(b'\n') {
            self.newline(0)?;
        }
        if self.same && !self.cmp.is_empty() {
            self.same = false;
        }
        self.out.flush()?;
        Ok(FormatStats {
            read: self.read,
            written: self.written,
            unchanged: self.same && self.read == self.written,
        })
    }
}

fn is_delim(c: u8) -> bool {
    matches!(
        c,
        b' ' | b'\t' | b'\n' | b'\r' | b',' | b':' | b'{' | b'}' | b'[' | b']' | b'"'
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    use proptest::prelude::*;

    fn fmt(s: &str) -> String {
        String::from_utf8(format_bytes(s.as_bytes(), FormatOptions::default()).unwrap()).unwrap()
    }

    #[test]
    fn layout_matches_the_formatted_view() {
        assert_eq!(
            fmt(r#"{"a":1,"b":[true,null,{"c":"x y"}],"e":{},"f":[]}"#),
            "{\n  \"a\": 1,\n  \"b\": [\n    true,\n    null,\n    {\n      \"c\": \"x y\"\n    }\n  ],\n  \"e\": {},\n  \"f\": []\n}"
        );
    }

    #[test]
    fn tokens_keep_their_exact_bytes() {
        let s = r#"{ "k\"ey" : -1.50E+3 , "s":"a\\\"b\u00e9 \n" , "u": "ü" }"#;
        assert_eq!(
            fmt(s),
            "{\n  \"k\\\"ey\": -1.50E+3,\n  \"s\": \"a\\\\\\\"b\\u00e9 \\n\",\n  \"u\": \"ü\"\n}"
        );
    }

    #[test]
    fn json_lines_stay_one_value_per_line() {
        assert_eq!(
            fmt("{\"a\":1}\n{\"b\":2}\n"),
            "{\n  \"a\": 1\n}\n{\n  \"b\": 2\n}\n"
        );
        assert_eq!(fmt("1 2"), "1\n2");
    }

    #[test]
    fn crlf_and_final_newline() {
        let o = FormatOptions {
            crlf: true,
            ..FormatOptions::default()
        };
        let out = format_bytes(b"[1,2]\r\n", o).unwrap();
        assert_eq!(out, b"[\r\n  1,\r\n  2\r\n]\r\n");
    }

    #[test]
    fn broken_documents_are_refused() {
        for s in [
            r#"{"a":1"#,
            r#"{"a":"x}"#,
            r#"[1}"#,
            r#"]"#,
            r#"{,}"#,
            r#"[:]"#,
        ] {
            assert!(
                matches!(
                    format_bytes(s.as_bytes(), FormatOptions::default()),
                    Err(FormatError::Invalid { .. })
                ),
                "{s}"
            );
        }
    }

    #[test]
    fn already_formatted_is_reported_unchanged() {
        let once = fmt(r#"{"a":[1,{"b":2}],"c":{}}"#);
        let mut out = Vec::new();
        let st = format(
            once.as_bytes(),
            &mut out,
            FormatOptions::default(),
            u64::MAX,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        assert!(st.unchanged);
        assert_eq!(out, once.as_bytes());
        let st = format(
            &b"[1,2]"[..],
            &mut Vec::new(),
            FormatOptions::default(),
            u64::MAX,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        assert!(!st.unchanged);
    }

    #[test]
    fn limit_and_cancel() {
        let big = format!("[{}]", vec!["1"; 1000].join(","));
        assert!(matches!(
            format(
                big.as_bytes(),
                &mut Vec::new(),
                FormatOptions::default(),
                100,
                &AtomicBool::new(false),
                |_| {}
            ),
            Err(FormatError::TooLarge(100))
        ));
        assert!(matches!(
            format(
                big.as_bytes(),
                &mut Vec::new(),
                FormatOptions::default(),
                u64::MAX,
                &AtomicBool::new(true),
                |_| {}
            ),
            Err(FormatError::Cancelled)
        ));
    }

    /// A reader that hands out 1..=7 bytes at a time: chunk boundaries everywhere.
    struct Dribble<'a>(&'a [u8], usize);
    impl Read for Dribble<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.1 = self.1 % 7 + 1;
            let n = self.1.min(buf.len()).min(self.0.len());
            buf[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }

    fn arb_json() -> impl Strategy<Value = serde_json::Value> {
        let leaf = prop_oneof![
            Just(serde_json::Value::Null),
            any::<bool>().prop_map(serde_json::Value::Bool),
            any::<i64>().prop_map(|n| serde_json::json!(n)),
            "[ -~é\"\\\\\n]{0,12}".prop_map(serde_json::Value::String),
        ];
        leaf.prop_recursive(5, 64, 6, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..6).prop_map(serde_json::Value::Array),
                prop::collection::btree_map("[a-z\"]{0,5}", inner, 0..6)
                    .prop_map(|m| serde_json::Value::Object(m.into_iter().collect())),
            ]
        })
    }

    proptest! {
        /// Same value, the formatted view's layout (serde_json's pretty printer uses the same
        /// rules), idempotent, independent of chunking and of the input's whitespace.
        #[test]
        fn formats_like_a_pretty_printer(v in arb_json(), ws in 0usize..3) {
            let compact = serde_json::to_string(&v).unwrap();
            let input = match ws {
                0 => compact.clone(),
                1 => serde_json::to_string_pretty(&v).unwrap(),
                _ => compact.replace(',', " , ").replace(':', " :  "),
            };
            // (The last variant also adds spaces inside strings: still valid, other values.)
            let parsed: serde_json::Value = serde_json::from_str(&input).unwrap();
            let want = serde_json::to_string_pretty(&parsed).unwrap();
            let got = format_bytes(input.as_bytes(), FormatOptions::default()).unwrap();
            prop_assert_eq!(String::from_utf8(got.clone()).unwrap(), want.clone());
            let mut dribbled = Vec::new();
            format(Dribble(input.as_bytes(), 0), &mut dribbled, FormatOptions::default(), u64::MAX, &AtomicBool::new(false), |_| {}).unwrap();
            prop_assert_eq!(&dribbled, &got);
            prop_assert_eq!(format_bytes(&got, FormatOptions::default()).unwrap(), got);
        }
    }
}
