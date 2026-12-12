//! The file operations the save engine needs, behind a trait: the real file system, and (in
//! tests) a simulated disk that can lose power with unsynced writes half on the platter.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// Which file a handle points at, and its state: another program's rewrite of the same length
/// changes the time, a replacement (temp file + rename) the id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BaseId {
    pub len: u64,
    pub mtime_ns: u64,
    pub volume: u64,
    pub file_id: [u8; 16],
}

impl BaseId {
    pub fn of_file(f: &File) -> io::Result<Self> {
        let m = f.metadata()?;
        let mtime_ns = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos() as u64);
        let (volume, file_id) = crate::edit::sidecar::file_id(f);
        Ok(Self {
            len: m.len(),
            mtime_ns,
            volume,
            file_id,
        })
    }

    pub fn of_path(p: &Path) -> io::Result<Self> {
        Self::of_file(&File::open(p)?)
    }
}

/// How a file is opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Read only, shared.
    Read,
    /// Read + write an existing file, as exclusively as the platform allows (the document while
    /// it is rewritten in place).
    Exclusive,
    /// Read + write, created if missing, truncated (scratch files, the journal).
    Create,
    /// Read + write an existing file (the journal during recovery).
    Update,
}

pub trait Disk {
    type H;
    fn open(&self, p: &Path, m: Mode) -> io::Result<Self::H>;
    /// Exactly `buf.len()` bytes at `off` (short read = error).
    fn read_at(&self, h: &Self::H, buf: &mut [u8], off: u64) -> io::Result<()>;
    fn write_at(&self, h: &Self::H, buf: &[u8], off: u64) -> io::Result<()>;
    fn set_len(&self, h: &Self::H, n: u64) -> io::Result<()>;
    fn len(&self, h: &Self::H) -> io::Result<u64>;
    /// The handle's file id and state ([`BaseId`]).
    fn ident(&self, h: &Self::H) -> io::Result<BaseId>;
    /// Data and size durable (`fsync` / `FlushFileBuffers`).
    fn sync(&self, h: &Self::H) -> io::Result<()>;
    fn exists(&self, p: &Path) -> bool;
    fn remove(&self, p: &Path) -> io::Result<()>;
    /// `tmp` takes the place of `target` (Windows: `ReplaceFileW`, keeping the target's ACL,
    /// streams and creation time; Unix: `rename` after copying the mode bits).
    fn replace(&self, tmp: &Path, target: &Path) -> io::Result<()>;
    /// Makes the creation / removal / rename of entries in `p`'s directory durable.
    fn sync_dir(&self, p: &Path) -> io::Result<()>;
    /// Copies `src[0, len)` into `dst` (empty, same volume), cloning whole clusters when
    /// `cluster` is given.
    fn clone_into(
        &self,
        src: &Self::H,
        dst: &Self::H,
        len: u64,
        cluster: Option<u64>,
    ) -> io::Result<()>;
}

/// The real file system.
pub struct Real;

fn retry_busy<T>(f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    super::super::shift::retry_busy(f)
}

impl Disk for Real {
    type H = File;

    fn open(&self, p: &Path, m: Mode) -> io::Result<File> {
        let mut o = OpenOptions::new();
        match m {
            Mode::Read => {
                o.read(true);
            }
            Mode::Exclusive | Mode::Update => {
                o.read(true).write(true);
            }
            Mode::Create => {
                o.read(true).write(true).create(true).truncate(true);
            }
        }
        if m != Mode::Exclusive {
            return o.open(p);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            o.share_mode(0);
        }
        retry_busy(|| {
            let f = o.open(p)?;
            #[cfg(unix)]
            {
                use std::os::unix::io::AsRawFd;
                // SAFETY: a valid, open descriptor; the lock goes away when `f` is closed.
                if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(f)
        })
    }

    fn read_at(&self, h: &File, buf: &mut [u8], off: u64) -> io::Result<()> {
        let mut filled = 0;
        while filled < buf.len() {
            let Some(dst) = buf.get_mut(filled..) else {
                break;
            };
            #[cfg(windows)]
            let n = std::os::windows::fs::FileExt::seek_read(h, dst, off + filled as u64)?;
            #[cfg(unix)]
            let n = std::os::unix::fs::FileExt::read_at(h, dst, off + filled as u64)?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short read"));
            }
            filled += n;
        }
        Ok(())
    }

    fn write_at(&self, h: &File, mut buf: &[u8], mut off: u64) -> io::Result<()> {
        while !buf.is_empty() {
            #[cfg(windows)]
            let n = std::os::windows::fs::FileExt::seek_write(h, buf, off)?;
            #[cfg(unix)]
            let n = std::os::unix::fs::FileExt::write_at(h, buf, off)?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "write failed"));
            }
            buf = buf.get(n..).unwrap_or(&[]);
            off += n as u64;
        }
        Ok(())
    }

    fn set_len(&self, h: &File, n: u64) -> io::Result<()> {
        h.set_len(n)
    }

    fn len(&self, h: &File) -> io::Result<u64> {
        Ok(h.metadata()?.len())
    }

    fn ident(&self, h: &File) -> io::Result<BaseId> {
        BaseId::of_file(h)
    }

    fn sync(&self, h: &File) -> io::Result<()> {
        h.sync_all()
    }

    fn exists(&self, p: &Path) -> bool {
        p.exists()
    }

    fn remove(&self, p: &Path) -> io::Result<()> {
        match std::fs::remove_file(p) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            r => r,
        }
    }

    #[cfg(windows)]
    fn replace(&self, tmp: &Path, target: &Path) -> io::Result<()> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
            REPLACEFILE_IGNORE_MERGE_ERRORS, ReplaceFileW,
        };
        let w = |p: &Path| -> Vec<u16> { p.as_os_str().encode_wide().chain([0]).collect() };
        let (t, r) = (w(target), w(tmp));
        let replaced = retry_busy(|| {
            // SAFETY: NUL-terminated paths; no backup file, the reserved pointers are null.
            let ok = unsafe {
                ReplaceFileW(
                    t.as_ptr(),
                    r.as_ptr(),
                    std::ptr::null(),
                    REPLACEFILE_IGNORE_MERGE_ERRORS,
                    std::ptr::null(),
                    std::ptr::null(),
                )
            };
            if ok == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
        if replaced.is_ok() {
            return Ok(());
        }
        // `ReplaceFileW` refuses some targets (some network shares, a target that was removed
        // half-way: ERROR_UNABLE_TO_MOVE_REPLACEMENT). A plain replacing rename still keeps the
        // contract "the old or the new file is there"; it loses the target's ACL and streams.
        retry_busy(|| {
            // SAFETY: NUL-terminated paths.
            let ok = unsafe {
                MoveFileExW(
                    r.as_ptr(),
                    t.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            };
            if ok == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        })
    }

    #[cfg(unix)]
    fn replace(&self, tmp: &Path, target: &Path) -> io::Result<()> {
        if let Ok(m) = std::fs::metadata(target) {
            let _ = std::fs::set_permissions(tmp, m.permissions());
        }
        std::fs::rename(tmp, target)
    }

    #[cfg(not(any(windows, unix)))]
    fn replace(&self, tmp: &Path, target: &Path) -> io::Result<()> {
        std::fs::rename(tmp, target)
    }

    #[cfg(unix)]
    fn sync_dir(&self, p: &Path) -> io::Result<()> {
        let dir = match p.parent() {
            Some(d) if !d.as_os_str().is_empty() => d,
            _ => Path::new("."),
        };
        File::open(dir)?.sync_all()
    }

    /// NTFS journals its metadata, and the entries the engine creates are flushed with their
    /// handles; there is no directory handle to flush.
    #[cfg(not(unix))]
    fn sync_dir(&self, _: &Path) -> io::Result<()> {
        Ok(())
    }

    fn clone_into(&self, src: &File, dst: &File, len: u64, cluster: Option<u64>) -> io::Result<()> {
        dst.set_len(len)?;
        let mut done = 0u64;
        #[cfg(any(windows, target_os = "linux"))]
        if let Some(b) = cluster.filter(|&b| b > 0) {
            use super::super::reflink::{BlockClone, Cloner};
            let whole = len / b * b;
            // A volume that refuses the clone (a sparse source on ReFS, a probe that lied)
            // still gets a byte copy.
            if whole > 0 && BlockClone.clone_range(src, dst, 0, 0, whole).is_ok() {
                done = whole;
            }
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        let _ = cluster;
        let mut buf = vec![0u8; 8 << 20];
        while done < len {
            let n = (len - done).min(buf.len() as u64);
            let part = buf.get_mut(..n as usize).unwrap_or(&mut []);
            self.read_at(src, part, done)?;
            self.write_at(dst, part, done)?;
            done += n;
        }
        Ok(())
    }
}

#[cfg(test)]
pub mod sim {
    //! A simulated disk. Every write and size change lands in the page cache first and reaches
    //! the "platter" only on `sync`; directory entries likewise on `sync_dir`. A fault stops the
    //! machine at the n-th operation, after which either the process dies (the page cache
    //! survives: kill) or the power goes (each unsynced 512-byte sector write and each
    //! directory change, independently, made it or not).
    #![allow(
        clippy::indexing_slicing,
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::new_without_default
    )]

    use super::{Disk, Mode};
    use std::collections::BTreeMap;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    #[derive(Clone, Debug)]
    enum Pend {
        Write(u64, Vec<u8>),
        SetLen(u64),
    }

    #[derive(Clone, Debug, Default)]
    struct Inode {
        vol: Vec<u8>,
        dur: Vec<u8>,
        pend: Vec<Pend>,
    }

    #[derive(Clone, Debug)]
    enum NameOp {
        Link(PathBuf, usize),
        Unlink(PathBuf),
        Rename(PathBuf, PathBuf, usize),
    }

    #[derive(Clone, Debug, Default)]
    pub struct State {
        inodes: Vec<Inode>,
        names: BTreeMap<PathBuf, usize>,
        dur_names: BTreeMap<PathBuf, usize>,
        pend_names: Vec<NameOp>,
    }

    #[derive(Clone, Copy, Debug)]
    pub enum Crash {
        Kill,
        PowerLoss(u64),
    }

    pub struct Sim {
        st: Mutex<State>,
        ops: Mutex<(u64, Option<u64>)>,
    }

    fn dead() -> io::Error {
        io::Error::other("simulated crash")
    }

    fn apply(buf: &mut Vec<u8>, p: &Pend) {
        match p {
            Pend::Write(off, d) => {
                let end = *off as usize + d.len();
                if buf.len() < end {
                    buf.resize(end, 0);
                }
                buf[*off as usize..end].copy_from_slice(d);
            }
            Pend::SetLen(n) => buf.resize(*n as usize, 0),
        }
    }

    /// xorshift
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn coin(&mut self) -> bool {
            self.next() & 1 == 1
        }
    }

    impl Sim {
        pub fn new() -> Self {
            Self {
                st: Mutex::new(State::default()),
                ops: Mutex::new((0, None)),
            }
        }

        /// A disk holding `files`, all durable.
        pub fn with(files: &[(&Path, &[u8])]) -> Self {
            let s = Self::new();
            {
                let mut st = s.st.lock().unwrap();
                for (p, d) in files {
                    let id = st.inodes.len();
                    st.inodes.push(Inode {
                        vol: d.to_vec(),
                        dur: d.to_vec(),
                        pend: Vec::new(),
                    });
                    st.names.insert(p.to_path_buf(), id);
                    st.dur_names.insert(p.to_path_buf(), id);
                }
            }
            s
        }

        /// Fail at (and after) the `n`-th operation from now.
        /// Adds a file whose name is durable but whose bytes are still only in the page cache
        /// (written, never synced).
        pub fn add_unsynced(&self, p: &Path, data: &[u8]) {
            let mut st = self.st.lock().unwrap();
            let id = st.inodes.len();
            st.inodes.push(Inode {
                vol: data.to_vec(),
                dur: Vec::new(),
                pend: vec![Pend::Write(0, data.to_vec())],
            });
            st.names.insert(p.to_path_buf(), id);
            st.dur_names.insert(p.to_path_buf(), id);
        }

        pub fn fail_at(&self, n: u64) {
            let mut o = self.ops.lock().unwrap();
            o.1 = Some(o.0 + n);
        }

        pub fn ops(&self) -> u64 {
            self.ops.lock().unwrap().0
        }

        fn tick(&self) -> io::Result<()> {
            let mut o = self.ops.lock().unwrap();
            if o.1.is_some_and(|f| o.0 >= f) {
                return Err(dead());
            }
            o.0 += 1;
            Ok(())
        }

        /// What a fresh boot sees after the crash.
        pub fn after(&self, c: Crash) -> Sim {
            let st = self.st.lock().unwrap().clone();
            let mut out = State::default();
            match c {
                Crash::Kill => {
                    for ino in &st.inodes {
                        out.inodes.push(Inode {
                            vol: ino.vol.clone(),
                            dur: ino.vol.clone(),
                            pend: Vec::new(),
                        });
                    }
                    out.names = st.names.clone();
                }
                Crash::PowerLoss(seed) => {
                    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
                    for ino in &st.inodes {
                        let mut d = ino.dur.clone();
                        for p in &ino.pend {
                            match p {
                                Pend::Write(off, data) => {
                                    // Sector by sector, each independently.
                                    for (i, s) in data.chunks(512).enumerate() {
                                        if rng.coin() {
                                            apply(
                                                &mut d,
                                                &Pend::Write(off + (i * 512) as u64, s.to_vec()),
                                            );
                                        }
                                    }
                                }
                                Pend::SetLen(_) => {
                                    if rng.coin() {
                                        apply(&mut d, p);
                                    }
                                }
                            }
                        }
                        out.inodes.push(Inode {
                            vol: d.clone(),
                            dur: d,
                            pend: Vec::new(),
                        });
                    }
                    // Journaling file systems keep metadata operations in order: a prefix.
                    let mut names = st.dur_names.clone();
                    let keep = (rng.next() % (st.pend_names.len() as u64 + 1)) as usize;
                    for op in st.pend_names.iter().take(keep) {
                        match op {
                            NameOp::Link(p, id) => {
                                names.insert(p.clone(), *id);
                            }
                            NameOp::Unlink(p) => {
                                names.remove(p);
                            }
                            NameOp::Rename(from, to, id) => {
                                names.remove(from);
                                names.insert(to.clone(), *id);
                            }
                        }
                    }
                    out.names = names;
                }
            }
            out.dur_names = out.names.clone();
            Sim {
                st: Mutex::new(out),
                ops: Mutex::new((0, None)),
            }
        }

        pub fn read(&self, p: &Path) -> Option<Vec<u8>> {
            let st = self.st.lock().unwrap();
            st.names.get(p).map(|&id| st.inodes[id].vol.clone())
        }

        pub fn files(&self) -> Vec<PathBuf> {
            self.st.lock().unwrap().names.keys().cloned().collect()
        }
    }

    impl Disk for Sim {
        type H = usize;

        fn open(&self, p: &Path, m: Mode) -> io::Result<usize> {
            self.tick()?;
            let mut st = self.st.lock().unwrap();
            match (m, st.names.get(p).copied()) {
                (Mode::Create, Some(id)) => {
                    st.inodes[id].vol.clear();
                    st.inodes[id].pend.push(Pend::SetLen(0));
                    Ok(id)
                }
                (Mode::Create, None) => {
                    let id = st.inodes.len();
                    st.inodes.push(Inode::default());
                    st.names.insert(p.to_path_buf(), id);
                    st.pend_names.push(NameOp::Link(p.to_path_buf(), id));
                    Ok(id)
                }
                (_, Some(id)) => Ok(id),
                (_, None) => Err(io::Error::new(io::ErrorKind::NotFound, "no such file")),
            }
        }

        fn read_at(&self, h: &usize, buf: &mut [u8], off: u64) -> io::Result<()> {
            self.tick()?;
            let st = self.st.lock().unwrap();
            let v = &st.inodes[*h].vol;
            let end = off as usize + buf.len();
            if end > v.len() {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short read"));
            }
            buf.copy_from_slice(&v[off as usize..end]);
            Ok(())
        }

        fn write_at(&self, h: &usize, buf: &[u8], off: u64) -> io::Result<()> {
            self.tick()?;
            let mut st = self.st.lock().unwrap();
            let ino = &mut st.inodes[*h];
            let p = Pend::Write(off, buf.to_vec());
            apply(&mut ino.vol, &p);
            ino.pend.push(p);
            Ok(())
        }

        fn set_len(&self, h: &usize, n: u64) -> io::Result<()> {
            self.tick()?;
            let mut st = self.st.lock().unwrap();
            let ino = &mut st.inodes[*h];
            let p = Pend::SetLen(n);
            apply(&mut ino.vol, &p);
            ino.pend.push(p);
            Ok(())
        }

        fn len(&self, h: &usize) -> io::Result<u64> {
            self.tick()?;
            Ok(self.st.lock().unwrap().inodes[*h].vol.len() as u64)
        }

        fn ident(&self, h: &usize) -> io::Result<super::BaseId> {
            self.tick()?;
            let mut file_id = [0u8; 16];
            file_id[..8].copy_from_slice(&(*h as u64).to_le_bytes());
            Ok(super::BaseId {
                len: self.st.lock().unwrap().inodes[*h].vol.len() as u64,
                mtime_ns: 0,
                volume: 0,
                file_id,
            })
        }

        fn sync(&self, h: &usize) -> io::Result<()> {
            self.tick()?;
            let mut st = self.st.lock().unwrap();
            let ino = &mut st.inodes[*h];
            ino.dur = ino.vol.clone();
            ino.pend.clear();
            Ok(())
        }

        fn exists(&self, p: &Path) -> bool {
            self.st.lock().unwrap().names.contains_key(p)
        }

        fn remove(&self, p: &Path) -> io::Result<()> {
            self.tick()?;
            let mut st = self.st.lock().unwrap();
            if st.names.remove(p).is_some() {
                st.pend_names.push(NameOp::Unlink(p.to_path_buf()));
            }
            Ok(())
        }

        fn replace(&self, tmp: &Path, target: &Path) -> io::Result<()> {
            self.tick()?;
            let mut st = self.st.lock().unwrap();
            let id = st
                .names
                .remove(tmp)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no replacement"))?;
            st.names.insert(target.to_path_buf(), id);
            // One atomic metadata operation.
            st.pend_names
                .push(NameOp::Rename(tmp.to_path_buf(), target.to_path_buf(), id));
            Ok(())
        }

        fn sync_dir(&self, _: &Path) -> io::Result<()> {
            self.tick()?;
            let mut st = self.st.lock().unwrap();
            st.dur_names = st.names.clone();
            st.pend_names.clear();
            Ok(())
        }

        fn clone_into(&self, src: &usize, dst: &usize, len: u64, _: Option<u64>) -> io::Result<()> {
            let mut buf = vec![0u8; len as usize];
            self.read_at(src, &mut buf, 0)?;
            self.write_at(dst, &buf, 0)
        }
    }
}
