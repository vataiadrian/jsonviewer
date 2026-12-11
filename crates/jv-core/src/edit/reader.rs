//! Sequential reader over the logical document (search, export, pipe) and the materializing
//! export (`.tmp` → fsync → rename). Opens its own file handle and snapshots the piece list and
//! the add buffer, so the UI can keep editing meanwhile.

use super::pieces::{Buf, Piece};
use super::view::EditedSource;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub struct PieceReader {
    file: File,
    /// The spill file, for `Buf::Spill` pieces.
    spill: Option<File>,
    pieces: Vec<Piece>,
    add: Arc<Vec<u8>>,
    idx: usize,
    off: u64,
    total: u64,
}

impl EditedSource {
    /// Reader over the logical content (`path` is the base file).
    pub fn reader(&self, path: &Path) -> io::Result<PieceReader> {
        Ok(PieceReader {
            file: File::open(path)?,
            spill: self.spill_path().map(File::open).transpose()?,
            pieces: self.map.pieces.pieces().to_vec(),
            add: Arc::new(self.map.add.clone()),
            idx: 0,
            off: 0,
            total: self.len(),
        })
    }
}

impl EditedSource {
    /// Snapshot of the logical range `[a, b)` for a reader in another process: the pieces
    /// covering it (logical position 0 = `a`), add-buffer bytes copied and rebased into the
    /// returned buffer. Only the add bytes inside the range travel; `Buf::Spill` pieces stay as
    /// they are (the reader opens [`EditedSource::spill_path`]).
    pub fn snapshot(&self, a: u64, b: u64) -> (Vec<Piece>, Vec<u8>) {
        let mut out = Vec::new();
        let mut add = Vec::new();
        let mut pos = 0u64;
        for p in self.map.pieces.pieces() {
            let (s, e) = (pos.max(a), (pos + p.len).min(b));
            if s < e {
                let skip = s - pos;
                let len = e - s;
                match p.buf {
                    Buf::Orig => out.push(Piece {
                        buf: Buf::Orig,
                        start: p.start + skip,
                        len,
                    }),
                    Buf::Add => {
                        let from = usize::try_from(p.start + skip).unwrap_or(usize::MAX);
                        let to = from.saturating_add(usize::try_from(len).unwrap_or(usize::MAX));
                        out.push(Piece {
                            buf: Buf::Add,
                            start: add.len() as u64,
                            len,
                        });
                        add.extend_from_slice(self.map.add.get(from..to).unwrap_or(&[]));
                    }
                    Buf::Spill => out.push(Piece {
                        buf: Buf::Spill,
                        start: p.start + skip,
                        len,
                    }),
                }
            }
            pos += p.len;
            if pos >= b {
                break;
            }
        }
        (out, add)
    }
}

impl PieceReader {
    /// Reader over a snapshot (see [`EditedSource::snapshot`]); `file` is the base file.
    pub fn from_parts(file: File, pieces: Vec<Piece>, add: Vec<u8>) -> Self {
        let total = pieces.iter().map(|p| p.len).sum();
        Self {
            file,
            spill: None,
            pieces,
            add: Arc::new(add),
            idx: 0,
            off: 0,
            total,
        }
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    /// The spill file the snapshot's `Buf::Spill` pieces read from.
    pub fn with_spill(mut self, spill: Option<File>) -> Self {
        self.spill = spill;
        self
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

impl Read for PieceReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let Some(p) = self.pieces.get(self.idx).copied() else {
                return Ok(0);
            };
            if self.off >= p.len {
                self.idx += 1;
                self.off = 0;
                continue;
            }
            let want = usize::try_from(p.len - self.off)
                .unwrap_or(usize::MAX)
                .min(buf.len());
            let Some(dst) = buf.get_mut(..want) else {
                return Ok(0);
            };
            let n = match p.buf {
                Buf::Add => {
                    let s = usize::try_from(p.start + self.off).unwrap_or(usize::MAX);
                    let src = self.add.get(s..s + want).unwrap_or(&[]);
                    dst.get_mut(..src.len()).map_or(0, |d| {
                        d.copy_from_slice(src);
                        src.len()
                    })
                }
                Buf::Orig => read_at(&self.file, dst, p.start + self.off)?,
                Buf::Spill => match &self.spill {
                    Some(f) => read_at(f, dst, p.start + self.off)?,
                    None => return Err(io::Error::other("the spill file is not open")),
                },
            };
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the base file is shorter than expected (did it change in the meantime?)",
                ));
            }
            self.off += n as u64;
            return Ok(n);
        }
    }
}

/// Materialize: `reader` → a new scratch file beside `out` → fsync → atomic replace of `out`. `progress(written)`.
/// The scratch file is deleted on cancel / error; `out` is replaced only after full success.
pub fn export(
    mut reader: impl Read,
    out: &Path,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64),
) -> io::Result<u64> {
    // A fresh scratch file: an existing `out.tmp` may be the very file being read.
    let (tmp, file) = super::target::create_scratch(out)?;
    let res = (|| {
        let mut f = io::BufWriter::with_capacity(4 << 20, file);
        let mut buf = vec![0u8; 4 << 20];
        let mut done = 0u64;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            f.write_all(buf.get(..n).unwrap_or(&[]))?;
            done += n as u64;
            progress(done);
        }
        let f = f.into_inner().map_err(|e| e.into_error())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, out)?;
        Ok(done)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Write to an arbitrary writer (stdout pipe).
pub fn pipe(mut reader: impl Read, w: &mut impl Write) -> io::Result<u64> {
    let n = io::copy(&mut reader, w)?;
    w.flush()?;
    Ok(n)
}
