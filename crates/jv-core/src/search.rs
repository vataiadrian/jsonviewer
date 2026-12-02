//! Background search: sequential `read` in large blocks (the working set doesn't grow,
//! HDD-friendly), with rayon-parallel aho-corasick within a block (SIMD Teddy / memmem
//! prefilter).
//!
//! The needle is searched in several forms, since the file may contain any of them:
//! raw (also matching structure like `"email":`), JSON-string-escaped (`"` → `\"`), and
//! ASCII-escaped (`é` → `\u00e9`, e.g. the default of Python's `json.dumps`).

use crate::error::CoreError;
use crate::index::open_sequential;
use aho_corasick::{AhoCorasick, AhoCorasickBuilder, MatchKind};
use crossbeam_channel::{Receiver, unbounded};
use rayon::prelude::*;
use std::io::Read;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchQuery {
    pub text: String,
    /// ASCII case-insensitive (does not fold accented letters).
    pub case_insensitive: bool,
}

#[derive(Debug)]
pub enum SearchEvent {
    /// New hits (absolute offsets, ascending).
    Hits(Vec<u64>),
    Progress {
        scanned: u64,
    },
    Done {
        total: u64,
        elapsed: Duration,
    },
    Failed(String),
}

const BLOCK: usize = 16 * 1024 * 1024;
const SUB: usize = 1024 * 1024;

fn json_escape(s: &str, ascii: bool, upper_hex: bool) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if ascii && !c.is_ascii() => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    if upper_hex {
                        out.push_str(&format!("\\u{unit:04X}"));
                    } else {
                        out.push_str(&format!("\\u{unit:04x}"));
                    }
                }
            }
            c => out.push(c),
        }
    }
    out
}

/// The search patterns: raw, JSON-escaped, ASCII-escaped (deduplicated).
pub fn patterns_for(text: &str) -> Vec<Vec<u8>> {
    // The hex digits of an ASCII escape may be lower- or uppercase.
    let mut v: Vec<Vec<u8>> = vec![
        text.as_bytes().to_vec(),
        json_escape(text, false, false).into_bytes(),
        json_escape(text, true, false).into_bytes(),
        json_escape(text, true, true).into_bytes(),
    ];
    v.retain(|p| !p.is_empty());
    v.sort();
    v.dedup();
    v
}

/// Length of the longest pattern matching at the hit (start of `bytes`) — for highlighting the
/// hit's context (ARCHITECTURE.md §8). 0 if none matches.
pub fn match_len_at(bytes: &[u8], query: &SearchQuery) -> usize {
    patterns_for(&query.text)
        .iter()
        .filter(|p| {
            bytes.get(..p.len()).is_some_and(|b| {
                if query.case_insensitive {
                    b.eq_ignore_ascii_case(p)
                } else {
                    b == p.as_slice()
                }
            })
        })
        .map(Vec::len)
        .max()
        .unwrap_or(0)
}

fn build(query: &SearchQuery) -> Result<(AhoCorasick, usize), CoreError> {
    let pats = patterns_for(&query.text);
    let max_len = pats.iter().map(Vec::len).max().unwrap_or(0);
    let ac = AhoCorasickBuilder::new()
        .ascii_case_insensitive(query.case_insensitive)
        // Overlapping matches: makes the result independent of block and sub-slice boundaries.
        .match_kind(MatchKind::Standard)
        .build(&pats)
        .map_err(|e| CoreError::Internal(e.to_string()))?;
    Ok((ac, max_len))
}

/// Searches a reader. `block`/`sub`: block size and parallel sub-slice (adjustable for tests).
#[allow(clippy::too_many_arguments)]
pub fn search_reader_with<R: Read>(
    mut reader: R,
    query: &SearchQuery,
    max_hits: usize,
    block: usize,
    sub: usize,
    cancel: &AtomicBool,
    mut sink: impl FnMut(SearchEvent),
) -> Result<u64, CoreError> {
    let started = Instant::now();
    if query.text.is_empty() {
        sink(SearchEvent::Done {
            total: 0,
            elapsed: started.elapsed(),
        });
        return Ok(0);
    }
    let (ac, max_len) = build(query)?;
    let overlap = max_len.saturating_sub(1);
    let block = block.max(overlap + 1);
    let sub = sub.max(1);
    let mut buf: Vec<u8> = Vec::with_capacity(block + overlap);
    // Start of `buf`: the last `overlap` bytes of the previous block; `buf_abs` is the absolute
    // offset of buf[0].
    let mut buf_abs = 0u64;
    let mut carried = 0usize;
    let mut scanned = 0u64;
    let mut total = 0u64;
    let mut stored = 0usize;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(CoreError::Cancelled);
        }
        buf.truncate(carried);
        buf.resize(carried + block, 0);
        let mut filled = carried;
        while filled < buf.len() {
            let Some(dst) = buf.get_mut(filled..) else {
                break;
            };
            match reader.read(dst) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(CoreError::Io(e)),
            }
        }
        buf.truncate(filled);
        let fresh = filled - carried;
        let eof = filled < carried + block;
        let data = buf.as_slice();
        // This round only accepts hits STARTING before `limit`; the tail (last `overlap`
        // bytes) moves to the start of the next round, so nothing is counted twice.
        let limit = if eof {
            data.len()
        } else {
            data.len().saturating_sub(overlap)
        };
        let starts: Vec<usize> = (0..limit.div_ceil(sub)).map(|i| i * sub).collect();
        let ac = &ac;
        let mut hits: Vec<u64> = crate::pool::install(|| {
            starts
                .par_iter()
                .flat_map_iter(|&s| {
                    let e = (s + sub).min(limit);
                    let hay_end = (e + overlap).min(data.len());
                    let hay = data.get(s..hay_end).unwrap_or(&[]);
                    ac.find_overlapping_iter(hay)
                        .map(move |m| s + m.start())
                        .filter(move |&p| p < e)
                        .collect::<Vec<_>>()
                })
                .map(|p| buf_abs + p as u64)
                .collect()
        });
        hits.sort_unstable();
        hits.dedup();
        total += hits.len() as u64;
        if stored < max_hits && !hits.is_empty() {
            hits.truncate(max_hits - stored);
            stored += hits.len();
            sink(SearchEvent::Hits(hits));
        }
        scanned += fresh as u64;
        sink(SearchEvent::Progress { scanned });
        if eof {
            break;
        }
        // The unexamined tail (last `overlap` bytes) moves to the start of the next round.
        let keep_from = limit;
        buf_abs += keep_from as u64;
        buf.drain(..keep_from);
        carried = buf.len();
    }
    sink(SearchEvent::Done {
        total,
        elapsed: started.elapsed(),
    });
    Ok(total)
}

pub struct SearchHandle {
    pub events: Receiver<SearchEvent>,
    cancel: Arc<AtomicBool>,
}

impl SearchHandle {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Drop for SearchHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Searches the file on a background thread (up to `file_len` bytes); sends at most `max_hits`
/// offsets, but counts the full total.
pub fn spawn_search(
    path: &Path,
    file_len: u64,
    query: SearchQuery,
    max_hits: usize,
    notify: impl Fn() + Send + 'static,
) -> Result<SearchHandle, CoreError> {
    let file = open_sequential(path)?;
    spawn_search_in(file.take(file_len), query, max_hits, notify)
}

/// Background search over an arbitrary reader (e.g. the edited document's logical reader,
/// [`crate::edit::reader::PieceReader`]) — hits are offsets in that reader.
pub fn spawn_search_in<R: Read + Send + 'static>(
    reader: R,
    query: SearchQuery,
    max_hits: usize,
    notify: impl Fn() + Send + 'static,
) -> Result<SearchHandle, CoreError> {
    let (tx, rx) = unbounded();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel2 = Arc::clone(&cancel);
    std::thread::Builder::new()
        .name("jv-search".into())
        .spawn(move || {
            let tx2 = tx.clone();
            let r = catch_unwind(AssertUnwindSafe(|| {
                search_reader_with(reader, &query, max_hits, BLOCK, SUB, &cancel2, |e| {
                    let _ = tx2.send(e);
                    notify();
                })
            }));
            match r {
                Ok(Ok(_)) | Ok(Err(CoreError::Cancelled)) => {}
                Ok(Err(e)) => {
                    let _ = tx.send(SearchEvent::Failed(e.to_string()));
                }
                Err(_) => {
                    let _ = tx.send(SearchEvent::Failed("the search thread panicked".into()));
                }
            }
            notify();
        })?;
    Ok(SearchHandle { events: rx, cancel })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn run(
        data: &[u8],
        text: &str,
        ci: bool,
        block: usize,
        sub: usize,
        max_hits: usize,
    ) -> (Vec<u64>, u64) {
        let q = SearchQuery {
            text: text.into(),
            case_insensitive: ci,
        };
        let mut hits = Vec::new();
        let mut done_total = None;
        let total = search_reader_with(
            data,
            &q,
            max_hits,
            block,
            sub,
            &AtomicBool::new(false),
            |e| match e {
                SearchEvent::Hits(h) => hits.extend(h),
                SearchEvent::Done { total, .. } => done_total = Some(total),
                _ => {}
            },
        )
        .unwrap();
        assert_eq!(done_total, Some(total));
        (hits, total)
    }

    fn naive(data: &[u8], pats: &[Vec<u8>]) -> Vec<u64> {
        let ac = AhoCorasick::builder().build(pats).unwrap();
        let mut v: Vec<u64> = ac
            .find_overlapping_iter(data)
            .map(|m| m.start() as u64)
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    #[test]
    fn finds_across_block_and_sub_boundaries() {
        let data = b"xxxxneedlexxneedleneedlexxxxxxxxxxneedle".to_vec();
        for block in 1..20 {
            for sub in 1..8 {
                let (hits, total) = run(&data, "needle", false, block, sub, 100);
                assert_eq!(hits, vec![4, 12, 18, 34], "block={block} sub={sub}");
                assert_eq!(total, 4);
            }
        }
    }

    #[test]
    fn escaped_variants_and_case() {
        let data = "{\"név\":\"Árvíz \\\"q\\\" \\u00e1rv\\u00edz\"}".as_bytes();
        // raw UTF-8 key
        assert_eq!(run(data, "név", false, 7, 3, 10).0.len(), 1);
        // the needle contains a quote → it appears as \" in the file
        assert_eq!(run(data, "\"q\"", false, 7, 3, 10).0.len(), 1);
        // accented needle → also found in \u00e1 form
        assert_eq!(run(data, "árvíz", false, 7, 3, 10).0.len(), 1);
        // ASCII case-insensitive
        assert_eq!(run(b"Email EMAIL email", "email", true, 4, 2, 10).1, 3);
    }

    #[test]
    fn max_hits_caps_stored_but_counts_all() {
        let data = "ab".repeat(1000);
        let (hits, total) = run(data.as_bytes(), "ab", false, 64, 16, 10);
        assert_eq!(hits.len(), 10);
        assert_eq!(total, 1000);
    }

    #[test]
    fn cancel_is_honoured() {
        let q = SearchQuery {
            text: "x".into(),
            case_insensitive: false,
        };
        let r = search_reader_with(&b"xxxx"[..], &q, 10, 2, 1, &AtomicBool::new(true), |_| {});
        assert!(matches!(r, Err(CoreError::Cancelled)));
    }

    proptest! {
        #[test]
        fn equals_naive(data in prop::collection::vec(prop::sample::select(b"ab\"\\c".to_vec()), 0..300),
                        needle in "[ab\"]{1,4}", block in 1usize..64, sub in 1usize..16) {
            let (hits, total) = run(&data, &needle, false, block, sub, usize::MAX);
            let expected = naive(&data, &patterns_for(&needle));
            prop_assert_eq!(total, expected.len() as u64);
            prop_assert_eq!(hits, expected);
        }
    }
}
