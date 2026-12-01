//! `BaseGuard`: az alapfájl `FILE_SHARE_WRITE` nélküli handle-je, amíg a sidecarban függő
//! módosítás van (EDITING-PLAN §5). Windowson más program addig nem nyithatja írásra a .json-t
//! (32-es hiba); a saját olvasó handle-jeink (indexelő, kereső, pread, mmap) kompatibilisek.
//! Unixon nincs kötelező zár: ott a jv-watch ujjlenyomat-eltérése jelez.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

#[cfg(windows)]
const ERROR_SHARING_VIOLATION: i32 = 32;

#[derive(Debug)]
pub enum GuardError {
    /// Más program írásra (vagy megosztás nélkül) nyitva tartja a fájlt.
    Busy,
    Io(io::Error),
}

impl std::fmt::Display for GuardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => write!(
                f,
                "más program írásra nyitva tartja a fájlt — a módosítások a sidecarban maradnak"
            ),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

pub struct BaseGuard {
    file: File,
}

/// CSAK olvasási jog, `FILE_SHARE_READ | FILE_SHARE_DELETE` megosztás. Írási jogot szándékosan
/// NEM kérünk: egy író handle mellett minden olyan idegen olvasó is elbukna, amely csak olvasási
/// megosztást enged (pl. .NET `File.ReadAllText`) — a zár célja az idegen ÍRÓK kizárása. (Az E2
/// helyben írása a saját, rövid életű író handle-jét a guard ideiglenes elengedésével nyitja.)
#[cfg(windows)]
fn options() -> OpenOptions {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 0x1;
    const FILE_SHARE_DELETE: u32 = 0x4;
    let mut o = OpenOptions::new();
    o.read(true).share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
    o
}

#[cfg(not(windows))]
fn options() -> OpenOptions {
    let mut o = OpenOptions::new();
    o.read(true);
    o
}

fn busy(e: &io::Error) -> bool {
    #[cfg(windows)]
    {
        e.raw_os_error() == Some(ERROR_SHARING_VIOLATION)
    }
    #[cfg(not(windows))]
    {
        let _ = e;
        false
    }
}

impl BaseGuard {
    /// A zár megszerzése; ha más program írásra tartja a fájlt, `Busy`.
    pub fn acquire(path: &Path) -> Result<Self, GuardError> {
        match options().open(path) {
            Ok(file) => Ok(Self { file }),
            Err(e) if busy(&e) => Err(GuardError::Busy),
            Err(e) => Err(GuardError::Io(e)),
        }
    }

    pub fn file(&self) -> &File {
        &self.file
    }
}

// A megosztási szabályok Windows-specifikusak (Unixon nincs kötelező zár).
#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn foreign_writer_is_blocked_while_readers_work() {
        let p = std::env::temp_dir().join(format!("jv-guard-{}.json", std::process::id()));
        std::fs::write(&p, b"{\"a\":1}").unwrap();
        let g = BaseGuard::acquire(&p).unwrap();
        // Saját olvasó (Source, indexelő): működik.
        assert!(File::open(&p).is_ok());
        // Csak olvasási megosztást kérő idegen olvasó (pl. .NET File.ReadAllText) is működik.
        {
            use std::os::windows::fs::OpenOptionsExt;
            assert!(
                OpenOptions::new()
                    .read(true)
                    .share_mode(0x1)
                    .open(&p)
                    .is_ok()
            );
        }
        // Idegen író: 32-es megosztási hiba.
        let e = OpenOptions::new().write(true).open(&p).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(32));
        // Ha már más tartja írásra, a guard „Busy”.
        drop(g);
        let w = OpenOptions::new().write(true).open(&p).unwrap();
        assert!(matches!(BaseGuard::acquire(&p), Err(GuardError::Busy)));
        drop(w);
        // Elengedés után az író újra megnyithatja.
        assert!(BaseGuard::acquire(&p).is_ok());
        let _ = std::fs::remove_file(&p);
    }
}
