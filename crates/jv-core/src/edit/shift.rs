//! E3, class C: writes the grown ranges into the .json **by shifting the tail**, in place
//! (NTFS has no insert-range / block clone — the EDITING-RESEARCH "hard wall").
//!
//! From `p` (the first pending range) onward the file becomes the logical document; since
//! commit first writes every shrinking / same-length range in place (E2), the remaining ranges
//! only grow, so every target byte's source (old offset) is ≤ the target. Hence we proceed
//! **back to front**, chunk by chunk: writing a chunk can only overwrite its own source, never
//! the source of any later (lower) target.
//!
//! **Crash safety:** if a chunk's source overlaps its target (cumulative shift < chunk), the
//! chunk's new content first goes into the two-slot `.jvshift` journal ring (flush), and only
//! then into place — so in that case write traffic is ≈ 2 × (N − p). Before every step a
//! `ShiftStep` record is written to the sidecar (flush), then the .json is flushed too. If
//! interrupted, the .json is temporarily invalid JSON; the next start **resumes** from the
//! journal (the remaining sources are untouched, the interrupted chunk can be rewritten from the
//! journal or from its source).

use super::pieces::{Buf, Piece, PieceTable};
use super::sidecar::{self, Fingerprint, Record, SidecarWriter};
use super::view::EditedSource;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Default chunk size.
pub const CHUNK: u64 = 64 * 1024 * 1024;
const SLOT_HEADER: u64 = 32;
const JOURNAL_MAGIC: u32 = 0x4853_564A; // "JVSH"

/// Tail-shift plan (also stored in the sidecar so an interrupted shift can be resumed).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShiftPlan {
    /// First offset that changes (identical in old and new coordinates).
    pub p: u64,
    pub old_len: u64,
    pub new_len: u64,
    pub chunk: u64,
    /// Pieces of the logical document (Orig: old offsets, Add: the add buffer).
    pub pieces: Vec<Piece>,
}

/// One step in the sidecar: the `[t0, t1)` target chunk; `slot`: journal ring slot (if journaled).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    pub t0: u64,
    pub t1: u64,
    pub slot: Option<u8>,
}

/// Write-traffic estimate for the confirmation dialog.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Volume {
    /// Bytes written to the .json (N − p).
    pub data: u64,
    /// Bytes written to the journal ring (chunks whose source overlaps their target).
    pub journal: u64,
    /// Bytes read from the .json (the old sources).
    pub read: u64,
}

impl ShiftPlan {
    /// Plan from the current state (AFTER the shrinking ranges have been written in place).
    pub fn new(src: &EditedSource, chunk: u64) -> Result<Self, String> {
        let spans = super::inplace::spans(src);
        let Some(&(_, _, p, _)) = spans.first() else {
            return Err("no pending changes".into());
        };
        let pieces = src.map.pieces.pieces().to_vec();
        let mut l = 0u64;
        for pc in &pieces {
            if pc.buf == Buf::Orig && l + pc.len > p && l < pc.start {
                return Err(
                    "a shrunk section follows the grown one — the sections writable in place must be \
                     committed first"
                        .into(),
                );
            }
            l += pc.len;
        }
        Ok(Self {
            p,
            old_len: src.map.pieces.base_len(),
            new_len: src.len(),
            chunk: chunk.max(1),
            pieces,
        })
    }

    fn table(&self) -> PieceTable {
        PieceTable::from_pieces(self.old_len, &self.pieces)
    }

    /// The steps, back to front.
    pub fn steps(&self) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        let mut t1 = self.new_len;
        while t1 > self.p {
            let t0 = t1.saturating_sub(self.chunk).max(self.p);
            out.push((t0, t1));
            t1 = t0;
        }
        out
    }

    /// Whether the chunk's source overlaps its target (then it must be journaled).
    pub fn needs_journal(&self, t0: u64, t1: u64) -> bool {
        let t = self.table();
        let mut pos = t0;
        while pos < t1 {
            let Some((i, s)) = t.piece_at(pos) else { break };
            let Some(pc) = t.pieces().get(i) else { break };
            let end = t1.min(s + pc.len);
            if pc.buf == Buf::Orig {
                let src_end = pc.start + (end - s);
                if src_end > t0 {
                    return true;
                }
            }
            pos = end;
        }
        false
    }

    pub fn volume(&self) -> Volume {
        let t = self.table();
        let mut v = Volume::default();
        for (t0, t1) in self.steps() {
            v.data += t1 - t0;
            if self.needs_journal(t0, t1) {
                v.journal += t1 - t0;
            }
        }
        let mut l = 0u64;
        for pc in t.pieces() {
            let e = l + pc.len;
            if pc.buf == Buf::Orig && e > self.p {
                v.read += e - l.max(self.p);
            }
            l = e;
        }
        v
    }

    /// Bytes of logical `[t0, t1)` (from the old sources and the add buffer).
    fn read(&self, t: &PieceTable, f: &File, add: &[u8], t0: u64, t1: u64) -> io::Result<Vec<u8>> {
        let mut out = Vec::with_capacity(usize::try_from(t1 - t0).unwrap_or(0));
        let mut pos = t0;
        while pos < t1 {
            let Some((i, s)) = t.piece_at(pos) else { break };
            let Some(pc) = t.pieces().get(i) else { break };
            let end = t1.min(s + pc.len);
            let from = pc.start + (pos - s);
            let n = end - pos;
            match pc.buf {
                Buf::Add => {
                    out.extend_from_slice(add.get(from as usize..(from + n) as usize).ok_or_else(
                        || io::Error::other("the add buffer is shorter than expected"),
                    )?)
                }
                Buf::Orig => {
                    let mut buf = vec![0u8; usize::try_from(n).unwrap_or(0)];
                    read_exact_at(f, &mut buf, from)?;
                    out.extend_from_slice(&buf);
                }
                Buf::Spill => {
                    return Err(io::Error::other(
                        "a tail shift cannot write spilled bytes; save instead",
                    ));
                }
            }
            pos = end;
        }
        Ok(out)
    }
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

/// Path of the journal ring.
pub fn journal_path(base: &Path) -> PathBuf {
    let mut s = base.as_os_str().to_owned();
    s.push(".jvshift");
    PathBuf::from(s)
}

/// The journal ring: two slots (header: magic, t0, length, CRC; then the data).
struct Ring {
    f: File,
    chunk: u64,
}

impl Ring {
    fn open(path: &Path, chunk: u64) -> io::Result<Self> {
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        Ok(Self { f, chunk })
    }

    fn slot_off(&self, slot: u8) -> u64 {
        u64::from(slot) * (SLOT_HEADER + self.chunk)
    }

    fn put(&self, slot: u8, t0: u64, data: &[u8]) -> io::Result<()> {
        let off = self.slot_off(slot);
        write_all_at(&self.f, data, off + SLOT_HEADER)?;
        let mut h = Vec::with_capacity(SLOT_HEADER as usize);
        h.extend_from_slice(&JOURNAL_MAGIC.to_le_bytes());
        h.extend_from_slice(&t0.to_le_bytes());
        h.extend_from_slice(&(data.len() as u64).to_le_bytes());
        h.extend_from_slice(&crc32fast::hash(data).to_le_bytes());
        h.resize(SLOT_HEADER as usize, 0);
        write_all_at(&self.f, &h, off)?;
        self.f.sync_data()
    }

    fn get(&self, slot: u8, t0: u64, len: u64) -> io::Result<Vec<u8>> {
        let off = self.slot_off(slot);
        let mut h = [0u8; SLOT_HEADER as usize];
        read_exact_at(&self.f, &mut h, off)?;
        let field = |a: usize, b: usize| h.get(a..b).unwrap_or(&[]).to_vec();
        let magic = u32::from_le_bytes(field(0, 4).try_into().unwrap_or([0; 4]));
        let ht0 = u64::from_le_bytes(field(4, 12).try_into().unwrap_or([0; 8]));
        let hlen = u64::from_le_bytes(field(12, 20).try_into().unwrap_or([0; 8]));
        let crc = u32::from_le_bytes(field(20, 24).try_into().unwrap_or([0; 4]));
        if magic != JOURNAL_MAGIC || ht0 != t0 || hlen != len {
            return Err(io::Error::other(
                "the journal ring slot does not belong to this step",
            ));
        }
        let mut data = vec![0u8; usize::try_from(len).unwrap_or(0)];
        read_exact_at(&self.f, &mut data, off + SLOT_HEADER)?;
        if crc32fast::hash(&data) != crc {
            return Err(io::Error::other("the journal ring slot is corrupted"));
        }
        Ok(data)
    }
}

/// Opens for writing, as exclusively as the platform allows (the file is invalid JSON while the
/// tail is being shifted). Windows: share mode 0 — no other program can even read it. Unix:
/// an advisory `flock(LOCK_EX)`; it only stops programs that also use `flock` (e.g. a second
/// jsonviewer), others can still read or write — the confirmation dialog says so.
fn open_exclusive(path: &Path) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        o.share_mode(0);
    }
    retry_busy(|| {
        let f = o.open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            // SAFETY: a valid, open file descriptor; the lock is released when `f` is closed.
            if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(f)
    })
}

/// "Busy" error codes worth a short retry: the file is held by a process that is about to let go.
#[cfg(windows)]
const BUSY: &[i32] = &[5, 32, 33]; // ACCESS_DENIED (rename), SHARING_VIOLATION, LOCK_VIOLATION
#[cfg(unix)]
const BUSY: &[i32] = &[libc::EWOULDBLOCK]; // flock held by another holder
#[cfg(not(any(windows, unix)))]
const BUSY: &[i32] = &[];

/// One of our own threads that is just shutting down (the background `jv-unmap` of an E2
/// commit, a search being stopped) may hold the file for a few more ms: on a sharing / lock
/// error, wait briefly and retry (max. 5 s). Only for operations that changed nothing on error.
pub fn retry_busy<T>(mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut tries = 0;
    loop {
        match f() {
            Err(e) if tries < 50 && e.raw_os_error().is_some_and(|c| BUSY.contains(&c)) => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            r => return r,
        }
    }
}

/// An interrupted tail shift in the sidecar (must be resumed BEFORE anyone reads the file).
#[derive(Clone, Debug)]
pub struct Resume {
    pub plan: ShiftPlan,
    pub add: Vec<u8>,
    /// The last journaled step (may have been interrupted).
    pub last: Option<Step>,
    pub sidecar: PathBuf,
}

impl Resume {
    /// The interrupted step needs its journal copy, and the journal is gone (deleted by hand):
    /// resuming can only redo that step from the file as it is now.
    pub fn journal_lost(&self, base: &Path) -> bool {
        self.last.is_some_and(|s| s.slot.is_some()) && !journal_path(base).is_file()
    }
}

/// Whether the file has an interrupted tail shift.
pub fn pending(base: &Path) -> Option<Resume> {
    let quick = File::open(base).and_then(|f| Fingerprint::quick(&f)).ok()?;
    let side = sidecar::find(base, &quick)?;
    pending_at(&side)
}

/// Like [`pending`], for a given sidecar.
pub fn pending_at(side: &Path) -> Option<Resume> {
    let side = side.to_path_buf();
    let l = sidecar::read(&side).ok()??;
    let at = l
        .records
        .iter()
        .position(|r| matches!(r, Record::Shift(_)))?;
    let Some(Record::Shift(plan)) = l.records.get(at) else {
        return None;
    };
    let mut add = Vec::new();
    for r in l.records.get(..at).unwrap_or(&[]) {
        if let Some(bytes) = r.add_bytes() {
            add.extend_from_slice(bytes);
        }
    }
    let last = l
        .records
        .get(at + 1..)
        .unwrap_or(&[])
        .iter()
        .rev()
        .find_map(|r| match r {
            Record::Step(s) => Some(*s),
            _ => None,
        });
    Some(Resume {
        plan: (**plan).clone(),
        add,
        last,
        sidecar: side,
    })
}

/// Runs (or resumes) the tail shift. `progress`: number of finished target bytes.
/// `fail_after`: for tests — "crashes" after this many steps (writes half of the next step).
/// On success the .json is the logical document; the caller deletes the sidecar and journal.
pub fn run(
    base: &Path,
    side: &Path,
    plan: &ShiftPlan,
    add: &[u8],
    resume: Option<Option<Step>>,
    progress: &AtomicU64,
    fail_after: Option<usize>,
) -> io::Result<()> {
    let f = open_exclusive(base)?;
    let loaded = sidecar::read(side)?.ok_or_else(|| io::Error::other("the sidecar is missing"))?;
    // The journal ring is created on demand: a missing one must not turn into an empty one the
    // interrupted step would be "restored" from (a short read on every attempt).
    if let Some(Some(s)) = resume
        && s.slot.is_some()
        && !journal_path(base).is_file()
    {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "the tail-shift journal ({}) is missing — the interrupted step cannot be restored \
                 from it",
                journal_path(base).display()
            ),
        ));
    }
    let mut w = SidecarWriter::resume(side, loaded.valid_end, add.len() as u64)?;
    let ring = Ring::open(&journal_path(base), plan.chunk)?;
    let t = plan.table();
    let steps = plan.steps();
    let mut start = 0usize;
    match resume {
        None => {
            w.log_shift(plan)?;
            f.set_len(plan.new_len.max(plan.old_len))?;
            f.sync_all()?;
        }
        Some(last) => {
            if f.metadata()?.len() < plan.new_len {
                f.set_len(plan.new_len)?;
            }
            if let Some(s) = last {
                // Rewrite the interrupted step: from the journal, or (if there was no overlap)
                // from its source, which is untouched.
                let data = match s.slot {
                    Some(slot) => ring.get(slot, s.t0, s.t1 - s.t0)?,
                    None => plan.read(&t, &f, add, s.t0, s.t1)?,
                };
                write_all_at(&f, &data, s.t0)?;
                f.sync_all()?;
                start = steps
                    .iter()
                    .position(|&(t0, _)| t0 == s.t0)
                    .map_or(steps.len(), |i| i + 1);
                progress.store(plan.new_len - s.t0, Ordering::Relaxed);
            }
        }
    }
    for (k, &(t0, t1)) in steps.iter().enumerate().skip(start) {
        let data = plan.read(&t, &f, add, t0, t1)?;
        let slot = plan
            .needs_journal(t0, t1)
            .then_some(u8::try_from(k % 2).unwrap_or(0));
        if let Some(slot) = slot {
            ring.put(slot, t0, &data)?;
        }
        w.log_step(&Step { t0, t1, slot })?;
        if fail_after == Some(k) {
            let half = data.get(..data.len() / 2).unwrap_or(&[]);
            let _ = write_all_at(&f, half, t0);
            return Err(io::Error::other("simulated crash"));
        }
        write_all_at(&f, &data, t0)?;
        f.sync_all()?;
        progress.store(plan.new_len - t0, Ordering::Relaxed);
    }
    if plan.new_len < plan.old_len {
        f.set_len(plan.new_len)?;
    }
    f.sync_all()
}

/// Cleanup after a finished shift: deletes the sidecar (with the plan and steps) and the journal.
pub fn finish(base: &Path, side: &Path) -> io::Result<()> {
    std::fs::remove_file(side)?;
    let _ = std::fs::remove_file(journal_path(base));
    Ok(())
}

/// Drive kind, for the time estimate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drive {
    Nvme,
    Ssd,
    Hdd,
    Unknown,
}

impl Drive {
    /// Conservative sequential throughput (MB/s) — the estimate band is ~40–100 % of this.
    pub fn mb_per_s(self) -> f64 {
        match self {
            Self::Nvme => 1500.0,
            Self::Ssd => 450.0,
            Self::Hdd => 150.0,
            Self::Unknown => 300.0,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Nvme => "NVMe SSD",
            Self::Ssd => "SSD",
            Self::Hdd => "HDD",
            Self::Unknown => "unknown drive",
        }
    }
}

/// Kind of drive holding the file (Windows: `IOCTL_STORAGE_QUERY_PROPERTY`).
#[cfg(windows)]
pub fn drive_of(path: &Path) -> Drive {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{BusTypeNvme, GetVolumePathNameW};
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        DEVICE_SEEK_PENALTY_DESCRIPTOR, IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery,
        STORAGE_DEVICE_DESCRIPTOR, STORAGE_PROPERTY_QUERY, StorageDeviceProperty,
        StorageDeviceSeekPenaltyProperty,
    };
    let Ok(abs) = std::fs::canonicalize(path) else {
        return Drive::Unknown;
    };
    let wide: Vec<u16> = abs.as_os_str().encode_wide().chain([0]).collect();
    let mut root = [0u16; 512];
    // SAFETY: NUL-terminated UTF-16 input; the output buffer length is passed correctly.
    if unsafe { GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
        return Drive::Unknown;
    }
    // `\\?\C:\` → `\\.\C:` (volume handle).
    let root: String = String::from_utf16_lossy(&root)
        .trim_end_matches('\0')
        .trim_start_matches(r"\\?\")
        .trim_end_matches('\\')
        .to_owned();
    if root.len() != 2 {
        return Drive::Unknown;
    }
    // Volume handle opened with 0 access rights, for queries only (no admin needed).
    let Ok(vol) = OpenOptions::new()
        .access_mode(0)
        .share_mode(0x1 | 0x2)
        .open(format!(r"\\.\{root}"))
    else {
        return Drive::Unknown;
    };
    let h = vol.as_raw_handle();
    let query = |id| STORAGE_PROPERTY_QUERY {
        PropertyId: id,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let mut ret = 0u32;
    let mut dd = [0u8; 1024];
    let q = query(StorageDeviceProperty);
    // SAFETY: valid handle; input and output buffer sizes are passed correctly.
    let ok_dev = unsafe {
        DeviceIoControl(
            h,
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&raw const q).cast(),
            std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            dd.as_mut_ptr().cast(),
            dd.len() as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    } != 0;
    let mut sp = DEVICE_SEEK_PENALTY_DESCRIPTOR {
        Version: 0,
        Size: 0,
        IncursSeekPenalty: false,
    };
    let q = query(StorageDeviceSeekPenaltyProperty);
    // SAFETY: same as above; the output is a DEVICE_SEEK_PENALTY_DESCRIPTOR.
    let ok_sp = unsafe {
        DeviceIoControl(
            h,
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&raw const q).cast(),
            std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            (&raw mut sp).cast(),
            std::mem::size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    } != 0;
    drop(vol);
    let bus = ok_dev.then(|| {
        // SAFETY: the buffer is at least STORAGE_DEVICE_DESCRIPTOR-sized; unaligned read.
        unsafe { std::ptr::read_unaligned(dd.as_ptr().cast::<STORAGE_DEVICE_DESCRIPTOR>()) }.BusType
    });
    match (bus, ok_sp.then_some(sp.IncursSeekPenalty)) {
        (Some(b), _) if b == BusTypeNvme => Drive::Nvme,
        (_, Some(false)) => Drive::Ssd,
        (_, Some(true)) => Drive::Hdd,
        _ => Drive::Unknown,
    }
}

/// Linux: `queue/rotational` of the block device that holds the file (1 = HDD). The device is
/// found from `st_dev`; when that is not a block device (btrfs, overlay: major 0), from the
/// mount source in `/proc/self/mountinfo`. Partitions and device-mapper devices are resolved to
/// the device that has a `queue` directory.
#[cfg(target_os = "linux")]
pub fn drive_of(path: &Path) -> Drive {
    use std::os::unix::fs::MetadataExt;
    let Ok(dev) = std::fs::metadata(path).map(|m| m.dev()) else {
        return Drive::Unknown;
    };
    let (major, minor) = linux::dev_split(dev);
    let mut cands = vec![PathBuf::from(format!("/sys/dev/block/{major}:{minor}"))];
    if let Some(src) = linux::mount_source(path) {
        cands.extend(linux::sys_block_of_dev_node(&src));
    }
    cands
        .iter()
        .find_map(|c| linux::classify(c))
        .unwrap_or(Drive::Unknown)
}

// Pure sysfs / mountinfo path logic: also compiled for tests on other platforms, so the fake
// sysfs trees below are exercised everywhere.
#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod linux {
    use super::Drive;
    use std::path::{Path, PathBuf};

    /// glibc `major()` / `minor()` for a 64-bit `dev_t`.
    pub fn dev_split(dev: u64) -> (u64, u64) {
        let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & 0xffff_f000);
        let minor = (dev & 0xff) | ((dev >> 12) & 0xffff_ff00);
        (major, minor)
    }

    /// `queue/rotational` of a `/sys/dev/block/..` or `/sys/class/block/..` entry, looking at the
    /// parent device for a partition, and at the first slave for device-mapper / md devices.
    pub fn classify(sys: &Path) -> Option<Drive> {
        let dir = std::fs::canonicalize(sys).ok()?;
        let name = dir.file_name()?.to_string_lossy().into_owned();
        // A whole disk has its own `queue/`; a partition (`…/sda/sda5`) uses its parent's. `dir`
        // is canonical, so its parent is the real disk directory — no `..` components, whose
        // `file_name()` would be `None` (that made every partition "unknown").
        let dev = [Some(dir.as_path()), dir.parent()]
            .into_iter()
            .flatten()
            .find(|d| d.join("queue/rotational").is_file())?;
        let rot = std::fs::read_to_string(dev.join("queue/rotational"))
            .ok()?
            .trim()
            == "1";
        // dm-crypt / LVM / md often report 0 on their own: trust the underlying device.
        if let Ok(mut slaves) = std::fs::read_dir(dir.join("slaves"))
            && let Some(Ok(s)) = slaves.next()
            && let Some(d) = classify(&s.path())
        {
            return Some(d);
        }
        let disk = dev.file_name()?.to_string_lossy().into_owned();
        if name.starts_with("nvme") || disk.starts_with("nvme") {
            return Some(Drive::Nvme);
        }
        Some(if rot { Drive::Hdd } else { Drive::Ssd })
    }

    /// The mount source (e.g. `/dev/sda3`) of the longest mount point that contains `path`.
    pub fn mount_source(path: &Path) -> Option<PathBuf> {
        let abs = std::fs::canonicalize(path).ok()?;
        let info = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
        let mut best: Option<(usize, PathBuf)> = None;
        for line in info.lines() {
            let mut fields = line.split(' ');
            let mount_point = fields.nth(4)?;
            let source = line.split(" - ").nth(1)?.split(' ').nth(1)?;
            let mp = PathBuf::from(unescape(mount_point));
            if abs.starts_with(&mp) && best.as_ref().is_none_or(|(l, _)| mp.as_os_str().len() > *l)
            {
                best = Some((mp.as_os_str().len(), PathBuf::from(unescape(source))));
            }
        }
        best.map(|(_, s)| s).filter(|s| s.starts_with("/dev/"))
    }

    /// `/dev/sda3` or `/dev/mapper/luks-…` → `/sys/class/block/<kernel name>`.
    pub fn sys_block_of_dev_node(node: &Path) -> Option<PathBuf> {
        let real = std::fs::canonicalize(node).ok()?;
        Some(Path::new("/sys/class/block").join(real.file_name()?))
    }

    /// mountinfo escapes spaces etc. as `\040`-style octal.
    fn unescape(s: &str) -> String {
        let b = s.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            match (b.get(i), b.get(i + 1..i + 4)) {
                (Some(b'\\'), Some(o)) if o.iter().all(|c| (b'0'..=b'7').contains(c)) => {
                    out.push(o.iter().fold(0u8, |a, c| a.wrapping_mul(8) + (c - b'0')));
                    i += 4;
                }
                (Some(&c), _) => {
                    out.push(c);
                    i += 1;
                }
                (None, _) => break,
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn dev_split_matches_glibc() {
            // glibc makedev()
            let makedev = |ma: u64, mi: u64| {
                ((ma & 0xfff) << 8)
                    | ((ma & 0xffff_f000) << 32)
                    | (mi & 0xff)
                    | ((mi & 0xffff_ff00) << 12)
            };
            assert_eq!(super::dev_split(0x0803), (8, 3));
            for (ma, mi) in [(259, 65537), (4099, 7), (0, 42)] {
                assert_eq!(super::dev_split(makedev(ma, mi)), (ma, mi));
            }
        }

        /// A fake `/sys/class/block`-like tree: disks with `queue/rotational`, partitions as
        /// subdirectories without their own `queue/`.
        fn fake_sysfs(tag: &str) -> std::path::PathBuf {
            let root = crate::scratch::root()
                .join(format!("jv-sysfs-{tag}-{}", std::process::id()))
                .join("block");
            let _ = std::fs::remove_dir_all(&root);
            for (disk, rot, part) in [
                ("sda", "1", "sda5"),
                ("sdb", "0", "sdb1"),
                ("nvme0n1", "0", "nvme0n1p2"),
            ] {
                std::fs::create_dir_all(root.join(disk).join("queue")).unwrap();
                std::fs::write(root.join(disk).join("queue/rotational"), format!("{rot}\n"))
                    .unwrap();
                std::fs::create_dir_all(root.join(disk).join(part)).unwrap();
            }
            root
        }

        #[test]
        fn partitions_use_the_parent_disk_queue() {
            use super::super::Drive;
            let b = fake_sysfs("part");
            // Partitions (the field-test case: /dev/sda5 on an HDD, btrfs and ext4).
            assert_eq!(super::classify(&b.join("sda/sda5")), Some(Drive::Hdd));
            assert_eq!(super::classify(&b.join("sdb/sdb1")), Some(Drive::Ssd));
            assert_eq!(
                super::classify(&b.join("nvme0n1/nvme0n1p2")),
                Some(Drive::Nvme)
            );
            // The same partition reached through a `..` path, like `/sys/dev/block/8:5/..`.
            assert_eq!(
                super::classify(&b.join("sda/sda5/../sda5")),
                Some(Drive::Hdd)
            );
            // Whole disks.
            assert_eq!(super::classify(&b.join("sda")), Some(Drive::Hdd));
            assert_eq!(super::classify(&b.join("nvme0n1")), Some(Drive::Nvme));
            // Not a block device directory at all.
            assert_eq!(super::classify(&b), None);
            let _ = std::fs::remove_dir_all(b.parent().unwrap());
        }

        /// device-mapper (LUKS / LVM) reports its own `rotational` 0: the first slave decides.
        #[cfg(unix)]
        #[test]
        fn device_mapper_follows_its_slave() {
            use super::super::Drive;
            let b = fake_sysfs("dm");
            let dm = b.join("dm-0");
            std::fs::create_dir_all(dm.join("queue")).unwrap();
            std::fs::write(dm.join("queue/rotational"), "0\n").unwrap();
            std::fs::create_dir_all(dm.join("slaves")).unwrap();
            std::os::unix::fs::symlink(b.join("sda/sda5"), dm.join("slaves/sda5")).unwrap();
            assert_eq!(super::classify(&dm), Some(Drive::Hdd));
            let _ = std::fs::remove_dir_all(b.parent().unwrap());
        }

        #[test]
        fn mountinfo_octal_unescape() {
            assert_eq!(super::unescape("/mnt/my\\040disk"), "/mnt/my disk");
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn drive_of(_: &Path) -> Drive {
    Drive::Unknown
}

/// Free space on the file's volume (bytes).
#[cfg(windows)]
pub fn free_space(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let dir = std::fs::canonicalize(path).ok()?.parent()?.to_path_buf();
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0u64;
    // SAFETY: NUL-terminated path; outputs not requested are null pointers.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free)
}

/// Free space available to unprivileged users (`f_bavail × f_frsize`) on the file's volume.
#[cfg(unix)]
pub fn free_space(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let dir = std::fs::canonicalize(path).ok()?.parent()?.to_path_buf();
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: `statvfs` is plain old data; zero-initialisation is a valid value for it.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: NUL-terminated path and a valid out-pointer.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    #[allow(clippy::unnecessary_cast)] // the field types differ between Linux and macOS
    let free = (st.f_bavail as u64).saturating_mul(st.f_frsize as u64);
    Some(free)
}

#[cfg(not(any(windows, unix)))]
pub fn free_space(_: &Path) -> Option<u64> {
    None
}

/// Maximum size of the journal (`.jvshift`): two block slots.
pub fn journal_bytes(plan: &ShiftPlan) -> u64 {
    if plan.volume().journal > 0 {
        2 * plan.chunk
    } else {
        0
    }
}

/// Estimated time band (seconds) from the write / read traffic.
pub fn estimate_secs(v: &Volume, d: Drive) -> (f64, f64) {
    let bytes = (v.data + v.journal + v.read) as f64;
    let fast = bytes / (d.mb_per_s() * 1e6);
    (fast, fast / 0.4)
}

/// Final content according to the plan (for tests / verification): `[0, p)` from the file,
/// then the logical pieces.
pub fn logical_bytes(plan: &ShiftPlan, base: &Path, add: &[u8]) -> io::Result<Vec<u8>> {
    let f = File::open(base)?;
    let t = plan.table();
    let mut head = vec![0u8; usize::try_from(plan.p).unwrap_or(0)];
    read_exact_at(&f, &mut head, 0)?;
    let mut tail = plan.read(&t, &f, add, plan.p, plan.new_len)?;
    head.append(&mut tail);
    Ok(head)
}
