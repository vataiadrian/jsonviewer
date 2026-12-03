//! Splits the logical range of a stream job into records, chunk by chunk (a record may span
//! any number of chunks): NDJSON lines, or the elements of one JSON array. Only structure is
//! found here; storing and size limits are the [`Sink`]'s business.

/// Receives the records in order.
pub trait Sink {
    /// A record starts at this logical offset (its first non-whitespace byte).
    fn start(&mut self, offset: u64);
    /// More bytes of the current record.
    fn bytes(&mut self, b: &[u8]);
    /// The current record is complete.
    fn end(&mut self);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Every non-blank line is a record.
    Lines,
    /// The range is one array; every element is a record.
    Elements,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Elements: before the opening bracket.
    Open,
    /// Between records.
    Gap,
    /// Inside a record.
    Rec,
    /// Elements: after the closing bracket.
    Closed,
}

pub struct Splitter {
    kind: Kind,
    phase: Phase,
    /// Elements: nesting inside the current element; string state.
    depth: u64,
    in_str: bool,
    esc: bool,
}

fn is_ws(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\r' | b'\n')
}

impl Splitter {
    pub fn new(kind: Kind) -> Self {
        Self {
            kind,
            phase: match kind {
                Kind::Lines => Phase::Gap,
                Kind::Elements => Phase::Open,
            },
            depth: 0,
            in_str: false,
            esc: false,
        }
    }

    /// Feeds the next chunk, which starts at logical offset `base`.
    pub fn feed(&mut self, chunk: &[u8], base: u64, sink: &mut impl Sink) -> Result<(), String> {
        match self.kind {
            Kind::Lines => {
                self.lines(chunk, base, sink);
                Ok(())
            }
            Kind::Elements => self.elements(chunk, base, sink),
        }
    }

    /// The range ended: closes an open record; an array must have been closed.
    pub fn finish(&mut self, sink: &mut impl Sink) -> Result<(), String> {
        match (self.kind, self.phase) {
            (Kind::Lines, Phase::Rec) => {
                sink.end();
                self.phase = Phase::Gap;
                Ok(())
            }
            (Kind::Lines, _) | (Kind::Elements, Phase::Closed) => Ok(()),
            (Kind::Elements, Phase::Open) => Err("the range is empty, not an array".into()),
            (Kind::Elements, _) => Err("the array is not closed (the range ends inside it)".into()),
        }
    }

    fn lines(&mut self, chunk: &[u8], base: u64, sink: &mut impl Sink) {
        let mut i = 0;
        while i < chunk.len() {
            if self.phase != Phase::Rec {
                while chunk.get(i).is_some_and(|&c| is_ws(c)) {
                    i += 1;
                }
                if i == chunk.len() {
                    return;
                }
                sink.start(base + i as u64);
                self.phase = Phase::Rec;
            }
            let rest = chunk.get(i..).unwrap_or(&[]);
            match memchr::memchr(b'\n', rest) {
                Some(k) => {
                    sink.bytes(rest.get(..k).unwrap_or(&[]));
                    sink.end();
                    self.phase = Phase::Gap;
                    i += k + 1;
                }
                None => {
                    sink.bytes(rest);
                    return;
                }
            }
        }
    }

    fn elements(&mut self, chunk: &[u8], base: u64, sink: &mut impl Sink) -> Result<(), String> {
        let mut i = 0;
        while i < chunk.len() {
            match self.phase {
                Phase::Closed => return Ok(()),
                Phase::Open => {
                    while chunk.get(i).is_some_and(|&c| is_ws(c)) {
                        i += 1;
                    }
                    match chunk.get(i) {
                        None => return Ok(()),
                        Some(b'[') => {
                            i += 1;
                            self.phase = Phase::Gap;
                        }
                        Some(_) => return Err("the range is not an array".into()),
                    }
                }
                Phase::Gap => {
                    while chunk.get(i).is_some_and(|&c| is_ws(c) || c == b',') {
                        i += 1;
                    }
                    match chunk.get(i) {
                        None => return Ok(()),
                        Some(b']') => {
                            i += 1;
                            self.phase = Phase::Closed;
                        }
                        Some(_) => {
                            sink.start(base + i as u64);
                            self.phase = Phase::Rec;
                            self.depth = 0;
                            self.in_str = false;
                            self.esc = false;
                        }
                    }
                }
                Phase::Rec => {
                    let start = i;
                    let end = self.scan(chunk, &mut i);
                    sink.bytes(chunk.get(start..i).unwrap_or(&[]));
                    if let Some(closed) = end {
                        sink.end();
                        i += 1; // the delimiter
                        self.phase = if closed { Phase::Closed } else { Phase::Gap };
                    }
                }
            }
        }
        Ok(())
    }

    /// Advances `i` to the delimiter of the current element (`,` or the closing `]` at its
    /// level): `Some(closed)` there, `None` at the end of the chunk.
    fn scan(&mut self, chunk: &[u8], i: &mut usize) -> Option<bool> {
        while let Some(&c) = chunk.get(*i) {
            if self.in_str {
                if self.esc {
                    self.esc = false;
                    *i += 1;
                    continue;
                }
                // Jump to the next quote or backslash.
                let rest = chunk.get(*i..).unwrap_or(&[]);
                match memchr::memchr2(b'"', b'\\', rest) {
                    Some(k) => {
                        *i += k;
                        if chunk.get(*i) == Some(&b'"') {
                            self.in_str = false;
                        } else {
                            self.esc = true;
                        }
                        *i += 1;
                    }
                    None => *i = chunk.len(),
                }
                continue;
            }
            match c {
                b'"' => self.in_str = true,
                b'[' | b'{' => self.depth += 1,
                b']' if self.depth == 0 => return Some(true),
                // A stray `}` at the element level is invalid JSON: the parser reports it.
                b']' | b'}' => self.depth = self.depth.saturating_sub(1),
                b',' if self.depth == 0 => return Some(false),
                _ => {}
            }
            *i += 1;
        }
        None
    }
}
