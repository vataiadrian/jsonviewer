//! Bájtnézet abszolút fájl-offsetekkel. A parser és a szövegkiolvasás ezen keresztül éri el az
//! adatot, így ugyanaz a kód fut mmap-en (a teljes fájl zero-copy nézete) és pread-en (a fájl
//! egy beolvasott ablaka) — lásd [`ByteSource`].

use std::ops::{Bound, Range, RangeBounds};

/// A fájl egy összefüggő szelete, abszolút offsetekkel címezve.
#[derive(Clone, Copy, Debug)]
pub struct Bytes<'a> {
    data: &'a [u8],
    base: usize,
    file_len: u64,
}

impl<'a> Bytes<'a> {
    /// A teljes fájl (mmap / memóriában lévő adat).
    pub fn whole(data: &'a [u8]) -> Self {
        Self {
            data,
            base: 0,
            file_len: data.len() as u64,
        }
    }

    /// A fájl `[base, base + data.len())` szelete.
    pub fn window(data: &'a [u8], base: u64, file_len: u64) -> Self {
        Self {
            data,
            base: usize::try_from(base).unwrap_or(usize::MAX),
            file_len,
        }
    }

    /// Abszolút offseten lévő bájt (a nézeten kívül `None`).
    #[inline(always)]
    pub fn get(&self, abs: usize) -> Option<&'a u8> {
        // Egyetlen határellenőrzés: a nézet előtti offset a wrapping kivonással óriási lesz.
        self.data.get(abs.wrapping_sub(self.base))
    }

    /// Abszolút tartomány; a nézet végén levágva (a nézet elé eső kezdetnél `None`).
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

    /// A nézet utáni első abszolút offset.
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

    /// A nézet vége egyben a fájl vége is.
    #[inline]
    pub fn reaches_eof(&self) -> bool {
        self.end() as u64 >= self.file_len
    }

    /// Szelet a tartományból (`range` levágott változata, üres, ha kívül esik).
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

/// Egy [`ByteSource`] által adott ablak: kölcsönzött (mmap) vagy saját (pread).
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

/// Bájtforrás a navigációhoz. A `window(start, len)` legalább a `[start, start + len)`
/// tartományt adja (a fájl végén levágva); mmap-en a teljes fájlt, másolás nélkül.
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
