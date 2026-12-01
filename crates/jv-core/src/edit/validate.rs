//! Strict RFC 8259 validator for edit drafts. Deliberately separate from the tolerant window
//! parser (which displays broken files): only exactly one valid JSON value may enter the piece
//! table (EDITING-PLAN §4). Iterative, so deep nesting cannot overflow the stack.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VKind {
    Null,
    Bool,
    Number,
    String,
    Array,
    Object,
}

impl VKind {
    pub fn is_container(self) -> bool {
        matches!(self, Self::Array | Self::Object)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VError {
    /// Byte position in the draft.
    pub at: usize,
    pub msg: &'static str,
}

/// The valid value: its kind and the `[start, end)` range without surrounding whitespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Valid {
    pub kind: VKind,
    pub start: usize,
    pub end: usize,
}

fn err<T>(at: usize, msg: &'static str) -> Result<T, VError> {
    Err(VError { at, msg })
}

fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

struct P<'a> {
    b: &'a [u8],
    i: usize,
}

impl P<'_> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn ws(&mut self) {
        while self.peek().is_some_and(is_ws) {
            self.i += 1;
        }
    }

    fn string(&mut self) -> Result<(), VError> {
        let start = self.i;
        self.i += 1; // opening "
        loop {
            match self.peek() {
                None => return err(start, "lezáratlan string"),
                Some(b'"') => {
                    self.i += 1;
                    return Ok(());
                }
                Some(b'\\') => {
                    let at = self.i;
                    self.i += 1;
                    match self.peek() {
                        Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => self.i += 1,
                        Some(b'u') => {
                            let hex = self.b.get(self.i + 1..self.i + 5);
                            if !hex.is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit)) {
                                return err(at, "érvénytelen \\u escape");
                            }
                            self.i += 5;
                        }
                        _ => return err(at, "érvénytelen escape"),
                    }
                }
                Some(c) if c < 0x20 => return err(self.i, "vezérlőkarakter a stringben"),
                Some(_) => self.i += 1,
            }
        }
    }

    fn digits(&mut self) -> usize {
        let s = self.i;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.i += 1;
        }
        self.i - s
    }

    fn number(&mut self) -> Result<(), VError> {
        let start = self.i;
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        match self.peek() {
            Some(b'0') => self.i += 1,
            Some(b'1'..=b'9') => {
                self.digits();
            }
            _ => return err(start, "érvénytelen szám"),
        }
        if self.peek() == Some(b'.') {
            self.i += 1;
            if self.digits() == 0 {
                return err(start, "érvénytelen szám (tizedesjegy hiányzik)");
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.i += 1;
            }
            if self.digits() == 0 {
                return err(start, "érvénytelen szám (kitevő hiányzik)");
            }
        }
        Ok(())
    }

    fn literal(&mut self, lit: &[u8]) -> Result<(), VError> {
        if self.b.get(self.i..self.i + lit.len()) == Some(lit) {
            self.i += lit.len();
            Ok(())
        } else {
            err(self.i, "ismeretlen érték")
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum St {
    /// After a container opens: first element or closer.
    First,
    /// After a comma: an element is required.
    Next,
    /// After an element: comma or closer.
    After,
}

/// Exactly one JSON value, with at most whitespace before and after.
pub fn validate_value(b: &[u8]) -> Result<Valid, VError> {
    let mut p = P { b, i: 0 };
    p.ws();
    let start = p.i;
    let first = p.peek();
    // (is_object, state)
    let mut stack: Vec<(bool, St)> = Vec::new();
    let mut kind = None;
    loop {
        p.ws();
        // Inside a container: separators / closer / key.
        if let Some(&(obj, st)) = stack.last() {
            let c = p.peek();
            match (st, c) {
                (St::First, Some(b'}')) if obj => {
                    p.i += 1;
                    stack.pop();
                    if stack.is_empty() {
                        break;
                    }
                    continue;
                }
                (St::First, Some(b']')) if !obj => {
                    p.i += 1;
                    stack.pop();
                    if stack.is_empty() {
                        break;
                    }
                    continue;
                }
                (St::After, Some(b',')) => {
                    p.i += 1;
                    if let Some(t) = stack.last_mut() {
                        t.1 = St::Next;
                    }
                    continue;
                }
                (St::After, Some(b'}')) if obj => {
                    p.i += 1;
                    stack.pop();
                    if stack.is_empty() {
                        break;
                    }
                    continue;
                }
                (St::After, Some(b']')) if !obj => {
                    p.i += 1;
                    stack.pop();
                    if stack.is_empty() {
                        break;
                    }
                    continue;
                }
                (St::After, None) => return err(p.i, "lezáratlan konténer"),
                (St::After, _) => return err(p.i, "hiányzó vessző vagy záró zárójel"),
                (St::First | St::Next, None) => return err(p.i, "lezáratlan konténer"),
                (St::First | St::Next, _) => {}
            }
            if let Some(t) = stack.last_mut() {
                t.1 = St::After;
            }
            if obj {
                if p.peek() != Some(b'"') {
                    return err(p.i, "kulcs (string) várható");
                }
                p.string()?;
                p.ws();
                if p.peek() != Some(b':') {
                    return err(p.i, "kettőspont várható");
                }
                p.i += 1;
                p.ws();
            }
        }
        // A value.
        let at = p.i;
        match p.peek() {
            None => return err(at, "érték várható"),
            Some(b'{') => {
                p.i += 1;
                stack.push((true, St::First));
                kind.get_or_insert(VKind::Object);
                continue;
            }
            Some(b'[') => {
                p.i += 1;
                stack.push((false, St::First));
                kind.get_or_insert(VKind::Array);
                continue;
            }
            Some(b'"') => {
                p.string()?;
                kind.get_or_insert(VKind::String);
            }
            Some(b'-' | b'0'..=b'9') => {
                p.number()?;
                kind.get_or_insert(VKind::Number);
            }
            Some(b't') => {
                p.literal(b"true")?;
                kind.get_or_insert(VKind::Bool);
            }
            Some(b'f') => {
                p.literal(b"false")?;
                kind.get_or_insert(VKind::Bool);
            }
            Some(b'n') => {
                p.literal(b"null")?;
                kind.get_or_insert(VKind::Null);
            }
            Some(_) => return err(at, "érték várható"),
        }
        if stack.is_empty() {
            break;
        }
    }
    let end = p.i;
    p.ws();
    if p.i < b.len() {
        return err(p.i, "fölösleges tartalom az érték után");
    }
    let kind = match (kind, first) {
        (Some(k), _) => k,
        (None, _) => return err(start, "érték várható"),
    };
    Ok(Valid { kind, start, end })
}

/// A key (plain text) encoded as a JSON string literal (with the mandatory escapes).
pub fn encode_key(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Draft destined for an NDJSON line: newlines between tokens become spaces (only whitespace
/// changes; a raw newline cannot occur inside a string anyway, the validator rejects it).
pub fn flatten_newlines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_str = false;
    let mut esc = false;
    for c in s.chars() {
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_str = true;
                out.push(c);
            }
            '\n' | '\r' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn out_of_range_number_is_valid_json() {
        // RFC 8259 does not limit number range (serde_json does, via f64).
        assert!(validate_value(b"1.5e311").is_ok());
        assert!(validate_value(b"1.5e311.5e3").is_err());
    }

    #[test]
    fn accepts_and_rejects() {
        for ok in [
            "1",
            " -0.5e+3 ",
            "\"a\\u00e9\\n\"",
            "[]",
            "{}",
            "[1,[2,{\"a\":null}]]",
            "{\"a\":1,\"b\":[true,false]}",
            "\n\t\"x\"\r\n",
        ] {
            assert!(validate_value(ok.as_bytes()).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "  ",
            "01",
            "1.",
            ".5",
            "1e",
            "+1",
            "[1,]",
            "[,1]",
            "{\"a\"}",
            "{\"a\":}",
            "{a:1}",
            "[1 2]",
            "\"\\x\"",
            "\"a\nb\"",
            "tru",
            "nul",
            "1 2",
            "[1]]",
            "{\"a\":1,}",
            "[",
            "\"abc",
            "NaN",
            "{\"a\" 1}",
        ] {
            assert!(validate_value(bad.as_bytes()).is_err(), "{bad:?}");
        }
        let v = validate_value(b"  [1] ").unwrap();
        assert_eq!((v.kind, v.start, v.end), (VKind::Array, 2, 5));
        // Deep nesting: no stack overflow.
        let deep = format!("{}{}", "[".repeat(200_000), "]".repeat(200_000));
        assert!(validate_value(deep.as_bytes()).is_ok());
    }

    #[test]
    fn key_encoding_and_flatten() {
        let k = encode_key("a\"b\\c\nd\u{1}é");
        assert_eq!(k, "\"a\\\"b\\\\c\\nd\\u0001é\"");
        assert_eq!(
            validate_value(k.as_bytes()).map(|v| v.kind),
            Ok(VKind::String)
        );
        assert_eq!(
            flatten_newlines("{\n \"a\\\"\\n\": 1\r\n}"),
            "{  \"a\\\"\\n\": 1  }"
        );
    }

    fn tokens() -> impl Strategy<Value = String> {
        let t = prop::sample::select(vec![
            "{", "}", "[", "]", ",", ":", "\"a\"", "\"\\n\"", "\"x", "1", "-0", "1.5e3", "01",
            "true", "null", "fals", " ", "\n", "2",
        ]);
        prop::collection::vec(t, 0..14).prop_map(|v| v.concat())
    }

    proptest! {
        #[test]
        fn agrees_with_serde_json(s in tokens()) {
            let ours = validate_value(s.as_bytes()).is_ok();
            // RFC 8259: an out-of-range number (e.g. 1.5e311) is valid JSON, but serde_json stops
            // at the f64 conversion, so it is no oracle there: skip these.
            let parsed = serde_json::from_str::<serde_json::Value>(&s);
            prop_assume!(!parsed.as_ref().is_err_and(|e| e.to_string().contains("number out of range")));
            let theirs = parsed.is_ok();
            prop_assert_eq!(ours, theirs, "{:?}", s);
        }
    }
}
