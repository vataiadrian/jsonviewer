//! E3, C osztály gyorsút: **reflink-splice** ott, ahol a fájlrendszer tud blokk-klónt
//! (Windows: ReFS / Dev Drive, `FSCTL_DUPLICATE_EXTENTS_TO_FILE`). A képességet futásidőben,
//! egy egyklaszteres próbával döntjük el — a fájlrendszer neve alapján nem.
//!
//! Recept (EDITING-RESEARCH 1. irány): új fájl ugyanabban a könyvtárban; a változatlan,
//! klaszterhatárra eső szakaszok klónok (metaadat), a változott szakaszok köré igazított „híd”
//! fizikailag íródik, és a híd végére annyi whitespace kerül, hogy a következő klón célja is
//! klaszterhatárra essen; flush → atomi átnevezés a régire. Az átnevezés előtti összeomlás az
//! eredetit érintetlenül hagyja.
//!
//! Linux (XFS / Btrfs `FICLONERANGE`) és macOS nincs megvalósítva: ott a próba `None`, és a
//! farok-eltolás fut.

use super::pieces::Anchor;
use super::view::EditedSource;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// Blokk-klónozó: `src[src_off..+len)` → `dst[dst_off..)`.
pub trait Cloner {
    fn clone_range(
        &self,
        src: &File,
        dst: &File,
        src_off: u64,
        dst_off: u64,
        len: u64,
    ) -> io::Result<()>;
}

/// Szimulált klónozó (tesztekhez): fizikai másolás, de ellenőrzi a klaszter-igazítást.
pub struct CopyCloner {
    pub cluster: u64,
}

fn read_exact_at(f: &File, buf: &mut [u8], off: u64) -> io::Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        let Some(dst) = buf.get_mut(filled..) else {
            break;
        };
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_read(f, dst, off + filled as u64)?;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::read_at(f, dst, off + filled as u64)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "rövid olvasás",
            ));
        }
        filled += n;
    }
    Ok(())
}

fn write_all_at(f: &File, mut buf: &[u8], mut off: u64) -> io::Result<()> {
    while !buf.is_empty() {
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_write(f, buf, off)?;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::write_at(f, buf, off)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "nem sikerült írni",
            ));
        }
        buf = buf.get(n..).unwrap_or(&[]);
        off += n as u64;
    }
    Ok(())
}

fn copy_range(src: &File, dst: &File, src_off: u64, dst_off: u64, len: u64) -> io::Result<()> {
    const STEP: u64 = 8 * 1024 * 1024;
    let mut done = 0;
    while done < len {
        let n = STEP.min(len - done);
        let mut buf = vec![0u8; usize::try_from(n).unwrap_or(0)];
        read_exact_at(src, &mut buf, src_off + done)?;
        write_all_at(dst, &buf, dst_off + done)?;
        done += n;
    }
    Ok(())
}

impl Cloner for CopyCloner {
    fn clone_range(
        &self,
        src: &File,
        dst: &File,
        src_off: u64,
        dst_off: u64,
        len: u64,
    ) -> io::Result<()> {
        let b = self.cluster;
        if !src_off.is_multiple_of(b) || !dst_off.is_multiple_of(b) || !len.is_multiple_of(b) {
            return Err(io::Error::other(format!(
                "nem klaszterhatáros klón: {src_off} → {dst_off}, {len} B (klaszter {b})"
            )));
        }
        copy_range(src, dst, src_off, dst_off, len)
    }
}

/// Valódi blokk-klón (ReFS / Dev Drive). Hívásonként < 4 GiB (a dokumentált korlát).
#[cfg(windows)]
pub struct BlockClone;

#[cfg(windows)]
impl Cloner for BlockClone {
    fn clone_range(
        &self,
        src: &File,
        dst: &File,
        src_off: u64,
        dst_off: u64,
        len: u64,
    ) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::IO::DeviceIoControl;
        use windows_sys::Win32::System::Ioctl::{
            DUPLICATE_EXTENTS_DATA, FSCTL_DUPLICATE_EXTENTS_TO_FILE,
        };
        const MAX: u64 = 1 << 31; // 2 GiB hívásonként (< 4 GiB, klaszter-többszörös)
        let mut done = 0;
        while done < len {
            let n = MAX.min(len - done);
            let d = DUPLICATE_EXTENTS_DATA {
                FileHandle: src.as_raw_handle(),
                SourceFileOffset: i64::try_from(src_off + done).unwrap_or(i64::MAX),
                TargetFileOffset: i64::try_from(dst_off + done).unwrap_or(i64::MAX),
                ByteCount: i64::try_from(n).unwrap_or(i64::MAX),
            };
            let mut ret = 0u32;
            // SAFETY: érvényes, nyitott handle-ök; a bemeneti struktúra mérete helyes, kimenet nincs.
            let ok = unsafe {
                DeviceIoControl(
                    dst.as_raw_handle(),
                    FSCTL_DUPLICATE_EXTENTS_TO_FILE,
                    (&raw const d).cast(),
                    std::mem::size_of::<DUPLICATE_EXTENTS_DATA>() as u32,
                    std::ptr::null_mut(),
                    0,
                    &mut ret,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            done += n;
        }
        Ok(())
    }
}

/// A kötet klasztermérete.
#[cfg(windows)]
fn cluster_of(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceW, GetVolumePathNameW};
    let abs = std::fs::canonicalize(dir).ok()?;
    let wide: Vec<u16> = abs.as_os_str().encode_wide().chain([0]).collect();
    let mut root = [0u16; 512];
    // SAFETY: nullával lezárt bemenet, a kimeneti puffer hossza helyesen megadva.
    if unsafe { GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
        return None;
    }
    let (mut spc, mut bps, mut free, mut total) = (0u32, 0u32, 0u32, 0u32);
    // SAFETY: nullával lezárt gyökér-útvonal, négy írható u32 kimenet.
    let ok = unsafe { GetDiskFreeSpaceW(root.as_ptr(), &mut spc, &mut bps, &mut free, &mut total) };
    (ok != 0).then_some(u64::from(spc) * u64::from(bps))
}

/// Képesség-próba: egy klaszter klónozása két ideiglenes fájl között a megadott könyvtárban.
/// `Some(klaszterméret)`, ha a blokk-klón működik (és bájtra helyes).
#[cfg(windows)]
pub fn probe(dir: &Path) -> Option<u64> {
    let b = cluster_of(dir)?;
    let tag = std::process::id();
    let (ps, pd) = (
        dir.join(format!(".jvprobe-{tag}.a")),
        dir.join(format!(".jvprobe-{tag}.b")),
    );
    let result = (|| -> io::Result<bool> {
        let src = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&ps)?;
        let data: Vec<u8> = (0..b).map(|i| (i % 251) as u8).collect();
        write_all_at(&src, &data, 0)?;
        src.sync_all()?;
        let dst = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&pd)?;
        dst.set_len(2 * b)?;
        if BlockClone.clone_range(&src, &dst, 0, b, b).is_err() {
            return Ok(false);
        }
        let mut back = vec![0u8; usize::try_from(b).unwrap_or(0)];
        read_exact_at(&dst, &mut back, b)?;
        Ok(back == data)
    })();
    let _ = std::fs::remove_file(&ps);
    let _ = std::fs::remove_file(&pd);
    matches!(result, Ok(true)).then_some(b)
}

#[cfg(not(windows))]
pub fn probe(_: &Path) -> Option<u64> {
    None
}

/// Az új fájl helye (ugyanabban a könyvtárban — a klón csak azonos köteten működik).
pub fn new_path(base: &Path) -> PathBuf {
    let mut s = base.as_os_str().to_owned();
    s.push(".jvnew");
    PathBuf::from(s)
}

/// Egy összevont híd: régi `[a0, s1)` ↔ logikai `[l0, l1)`, kitöltés `pad` bájt a `pad_at`
/// logikai pozíciónál.
struct Bridge {
    a0: u64,
    s1: u64,
    l0: u64,
    l1: u64,
    pad_at: u64,
    pad: u64,
}

/// Statisztika.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpliceStats {
    pub new_len: u64,
    /// Fizikailag írt bájtok (hidak + a farok utolsó, nem teljes klasztere).
    pub written: u64,
    /// Klónozott (metaadat) bájtok.
    pub cloned: u64,
    /// A klaszter-igazításhoz beszúrt whitespace.
    pub padding: u64,
}

/// Az új fájl felépítése: klónok + hidak. Az `out`-ot létrehozza / felülírja; az eredetihez
/// nem nyúl. A logikai tartalom értéke egyezik a dokumentuméval (csak whitespace kerül bele).
pub fn splice(
    src: &EditedSource,
    base: &Path,
    out: &Path,
    cluster: u64,
    cloner: &dyn Cloner,
) -> io::Result<SpliceStats> {
    let b = cluster.max(1);
    let old_len = src.map.pieces.base_len();
    let pieces = &src.map.pieces;
    // Hidak a szakaszok köré, klaszterhatárra igazítva, átfedésnél összevonva — előbb régi
    // koordinátákban (tranzitív összevonás), a logikai határok csak utána (az összevont híd
    // széle biztosan élő eredeti bájt).
    struct Raw {
        a0: u64,
        a: u64,
        ls: u64,
        s1: u64,
        sb: u64,
        le: u64,
    }
    let mut raw: Vec<Raw> = Vec::new();
    for (ls, le, a, sb) in super::inplace::spans(src) {
        let a0 = a / b * b;
        let s1 = sb.div_ceil(b).saturating_mul(b).min(old_len);
        match raw.last_mut() {
            Some(last) if a0 <= last.s1 => {
                last.s1 = last.s1.max(s1);
                last.sb = sb;
                last.le = le;
            }
            _ => raw.push(Raw {
                a0,
                a,
                ls,
                s1,
                sb,
                le,
            }),
        }
    }
    let mut bridges: Vec<Bridge> = Vec::with_capacity(raw.len());
    for r in raw {
        let edge = |o: u64, what: &str| {
            pieces
                .logical(Anchor::Orig(o))
                .ok_or_else(|| io::Error::other(format!("a híd {what} nem élő eredeti bájt ({o})")))
        };
        let l0 = if r.a0 < r.a {
            edge(r.a0, "eleje")?
        } else {
            r.ls
        };
        let l1 = if r.s1 >= old_len {
            src.len()
        } else if r.s1 > r.sb {
            edge(r.s1, "vége")?
        } else {
            r.le
        };
        let pad = if r.s1 < old_len {
            (b - (l1 - l0) % b) % b
        } else {
            0
        };
        bridges.push(Bridge {
            a0: r.a0,
            s1: r.s1,
            l0,
            l1,
            pad_at: r.le,
            pad,
        });
    }
    let f = File::open(base)?;
    let dst = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(out)?;
    let mut st = SpliceStats::default();
    let (mut cur_old, mut cur_new) = (0u64, 0u64);
    let new_len = bridges.iter().fold(old_len, |n, br| {
        n + (br.l1 - br.l0) + br.pad - (br.s1 - br.a0)
    });
    dst.set_len(new_len)?;
    for br in &bridges {
        if br.a0 > cur_old {
            cloner.clone_range(&f, &dst, cur_old, cur_new, br.a0 - cur_old)?;
            st.cloned += br.a0 - cur_old;
            cur_new += br.a0 - cur_old;
        }
        let mut bytes = src.read_range(br.l0, br.pad_at).into_owned();
        bytes.resize(bytes.len() + usize::try_from(br.pad).unwrap_or(0), b' ');
        bytes.extend_from_slice(&src.read_range(br.pad_at, br.l1));
        write_all_at(&dst, &bytes, cur_new)?;
        st.written += bytes.len() as u64;
        st.padding += br.pad;
        cur_new += bytes.len() as u64;
        cur_old = br.s1;
    }
    if cur_old < old_len {
        let tail = old_len - cur_old;
        let aligned = tail / b * b;
        if aligned > 0 {
            cloner.clone_range(&f, &dst, cur_old, cur_new, aligned)?;
            st.cloned += aligned;
        }
        // Az utolsó, nem teljes klaszter fizikailag (a klón csak teljes klasztert visz).
        if tail > aligned {
            copy_range(
                &f,
                &dst,
                cur_old + aligned,
                cur_new + aligned,
                tail - aligned,
            )?;
            st.written += tail - aligned;
        }
    }
    dst.sync_all()?;
    st.new_len = new_len;
    Ok(st)
}

/// A kész `.jvnew` beiktatása. A hívó ELŐTTE elenged minden handle-t / leképezést a .json-ra.
/// Sorrend: `Replace` rekord a sidecarba (flush — ez a commit-pont) → atomi átnevezés a régire →
/// a sidecar törlése. A commit-pont előtti összeomlás után az eredeti érintetlen (a `.jvnew`
/// eldobható), utána a [`recover`] előregörget. `fail_after_log`: teszt-összeomlás a commit-pont
/// után, az átnevezés előtt.
pub fn install(base: &Path, side: &Path, new_len: u64, fail_after_log: bool) -> io::Result<()> {
    let out = new_path(base);
    if std::fs::metadata(&out)?.len() != new_len {
        return Err(io::Error::other("a .jvnew mérete nem a vártnak megfelelő"));
    }
    let loaded =
        super::sidecar::read(side)?.ok_or_else(|| io::Error::other("a sidecar hiányzik"))?;
    let add: u64 = loaded
        .records
        .iter()
        .map(|r| match r {
            super::sidecar::Record::Add { bytes, .. } => bytes.len() as u64,
            _ => 0,
        })
        .sum();
    let mut w = super::sidecar::SidecarWriter::resume(side, loaded.valid_end, add)?;
    w.log_replace(new_len)?;
    drop(w);
    if fail_after_log {
        return Err(io::Error::other("teszt: összeomlás a commit-pont után"));
    }
    roll_forward(base, side, new_len)
}

fn roll_forward(base: &Path, side: &Path, new_len: u64) -> io::Result<()> {
    let out = new_path(base);
    if out.is_file() {
        if std::fs::metadata(&out)?.len() != new_len {
            return Err(io::Error::other("a .jvnew csonka — nem iktatható be"));
        }
        super::shift::retry_busy(|| std::fs::rename(&out, base))?;
    }
    match std::fs::remove_file(side) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Megnyitás előtti helyreállítás: ha a sidecar utolsó rekordja `Replace`, a csere előregördül
/// (`Ok(true)`); egyébként egy ottmaradt `.jvnew` törlődik (`Ok(false)`).
pub fn recover(base: &Path, side: &Path) -> io::Result<bool> {
    let replace = match super::sidecar::read(side) {
        Ok(Some(l)) => l.records.iter().rev().find_map(|r| match r {
            super::sidecar::Record::Replace(n) => Some(*n),
            _ => None,
        }),
        _ => None,
    };
    match replace {
        Some(n) => roll_forward(base, side, n).map(|()| true),
        None => {
            let out = new_path(base);
            if out.is_file() {
                std::fs::remove_file(out)?;
            }
            Ok(false)
        }
    }
}
