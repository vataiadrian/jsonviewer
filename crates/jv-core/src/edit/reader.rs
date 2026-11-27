//! Szekvenciális olvasó a logikai dokumentumra (keresés, export, pipe) és a materializáló
//! export (`.tmp` → fsync → rename). Saját fájl-handle-t nyit, a darablistáról és az add
//! bufferről pillanatképet tart — a UI közben tovább szerkeszthet.

use super::pieces::{Buf, Piece};
use super::view::EditedSource;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub struct PieceReader {
    file: File,
    pieces: Vec<Piece>,
    add: Arc<Vec<u8>>,
    idx: usize,
    off: u64,
    total: u64,
}

impl EditedSource {
    /// Olvasó a logikai tartalomra (a `path` az alapfájl).
    pub fn reader(&self, path: &Path) -> io::Result<PieceReader> {
        Ok(PieceReader {
            file: File::open(path)?,
            pieces: self.map.pieces.pieces().to_vec(),
            add: Arc::new(self.map.add.clone()),
            idx: 0,
            off: 0,
            total: self.len(),
        })
    }
}

impl PieceReader {
    pub fn total(&self) -> u64 {
        self.total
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
            };
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "az alapfájl rövidebb a vártnál (közben megváltozott?)",
                ));
            }
            self.off += n as u64;
            return Ok(n);
        }
    }
}

/// Materializálás: `reader` → `out.tmp` → fsync → atomi csere `out`-ra. `progress(kiírt)`.
/// A `.tmp` megszakításkor / hibánál törlődik; az `out` csak teljes siker után cserélődik.
pub fn export(
    mut reader: impl Read,
    out: &Path,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64),
) -> io::Result<u64> {
    let mut tmp: PathBuf = out.as_os_str().to_owned().into();
    tmp.set_extension(match out.extension() {
        Some(e) => format!("{}.tmp", e.to_string_lossy()),
        None => "tmp".into(),
    });
    let res = (|| {
        let mut f = io::BufWriter::with_capacity(4 << 20, File::create(&tmp)?);
        let mut buf = vec![0u8; 4 << 20];
        let mut done = 0u64;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "megszakítva"));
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

/// Kiírás egy tetszőleges íróra (stdout-pipe).
pub fn pipe(mut reader: impl Read, w: &mut impl Write) -> io::Result<u64> {
    let n = io::copy(&mut reader, w)?;
    w.flush()?;
    Ok(n)
}
