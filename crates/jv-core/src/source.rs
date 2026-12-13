//! File source for display, plus format / content detection.
//!
//! Two modes (ARCHITECTURE.md §4):
//! - **mmap** (default): zero-copy; navigation works on a view of the whole file.
//! - **pread**: positioned reads with a small LRU page cache (64 × 64 KiB = 4 MiB). Does not
//!   keep the file mapped, so another process can truncate / delete it (on Windows mmap forbids
//!   this, on Unix truncation would cause SIGBUS), and it is reliable on network drives.
//!   Automatic fallback if mapping fails; manually: `--no-mmap` / UI option.

use crate::bytes::{ByteSource, Bytes, Win};
use crate::config::Format;
use crate::error::CoreError;
use crate::window::{NoBig, Stop, parse_value};
use memmap2::Mmap;
use std::borrow::Cow;
use std::cell::RefCell;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::rc::Rc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Mmap,
    Pread,
}

/// pread page size and the number of pages kept in the cache.
pub const PAGE: usize = 64 * 1024;
pub const CACHE_PAGES: usize = 64;

struct PageCache {
    pages: Vec<(u64, Rc<[u8]>, u64)>,
    clock: u64,
    hits: u64,
    misses: u64,
}

struct PreadFile {
    file: File,
    len: u64,
    cache: RefCell<PageCache>,
}

enum Inner {
    Mapped(Mmap),
    Pread(PreadFile),
    Empty,
}

pub struct Source {
    inner: Inner,
    len: u64,
    fallback_reason: Option<String>,
}

fn read_at(file: &File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_at(file, buf, off)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::FileExt::seek_read(file, buf, off)
    }
}

/// Fills `buf` from position `off`; returns the number of bytes actually read.
fn read_full_at(file: &File, buf: &mut [u8], off: u64) -> usize {
    let mut filled = 0;
    while filled < buf.len() {
        let Some(dst) = buf.get_mut(filled..) else {
            break;
        };
        match read_at(file, dst, off + filled as u64) {
            Ok(0) | Err(_) => break,
            Ok(n) => filled += n,
        }
    }
    filled
}

impl PreadFile {
    fn page(&self, no: u64) -> Rc<[u8]> {
        let mut c = self.cache.borrow_mut();
        c.clock += 1;
        let clock = c.clock;
        if let Some(e) = c.pages.iter_mut().find(|e| e.0 == no) {
            e.2 = clock;
            let page = Rc::clone(&e.1);
            c.hits += 1;
            return page;
        }
        c.misses += 1;
        let off = no * PAGE as u64;
        let want = usize::try_from(self.len.saturating_sub(off))
            .unwrap_or(PAGE)
            .min(PAGE);
        let mut buf = vec![0u8; want];
        let got = read_full_at(&self.file, &mut buf, off);
        buf.truncate(got);
        let page: Rc<[u8]> = Rc::from(buf);
        if c.pages.len() >= CACHE_PAGES
            && let Some(oldest) = c
                .pages
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.2)
                .map(|(i, _)| i)
        {
            c.pages.swap_remove(oldest);
        }
        c.pages.push((no, Rc::clone(&page), clock));
        page
    }

    fn window(&self, start: u64, len: usize) -> Vec<u8> {
        let end = start.saturating_add(len as u64).min(self.len);
        let mut out = Vec::with_capacity(usize::try_from(end.saturating_sub(start)).unwrap_or(0));
        let mut pos = start;
        while pos < end {
            let no = pos / PAGE as u64;
            let page = self.page(no);
            let in_page = usize::try_from(pos - no * PAGE as u64).unwrap_or(0);
            let take = usize::try_from(end - pos)
                .unwrap_or(usize::MAX)
                .min(page.len().saturating_sub(in_page));
            if take == 0 {
                break; // short read (e.g. the file shrank meanwhile): truncated window, no panic
            }
            out.extend_from_slice(page.get(in_page..in_page + take).unwrap_or(&[]));
            pos += take as u64;
        }
        out
    }
}

impl Source {
    /// Opens in the requested mode. On mmap failure, falls back to pread automatically
    /// (see [`Self::fallback_reason`]).
    pub fn open(path: &Path, mode: Mode) -> Result<Self, CoreError> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        if len == 0 {
            return Ok(Self {
                inner: Inner::Empty,
                len: 0,
                fallback_reason: None,
            });
        }
        let pread = |file: File, reason: Option<String>| Self {
            inner: Inner::Pread(PreadFile {
                file,
                len,
                cache: RefCell::new(PageCache {
                    pages: Vec::new(),
                    clock: 0,
                    hits: 0,
                    misses: 0,
                }),
            }),
            len,
            fallback_reason: reason,
        };
        match mode {
            Mode::Pread => Ok(pread(file, None)),
            // SAFETY: the map is read-only. Known limitation: if ANOTHER process truncates the
            // file, reading the cut-off pages causes SIGBUS on Unix (Windows forbids truncation
            // while mapped) — hence the pread mode. This is the crate's only such `unsafe`.
            Mode::Mmap => match unsafe { Mmap::map(&file) } {
                Ok(map) => Ok(Self {
                    inner: Inner::Mapped(map),
                    len,
                    fallback_reason: None,
                }),
                Err(e) => Ok(pread(
                    file,
                    Some(format!("mmap failed ({e}), switched to pread mode")),
                )),
            },
        }
    }

    /// Empty source (placeholder while the real one is detached for our own in-place write).
    pub fn empty() -> Self {
        Self {
            inner: Inner::Empty,
            len: 0,
            fallback_reason: None,
        }
    }

    /// Decomposes the source: the mapping (if any) is returned as `Send` so it can be dropped
    /// on another thread — unmapping can take tens of ms with many resident pages (E2: MANDATORY
    /// before our own write, since modifying the file under a live mmap slice is UB at the Rust
    /// level).
    pub fn into_unmap(self) -> Option<Box<dyn Send>> {
        match self.inner {
            Inner::Mapped(m) => Some(Box::new(m)),
            _ => None,
        }
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn mode(&self) -> Mode {
        match self.inner {
            Inner::Pread(_) => Mode::Pread,
            _ => Mode::Mmap,
        }
    }

    pub fn fallback_reason(&self) -> Option<&str> {
        self.fallback_reason.as_deref()
    }

    /// Slice of the whole file if mmapped (`None` in pread mode).
    pub fn mapped_bytes(&self) -> Option<&[u8]> {
        match &self.inner {
            Inner::Mapped(m) => Some(m),
            Inner::Empty => Some(&[]),
            Inner::Pread(_) => None,
        }
    }

    /// Bytes of `[a, b)` (mmap: borrowed, pread: read).
    pub fn read_range(&self, a: u64, b: u64) -> Cow<'_, [u8]> {
        let b = b.min(self.len);
        let (Ok(s), Ok(e)) = (usize::try_from(a), usize::try_from(b)) else {
            return Cow::Borrowed(&[]);
        };
        match &self.inner {
            Inner::Mapped(m) => Cow::Borrowed(m.get(s..e.max(s)).unwrap_or(&[])),
            Inner::Empty => Cow::Borrowed(&[]),
            Inner::Pread(p) => {
                let mut buf = vec![0u8; e.saturating_sub(s)];
                let got = read_full_at(&p.file, &mut buf, a);
                buf.truncate(got);
                Cow::Owned(buf)
            }
        }
    }

    /// Writes `[a, b)` piece by piece (saving a large subtree does not load it at once, even in
    /// pread mode).
    pub fn copy_range_to(&self, a: u64, b: u64, w: &mut impl Write) -> std::io::Result<()> {
        const STEP: u64 = 8 * 1024 * 1024;
        let mut pos = a;
        while pos < b.min(self.len) {
            let next = (pos + STEP).min(b).min(self.len);
            w.write_all(&self.read_range(pos, next))?;
            pos = next;
        }
        Ok(())
    }

    /// pread cache hits / misses (diagnostics).
    pub fn cache_stats(&self) -> Option<(u64, u64)> {
        match &self.inner {
            Inner::Pread(p) => {
                let c = p.cache.borrow();
                Some((c.hits, c.misses))
            }
            _ => None,
        }
    }
}

impl ByteSource for Source {
    fn len(&self) -> u64 {
        self.len
    }

    fn window(&self, start: u64, len: usize) -> Win<'_> {
        match &self.inner {
            Inner::Mapped(m) => Win::Borrowed(Bytes::whole(m)),
            Inner::Empty => Win::Borrowed(Bytes::whole(&[])),
            Inner::Pread(p) => Win::Owned {
                data: p.window(start, len),
                base: start,
                file_len: self.len,
            },
        }
    }
}

/// File content kind based on the first bytes. Only looks at the given prefix (≤ 8 KiB).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Content {
    /// UTF-8 / ASCII text (with or without a UTF-8 BOM).
    Text,
    Utf16Le,
    Utf16Be,
    /// NUL bytes or many control characters: not text.
    Binary,
}

pub fn sniff_content(prefix: &[u8]) -> Content {
    let p = prefix.get(..prefix.len().min(8192)).unwrap_or(prefix);
    if p.starts_with(&[0xFF, 0xFE]) {
        return Content::Utf16Le;
    }
    if p.starts_with(&[0xFE, 0xFF]) {
        return Content::Utf16Be;
    }
    let nul = p.iter().filter(|&&b| b == 0).count();
    if nul == 0 {
        let ctrl = p
            .iter()
            .filter(|&&b| b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r' | 0x0C))
            .count();
        return if p.len() >= 64 && ctrl * 10 > p.len() {
            Content::Binary
        } else {
            Content::Text
        };
    }
    // UTF-16 without BOM: the NULs are almost all at even or almost all at odd positions.
    let even = p.iter().step_by(2).filter(|&&b| b == 0).count();
    let odd = nul - even;
    let half = p.len() / 2;
    if half > 0 && odd * 10 >= half * 4 && even * 20 < half {
        Content::Utf16Le
    } else if half > 0 && even * 10 >= half * 4 && odd * 20 < half {
        Content::Utf16Be
    } else {
        Content::Binary
    }
}
/// NDJSON detection: by extension, otherwise a line end + another value after the first value.
pub fn detect_format(prefix: &[u8], extension: Option<&str>) -> Format {
    if let Some(ext) = extension {
        let ext = ext.to_ascii_lowercase();
        if matches!(ext.as_str(), "ndjson" | "jsonl" | "ldjson") {
            return Format::Ndjson;
        }
    }
    // Skip the UTF-8 BOM.
    let prefix = prefix
        .strip_prefix(&crate::index::BOM[..])
        .unwrap_or(prefix);
    let start = prefix
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .unwrap_or(prefix.len());
    let budget = u32::try_from(prefix.len()).unwrap_or(u32::MAX);
    let tape = parse_value(prefix, start as u64, budget, &NoBig);
    if tape.stop != Stop::Complete || tape.error.is_some() {
        return Format::Json;
    }
    let rest = prefix
        .get(usize::try_from(tape.end).unwrap_or(prefix.len())..)
        .unwrap_or(&[]);
    let mut saw_newline = false;
    for &b in rest {
        match b {
            b'\n' => saw_newline = true,
            b' ' | b'\t' | b'\r' => {}
            _ => {
                return if saw_newline {
                    Format::Ndjson
                } else {
                    Format::Json
                };
            }
        }
    }
    Format::Json
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_formats() {
        assert_eq!(
            detect_format(b"{\"a\":1}\n{\"a\":2}\n", None),
            Format::Ndjson
        );
        assert_eq!(detect_format(b"{\n  \"a\": 1\n}\n", None), Format::Json);
        assert_eq!(detect_format(b"[1,2]", None), Format::Json);
        assert_eq!(detect_format(b"{\"a\":", Some("JSONL")), Format::Ndjson);
        assert_eq!(detect_format(b"{\"a\":\"cut", None), Format::Json);
    }

    fn tmp(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let dir = crate::scratch::root().join(format!("jv-core-src-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    }

    #[test]
    fn maps_file_and_empty_file() {
        let p = tmp("a.json", b"[1]");
        assert_eq!(
            Source::open(&p, Mode::Mmap).unwrap().mapped_bytes(),
            Some(&b"[1]"[..])
        );
        let e = tmp("e.json", b"");
        assert!(Source::open(&e, Mode::Mmap).unwrap().is_empty());
        assert!(Source::open(&e, Mode::Pread).unwrap().is_empty());
    }

    #[test]
    fn pread_windows_match_file_across_pages_and_cache_evicts() {
        let data: Vec<u8> = (0..(PAGE * 70 + 123)).map(|i| (i % 251) as u8).collect();
        let p = tmp("pages.bin", &data);
        let src = Source::open(&p, Mode::Pread).unwrap();
        assert_eq!(src.mode(), Mode::Pread);
        assert!(src.mapped_bytes().is_none());
        for (start, len) in [
            (0usize, 10usize),
            (PAGE - 3, 7),
            (PAGE * 5 + 1, PAGE * 3),
            (data.len() - 5, 100),
            (data.len() + 10, 5),
        ] {
            let w = src.window(start as u64, len);
            let b = w.bytes();
            let expect = data
                .get(start.min(data.len())..(start + len).min(data.len()))
                .unwrap();
            assert_eq!(
                b.range(start..start + len).unwrap_or(&[]),
                expect,
                "window {start}+{len}"
            );
            assert_eq!(b.file_len(), data.len() as u64);
        }
        // Read through 70+ pages: the cache doesn't grow beyond 64 pages; the second read hits.
        let _ = src.window(0, data.len());
        let (h0, m0) = src.cache_stats().unwrap();
        let _ = src.window((data.len() - PAGE) as u64, 16);
        let (h1, m1) = src.cache_stats().unwrap();
        assert_eq!((h1 - h0, m1 - m0), (1, 0));
        assert_eq!(
            &*src.read_range(PAGE as u64 - 2, PAGE as u64 + 2),
            &data[PAGE - 2..PAGE + 2]
        );
        let mut out = Vec::new();
        src.copy_range_to(10, 20, &mut out).unwrap();
        assert_eq!(out, &data[10..20]);
    }

    #[test]
    fn sniffs_content() {
        assert_eq!(sniff_content(b"{\"a\": 1}\n"), Content::Text);
        assert_eq!(
            sniff_content(&[0xEF, 0xBB, 0xBF, b'{', b'}']),
            Content::Text
        );
        assert_eq!(
            sniff_content(&[0xFF, 0xFE, b'{', 0, b'}', 0]),
            Content::Utf16Le
        );
        let le: Vec<u8> = "{\"név\": 1}"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(sniff_content(&le), Content::Utf16Le);
        let be: Vec<u8> = "{\"név\": 1}"
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect();
        assert_eq!(sniff_content(&be), Content::Utf16Be);
        let bin: Vec<u8> = (0..4096u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        assert_eq!(sniff_content(&bin), Content::Binary);
    }

    #[test]
    fn navigation_on_pread_equals_mmap() {
        use crate::index::index_slice;
        use crate::nav::Doc;
        let mut s = String::from("{\"meta\":{\"v\":1},\"items\":[");
        for i in 0..40_000 {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&format!("{{\"id\":{i},\"s\":\"x{}\"}}", "y".repeat(i % 50)));
        }
        s.push_str("]}");
        let p = tmp("nav.json", s.as_bytes());
        let cfg = crate::IndexConfig::new(Format::Json);
        let skel = index_slice(s.as_bytes(), &cfg).unwrap();
        let mm = Source::open(&p, Mode::Mmap).unwrap();
        let pr = Source::open(&p, Mode::Pread).unwrap();
        let (dm, dp) = (Doc::new(&mm, &skel, &cfg), Doc::new(&pr, &skel, &cfg));
        let top_m = dm.child(dm.root(), 0).unwrap().node_ref().unwrap();
        let top_p = dp.child(dp.root(), 0).unwrap().node_ref().unwrap();
        assert_eq!(top_m, top_p);
        let items = dm.child(top_m, 1).unwrap().node_ref().unwrap();
        for from in [0u64, 17, 20_000, 39_990] {
            assert_eq!(
                dm.children(items, from, 10),
                dp.children(items, from, 10),
                "from={from}"
            );
        }
        for off in [5u64, 1000, s.len() as u64 / 2, s.len() as u64 - 10] {
            let (a, b) = (dm.locate(off), dp.locate(off));
            assert_eq!(a, b, "locate({off})");
            assert_eq!(dm.json_path(&a), dp.json_path(&b));
        }
    }
}
