//! Oracle: every line / row query on the raw text equals a direct scan of the materialized
//! bytes, without edits and after random byte-level splices (the piece table edited directly,
//! like typing will).

use super::*;
use crate::config::Format;
use crate::edit::pieces::Piece;
use crate::index::index_slice;
use crate::index::tests::small_cfg;
use crate::source::{Mode, Source};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

fn tmp(bytes: &[u8]) -> PathBuf {
    let p = crate::scratch::root().join(format!(
        "jv-raw-{}-{}.json",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&p, bytes).unwrap();
    p
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// Random text: short lines (some with two-byte characters or CRLF), now and then a long one.
fn text(r: &mut Rng, lines: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for _ in 0..lines {
        let len = if r.below(12) == 0 {
            LONG_LINE + r.below(2 * LONG_LINE)
        } else {
            r.below(120)
        };
        for _ in 0..len {
            match r.below(40) {
                0 => out.extend_from_slice(&[0xC3, 0xA9]),
                1 => out.push(b'"'),
                _ => out.push(b'a' + (r.below(26) as u8)),
            }
        }
        if r.below(10) == 0 {
            out.push(b'\r');
        }
        out.push(b'\n');
    }
    if r.below(2) == 0 {
        out.pop();
    }
    out
}

/// Lines of `b`: (start, end of content).
fn naive_lines(b: &[u8]) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    let mut s = 0usize;
    for (i, &c) in b.iter().enumerate() {
        if c == b'\n' {
            out.push((s as u64, i as u64));
            s = i + 1;
        }
    }
    out.push((s as u64, b.len() as u64));
    out
}

fn ceil_char(b: &[u8], mut p: usize, end: usize) -> usize {
    let mut n = 0;
    while p < end && n < 3 && b.get(p).is_some_and(|&c| c & 0xC0 == 0x80) {
        p += 1;
        n += 1;
    }
    p.min(end)
}

/// Rows of `b` with wrap width `wb`: (line, k, start, end, last).
fn naive_rows(b: &[u8], wb: u64) -> Vec<(u64, u64, u64, u64, bool)> {
    let mut out = Vec::new();
    for (n, &(s, e)) in naive_lines(b).iter().enumerate() {
        if e - s <= LONG_LINE {
            out.push((n as u64, 0, s, e, true));
            continue;
        }
        let rows = (e - s).div_ceil(wb);
        for k in 0..rows {
            let a = ceil_char(b, (s + k * wb) as usize, e as usize) as u64;
            let z = if k + 1 >= rows {
                e
            } else {
                ceil_char(b, (s + (k + 1) * wb) as usize, e as usize) as u64
            };
            out.push((n as u64, k, a, z, k + 1 >= rows));
        }
    }
    out
}

fn check(text: &RawText<'_>, wb: u64, r: &mut Rng, what: &str) {
    let b = text.src.read_range(0, text.len()).into_owned();
    let lines = naive_lines(&b);
    assert_eq!(text.line_count(), lines.len() as u64, "{what}: line count");
    let long: Vec<(u64, u64, u64)> = lines
        .iter()
        .enumerate()
        .filter(|(_, (s, e))| e - s > LONG_LINE)
        .map(|(n, (s, e))| (*s, e - s, n as u64))
        .collect();
    let got: Vec<(u64, u64, u64)> = text
        .long_lines()
        .iter()
        .map(|x| (x.start, x.len, x.line))
        .collect();
    assert_eq!(got, long, "{what}: long lines");
    for (n, &(s, e)) in lines.iter().enumerate() {
        assert_eq!(
            text.line_start(n as u64),
            Some(s),
            "{what}: start of line {n}"
        );
        assert_eq!(text.line_end(s), Some(e), "{what}: end of line {n}");
        for off in [s, e, s + (e - s) / 2] {
            assert_eq!(text.line_of(off), Some(n as u64), "{what}: line of {off}");
        }
    }
    let rows = Rows::new(text, wb);
    let want = naive_rows(&b, wb);
    assert_eq!(rows.total(), want.len() as u64, "{what}: rows");
    let all: Vec<_> = rows_from(*text, &rows, 0)
        .map(|x| (x.line, x.k, x.start, x.end, x.last))
        .collect();
    assert_eq!(all, want, "{what}: all rows");
    for _ in 0..50 {
        let i = r.below(want.len() as u64);
        let first = rows_from(*text, &rows, i)
            .next()
            .map(|x| (x.line, x.k, x.start, x.end, x.last));
        assert_eq!(first, want.get(i as usize).copied(), "{what}: row {i}");
        let (line, k, ..) = want[i as usize];
        assert_eq!(rows.line_of_row(i), (line, k), "{what}: line of row {i}");
        if k == 0 {
            assert_eq!(rows.row_of_line(line), i, "{what}: row of line {line}");
        }
    }
    for _ in 0..200 {
        let off = r.below(b.len() as u64 + 1);
        let i = want
            .iter()
            .position(|&(_, _, s, e, last)| s <= off && (off < e || (last && off == e)))
            .unwrap() as u64;
        assert_eq!(
            row_of_offset(text, &rows, off),
            Some(i),
            "{what}: row of offset {off}"
        );
    }
}

#[test]
fn raw_lines_and_rows_match_a_scan() {
    for seed in 1..=6u64 {
        let mut r = Rng(0x9E37_79B9_7F4A_7C15 ^ seed);
        let base = text(&mut r, 400);
        let mut cfg = small_cfg(Format::Json, 4096);
        cfg.line_stride = 1024;
        cfg.chunk_size = 1 << (10 + r.below(8));
        cfg.first_chunk_size = cfg.chunk_size;
        let skel = index_slice(&base, &cfg).unwrap();
        let path = tmp(&base);
        let mode = if seed % 2 == 0 {
            Mode::Mmap
        } else {
            Mode::Pread
        };
        let mut src = EditedSource::new(Source::open(&path, mode).unwrap());
        let wb = 1000 + r.below(9000);
        check(
            &RawText::new(&src, &skel, None),
            wb,
            &mut r,
            &format!("seed {seed}, no edits"),
        );
        for step in 0..25 {
            let len = src.len();
            let at = r.below(len + 1);
            let remove = match r.below(4) {
                0 => 0,
                1 => r.below(3 * LONG_LINE).min(len - at),
                _ => r.below(300).min(len - at),
            };
            // Every third insert goes through the spill file, some over many index blocks.
            let spill = step % 3 == 0;
            let ins = match r.below(4) {
                0 => Vec::new(),
                1 if spill => text(&mut r, 150),
                1 => text(&mut r, 3),
                _ => {
                    let mut t = text(&mut r, 1);
                    t.truncate(r.below(t.len() as u64 + 1) as usize);
                    t
                }
            };
            let piece = if spill {
                if src.map.spill.is_none() {
                    src.map
                        .attach_spill(&path.with_extension("jvspill"))
                        .unwrap();
                }
                let mut w = src.map.spill_appender().unwrap();
                // Written in odd slices: the line-feed counts cross block boundaries.
                for c in ins.chunks(7919) {
                    w.write(c).unwrap();
                }
                let span = w.finish();
                // Through the map once to install the index, then undone: only the table
                // splice below stays.
                src.map.splice_spill(0, 0, &span).unwrap();
                src.map.undo();
                Piece {
                    buf: crate::edit::pieces::Buf::Spill,
                    start: span.start,
                    len: span.len,
                }
            } else {
                let p = Piece {
                    buf: crate::edit::pieces::Buf::Add,
                    start: src.map.add.len() as u64,
                    len: ins.len() as u64,
                };
                src.map.add.extend_from_slice(&ins);
                p
            };
            let insert: Vec<Piece> = if ins.is_empty() {
                Vec::new()
            } else {
                vec![piece]
            };
            src.map.pieces.splice(at, remove, &insert);
            let pl = PieceLines::build(&src, &skel).unwrap();
            let what = format!(
                "seed {seed}, step {step} (at {at}, -{remove}, +{})",
                ins.len()
            );
            check(&RawText::new(&src, &skel, Some(&pl)), wb, &mut r, &what);
        }
        drop(src);
        let _ = std::fs::remove_file(path);
    }
}

#[test]
fn lexer_classes_and_string_state() {
    let (spans, open) = lex(
        br#"  "k": [1, -2.5e3, true, null, "s\"x", nope] "open"#,
        false,
    );
    let kinds: Vec<Tok> = spans.iter().map(|s| s.0).collect();
    use Tok::*;
    assert_eq!(
        kinds,
        [
            Key, Punct, Punct, Num, Punct, Num, Punct, Lit, Punct, Lit, Punct, Str, Punct, Invalid,
            Punct, Str
        ]
    );
    assert!(open);
    let (spans, open) = lex(br#"rest of a string", 1"#, true);
    assert_eq!(
        spans.first().map(|s| (s.0, s.1.clone())),
        Some((Str, 0..17))
    );
    assert!(!open);
}
