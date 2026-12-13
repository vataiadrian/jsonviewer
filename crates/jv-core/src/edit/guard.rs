//! `BaseGuard`: a handle on the base file without `FILE_SHARE_WRITE`, held while the sidecar
//! has pending changes (ARCHITECTURE.md §10.5). On Windows no other program can open the .json for
//! writing meanwhile (error 32); our own read handles (indexer, search, pread, mmap) remain
//! compatible. Unix has no mandatory lock: there the jv-watch fingerprint mismatch reports it.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

#[cfg(windows)]
const ERROR_SHARING_VIOLATION: i32 = 32;

#[derive(Debug)]
pub enum GuardError {
    /// Another program holds the file open for writing (or without sharing).
    Busy,
    Io(io::Error),
}

impl std::fmt::Display for GuardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => write!(
                f,
                "another program has the file open for writing — the changes stay in the sidecar"
            ),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

pub struct BaseGuard {
    file: File,
}

/// Read access ONLY, sharing `FILE_SHARE_READ | FILE_SHARE_DELETE`. Write access is deliberately
/// NOT requested: next to a write handle every foreign reader that only allows read sharing
/// (e.g. .NET `File.ReadAllText`) would fail too; the lock exists to keep out foreign WRITERS.
/// (E2 in-place writes open their own short-lived write handle by temporarily releasing the
/// guard.)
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
    /// Acquire the lock; `Busy` if another program holds the file open for writing.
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

// The sharing rules are Windows-specific (Unix has no mandatory lock).
#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn foreign_writer_is_blocked_while_readers_work() {
        let p = crate::scratch::root().join(format!("jv-guard-{}.json", std::process::id()));
        std::fs::write(&p, b"{\"a\":1}").unwrap();
        let g = BaseGuard::acquire(&p).unwrap();
        // Our own reader (Source, indexer): works.
        assert!(File::open(&p).is_ok());
        // A foreign reader requesting read-only sharing (e.g. .NET File.ReadAllText) also works.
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
        // Foreign writer: sharing violation (error 32).
        let e = OpenOptions::new().write(true).open(&p).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(32));
        // If someone else already holds it for writing, the guard reports `Busy`.
        drop(g);
        let w = OpenOptions::new().write(true).open(&p).unwrap();
        assert!(matches!(BaseGuard::acquire(&p), Err(GuardError::Busy)));
        drop(w);
        // After release the writer can open it again.
        assert!(BaseGuard::acquire(&p).is_ok());
        let _ = std::fs::remove_file(&p);
    }
}
