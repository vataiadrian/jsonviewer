//! E2: helyben írás a .json-ba (A és D osztály) undo-naplóval.
//!
//! **Egység a „piszkos szakasz”**: két egymást követő eredeti (Orig) darab közti maximális
//! nem-identitás futam — az eredeti rés `[a, b)` és a logikai tartalom `L` (`[ls, le)`).
//! - **A / D-csere / D-törlés:** ha `|L| ≤ b − a`, az `L` a rés elejére kerül, a maradék `0x20`.
//!   Ha a rés után a sorban csak (egy) vessző és whitespace áll az LF-ig, a vessző közvetlenül
//!   `L` mögé költözik, a kitöltés pedig az LF elé (`"x",␠␠␠\n`). Zárójel sosem mozdul (a Skeleton
//!   konténer-végei rájuk mutatnak).
//! - **Fájlvég (D-append, utolsó NDJSON-sor törlése, fájlvégi csere):** `L` az `a`-ra, a fájl új
//!   hossza `a + |L|` (`set_len`).
//! - Minden más (hosszabb lett, középen) marad a sidecarban (B/C osztály, E3).
//!
//! **Napló:** minden érintett, 4 KiB-ra igazított blokk pre-image-e (+ a post-image CRC-je) a
//! sidecarba kerül ÉS flush-ölődik, mielőtt a .json-hoz nyúlunk. Megszakadt írás után a
//! [`rollback`] a pre-image-eket visszaírja (idempotens): a .json a régi, a módosítások a
//! sidecarban — adat nem vész el.

use super::map::{SpanRange, Written};
use super::pieces::Buf;
use super::sidecar::{self, Fingerprint, Header, Record, SidecarWriter};
use super::view::EditedSource;
use crate::config::Format;
use crate::source::Source;
use std::fs::File;
use std::io;
use std::path::Path;

pub const BLOCK: u64 = 4096;
/// Egy véglegesítés pre-image-einek felső korlátja (a napló mérete ennyivel nő).
pub const MAX_JOURNAL: u64 = 64 * 1024 * 1024;
/// NDJSON-törlésnél a szomszéd sor (a szóközökkel együtt) legfeljebb ekkora lehet.
pub const NDJSON_LINE_CAP: u64 = 16 * 1024 * 1024;

/// Egy blokk a naplóban.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub off: u64,
    pub pre: Vec<u8>,
    pub post_crc: u32,
}

/// Helyben írás szándéka (a sidecarba írva, a .json érintése ELŐTT).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Intent {
    pub id: u64,
    pub len_before: u64,
    pub len_after: u64,
    pub blocks: Vec<Block>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Class {
    /// Helyben (A / D-csere / D-törlés, B: whitespace-kölcsönzés): `bytes` a
    /// `[a, a + bytes.len())` régióra. `stolen`: B osztálynál a `[b, b + tail_len)` régióból
    /// ellopott whitespace régi offsetjei (A osztálynál üres).
    InPlace {
        bytes: Vec<u8>,
        tail_len: u64,
        stolen: Vec<u64>,
    },
    /// Fájlvég: `bytes` az `a`-ra, utána csonkolás / bővítés `a + bytes.len()`-re.
    Tail { bytes: Vec<u8> },
    /// Marad a sidecarban; az ok emberi nyelven.
    Remains(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpanPlan {
    pub ls: u64,
    pub le: u64,
    pub ext_end: u64,
    pub a: u64,
    pub b: u64,
    pub class: Class,
}

impl SpanPlan {
    pub fn writes(&self) -> bool {
        !matches!(self.class, Class::Remains(_))
    }

    /// A materializáláshoz (`EditMap::materialize`).
    pub fn written(&self) -> Option<Written> {
        let (region_len, tail_len, stolen) = match &self.class {
            Class::InPlace {
                bytes,
                tail_len,
                stolen,
            } => (bytes.len() as u64, *tail_len, stolen.clone()),
            Class::Tail { bytes } => (bytes.len() as u64, 0, Vec::new()),
            Class::Remains(_) => return None,
        };
        Some(Written {
            ls: self.ls,
            l_len: self.le - self.ls,
            tail_len,
            a: self.a,
            b: self.b,
            region_len,
            stolen,
        })
    }

    pub fn range(&self) -> SpanRange {
        SpanRange {
            ls: self.ls,
            le: self.le,
            ext_end: self.ext_end,
            written: self.writes(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub spans: Vec<SpanPlan>,
    pub len_before: u64,
    pub len_after: u64,
}

impl Plan {
    pub fn writable(&self) -> usize {
        self.spans.iter().filter(|s| s.writes()).count()
    }

    pub fn ranges(&self) -> Vec<SpanRange> {
        self.spans.iter().map(SpanPlan::range).collect()
    }

    pub fn written(&self) -> Vec<Written> {
        self.spans.iter().filter_map(SpanPlan::written).collect()
    }
}

/// A piszkos szakaszok: (ls, le, a, b).
pub fn spans(src: &EditedSource) -> Vec<(u64, u64, u64, u64)> {
    let pieces = src.map.pieces.pieces();
    let base_len = src.map.pieces.base_len();
    let mut out = Vec::new();
    let (mut pe, mut l) = (0u64, 0u64);
    let mut start: Option<u64> = None;
    for p in pieces {
        match p.buf {
            Buf::Add => {
                start.get_or_insert(l);
            }
            Buf::Orig => {
                if p.start != pe || start.is_some() {
                    out.push((start.unwrap_or(l), l, pe, p.start));
                }
                start = None;
                pe = p.end();
            }
        }
        l += p.len;
    }
    if start.is_some() || pe != base_len {
        out.push((start.unwrap_or(l), l, pe, base_len));
    }
    out
}

fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

/// B osztály: a régió legfeljebb ekkora (a napló pre-image-e is ennyi).
pub const MAX_SLACK_REGION: u64 = 4 * 1024 * 1024;
/// B osztály: egy szakaszhoz legfeljebb ennyi whitespace lopható.
pub const MAX_STOLEN: u64 = 64 * 1024;

/// Egy whitespace-futam (LF nélkül) a régióban, a lopási osztályával (kisebb = előbb).
struct Run {
    start: u64,
    len: u64,
    class: u8,
}

/// Lopható whitespace keresése a `b`-től előre (a `b` stringen kívül esik — érték-határ),
/// legfeljebb `end`-ig, amíg `need` bájt össze nem gyűlik. Lopási sorrend (EDITING-RESEARCH
/// 3. irány): (1) korábbi kitöltés, (2) sorvégi szóköz / CR, (3) `:` utáni szóköz, (4)
/// behúzás, (5) egyéb tokenközi szóköz. LF és stringen belüli bájt soha; két érték-token közti
/// utolsó whitespace-bájt sem (pl. `1 2` a gyökérben). Visszaad: (régió vége, ellopott offsetek).
fn steal(src: &EditedSource, b: u64, end: u64, need: u64) -> Option<(u64, Vec<u64>)> {
    const STEP: u64 = 64 * 1024;
    let word = |c: u8| !(is_ws(c) || matches!(c, b',' | b':' | b'{' | b'}' | b'[' | b']'));
    let mut runs: Vec<Run> = Vec::new();
    let mut have = 0u64;
    let (mut in_str, mut esc) = (false, false);
    let (mut prev, mut run_start): (u8, Option<u64>) = (b',', None);
    // Relatív mélység a szakasz szülőjéhez képest. Csak a szakasz saját konténeréből vagy egy
    // őséből lopunk (mélység = az eddigi minimum): egy testvér konténer belsejéből lopva az
    // zsugorodna, és a friss indexben „kicsivé” válhatna — a hozzá kulcsolt tények gazdátlanok.
    let (mut depth, mut min_depth) = (0i64, 0i64);
    let mut pos = b;
    'scan: while pos < end {
        let chunk = src.base.read_range(pos, (pos + STEP).min(end));
        if chunk.is_empty() {
            break;
        }
        for (i, &c) in chunk.iter().enumerate() {
            let at = pos + i as u64;
            if in_str {
                if esc {
                    esc = false;
                } else if c == b'\\' {
                    esc = true;
                } else if c == b'"' {
                    in_str = false;
                }
                prev = c;
                continue;
            }
            if matches!(c, b' ' | b'\t' | b'\r') {
                run_start.get_or_insert(at);
                continue;
            }
            if let Some(s) = run_start.take() {
                let len = at - s;
                let before = if s == b { b',' } else { prev };
                let class = if c == b'\n' {
                    1
                } else if before == b'\n' {
                    3
                } else if before == b':' {
                    2
                } else if len >= 2 {
                    0
                } else {
                    4
                };
                // Két érték-token között egy bájtnak maradnia kell.
                let len = if word(before) && word(c) {
                    len - 1
                } else {
                    len
                };
                if len > 0 && depth == min_depth {
                    runs.push(Run {
                        start: s,
                        len,
                        class,
                    });
                    have += len;
                    if have >= need {
                        break 'scan;
                    }
                }
            }
            match c {
                b'"' => in_str = true,
                b'{' | b'[' => depth += 1,
                b'}' | b']' => {
                    depth -= 1;
                    min_depth = min_depth.min(depth);
                }
                _ => {}
            }
            prev = c;
        }
        pos += chunk.len() as u64;
    }
    if have < need {
        return None;
    }
    // A legjobb osztályúakból lopunk; egy futamon belül a végéről (a következő token elől).
    let mut order: Vec<usize> = (0..runs.len()).collect();
    order.sort_by_key(|&i| runs.get(i).map_or(u8::MAX, |r| r.class));
    let mut stolen = Vec::with_capacity(usize::try_from(need).unwrap_or(0));
    let mut left = need;
    for i in order {
        let Some(r) = runs.get(i) else { continue };
        let take = r.len.min(left);
        stolen.extend(r.start + r.len - take..r.start + r.len);
        left -= take;
        if left == 0 {
            break;
        }
    }
    stolen.sort_unstable();
    let r1 = stolen.last().map_or(b, |&x| x + 1);
    Some((r1, stolen))
}

/// Osztályozás: mi írható helyben, és hogyan.
pub fn plan(src: &EditedSource, format: Format) -> Plan {
    let base_len = src.map.pieces.base_len();
    let mut journal = 0u64;
    let mut len_after = base_len;
    let mut out = Vec::new();
    let all = spans(src);
    for (i, &(ls, le, a, b)) in all.iter().enumerate() {
        // A következő szakasz rése: a vessző-áthelyezés nem nyúlhat bele.
        let next_a = all.get(i + 1).map_or(base_len, |n| n.2);
        // A szakasz mögötti whitespace / vessző (a tények szétválogatásához).
        let after = src.read_range(le, le + 256);
        let ext_end = le + after.iter().take_while(|&&c| is_ws(c) || c == b',').count() as u64;
        let l = le - ls;
        let gap = b - a;
        let aligned = a / BLOCK * BLOCK;
        let class = if b == base_len {
            let cost = base_len - aligned + BLOCK;
            if journal + cost > MAX_JOURNAL {
                Class::Remains(format!(
                    "a fájl végén túl nagy terület ({} MiB) a naplóhoz",
                    (base_len - a) >> 20
                ))
            } else {
                journal += cost;
                len_after = a + l;
                Class::Tail {
                    bytes: src.read_range(ls, le).into_owned(),
                }
            }
        } else if l > gap {
            let need = l - gap;
            let end = next_a.min(b + MAX_SLACK_REGION).min(base_len);
            match (need <= MAX_STOLEN)
                .then(|| steal(src, b, end, need))
                .flatten()
            {
                Some((r1, stolen)) => {
                    let cost = r1.div_ceil(BLOCK) * BLOCK - aligned;
                    if journal + cost > MAX_JOURNAL {
                        Class::Remains(format!(
                            "a napló-plafon ({} MiB) betelt — a következő véglegesítéssel",
                            MAX_JOURNAL >> 20
                        ))
                    } else {
                        journal += cost;
                        // L, majd a régi [b, r1) az ellopott whitespace nélkül: azonos hossz.
                        let mut bytes = src.read_range(ls, le).into_owned();
                        let old = src.base.read_range(b, r1);
                        let mut k = 0usize;
                        for (i, &c) in old.iter().enumerate() {
                            if stolen.get(k) == Some(&(b + i as u64)) {
                                k += 1;
                            } else {
                                bytes.push(c);
                            }
                        }
                        Class::InPlace {
                            bytes,
                            tail_len: r1 - b,
                            stolen,
                        }
                    }
                }
                None => Class::Remains(format!(
                    "{need} B-tal hosszabb lett, és a közelben nincs elég ellopható whitespace \
                     (≤ {} MiB régió, ≤ {} KiB) — farok-eltolás kell",
                    MAX_SLACK_REGION >> 20,
                    MAX_STOLEN >> 10
                )),
            }
        } else {
            let tail = src.base.read_range(b, (b + 64).min(base_len));
            let nl = tail.iter().position(|&c| c == b'\n');
            let comma_move = nl.is_some_and(|t| b + t as u64 <= next_a)
                && nl.is_some_and(|t| {
                    let s = tail.get(..t).unwrap_or(&[]);
                    s.iter().filter(|&&c| c == b',').count() == 1
                        && s.iter()
                            .all(|&c| c == b',' || matches!(c, b' ' | b'\t' | b'\r'))
                });
            let ndjson_too_long = format == Format::Ndjson && l == 0 && {
                // A törölt sor (és LF-je) helyére kerülő szóközök a következő sorhoz tapadnak.
                let rest = src.base.read_range(b, (b + NDJSON_LINE_CAP).min(base_len));
                match rest.iter().position(|&c| c == b'\n') {
                    Some(n) => gap + n as u64 > NDJSON_LINE_CAP,
                    None => b + (rest.len() as u64) < base_len,
                }
            };
            let tail_len = if comma_move {
                nl.unwrap_or(0) as u64
            } else {
                0
            };
            let region = gap + tail_len;
            let cost = (a + region).div_ceil(BLOCK) * BLOCK - aligned;
            if ndjson_too_long {
                Class::Remains(
                    "a törölt sor helyére kerülő szóközök túl hosszú sort adnának".into(),
                )
            } else if journal + cost > MAX_JOURNAL {
                Class::Remains(format!(
                    "a napló-plafon ({} MiB) betelt — a következő véglegesítéssel",
                    MAX_JOURNAL >> 20
                ))
            } else {
                journal += cost;
                let mut bytes = src.read_range(ls, le).into_owned();
                if comma_move {
                    bytes.push(b',');
                }
                bytes.resize(usize::try_from(region).unwrap_or(0), b' ');
                Class::InPlace {
                    bytes,
                    tail_len,
                    stolen: Vec::new(),
                }
            }
        };
        out.push(SpanPlan {
            ls,
            le,
            ext_end,
            a,
            b,
            class,
        });
    }
    Plan {
        spans: out,
        len_before: base_len,
        len_after,
    }
}

fn read_at(f: &File, buf: &mut [u8], off: u64) -> io::Result<usize> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_at(f, buf, off)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::FileExt::seek_read(f, buf, off)
    }
}

fn write_all_at(f: &File, mut buf: &[u8], mut off: u64) -> io::Result<()> {
    while !buf.is_empty() {
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::write_at(f, buf, off)?;
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_write(f, buf, off)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "nem sikerült írni",
            ));
        }
        buf = buf.get(n..).unwrap_or(&[]);
        off += n as u64;
    }
    Ok(())
}

fn read_exact_at(f: &File, off: u64, len: u64) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; usize::try_from(len).unwrap_or(0)];
    let mut filled = 0;
    while filled < buf.len() {
        let Some(dst) = buf.get_mut(filled..) else {
            break;
        };
        match read_at(f, dst, off + filled as u64)? {
            0 => break,
            n => filled += n,
        }
    }
    buf.truncate(filled);
    Ok(buf)
}

/// A napló-blokkok (pre-image, post-image) a tervből; a `f` a jelenlegi .json (olvasásra).
/// Az egymást érintő / átfedő blokkokat összevonja.
pub fn build(plan: &Plan, f: &File, id: u64) -> io::Result<(Intent, Vec<Vec<u8>>)> {
    let len = plan.len_before;
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    for s in &plan.spans {
        let (start, end) = match &s.class {
            Class::InPlace { bytes, .. } => (s.a, s.a + bytes.len() as u64),
            Class::Tail { .. } => (s.a, len),
            Class::Remains(_) => continue,
        };
        let a = start / BLOCK * BLOCK;
        let b = end.div_ceil(BLOCK).saturating_mul(BLOCK).min(len).max(a);
        ranges.push((a, b));
    }
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for r in ranges {
        match merged.last_mut() {
            Some(m) if r.0 <= m.1 => m.1 = m.1.max(r.1),
            _ => merged.push(r),
        }
    }
    let mut blocks = Vec::new();
    let mut posts = Vec::new();
    for (a, b) in merged {
        let pre = read_exact_at(f, a, b - a)?;
        if pre.len() as u64 != b - a {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "a .json rövidebb a vártnál",
            ));
        }
        let mut post = pre.clone();
        for s in &plan.spans {
            let (off, bytes, truncate) = match &s.class {
                Class::InPlace { bytes, .. } => (s.a, bytes, false),
                Class::Tail { bytes } => (s.a, bytes, true),
                Class::Remains(_) => continue,
            };
            let end = off + bytes.len() as u64;
            if truncate && off >= a && off <= b {
                post.truncate(usize::try_from(off - a).unwrap_or(0));
                post.extend_from_slice(bytes);
                continue;
            }
            if end <= a || off >= b {
                continue;
            }
            for (i, &byte) in bytes.iter().enumerate() {
                let p = off + i as u64;
                if p >= a
                    && p < b
                    && let Some(slot) = post.get_mut(usize::try_from(p - a).unwrap_or(usize::MAX))
                {
                    *slot = byte;
                }
            }
        }
        blocks.push(Block {
            off: a,
            post_crc: crc32fast::hash(&post),
            pre,
        });
        posts.push(post);
    }
    Ok((
        Intent {
            id,
            len_before: len,
            len_after: plan.len_after,
            blocks,
        },
        posts,
    ))
}

#[derive(Debug)]
pub enum WriteError {
    /// A .json a szándék rögzítése óta megváltozott (más program írt bele): nem írtunk.
    Changed,
    Io(io::Error),
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Changed => write!(f, "a .json közben megváltozott — nem írtunk bele"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

/// A szándék végrehajtása az írható `f` handle-en: ellenőrzés (hossz + minden pre-image), írás,
/// hossz-igazítás, tartós flush. `fail_after`: tesztekhez — ennyi blokk után „összeomlik”.
pub fn execute(
    f: &File,
    intent: &Intent,
    posts: &[Vec<u8>],
    fail_after: Option<usize>,
) -> Result<(), WriteError> {
    let len = f.metadata().map_err(WriteError::Io)?.len();
    if len != intent.len_before {
        return Err(WriteError::Changed);
    }
    for b in &intent.blocks {
        let now = read_exact_at(f, b.off, b.pre.len() as u64).map_err(WriteError::Io)?;
        if now != b.pre {
            return Err(WriteError::Changed);
        }
    }
    if intent.len_after > intent.len_before {
        f.set_len(intent.len_after).map_err(WriteError::Io)?;
    }
    for (i, (b, post)) in intent.blocks.iter().zip(posts).enumerate() {
        if fail_after == Some(i) {
            // Szimulált összeomlás: félbehagyott írás (fél blokk), flush nélkül.
            let half = post.get(..post.len() / 2).unwrap_or(&[]);
            let _ = write_all_at(f, half, b.off);
            return Err(WriteError::Io(io::Error::other("szimulált összeomlás")));
        }
        write_all_at(f, post, b.off).map_err(WriteError::Io)?;
    }
    if intent.len_after < intent.len_before {
        f.set_len(intent.len_after).map_err(WriteError::Io)?;
    }
    f.sync_all().map_err(WriteError::Io)
}

/// Visszagörgetés (helyreállítás megszakadt írás után): a pre-image-ek visszaírása és az
/// eredeti hossz, tartós flush. Idempotens.
pub fn rollback(f: &File, intent: &Intent) -> io::Result<()> {
    if f.metadata()?.len() < intent.len_before {
        f.set_len(intent.len_before)?;
    }
    for b in &intent.blocks {
        write_all_at(f, &b.pre, b.off)?;
    }
    f.set_len(intent.len_before)?;
    f.sync_all()
}

/// Írásra nyitás a saját commithoz: `FILE_SHARE_READ | FILE_SHARE_DELETE` (idegen író nem
/// nyithatja meg közben; ha már nyitva tartja, ez 32-vel elbukik → nem írunk).
pub fn open_rw(path: &Path) -> io::Result<File> {
    let mut o = std::fs::OpenOptions::new();
    o.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        o.share_mode(0x1 | 0x4);
    }
    o.open(path)
}

/// Egy véglegesítés eredménye.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitReport {
    /// Helyben beírt szakaszok és a fizikailag írt bájtok.
    pub written: usize,
    pub bytes: u64,
    /// A sidecarban maradt szakaszok: (logikai kezdet a véglegesítés ELŐTT, ok).
    pub remaining: Vec<(u64, String)>,
    pub len_after: u64,
    /// Maradt-e függő módosítás (különben a sidecar törlődött, a zár elengedhető).
    pub pending_left: bool,
}

#[derive(Debug)]
pub enum CommitError {
    /// Nem írtunk semmit (a .json és a sidecar is a régi).
    NotWritten(String),
    /// Megszakadt; a megnyitáskori helyreállítás rendbe teszi (a napló a sidecarban).
    Interrupted(String),
}

impl std::fmt::Display for CommitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotWritten(e) => write!(f, "nem írtunk a .json-ba: {e}"),
            Self::Interrupted(e) => write!(
                f,
                "a véglegesítés megszakadt ({e}); a következő megnyitáskor a napló alapján visszaáll"
            ),
        }
    }
}

/// A zár kezelése a commit idejére (az app `BaseGuard`-ja).
pub trait Lock {
    fn release(&mut self);
    fn acquire(&mut self);
}

/// A teljes helyben írás (E2), lépésenként:
/// 1. terv + napló-blokkok, a szándék a sidecarba (flush);
/// 2. a leképezés leválasztása (unmap háttérszálon) — a saját írás alatt nincs élő mmap-szelet;
/// 3. a zár elengedése, azonnal RW-megnyitás `FILE_SHARE_WRITE` nélkül (a résben bejutott
///    idegen író → 32, vagy a pre-image-ellenőrzés bukik → nem írunk);
/// 4. írás + `FlushFileBuffers`, új ujjlenyomat;
/// 5. **commit-pont:** a sidecar atomi cseréje a megmaradt függő állapottal, vagy törlése;
/// 6. a `Source` újranyitása (remap) a hívó szálon, a zár vissza (ha maradt függő módosítás).
///
/// `fail_after`: tesztekhez — szimulált összeomlás az n. blokk írása közben (takarítás nélkül).
pub fn commit(
    src: &mut EditedSource,
    path: &Path,
    writer: &mut Option<SidecarWriter>,
    header: &Header,
    lock: &mut dyn Lock,
    fail_after: Option<usize>,
) -> Result<CommitReport, CommitError> {
    let nw = |e: String| CommitError::NotWritten(e);
    let plan = plan(src, header.format);
    let remaining: Vec<(u64, String)> = plan
        .spans
        .iter()
        .filter_map(|s| match &s.class {
            Class::Remains(why) => Some((s.ls, why.clone())),
            _ => None,
        })
        .collect();
    if plan.spans.is_empty() {
        // A szerkesztések nettó hatása nulla (pl. beszúrás, majd törlése): nincs mit írni,
        // nincs mit őrizni — a sidecar törölhető.
        src.map.materialize(&[], &[], plan.len_before);
        if let Some(w) = writer.take() {
            let _ = w.delete();
        }
        return Ok(CommitReport {
            written: 0,
            bytes: 0,
            pending_left: false,
            remaining,
            len_after: plan.len_before,
        });
    }
    if plan.writable() == 0 {
        return Ok(CommitReport {
            written: 0,
            bytes: 0,
            pending_left: true,
            remaining,
            len_after: plan.len_before,
        });
    }
    let Some(w) = writer.as_mut() else {
        return Err(nw("nincs aktív sidecar".into()));
    };
    let id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(0));
    let (intent, posts) = File::open(path)
        .and_then(|f| build(&plan, &f, id))
        .map_err(|e| nw(e.to_string()))?;
    let bytes: u64 = plan
        .spans
        .iter()
        .map(|s| match &s.class {
            Class::InPlace { bytes, .. } | Class::Tail { bytes } => bytes.len() as u64,
            Class::Remains(_) => 0,
        })
        .sum();
    let intent_at = w.log_intent(&intent).map_err(|e| nw(e.to_string()))?;
    let mode = src.mode();
    // 2) Leválasztás: a régi leképezés háttérszálon szűnik meg. Csökkenő fájlméretnél meg kell
    //    várni (Windows: leképezett fájl nem csonkolható — 1224), különben nem.
    if let Some(m) = src.detach_base().into_unmap() {
        let h = std::thread::Builder::new()
            .name("jv-unmap".into())
            .spawn(move || drop(m));
        if intent.len_after < intent.len_before
            && let Ok(h) = h
        {
            let _ = h.join();
        }
    }
    let reopen = |src: &mut EditedSource| -> Result<(), String> {
        let s = Source::open(path, mode).map_err(|e| e.to_string())?;
        src.set_base(s);
        Ok(())
    };
    // Visszalépés írás nélkül: a szándék törlése, a forrás és a zár vissza.
    let abort =
        |src: &mut EditedSource, w: &mut SidecarWriter, lock: &mut dyn Lock, why: String| {
            let _ = w.truncate_to(intent_at);
            let _ = reopen(src);
            lock.acquire();
            CommitError::NotWritten(why)
        };
    lock.release();
    let rw = match open_rw(path) {
        Ok(f) => f,
        Err(e) => {
            let why = if e.raw_os_error() == Some(32) {
                "más program írásra nyitva tartja a fájlt".to_owned()
            } else {
                e.to_string()
            };
            return Err(abort(src, w, lock, why));
        }
    };
    match execute(&rw, &intent, &posts, fail_after) {
        Ok(()) => {}
        Err(WriteError::Changed) => {
            drop(rw);
            return Err(abort(src, w, lock, WriteError::Changed.to_string()));
        }
        Err(WriteError::Io(e)) if fail_after.is_some() => {
            // Szimulált összeomlás: semmi takarítás (a megnyitáskori helyreállítást teszteljük).
            return Err(CommitError::Interrupted(e.to_string()));
        }
        Err(WriteError::Io(e)) => {
            let rolled = rollback(&rw, &intent).is_ok();
            drop(rw);
            if rolled {
                return Err(abort(src, w, lock, e.to_string()));
            }
            let _ = reopen(src);
            lock.acquire();
            return Err(CommitError::Interrupted(e.to_string()));
        }
    }
    let fp = Fingerprint::of(&rw).map_err(|e| CommitError::Interrupted(e.to_string()));
    let mut next = src.map.clone();
    next.materialize(&plan.ranges(), &plan.written(), plan.len_after);
    let pending_left = next.pending() > 0;
    // 5) Commit-pont.
    let committed = fp.and_then(|fp| {
        if pending_left {
            let h = Header {
                seq: 1,
                flags: header.flags,
                format: header.format,
                base: fp,
            };
            SidecarWriter::replace(w.path(), &h, &next.add, &next.snapshot())
                .map(|neww| *w = neww)
                .map_err(|e| CommitError::Interrupted(e.to_string()))
        } else {
            Ok(())
        }
    });
    if let Err(e) = committed {
        // A sidecar nem cserélhető: a .json-t azonnal visszagörgetjük (a régi napló érvényes).
        let rolled = rollback(&rw, &intent).is_ok();
        drop(rw);
        if rolled {
            let _ = w.truncate_to(intent_at);
        }
        let _ = reopen(src);
        lock.acquire();
        return Err(e);
    }
    drop(rw);
    if !pending_left && let Some(w) = writer.take() {
        // Nincs több függő módosítás: a sidecar törlése a commit-pont.
        let _ = w.delete();
    }
    src.map = next;
    // 6) Új leképezés a hívó (UI) szálon.
    reopen(src).map_err(CommitError::Interrupted)?;
    if pending_left {
        lock.acquire();
    }
    Ok(CommitReport {
        written: plan.writable(),
        bytes,
        remaining,
        len_after: plan.len_after,
        pending_left,
    })
}

/// Megnyitáskor, a `Source` ELŐTT: ha a sidecar egy félbeszakadt helyben írás szándékával
/// végződik, a pre-image-ek visszaírása, a szándék levágása és a fejléc-ujjlenyomat frissítése.
/// `Ok(Some(üzenet))`, ha helyreállítás történt.
pub fn recover_interrupted(base: &Path, side: &Path) -> io::Result<Option<String>> {
    let Some(l) = sidecar::read(side)? else {
        return Ok(None);
    };
    let Some(Record::Intent(intent)) = l.records.last() else {
        return Ok(None);
    };
    let f = open_rw(base)?;
    rollback(&f, intent)?;
    let fp = Fingerprint::of(&f)?;
    drop(f);
    let keep = l.records.len() - 1;
    let end = sidecar::end_of(&l, keep);
    let mut w = SidecarWriter::resume(side, end, 0)?;
    // A tartalom a régi: méret, azonosító és minták egyeznek, csak az mtime új.
    let same = fp.len == l.header.base.len
        && fp.file_id == l.header.base.file_id
        && fp.samples == l.header.base.samples;
    if same {
        let h = Header {
            seq: l.header.seq + 1,
            base: fp,
            ..l.header.clone()
        };
        w.update_header(&h)?;
    }
    Ok(Some(
        "Egy megszakadt véglegesítést visszagörgettünk: a .json a korábbi állapotú, a módosítások \
         a sidecarban vannak."
            .into(),
    ))
}
