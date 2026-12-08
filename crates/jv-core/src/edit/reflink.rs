//! E3, class C fast path: **reflink splice** where the filesystem supports block cloning
//! (Windows: ReFS / Dev Drive, `FSCTL_DUPLICATE_EXTENTS_TO_FILE`; Linux: XFS / Btrfs / bcachefs /
//! OCFS2 …, `FICLONERANGE`). The capability is decided at runtime by a single-cluster probe, not
//! by the filesystem name.
//!
//! Recipe (EDITING-RESEARCH direction 1): a new file in the same directory; unchanged,
//! cluster-aligned ranges are clones (metadata only), a cluster-aligned "bridge" around the
//! changed ranges is written physically, and each bridge ends with enough whitespace that the
//! next clone's target is cluster-aligned too; flush → atomic rename over the original. A crash
//! before the rename leaves the original untouched.
//!
//! macOS (APFS) is not implemented (it has no range clone, only whole-file `clonefile`): there
//! the probe returns `None` and the tail shift runs — as on any filesystem without cloning
//! (ext4, NTFS, tmpfs …).

use super::pieces::Anchor;
use super::view::EditedSource;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// Block cloner: `src[src_off..+len)` → `dst[dst_off..)`.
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

/// Simulated cloner (for tests): copies physically but checks cluster alignment.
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
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short read"));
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
            return Err(io::Error::new(io::ErrorKind::WriteZero, "write failed"));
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
                "clone not on a cluster boundary: {src_off} → {dst_off}, {len} B (cluster {b})"
            )));
        }
        copy_range(src, dst, src_off, dst_off, len)
    }
}

/// Real block clone of the platform (Windows: ReFS / Dev Drive; Linux: `FICLONERANGE`).
#[cfg(any(windows, target_os = "linux"))]
pub struct BlockClone;

/// Windows: each call < 4 GiB (the documented limit).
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
        const MAX: u64 = 1 << 31; // 2 GiB per call (< 4 GiB, a multiple of the cluster size)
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
            // SAFETY: valid, open handles; the input struct size is correct, no output.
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

/// Real block clone (Linux `FICLONERANGE`: XFS with reflink, Btrfs, bcachefs, OCFS2 …).
/// Offsets and lengths must be multiples of the filesystem block size (the splice guarantees it;
/// the unaligned last piece is copied). Chunked like the Windows path to keep each call short.
#[cfg(target_os = "linux")]
impl Cloner for BlockClone {
    fn clone_range(
        &self,
        src: &File,
        dst: &File,
        src_off: u64,
        dst_off: u64,
        len: u64,
    ) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        const MAX: u64 = 1 << 31; // 2 GiB per call (a multiple of any block size)
        let mut done = 0;
        while done < len {
            let n = MAX.min(len - done);
            let arg = libc::file_clone_range {
                src_fd: i64::from(src.as_raw_fd()),
                src_offset: src_off + done,
                // Never 0: that would mean "to the end of the source".
                src_length: n,
                dest_offset: dst_off + done,
            };
            // SAFETY: valid, open descriptors; `arg` is a correctly sized, initialised struct
            // that the kernel only reads.
            let r = unsafe { libc::ioctl(dst.as_raw_fd(), libc::FICLONERANGE, &raw const arg) };
            if r != 0 {
                return Err(io::Error::last_os_error());
            }
            done += n;
        }
        Ok(())
    }
}

/// Cluster size of the volume.
#[cfg(windows)]
fn cluster_of(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceW, GetVolumePathNameW};
    let abs = std::fs::canonicalize(dir).ok()?;
    let wide: Vec<u16> = abs.as_os_str().encode_wide().chain([0]).collect();
    let mut root = [0u16; 512];
    // SAFETY: NUL-terminated input; the output buffer length is passed correctly.
    if unsafe { GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
        return None;
    }
    let (mut spc, mut bps, mut free, mut total) = (0u32, 0u32, 0u32, 0u32);
    // SAFETY: NUL-terminated root path, four writable u32 outputs.
    let ok = unsafe { GetDiskFreeSpaceW(root.as_ptr(), &mut spc, &mut bps, &mut free, &mut total) };
    (ok != 0).then_some(u64::from(spc) * u64::from(bps))
}

/// Block size of the filesystem holding `dir` (`f_bsize`: the clone granularity of XFS / Btrfs).
#[cfg(target_os = "linux")]
fn cluster_of(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: zeroed POD output struct, NUL-terminated path.
    let mut sv: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: see above; `sv` is writable and correctly sized.
    if unsafe { libc::statvfs(c.as_ptr(), &raw mut sv) } != 0 {
        return None;
    }
    #[allow(clippy::useless_conversion)] // `c_ulong` is u32 on 32-bit targets
    let b = u64::try_from(sv.f_bsize).ok()?;
    (b.is_power_of_two() && b >= 512).then_some(b)
}

/// Capability probe: clones one cluster between two temp files in the given directory.
/// `Some(cluster_size)` if block cloning works (and is byte-exact).
#[cfg(any(windows, target_os = "linux"))]
pub fn probe(dir: &Path) -> Option<u64> {
    let b = cluster_of(dir)?;
    // Unique per call: concurrent probes (tests, a background save estimate) must not collide.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tag = format!(
        "{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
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

#[cfg(not(any(windows, target_os = "linux")))]
pub fn probe(_: &Path) -> Option<u64> {
    None
}

/// Path of the new file (same directory — cloning only works within one volume).
pub fn new_path(base: &Path) -> PathBuf {
    let mut s = base.as_os_str().to_owned();
    s.push(".jvnew");
    PathBuf::from(s)
}

/// One merged bridge: old `[a0, s1)` ↔ logical `[l0, l1)`, with `pad` padding bytes at
/// logical position `pad_at`.
struct Bridge {
    a0: u64,
    s1: u64,
    l0: u64,
    l1: u64,
    pad_at: u64,
    pad: u64,
}

/// Splice statistics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpliceStats {
    pub new_len: u64,
    /// Bytes written physically (bridges + the last, partial cluster of the tail).
    pub written: u64,
    /// Cloned (metadata-only) bytes.
    pub cloned: u64,
    /// Whitespace inserted for cluster alignment.
    pub padding: u64,
}

/// Builds the new file from clones + bridges. Creates / overwrites `out`; never touches the
/// original. The logical content is value-equal to the document's (only whitespace is added).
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
    // Bridges around the ranges, cluster-aligned and merged on overlap — first in old
    // coordinates (transitive merging), logical bounds only afterwards (the edge of a merged
    // bridge is guaranteed to be a live original byte).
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
            pieces.logical(Anchor::Orig(o)).ok_or_else(|| {
                io::Error::other(format!("bridge {what} is not a live original byte ({o})"))
            })
        };
        let l0 = if r.a0 < r.a {
            edge(r.a0, "start")?
        } else {
            r.ls
        };
        let l1 = if r.s1 >= old_len {
            src.len()
        } else if r.s1 > r.sb {
            edge(r.s1, "end")?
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
    // The new file replaces the original: keep its mode bits (owner / group stay the creator's).
    #[cfg(unix)]
    dst.set_permissions(f.metadata()?.permissions())?;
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
        // The last, partial cluster is written physically (a clone only moves whole clusters).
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

/// Commits the finished `.jvnew`. The caller must FIRST release every handle / mapping on the
/// .json. Order: `Replace` record into the sidecar (flush — this is the commit point) → atomic
/// rename over the original → delete the sidecar. A crash before the commit point leaves the
/// original intact (the `.jvnew` is disposable); after it, [`recover`] rolls forward.
/// `fail_after_log`: simulated crash after the commit point, before the rename (tests).
pub fn install(base: &Path, side: &Path, new_len: u64, fail_after_log: bool) -> io::Result<()> {
    let out = new_path(base);
    if std::fs::metadata(&out)?.len() != new_len {
        return Err(io::Error::other("the .jvnew size is not the expected one"));
    }
    let loaded =
        super::sidecar::read(side)?.ok_or_else(|| io::Error::other("the sidecar is missing"))?;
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
        return Err(io::Error::other("test: crash after the commit point"));
    }
    roll_forward(base, side, new_len)
}

fn roll_forward(base: &Path, side: &Path, new_len: u64) -> io::Result<()> {
    let out = new_path(base);
    if out.is_file() {
        if std::fs::metadata(&out)?.len() != new_len {
            return Err(io::Error::other(
                "the .jvnew is truncated — cannot be installed",
            ));
        }
        super::shift::retry_busy(|| std::fs::rename(&out, base))?;
    }
    match std::fs::remove_file(side) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Pre-open recovery: if the sidecar's last record is `Replace`, the swap is rolled forward
/// (`Ok(true)`); otherwise a leftover `.jvnew` is deleted (`Ok(false)`).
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
