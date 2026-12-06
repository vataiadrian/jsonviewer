//! Byte prefilter of the stream mode: a record that cannot produce an output is skipped
//! before it is parsed (`docs/JQ-RESEARCH.md` §3.3: 4× at 25 % selectivity, ~200× for rare
//! matches).
//!
//! It must stay a **necessary condition**, or results silently go missing. A string value `v`
//! appears in a record's JSON text either verbatim (no escape used) or with at least one
//! backslash in it. So a record passes when its raw bytes contain `v`, or when it contains a
//! backslash and its escape-decoded bytes contain `v` (decoded exactly as [`super::val`] does).
//! Anything the decoder does not understand lets the record through.
//!
//! [`derive`] takes the literal automatically, only from the shape
//! `select(PATH == "literal" [and …]) [| rest]`: there every output needs that string in the
//! record. Any other shape gets no automatic prefilter.

use memchr::memmem;

pub struct Prefilter {
    finder: memmem::Finder<'static>,
    /// An integer: the record may also hold it as `2.53e6`, `2530000.0` … (jq compares
    /// numbers by value), so a non-integer number token equal to it as an `f64` lets it
    /// through ([`has_equal_non_integer`]).
    number: Option<i64>,
}

/// Significant digits a decimal survives an `f64` round trip with (`f64::DIGITS`); a token
/// with more always lets its record through.
const EXACT_DIGITS: usize = 15;

impl Prefilter {
    /// A string value. `None` for an empty pattern (it would match everything).
    pub fn new(pattern: &[u8]) -> Option<Self> {
        (!pattern.is_empty()).then(|| Self {
            finder: memmem::Finder::new(pattern).into_owned(),
            number: None,
        })
    }

    /// An integer with `|n| < 2^53`: every integer token equal to it is written exactly as
    /// its decimal digits (an integer token is exact below 2^53 and at least 2^53 above), any
    /// other token equal to it has a `.` or an exponent.
    pub fn number(n: i64) -> Self {
        Self {
            finder: memmem::Finder::new(n.to_string().as_bytes()).into_owned(),
            number: Some(n),
        }
    }

    /// The prefilter for a literal the filter needs.
    pub fn of(literal: &super::mutation::Literal) -> Option<Self> {
        match literal {
            super::mutation::Literal::Str(s) => Self::new(s),
            super::mutation::Literal::Int(n) => Some(Self::number(*n)),
        }
    }

    pub fn pattern(&self) -> &[u8] {
        self.finder.needle()
    }

    pub fn is_number(&self) -> bool {
        self.number.is_some()
    }

    /// Whether the record can contain the pattern as (part of) a decoded string, or for a
    /// number, as a number equal to it. `scratch` is reused between calls.
    pub fn may_match(&self, record: &[u8], scratch: &mut Vec<u8>) -> bool {
        if let Some(n) = self.number {
            return self.has_integer_token(record, n) || has_equal_non_integer(record, n);
        }
        if self.finder.find(record).is_some() {
            return true;
        }
        if memchr::memchr(b'\\', record).is_none() {
            return false;
        }
        if !unescape_into(record, scratch) {
            return true; // an escape we do not decode: let the parser decide
        }
        self.finder.find(scratch).is_some()
    }
}

impl Prefilter {
    /// Whether `b` holds `n`'s digits as a whole integer token: not inside a longer number
    /// (`47`, `17.5`, `7e3`, `1e7` for 7) — no digit, `.`, `e` / `E` or `+` before it (nor a
    /// `-`, except for 0: `-0` equals it), no digit, `.` or exponent after it. A token with a
    /// fraction or an exponent is [`has_equal_non_integer`]'s. Inside strings this only adds
    /// false positives.
    fn has_integer_token(&self, b: &[u8], n: i64) -> bool {
        let len = self.finder.needle().len();
        self.finder.find_iter(b).any(|at| {
            let before = at.checked_sub(1).and_then(|i| b.get(i));
            let after = b.get(at + len);
            let exponent = |i: Option<usize>| {
                i.and_then(|i| b.get(i))
                    .is_some_and(|c| matches!(c, b'e' | b'E'))
            };
            let open = match before {
                Some(c) if c.is_ascii_digit() || matches!(c, b'.' | b'e' | b'E' | b'+') => false,
                Some(b'-') => n == 0 && !exponent(at.checked_sub(2)),
                _ => true,
            };
            open && !after.is_some_and(|c| c.is_ascii_digit() || matches!(c, b'.' | b'e' | b'E'))
        })
    }
}

/// The number of significant digits (leading and trailing zeros dropped): `0025300` → 3.
fn significant_len(digits: &[u8]) -> usize {
    let start = digits
        .iter()
        .position(|&c| c != b'0')
        .unwrap_or(digits.len());
    let end = digits
        .iter()
        .rposition(|&c| c != b'0')
        .map_or(start, |i| i + 1);
    end - start
}

/// Whether `b` may hold a non-integer number token (a fraction or an exponent) equal to `n`
/// (`|n| < 2^53`) as jq compares numbers, as `f64`s: `7.0`, `7e0`, `0.7e1` for 7, but not
/// `47.0007`, `7.7` or `0.7`. A token that does not parse, or has more than [`EXACT_DIGITS`]
/// significant digits, lets the record through. Inside strings this only adds false
/// positives.
pub fn has_equal_non_integer(b: &[u8], n: i64) -> bool {
    // Exact: |n| < 2^53.
    #[allow(clippy::cast_precision_loss)]
    let want = n as f64;
    let digit = |i: usize| b.get(i).is_some_and(u8::is_ascii_digit);
    let mant = |i: usize| b.get(i).is_some_and(|c| c.is_ascii_digit() || *c == b'.');
    memchr::memchr3_iter(b'.', b'e', b'E', b).any(|i| {
        let number = i > 0
            && digit(i - 1)
            && match b.get(i) {
                Some(b'.') => digit(i + 1),
                _ => digit(i + 1) || matches!(b.get(i + 1), Some(b'+' | b'-')),
            };
        if !number {
            return false;
        }
        // The token: `-`, the mantissa (digits and its `.`), the exponent.
        let mut s = i;
        while s > 0 && mant(s - 1) {
            s -= 1;
        }
        let start = if s > 0 && b.get(s - 1) == Some(&b'-') {
            s - 1
        } else {
            s
        };
        let mut e = s;
        while mant(e) {
            e += 1;
        }
        let digits: Vec<u8> = b
            .get(s..e)
            .unwrap_or_default()
            .iter()
            .copied()
            .filter(u8::is_ascii_digit)
            .collect();
        if significant_len(&digits) > EXACT_DIGITS {
            return true;
        }
        let mut end = e;
        if matches!(b.get(end), Some(b'e' | b'E')) {
            end += 1;
            if matches!(b.get(end), Some(b'+' | b'-')) {
                end += 1;
            }
            while digit(end) {
                end += 1;
            }
        }
        let token = b.get(start..end).unwrap_or_default();
        match std::str::from_utf8(token)
            .ok()
            .and_then(|t| t.parse::<f64>().ok())
        {
            Some(v) => v == want,
            None => true,
        }
    })
}

/// Decodes every JSON escape in `b` into `out` (the bytes between escapes are copied as is).
/// Matches [`super::val`]: surrogate pairs combine, a lone surrogate becomes U+FFFD. Returns
/// false on an escape that is not valid JSON.
pub fn unescape_into(b: &[u8], out: &mut Vec<u8>) -> bool {
    out.clear();
    out.reserve(b.len());
    let mut i = 0;
    while let Some(k) = memchr::memchr(b'\\', b.get(i..).unwrap_or(&[])) {
        out.extend_from_slice(b.get(i..i + k).unwrap_or(&[]));
        i += k + 1;
        let Some(&e) = b.get(i) else { return false };
        i += 1;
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
                let Some(hi) = hex4(b, i) else { return false };
                i += 4;
                let cp = if (0xD800..0xDC00).contains(&hi) && b.get(i..i + 2) == Some(b"\\u") {
                    match hex4(b, i + 2) {
                        Some(lo) if (0xDC00..0xE000).contains(&lo) => {
                            i += 6;
                            0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                        }
                        Some(_) => 0xFFFD, // the next escape stands alone
                        None => return false,
                    }
                } else {
                    hi
                };
                char::from_u32(cp).unwrap_or('\u{FFFD}')
            }
            _ => return false,
        };
        let mut buf = [0u8; 4];
        out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    }
    out.extend_from_slice(b.get(i..).unwrap_or(&[]));
    true
}

fn hex4(b: &[u8], i: usize) -> Option<u32> {
    let s = b.get(i..i + 4)?;
    let s = std::str::from_utf8(s).ok()?;
    if !s.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(s, 16).ok()
}

/// The literal of `select(PATH == "literal" [and PATH == "literal" …]) [| rest]` (either side
/// of `==`), the longest one of a conjunction. `None` for any other shape.
pub fn derive(filter: &str) -> Option<Vec<u8>> {
    let mut p = Lex {
        s: filter.as_bytes(),
        i: 0,
    };
    p.ws();
    p.word("select")?;
    p.ws();
    p.eat(b'(')?;
    let mut best: Option<Vec<u8>> = None;
    loop {
        p.ws();
        let lit = p.equality()?;
        if best.as_ref().is_none_or(|b| lit.len() > b.len()) {
            best = Some(lit);
        }
        p.ws();
        if p.word("and").is_none() {
            break;
        }
    }
    p.ws();
    p.eat(b')')?;
    p.ws();
    // Only the end, or a pipe: `select(c) , x`, `select(c) // x`, `select(c) |= x`,
    // `select(c) as $x` and `select(c)?` all have other meanings.
    match (p.peek(), p.s.get(p.i + 1)) {
        (None, _) => {}
        (Some(b'|'), next) if next != Some(&b'=') => {}
        _ => return None,
    }
    best.filter(|b| !b.is_empty())
}

struct Lex<'a> {
    s: &'a [u8],
    i: usize,
}

impl Lex<'_> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.i += 1;
        }
    }

    fn eat(&mut self, c: u8) -> Option<()> {
        (self.peek() == Some(c)).then(|| self.i += 1)
    }

    fn is_ident(c: u8) -> bool {
        c.is_ascii_alphanumeric() || c == b'_'
    }

    fn word(&mut self, w: &str) -> Option<()> {
        let end = self.i + w.len();
        if self.s.get(self.i..end) != Some(w.as_bytes())
            || self.s.get(end).is_some_and(|&c| Self::is_ident(c))
        {
            return None;
        }
        self.i = end;
        Some(())
    }

    fn ident(&mut self) -> Option<()> {
        let start = self.i;
        if !self
            .peek()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        {
            return None;
        }
        while self.peek().is_some_and(Self::is_ident) {
            self.i += 1;
        }
        (self.i > start).then_some(())
    }

    /// `[ "key" ]` or `[ 12 ]`.
    fn bracket(&mut self) -> Option<()> {
        self.eat(b'[')?;
        self.ws();
        if self.peek() == Some(b'"') {
            self.string()?;
        } else {
            let start = self.i;
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.i += 1;
            }
            if self.i == start {
                return None;
            }
        }
        self.ws();
        self.eat(b']')
    }

    fn segment(&mut self) -> Option<()> {
        match self.peek() {
            Some(b'"') => self.string().map(|_| ()),
            Some(b'[') => self.bracket(),
            _ => self.ident(),
        }
    }

    /// `.a.b`, `."a b"`, `.["a"]`, `.a[0]`: a path that reads a value of the record.
    fn path(&mut self) -> Option<()> {
        self.eat(b'.')?;
        self.segment()?;
        loop {
            match self.peek() {
                Some(b'.') => {
                    self.i += 1;
                    self.segment()?;
                }
                Some(b'[') => self.bracket()?,
                _ => return Some(()),
            }
        }
    }

    fn equality(&mut self) -> Option<Vec<u8>> {
        if self.peek() == Some(b'"') {
            let lit = self.string()?;
            self.ws();
            self.eat(b'=')?;
            self.eat(b'=')?;
            self.ws();
            self.path()?;
            Some(lit)
        } else {
            self.path()?;
            self.ws();
            self.eat(b'=')?;
            self.eat(b'=')?;
            self.ws();
            self.string()
        }
    }

    /// A jq string literal without interpolation, decoded to UTF-8.
    fn string(&mut self) -> Option<Vec<u8>> {
        self.eat(b'"')?;
        let mut out = Vec::new();
        loop {
            let c = self.peek()?;
            self.i += 1;
            match c {
                b'"' => return Some(out),
                b'\\' => {
                    let e = self.peek()?;
                    self.i += 1;
                    let ch = match e {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let hi = hex4(self.s, self.i)?;
                            self.i += 4;
                            let cp = if (0xD800..0xDC00).contains(&hi) {
                                if self.s.get(self.i..self.i + 2) != Some(b"\\u") {
                                    return None;
                                }
                                let lo = hex4(self.s, self.i + 2)?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return None;
                                }
                                self.i += 6;
                                0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                            } else {
                                hi
                            };
                            char::from_u32(cp)? // a lone low surrogate: no prefilter
                        }
                        _ => return None, // `\(` interpolation or unknown
                    };
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                }
                c => out.push(c),
            }
        }
    }
}
