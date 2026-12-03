//! Bytes → `jaq_json::Val`: strict RFC 8259, iterative, with a nesting limit.
//!
//! `jaq-json`'s own parser recurses per nesting level and overflows the stack on deep input
//! (100,000 levels: measured, `docs/JQ-RESEARCH.md` §5). This one keeps an explicit stack, and
//! the limit also bounds the recursive `Drop` / `Display` of the resulting value.

use jaq_json::{Map, Rc, Val};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    /// Byte offset in the input.
    pub offset: usize,
    pub msg: String,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} at byte {}", self.msg, self.offset)
    }
}

enum Frame {
    Arr(Vec<Val>),
    /// The map and the key whose value is being parsed.
    Obj(Map, Val),
}

struct P<'a> {
    b: &'a [u8],
    i: usize,
}

impl P<'_> {
    fn err<T>(&self, msg: impl Into<String>) -> Result<T, ParseError> {
        Err(ParseError {
            offset: self.i,
            msg: msg.into(),
        })
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn ws(&mut self) {
        while let Some(b' ' | b'\t' | b'\n' | b'\r') = self.peek() {
            self.i += 1;
        }
    }

    fn expect(&mut self, c: u8) -> Result<(), ParseError> {
        self.ws();
        if self.peek() == Some(c) {
            self.i += 1;
            Ok(())
        } else {
            self.err(format!("expected `{}`", char::from(c)))
        }
    }

    fn literal(&mut self, word: &[u8], v: Val) -> Result<Val, ParseError> {
        if self.b.get(self.i..self.i + word.len()) == Some(word) {
            self.i += word.len();
            Ok(v)
        } else {
            self.err("invalid literal")
        }
    }

    fn digits(&mut self) -> usize {
        let s = self.i;
        while let Some(b'0'..=b'9') = self.peek() {
            self.i += 1;
        }
        self.i - s
    }

    fn number(&mut self) -> Result<Val, ParseError> {
        let s = self.i;
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        match self.peek() {
            Some(b'0') => self.i += 1,
            Some(b'1'..=b'9') => {
                self.digits();
            }
            _ => return self.err("invalid number"),
        }
        if self.peek() == Some(b'.') {
            self.i += 1;
            if self.digits() == 0 {
                return self.err("invalid number");
            }
        }
        if let Some(b'e' | b'E') = self.peek() {
            self.i += 1;
            if let Some(b'+' | b'-') = self.peek() {
                self.i += 1;
            }
            if self.digits() == 0 {
                return self.err("invalid number");
            }
        }
        let lit = self.b.get(s..self.i).unwrap_or(&[]);
        match jaq_json::read::parse_single_num(lit) {
            Some(n) => Ok(Val::Num(n)),
            None => self.err("invalid number"),
        }
    }

    fn hex4(&mut self) -> Result<u32, ParseError> {
        let h = self.b.get(self.i..self.i + 4).unwrap_or(&[]);
        let s = std::str::from_utf8(h).ok().filter(|s| s.len() == 4);
        match s.and_then(|s| u32::from_str_radix(s, 16).ok()) {
            Some(v) => {
                self.i += 4;
                Ok(v)
            }
            None => self.err("invalid unicode escape"),
        }
    }

    /// At the opening quote. Invalid UTF-8 in the source is kept as is (jaq preserves it).
    fn string(&mut self) -> Result<Vec<u8>, ParseError> {
        self.i += 1;
        let mut out = Vec::new();
        loop {
            let rest = self.b.get(self.i..).unwrap_or(&[]);
            let Some(n) = memchr::memchr2(b'"', b'\\', rest) else {
                self.i = self.b.len();
                return self.err("unterminated string");
            };
            let run = rest.get(..n).unwrap_or(&[]);
            if let Some(k) = run.iter().position(|&c| c < 0x20) {
                self.i += k;
                return self.err("control character in string");
            }
            out.extend_from_slice(run);
            self.i += n;
            if self.peek() == Some(b'"') {
                self.i += 1;
                return Ok(out);
            }
            self.i += 1; // backslash
            let Some(e) = self.peek() else {
                return self.err("unterminated string");
            };
            self.i += 1;
            let c = match e {
                b'"' => '"',
                b'\\' => '\\',
                b'/' => '/',
                b'b' => '\u{8}',
                b'f' => '\u{c}',
                b'n' => '\n',
                b'r' => '\r',
                b't' => '\t',
                b'u' => {
                    let hi = self.hex4()?;
                    let cp = if (0xD800..0xDC00).contains(&hi)
                        && self.b.get(self.i..self.i + 2) == Some(b"\\u")
                    {
                        let save = self.i;
                        self.i += 2;
                        let lo = self.hex4()?;
                        if (0xDC00..0xE000).contains(&lo) {
                            0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                        } else {
                            self.i = save; // lone high surrogate; the next escape stands alone
                            0xFFFD
                        }
                    } else {
                        hi
                    };
                    char::from_u32(cp).unwrap_or('\u{FFFD}')
                }
                _ => {
                    self.i -= 1;
                    return self.err("invalid escape");
                }
            };
            let mut buf = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        }
    }

    fn key(&mut self) -> Result<Val, ParseError> {
        self.ws();
        if self.peek() != Some(b'"') {
            return self.err("expected an object key");
        }
        let k = self.string()?;
        self.expect(b':')?;
        Ok(Val::utf8_str(k))
    }
}

/// Parses one JSON value (surrounding whitespace allowed; a leading UTF-8 BOM is skipped).
/// Containers nested deeper than `max_depth` are an error, not a stack overflow.
pub fn parse(bytes: &[u8], max_depth: usize) -> Result<Val, ParseError> {
    let mut p = P { b: bytes, i: 0 };
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        p.i = 3;
    }
    let mut stack: Vec<Frame> = Vec::new();
    'value: loop {
        p.ws();
        let mut v = match p.peek() {
            Some(c @ (b'[' | b'{')) => {
                if stack.len() >= max_depth {
                    return p.err(format!("nesting deeper than {max_depth} levels"));
                }
                p.i += 1;
                p.ws();
                if c == b'[' {
                    if p.peek() == Some(b']') {
                        p.i += 1;
                        Val::Arr(Rc::new(Vec::new()))
                    } else {
                        stack.push(Frame::Arr(Vec::new()));
                        continue 'value;
                    }
                } else if p.peek() == Some(b'}') {
                    p.i += 1;
                    Val::obj(Map::default())
                } else {
                    let k = p.key()?;
                    stack.push(Frame::Obj(Map::default(), k));
                    continue 'value;
                }
            }
            Some(b'"') => Val::utf8_str(p.string()?),
            Some(b't') => p.literal(b"true", Val::Bool(true))?,
            Some(b'f') => p.literal(b"false", Val::Bool(false))?,
            Some(b'n') => p.literal(b"null", Val::Null)?,
            Some(b'-' | b'0'..=b'9') => p.number()?,
            Some(_) => return p.err("unexpected character"),
            None => return p.err("unexpected end of input"),
        };
        // A complete value: hand it to the enclosing containers until one wants more.
        loop {
            match stack.last_mut() {
                None => {
                    p.ws();
                    if p.i != bytes.len() {
                        return p.err("trailing characters after the value");
                    }
                    return Ok(v);
                }
                Some(Frame::Arr(items)) => {
                    items.push(v);
                    p.ws();
                    match p.peek() {
                        Some(b',') => {
                            p.i += 1;
                            continue 'value;
                        }
                        Some(b']') => {
                            p.i += 1;
                            let Some(Frame::Arr(items)) = stack.pop() else {
                                unreachable!()
                            };
                            v = Val::Arr(Rc::new(items));
                        }
                        _ => return p.err("expected `,` or `]`"),
                    }
                }
                Some(Frame::Obj(map, key)) => {
                    map.insert(std::mem::take(key), v);
                    p.ws();
                    match p.peek() {
                        Some(b',') => {
                            p.i += 1;
                            let k = p.key()?;
                            if let Some(Frame::Obj(_, key)) = stack.last_mut() {
                                *key = k;
                            }
                            continue 'value;
                        }
                        Some(b'}') => {
                            p.i += 1;
                            let Some(Frame::Obj(map, _)) = stack.pop() else {
                                unreachable!()
                            };
                            v = Val::obj(map);
                        }
                        _ => return p.err("expected `,` or `}`"),
                    }
                }
            }
        }
    }
}
