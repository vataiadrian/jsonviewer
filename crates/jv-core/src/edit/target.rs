//! Where an export may write: never onto the open document (also when another spelling of its
//! path, such as a UNC share, names it), never onto jsonviewer's own files (sidecar, journal,
//! reflink scratch), and its scratch file never replaces a file that already exists.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// Identity of an existing file: (volume, file id). `None` if it cannot be opened or the file
/// system does not report one.
#[cfg(windows)]
fn identity(path: &Path) -> Option<(u64, [u8; 16])> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let f = File::open(path).ok()?;
    let id = super::sidecar::file_id(&f);
    if id != (0, [0; 16]) {
        return Some(id);
    }
    // FileIdInfo is not served by every file system (some network shares): the older 64-bit
    // index is.
    // SAFETY: zeroed POD output struct and a valid, open handle; the call writes only into it.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    let ok = unsafe { GetFileInformationByHandle(f.as_raw_handle(), &raw mut info) };
    if ok == 0 {
        return None;
    }
    let mut id = [0u8; 16];
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if let Some(s) = id.get_mut(..8) {
        s.copy_from_slice(&index.to_le_bytes());
    }
    Some((u64::from(info.dwVolumeSerialNumber), id))
}

#[cfg(not(windows))]
fn identity(path: &Path) -> Option<(u64, [u8; 16])> {
    let f = File::open(path).ok()?;
    let id = super::sidecar::file_id(&f);
    (id != (0, [0; 16])).then_some(id)
}

/// Whether `a` and `b` name the same existing file (hard links and other spellings of the path
/// included). Falls back to comparing the canonical paths when an identity is not available.
pub fn same_file(a: &Path, b: &Path) -> bool {
    if let (Some(x), Some(y)) = (identity(a), identity(b)) {
        return x == y;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// Endings of the files jsonviewer keeps beside a document: the sidecar (and its scratch and
/// set-aside copies), the tail-shift journal, the reflink's new file, the spill of generated
/// text, the save journal and the save's replacement file.
const RESERVED: [&str; 6] = [
    ".jvedit",
    ".jvshift",
    ".jvnew",
    ".jvspill",
    ".jvjournal",
    ".jvsave",
];

/// Whether `path` is (or would be) one of jsonviewer's own files: writing there destroys pending
/// modifications, a journal or an interrupted commit.
pub fn is_reserved(path: &Path) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    let name = name.to_string_lossy().to_lowercase();
    RESERVED.iter().any(|r| {
        name.ends_with(r) || {
            let mut mid = (*r).to_owned();
            mid.push('.');
            name.contains(&mid)
        }
    })
}

/// Why `target` cannot receive an export of `source` (`None`: it can).
pub fn export_refusal(source: &Path, target: &Path) -> Option<String> {
    if is_reserved(target) {
        return Some(format!(
            "{} is one of jsonviewer's own files (sidecar, journal) — choose another name",
            target.display()
        ));
    }
    if same_file(source, target) {
        return Some("you cannot export onto the open file — choose another name".into());
    }
    if is_stream(target) {
        return Some(format!(
            "{} names an alternate data stream (a ':' in the file name) — choose a plain file name",
            target.display()
        ));
    }
    None
}

/// `name.json:stream` on Windows writes into a hidden NTFS stream of `name.json` — of the open
/// file itself, if that is the name — instead of a file of its own.
fn is_stream(target: &Path) -> bool {
    cfg!(windows)
        && target
            .file_name()
            .is_some_and(|n| n.to_string_lossy().contains(':'))
}

/// Creates the scratch file of a write to `target` beside it: `name.ext.tmp`, or
/// `name.ext.N.tmp` if that already exists. Never opens an existing file, so the scratch file
/// can always be removed on failure without touching anything that was there before.
pub fn create_scratch(target: &Path) -> io::Result<(PathBuf, File)> {
    let ext = target.extension().map(|e| e.to_string_lossy().into_owned());
    for n in 0..1000u32 {
        let mut tmp = target.to_path_buf();
        let suffix = if n == 0 {
            "tmp".to_owned()
        } else {
            format!("{n}.tmp")
        };
        tmp.set_extension(match &ext {
            Some(e) => format!("{e}.{suffix}"),
            None => suffix,
        });
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(f) => return Ok((tmp, f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("no free scratch name beside {}", target.display()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = crate::scratch::root().join(format!("jv_target_{}_{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn reserved_names_are_refused() {
        for n in [
            "a.json.jvedit",
            "A.JSON.JVEDIT",
            "a.json.jvedit.bak",
            "a.json.jvedit.tmp",
            "a.json.jvshift",
            "a.json.jvnew",
        ] {
            assert!(is_reserved(Path::new(n)), "{n}");
        }
        for n in ["a.json", "a.jvedited.json", "jvedit", "a.json.tmp"] {
            assert!(!is_reserved(Path::new(n)), "{n}");
        }
    }

    #[test]
    fn alternate_data_streams_are_refused_on_windows() {
        let d = dir("ads");
        let a = d.join("a.json");
        std::fs::write(&a, b"[1]").unwrap();
        let stream = d.join("a.json:x");
        assert_eq!(export_refusal(&a, &stream).is_some(), cfg!(windows));
        assert_eq!(
            export_refusal(&a, &d.join("b.json:x")).is_some(),
            cfg!(windows)
        );
        assert!(export_refusal(&a, &d.join("b.json")).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn same_file_sees_through_spellings_and_links() {
        let d = dir("same");
        let a = d.join("a.json");
        std::fs::write(&a, b"[1]").unwrap();
        let dotted = d.join(".").join("a.json");
        assert!(same_file(&a, &dotted));
        let link = d.join("link.json");
        std::fs::hard_link(&a, &link).unwrap();
        assert!(same_file(&a, &link));
        let b = d.join("b.json");
        std::fs::write(&b, b"[1]").unwrap();
        assert!(!same_file(&a, &b));
        assert!(!same_file(&a, &d.join("missing.json")));
        assert!(export_refusal(&a, &link).is_some());
        assert!(export_refusal(&a, &d.join("a.json.jvedit")).is_some());
        assert!(export_refusal(&a, &b).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// QA: the open file was `data.json.tmp` and the export went to `data.json` — the scratch file
    /// of the export must not be the open file.
    #[test]
    fn scratch_never_reuses_an_existing_file() {
        let d = dir("scratch");
        let target = d.join("data.json");
        let src = d.join("data.json.tmp");
        std::fs::write(&src, b"[1,2,3]").unwrap();
        let (tmp, f) = create_scratch(&target).unwrap();
        drop(f);
        assert_ne!(tmp, src);
        assert_eq!(tmp, d.join("data.json.1.tmp"));
        assert_eq!(std::fs::read(&src).unwrap(), b"[1,2,3]");
        let (tmp2, _f) = create_scratch(&target).unwrap();
        assert_eq!(tmp2, d.join("data.json.2.tmp"));
        let (bare, _g) = create_scratch(&d.join("noext")).unwrap();
        assert_eq!(bare, d.join("noext.tmp"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
