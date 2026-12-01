//! Byte view with absolute file offsets. The parser and text extraction access data through
//! this, so the same code runs on mmap (zero-copy view of the whole file) and on pread (a
//! window read from the file) — see [`ByteSource`].

use std::ops::{Bound, Range, RangeBounds};

/// A contiguous slice of the file, addressed by absolute offsets.
#[derive(Clone, Copy, Debug)]
pub struct Bytes<'a> {
    data: &'a [u8],
    base: usize,
    file_len: u64,
}

impl<'a> Bytes<'a> {
    /// The whole file (mmap / in-memory data).
    pub fn whole(data: &'a [u8]) -> Self {
        Self {
            data,
            base: 0,
            file_len: data.len() as u64,
        }
    }

    /// The `[base, base + data.len())` slice of the file.
    pub fn window(data: &'a [u8], base: u64, file_len: u64) -> Self {
        Self {
            data,
            base: usize::try_from(base).unwrap_or(usize::MAX),
            file_len,
        }
    }

    /// Byte at an absolute offset (`None` outside the view).
    #[inline(always)]
    pub fn get(&self, abs: usize) -> Option<&'a u8> {
        // Single bounds check: an offset before the view becomes huge via wrapping subtraction.
        self.data.get(abs.wrapping_sub(self.base))
    }

    /// Absolute range, clipped at the end of the view (`None` if it starts before the view).
    #[inline(always)]
    pub fn range<R: RangeBounds<usize>>(&self, r: R) -> Option<&'a [u8]> {
        let start = match r.start_bound() {
            Bound::Included(&s) => s,
            Bound::Excluded(&s) => s + 1,
            Bound::Unbounded => self.base,
        };
        let s = start.checked_sub(self.base)?;
        let e = match r.end_bound() {
            Bound::Included(&e) => e.saturating_add(1),
            Bound::Excluded(&e) => e,
            Bound::Unbounded => self.end(),
        }
        .saturating_sub(self.base)
        .min(self.data.len());
        self.data.get(s..e.max(s))
    }

    /// First absolute offset after the view.
    #[inline(always)]
    pub fn end(&self) -> usize {
        self.base + self.data.len()
    }

    pub fn base(&self) -> usize {
        self.base
    }

    pub fn file_len(&self) -> u64 {
        self.file_len
    }

    /// The end of the view is also the end of the file.
    #[inline]
    pub fn reaches_eof(&self) -> bool {
        self.end() as u64 >= self.file_len
    }

    /// Slice of the range (clipped `range`; empty if outside the view).
    pub fn slice(&self, r: Range<usize>) -> &'a [u8] {
        self.range(r).unwrap_or(&[])
    }
}

impl<'a> From<&'a [u8]> for Bytes<'a> {
    fn from(d: &'a [u8]) -> Self {
        Self::whole(d)
    }
}

impl<'a> From<&'a Vec<u8>> for Bytes<'a> {
    fn from(d: &'a Vec<u8>) -> Self {
        Self::whole(d)
    }
}

impl<'a, const N: usize> From<&'a [u8; N]> for Bytes<'a> {
    fn from(d: &'a [u8; N]) -> Self {
        Self::whole(d)
    }
}

/// A window returned by a [`ByteSource`]: borrowed (mmap) or owned (pread).
pub enum Win<'a> {
    Borrowed(Bytes<'a>),
    Owned {
        data: Vec<u8>,
        base: u64,
        file_len: u64,
    },
}

impl Win<'_> {
    pub fn bytes(&self) -> Bytes<'_> {
        match self {
            Self::Borrowed(b) => *b,
            Self::Owned {
                data,
                base,
                file_len,
            } => Bytes::window(data, *base, *file_len),
        }
    }
}

/// Byte source for navigation. `window(start, len)` returns at least the `[start, start + len)`
/// range (clipped at end of file); on mmap, the whole file without copying.
pub trait ByteSource {
    fn len(&self) -> u64;
    fn window(&self, start: u64, len: usize) -> Win<'_>;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl ByteSource for [u8] {
    fn len(&self) -> u64 {
        <[u8]>::len(self) as u64
    }
    #[inline]
    fn window(&self, _start: u64, _len: usize) -> Win<'_> {
        Win::Borrowed(Bytes::whole(self))
    }
}

impl ByteSource for Vec<u8> {
    fn len(&self) -> u64 {
        <[u8]>::len(self) as u64
    }
    fn window(&self, _start: u64, _len: usize) -> Win<'_> {
        Win::Borrowed(Bytes::whole(self))
    }
}

impl<const N: usize> ByteSource for [u8; N] {
    fn len(&self) -> u64 {
        N as u64
    }
    fn window(&self, _start: u64, _len: usize) -> Win<'_> {
        Win::Borrowed(Bytes::whole(self))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_addressing() {
        let data = b"0123456789";
        let w = Bytes::window(&data[3..7], 3, 10);
        assert_eq!(w.get(3), Some(&b'3'));
        assert_eq!(w.get(2), None);
        assert_eq!(w.get(7), None);
        assert_eq!(w.range(4..20), Some(&b"456"[..]));
        assert_eq!(w.range(1..5), None);
        assert_eq!(w.end(), 7);
        assert!(!w.reaches_eof());
        assert!(Bytes::whole(data).reaches_eof());
    }
}
