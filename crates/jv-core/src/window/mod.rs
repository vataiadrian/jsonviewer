//! Lusta ablak-parser: egy korlátos bájttartományból sűrű, 12 bájtos csomópontú tape.
//!
//! Túlcsordulás-védelem (2. pontosítás): minden pozíció `usize`/`u64`; a `u32` ablak-offset
//! csak `base..=base + budget` tartományban képződik, és a `budget` maga `u32`. Ami ezen túllóg
//! (pl. egy 5 GiB-os string), azt `partial` jelzéssel zárjuk le és a parse megáll — a következő
//! testvért a hívó checkpointból éri el (a checkpoint-szabály garantálja, hogy ott van egy).

use crate::error::{ErrorKind, ParseError};
use crate::index::{ContainerKind, OPEN_END, Skeleton};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Null = 0,
    False = 1,
    True = 2,
    Number = 3,
    String = 4,
    Array = 5,
    Object = 6,
    Invalid = 7,
}

impl Kind {
    fn from_bits(b: u32) -> Self {
        match b & 0b111 {
            0 => Self::Null,
            1 => Self::False,
            2 => Self::True,
            3 => Self::Number,
            4 => Self::String,
            5 => Self::Array,
            6 => Self::Object,
            _ => Self::Invalid,
        }
    }

    pub fn is_container(self) -> bool {
        matches!(self, Self::Array | Self::Object)
    }
}

const KEY_BIT: u32 = 1 << 3;
const PARTIAL_BIT: u32 = 1 << 4;
const BIG_BIT: u32 = 1 << 5;
const N_SHIFT: u32 = 6;
/// `n` mező felső korlátja (26 bit). Nagyobb érték szaturál.
pub const N_MAX: u32 = (1 << 26) - 1;

/// Tape-csomópont: 12 bájt. Szöveget, szülőt, nyitott/csukott állapotot NEM tárol.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct Node {
    /// Ablak-relatív offset; objektumtagnál a KULCS nyitó idézőjele.
    pub off: u32,
    /// Részfa mérete csomópontban (önmagával együtt) → következő testvér: `i + skip`.
    pub skip: u32,
    /// kind:3 | key:1 | partial:1 | big:1 | n:26 (konténer: gyerekszám; skalár: bájthossz).
    pub info: u32,
}

const _: () = assert!(std::mem::size_of::<Node>() == 12);

impl Node {
    fn new(off: u32, kind: Kind, has_key: bool) -> Self {
        Self {
            off,
            skip: 1,
            info: kind as u32 | if has_key { KEY_BIT } else { 0 },
        }
    }
    pub fn kind(&self) -> Kind {
        Kind::from_bits(self.info)
    }
    pub fn has_key(&self) -> bool {
        self.info & KEY_BIT != 0
    }
    /// Az érték nem fért be az ablakba / hiba miatt félbemaradt.
    pub fn partial(&self) -> bool {
        self.info & PARTIAL_BIT != 0
    }
    /// Nagy konténer csonkja: a gyerekei a skeletonból érhetők el.
    pub fn big(&self) -> bool {
        self.info & BIG_BIT != 0
    }
    pub fn n(&self) -> u32 {
        self.info >> N_SHIFT
    }
    fn set_n(&mut self, n: u64) {
        let n = u32::try_from(n).unwrap_or(N_MAX).min(N_MAX);
        self.info = (self.info & ((1 << N_SHIFT) - 1)) | (n << N_SHIFT);
    }
    fn set_flag(&mut self, flag: u32) {
        self.info |= flag;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// Az összes kért érték / a konténer vége / fájlvég.
    Complete,
    /// Elértük a kért darabszámot; `resume` a következő testvér eleje.
    Count,
    /// Budget elfogyott. Ha testvérhatáron történt, `resume` kitöltve.
    Budget,
    /// Indexelés alatt még nyitott nagy gyerek: utána nem tudunk továbbmenni.
    OpenBigChild,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tape {
    pub base: u64,
    pub nodes: Vec<Node>,
    /// Parser-pozíció a megálláskor (abszolút).
    pub end: u64,
    /// Következő testvér eleje, ha testvérhatáron álltunk meg.
    pub resume: Option<u64>,
    pub stop: Stop,
    pub error: Option<ParseError>,
}

impl Tape {
    pub fn node(&self, i: usize) -> Option<&Node> {
        self.nodes.get(i)
    }
    pub fn start(&self, i: usize) -> Option<u64> {
        self.nodes.get(i).map(|n| self.base + u64::from(n.off))
    }
    /// A 0. szintű (testvér) csomópontok indexei.
    pub fn top_level(&self) -> SiblingIter<'_> {
        SiblingIter {
            tape: self,
            next: 0,
            end: self.nodes.len(),
        }
    }
    /// Az `i` csomópont közvetlen gyerekei.
    pub fn children(&self, i: usize) -> SiblingIter<'_> {
        let end = self
            .nodes
            .get(i)
            .map_or(i, |n| (i + n.skip as usize).min(self.nodes.len()));
        SiblingIter {
            tape: self,
            next: i + 1,
            end,
        }
    }
    /// Egy csomópont (részfa) vége: a részfa utáni első csomópont kezdete, vagy a tape vége.
    pub fn subtree_end(&self, i: usize) -> u64 {
        let after = self.nodes.get(i).map_or(i + 1, |n| i + n.skip as usize);
        self.start(after).unwrap_or(self.end)
    }
}

pub struct SiblingIter<'a> {
    tape: &'a Tape,
    next: usize,
    end: usize,
}

impl Iterator for SiblingIter<'_> {
    type Item = usize;
    fn next(&mut self) -> Option<usize> {
        if self.next >= self.end {
            return None;
        }
        let i = self.next;
        let skip = self.tape.nodes.get(i).map_or(1, |n| n.skip.max(1) as usize);
        self.next = i + skip;
        Some(i)
    }
}

/// Nagy konténer adatai a parser számára (csonk-csomóponthoz).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BigInfo {
    pub idx: u32,
    pub kind: ContainerKind,
    pub end: u64,
    pub child_count: u64,
}

pub trait BigLookup {
    fn big_child(&self, start: u64) -> Option<BigInfo>;
}

/// Nincs skeleton (kis konténer belseje, ahol nagy gyerek nem lehet).
pub struct NoBig;

impl BigLookup for NoBig {
    fn big_child(&self, _: u64) -> Option<BigInfo> {
        None
    }
}

impl BigLookup for Skeleton {
    fn big_child(&self, start: u64) -> Option<BigInfo> {
        let idx = self.big_at(start)?;
        let c = self.container(idx)?;
        (c.kind != ContainerKind::Root).then_some(BigInfo {
            idx,
            kind: c.kind,
            end: c.end,
            child_count: c.child_count,
        })
    }
}

/// A testvér-sorozat környezete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Context {
    /// Egyetlen érték.
    Single,
    /// Objektumtagok (`"k": v, ...`) a záró `}`-ig.
    Object,
    /// Tömbelemek a záró `]`-ig.
    Array,
    /// Top-level értékek whitespace-szel elválasztva; NDJSON-ban soronkénti hiba-helyreállítással.
    Root { ndjson: bool },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum St {
    FirstOrClose,
    Next,
    After,
}

struct Open {
    node: Option<usize>,
    is_obj: bool,
    count: u64,
    state: St,
}

struct Parser<'a, L: BigLookup> {
    src: &'a [u8],
    pos: usize,
    base: usize,
    budget: usize,
    /// Abszolút korlát skalárok szkenneléséhez: min(src.len(), base + budget).
    limit: usize,
    nodes: Vec<Node>,
    lookup: &'a L,
    error: Option<ParseError>,
    last_error_at: usize,
    resume: Option<u64>,
}

enum Step {
    Continue,
    Stop(Stop),
}

#[inline]
fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

#[inline]
fn is_delim(b: u8) -> bool {
    is_ws(b) || matches!(b, b',' | b'}' | b']' | b':')
}

impl<'a, L: BigLookup> Parser<'a, L> {
    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    /// Whitespace átugrása; visszaadja az első átlépett `\n` pozícióját.
    fn skip_ws(&mut self) -> Option<usize> {
        let mut newline = None;
        while let Some(b) = self.peek() {
            if !is_ws(b) {
                break;
            }
            if b == b'\n' && newline.is_none() {
                newline = Some(self.pos);
            }
            self.pos += 1;
        }
        newline
    }

    fn fail(&mut self, offset: usize, kind: ErrorKind) -> Step {
        self.last_error_at = offset;
        if self.error.is_none() {
            self.error = Some(ParseError {
                offset: offset as u64,
                kind,
            });
        }
        Step::Stop(Stop::Error)
    }

    fn rel(&self, abs: usize) -> Option<u32> {
        abs.checked_sub(self.base)
            .and_then(|r| u32::try_from(r).ok())
    }

    fn push_node(&mut self, start: usize, kind: Kind, has_key: bool) -> Option<usize> {
        let off = self.rel(start)?;
        self.nodes.push(Node::new(off, kind, has_key));
        Some(self.nodes.len() - 1)
    }

    /// String a `self.pos`-on (nyitó idézőjel). Ok(true): teljes; Ok(false): túllóg a limiten.
    fn scan_string(&mut self) -> Result<bool, (usize, ErrorKind)> {
        let mut i = self.pos + 1;
        loop {
            let hay = self.src.get(i..self.limit).unwrap_or(&[]);
            let Some(rel) = memchr::memchr2(b'"', b'\\', hay) else {
                if let Some(&bad) = hay.iter().find(|&&b| b < 0x20) {
                    let at = i + hay.iter().position(|&b| b == bad).unwrap_or(0);
                    return Err((at, ErrorKind::ControlCharInString));
                }
                if self.limit >= self.src.len() {
                    return Err((self.pos, ErrorKind::UnterminatedString));
                }
                self.pos = self.limit;
                return Ok(false);
            };
            let seg = hay.get(..rel).unwrap_or(&[]);
            if let Some(p) = seg.iter().position(|&b| b < 0x20) {
                return Err((i + p, ErrorKind::ControlCharInString));
            }
            let at = i + rel;
            if self.src.get(at) == Some(&b'"') {
                self.pos = at + 1;
                return Ok(true);
            }
            // backslash
            match self.src.get(at + 1) {
                Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => i = at + 2,
                Some(b'u') => {
                    let hex = self.src.get(at + 2..at + 6);
                    if !hex.is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit)) {
                        return Err((at, ErrorKind::InvalidEscape));
                    }
                    i = at + 6;
                }
                None if at + 1 >= self.src.len() => {
                    return Err((self.pos, ErrorKind::UnterminatedString));
                }
                _ => return Err((at, ErrorKind::InvalidEscape)),
            }
            if i >= self.limit && self.limit < self.src.len() {
                self.pos = self.limit;
                return Ok(false);
            }
        }
    }

    fn scan_number(&mut self) -> Result<(), (usize, ErrorKind)> {
        let start = self.pos;
        let digits = |p: &mut usize, src: &[u8]| -> usize {
            let s = *p;
            while src.get(*p).is_some_and(u8::is_ascii_digit) {
                *p += 1;
            }
            *p - s
        };
        let mut p = self.pos;
        if self.src.get(p) == Some(&b'-') {
            p += 1;
        }
        match self.src.get(p) {
            Some(b'0') => p += 1,
            Some(b'1'..=b'9') => {
                digits(&mut p, self.src);
            }
            _ => return Err((start, ErrorKind::InvalidNumber)),
        }
        if self.src.get(p) == Some(&b'.') {
            p += 1;
            if digits(&mut p, self.src) == 0 {
                return Err((start, ErrorKind::InvalidNumber));
            }
        }
        if matches!(self.src.get(p), Some(b'e' | b'E')) {
            p += 1;
            if matches!(self.src.get(p), Some(b'+' | b'-')) {
                p += 1;
            }
            if digits(&mut p, self.src) == 0 {
                return Err((start, ErrorKind::InvalidNumber));
            }
        }
        if self.src.get(p).is_some_and(|&b| !is_delim(b)) {
            return Err((start, ErrorKind::InvalidNumber));
        }
        self.pos = p;
        Ok(())
    }

    fn scan_literal(&mut self, lit: &[u8]) -> Result<(), (usize, ErrorKind)> {
        let end = self.pos + lit.len();
        if self.src.get(self.pos..end) != Some(lit)
            || self.src.get(end).is_some_and(|&b| !is_delim(b))
        {
            return Err((self.pos, ErrorKind::InvalidLiteral));
        }
        self.pos = end;
        Ok(())
    }

    /// Érték a `self.pos`-on. `elem_start`: a node offsetje (kulcs vagy érték eleje).
    fn value(
        &mut self,
        elem_start: usize,
        has_key: bool,
        depth0: bool,
        stack: &mut Vec<Open>,
    ) -> Step {
        let Some(b) = self.peek() else {
            return self.fail(self.pos, ErrorKind::UnexpectedEof);
        };
        match b {
            b'{' | b'[' => {
                let kind = if b == b'{' { Kind::Object } else { Kind::Array };
                if depth0 && let Some(big) = self.lookup.big_child(self.pos as u64) {
                    let Some(i) = self.push_node(elem_start, kind, has_key) else {
                        return Step::Stop(Stop::Budget);
                    };
                    if let Some(n) = self.nodes.get_mut(i) {
                        n.set_flag(BIG_BIT);
                        n.set_n(big.child_count);
                    }
                    if big.end == OPEN_END {
                        return Step::Stop(Stop::OpenBigChild);
                    }
                    self.pos = usize::try_from(big.end).unwrap_or(self.src.len());
                    return Step::Continue;
                }
                let Some(i) = self.push_node(elem_start, kind, has_key) else {
                    return Step::Stop(Stop::Budget);
                };
                stack.push(Open {
                    node: Some(i),
                    is_obj: b == b'{',
                    count: 0,
                    state: St::FirstOrClose,
                });
                self.pos += 1;
                Step::Continue
            }
            b'"' => {
                let Some(i) = self.push_node(elem_start, Kind::String, has_key) else {
                    return Step::Stop(Stop::Budget);
                };
                let value_start = self.pos;
                match self.scan_string() {
                    Ok(complete) => {
                        if let Some(n) = self.nodes.get_mut(i) {
                            // Ha a string az ablakhatáron túl kezdődik, a scan a határra áll vissza:
                            // telített kivonás (korábban debugban pánik, release-ben túlcsordulás).
                            n.set_n(self.pos.saturating_sub(value_start) as u64);
                            if !complete {
                                n.set_flag(PARTIAL_BIT);
                            }
                        }
                        if complete {
                            Step::Continue
                        } else {
                            Step::Stop(Stop::Budget)
                        }
                    }
                    Err((at, kind)) => self.fail(at, kind),
                }
            }
            b'-' | b'0'..=b'9' => self.scalar(elem_start, has_key, Kind::Number, None),
            b't' => self.scalar(elem_start, has_key, Kind::True, Some(b"true")),
            b'f' => self.scalar(elem_start, has_key, Kind::False, Some(b"false")),
            b'n' => self.scalar(elem_start, has_key, Kind::Null, Some(b"null")),
            _ => self.fail(self.pos, ErrorKind::UnexpectedChar),
        }
    }

    fn scalar(&mut self, elem_start: usize, has_key: bool, kind: Kind, lit: Option<&[u8]>) -> Step {
        let value_start = self.pos;
        let r = match lit {
            Some(l) => self.scan_literal(l),
            None => self.scan_number(),
        };
        if let Err((at, k)) = r {
            // Hibás skalár: Invalid csomópontként rögzítjük, hogy NDJSON-ban a sor látszódjon.
            if let Some(i) = self.push_node(elem_start, Kind::Invalid, has_key)
                && let Some(n) = self.nodes.get_mut(i)
            {
                n.set_flag(PARTIAL_BIT);
            }
            return self.fail(at, k);
        }
        let Some(i) = self.push_node(elem_start, kind, has_key) else {
            return Step::Stop(Stop::Budget);
        };
        if let Some(n) = self.nodes.get_mut(i) {
            n.set_n((self.pos - value_start) as u64);
        }
        Step::Continue
    }

    fn close_frame(&mut self, stack: &mut Vec<Open>) {
        if let Some(f) = stack.pop() {
            let len = self.nodes.len();
            if let Some(n) = f.node.and_then(|i| self.nodes.get_mut(i).map(|n| (i, n))) {
                let (i, node) = n;
                node.skip = u32::try_from(len - i).unwrap_or(u32::MAX);
                node.set_n(f.count);
            }
            self.pos += 1;
            if let Some(parent) = stack.last_mut() {
                parent.state = St::After;
            }
        }
    }

    /// Nyitva maradt keretek lezárása `partial` jelzéssel, a legalsó `keep` keret kivételével.
    fn finalize(&mut self, stack: &mut Vec<Open>, keep: usize) {
        let len = self.nodes.len();
        while stack.len() > keep {
            let Some(f) = stack.pop() else { break };
            if let Some(i) = f.node
                && let Some(node) = self.nodes.get_mut(i)
            {
                node.skip = u32::try_from(len - i).unwrap_or(u32::MAX);
                node.set_n(f.count);
                node.set_flag(PARTIAL_BIT);
            }
        }
    }

    fn run(&mut self, ctx: Context, max_count: u64) -> Stop {
        let root_ctx = matches!(ctx, Context::Root { .. });
        let ndjson = matches!(ctx, Context::Root { ndjson: true });
        let mut stack = vec![Open {
            node: None,
            is_obj: ctx == Context::Object,
            count: 0,
            state: St::FirstOrClose,
        }];
        let mut prev_recovery = 0usize;
        loop {
            let stop = match self.step(ctx, root_ctx, ndjson, max_count, &mut stack) {
                Step::Continue => continue,
                Step::Stop(s) => s,
            };
            // NDJSON helyreállítás: hibás sor után a következő sortól folytatjuk.
            if stop == Stop::Error && ndjson {
                // Mindig a LEGUTÓBBI hibától keressük a sorvéget (az első hiba offsetje
                // visszaugrást és végtelen ciklust okozna), és legalább egy bájtot haladunk.
                let err_at = self.last_error_at.max(prev_recovery);
                self.finalize(&mut stack, 1);
                let tail = self.src.get(err_at..).unwrap_or(&[]);
                match memchr::memchr(b'\n', tail) {
                    Some(nl) => {
                        self.pos = err_at + nl + 1;
                        prev_recovery = self.pos;
                        if let Some(outer) = stack.first_mut() {
                            outer.state = St::Next;
                        }
                        continue;
                    }
                    None => {
                        self.pos = self.src.len();
                        self.finalize(&mut stack, 0);
                        return Stop::Complete;
                    }
                }
            }
            self.finalize(&mut stack, 0);
            return stop;
        }
    }

    fn step(
        &mut self,
        ctx: Context,
        root_ctx: bool,
        ndjson: bool,
        max_count: u64,
        stack: &mut Vec<Open>,
    ) -> Step {
        let depth0 = stack.len() == 1;
        // Egyetlen érték után azonnal megállunk: a `tape.end` közvetlenül az érték vége legyen
        // (a formátum-felismerés az utána jövő whitespace-t vizsgálja).
        if depth0 && ctx == Context::Single && stack.first().is_some_and(|f| f.state == St::After) {
            return Step::Stop(Stop::Complete);
        }
        let crossed_newline = self.skip_ws();
        if ndjson
            && !depth0
            && let Some(nl) = crossed_newline
        {
            return self.fail(nl, ErrorKind::UnterminatedLine);
        }
        let Some(top) = stack.last_mut() else {
            return Step::Stop(Stop::Complete);
        };
        let b = self.src.get(self.pos).copied();
        let close = if top.is_obj { b'}' } else { b']' };
        let can_close = !(depth0 && (root_ctx || ctx == Context::Single));
        match top.state {
            St::After => {
                if depth0 && ctx == Context::Single {
                    return Step::Stop(Stop::Complete);
                }
                match b {
                    None if depth0 && root_ctx => Step::Stop(Stop::Complete),
                    None => self.fail(self.pos, ErrorKind::UnexpectedEof),
                    Some(b',') if !(depth0 && root_ctx) => {
                        self.pos += 1;
                        top.state = St::Next;
                        Step::Continue
                    }
                    Some(c) if c == close && can_close => {
                        if depth0 {
                            return Step::Stop(Stop::Complete);
                        }
                        self.close_frame(stack);
                        Step::Continue
                    }
                    Some(_) if depth0 && root_ctx => {
                        top.state = St::Next;
                        Step::Continue
                    }
                    Some(_) => self.fail(self.pos, ErrorKind::MissingComma),
                }
            }
            St::FirstOrClose | St::Next => {
                if b == Some(close) && can_close {
                    if top.state == St::Next {
                        return self.fail(self.pos, ErrorKind::TrailingComma);
                    }
                    if depth0 {
                        return Step::Stop(Stop::Complete);
                    }
                    self.close_frame(stack);
                    return Step::Continue;
                }
                if depth0 {
                    if top.count >= max_count {
                        self.resume = Some(self.pos as u64);
                        return Step::Stop(Stop::Count);
                    }
                    // Puha korlát: budget/2. Egy itt még elkezdett kicsi (< T) testvér így biztosan
                    // befér a kemény `limit`-be; csak a T-nél nagyobb skalárok lógnak ki.
                    if self.pos - self.base > self.budget / 2 {
                        self.resume = Some(self.pos as u64);
                        return Step::Stop(Stop::Budget);
                    }
                } else if self.pos > self.limit {
                    return Step::Stop(Stop::Budget);
                }
                let Some(c) = b else {
                    if depth0 && root_ctx {
                        return Step::Stop(Stop::Complete);
                    }
                    return self.fail(self.pos, ErrorKind::UnexpectedEof);
                };
                if depth0 && root_ctx && matches!(c, b'}' | b']' | b',' | b':') {
                    return self.fail(self.pos, ErrorKind::UnexpectedChar);
                }
                let elem_start = self.pos;
                let has_key = top.is_obj;
                top.count += 1;
                top.state = St::After;
                if has_key {
                    if c != b'"' {
                        return self.fail(self.pos, ErrorKind::ExpectedKey);
                    }
                    match self.scan_string() {
                        Ok(true) => {}
                        Ok(false) => return Step::Stop(Stop::Budget),
                        Err((at, k)) => return self.fail(at, k),
                    }
                    // NDJSON-ban egy tag sem nyúlhat át a következő sorba.
                    if let (true, Some(nl)) = (ndjson, self.skip_ws()) {
                        return self.fail(nl, ErrorKind::UnterminatedLine);
                    }
                    if self.peek() != Some(b':') {
                        return self.fail(self.pos, ErrorKind::MissingColon);
                    }
                    self.pos += 1;
                    if let (true, Some(nl)) = (ndjson, self.skip_ws()) {
                        return self.fail(nl, ErrorKind::UnterminatedLine);
                    }
                }
                self.value(elem_start, has_key, depth0, stack)
            }
        }
    }
}

fn parse<L: BigLookup>(
    src: &[u8],
    start: u64,
    ctx: Context,
    max_count: u64,
    budget: u32,
    lookup: &L,
) -> Tape {
    let base = usize::try_from(start).unwrap_or(src.len()).min(src.len());
    let budget = budget as usize;
    let mut p = Parser {
        src,
        pos: base,
        base,
        budget,
        limit: base.saturating_add(budget).min(src.len()),
        nodes: Vec::new(),
        lookup,
        error: None,
        last_error_at: base,
        resume: None,
    };
    let stop = p.run(ctx, max_count);
    Tape {
        base: base as u64,
        nodes: p.nodes,
        end: p.pos as u64,
        resume: p.resume,
        stop,
        error: p.error,
    }
}

/// Egyetlen érték (részfával) a `start` offseten.
pub fn parse_value<L: BigLookup>(src: &[u8], start: u64, budget: u32, lookup: &L) -> Tape {
    parse(src, start, Context::Single, 1, budget, lookup)
}

/// Legfeljebb `max_count` testvér a `start` offsettől (gyerek eleje: kulcs vagy érték).
pub fn parse_siblings<L: BigLookup>(
    src: &[u8],
    start: u64,
    ctx: Context,
    max_count: u64,
    budget: u32,
    lookup: &L,
) -> Tape {
    parse(src, start, ctx, max_count, budget, lookup)
}

#[cfg(test)]
mod tests;
