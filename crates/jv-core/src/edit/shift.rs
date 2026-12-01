//! E3, C osztály: a hosszabb lett szakaszok beírása a .json-ba **farok-eltolással**, helyben
//! (NTFS-en nincs insert-range / blokk-klón — EDITING-RESEARCH „kemény fal”).
//!
//! A fájl a `p`-től (az első függő szakasz) a logikai dokumentum lesz; mivel a véglegesítés
//! előbb minden rövidülő / azonos hosszú szakaszt helyben beír (E2), a megmaradt szakaszok csak
//! nőnek, így minden cél-bájt forrása (régi offset) ≤ a cél. Ezért **hátulról előre**, chunkonként
//! haladunk: egy chunk írása csak a saját forrását írhatja felül, egyetlen későbbi (alacsonyabb)
//! cél forrását sem.
//!
//! **Crash-biztonság:** ha egy chunk forrása átfed a céljával (a halmozott eltolás < chunk),
//! a chunk új tartalma előbb a `.jvshift` kétslotos naplógyűrűbe kerül (flush), és csak utána a
//! helyére — ezért ilyenkor az írási forgalom ≈ 2 × (N − p). Minden lépés előtt egy `ShiftStep`
//! rekord kerül a sidecarba (flush), utána a .json is flush-öl. Megszakadáskor a .json
//! átmenetileg érvénytelen JSON; a következő indítás a naplóból **folytatja** (a hátralévő
//! források érintetlenek, a félbeszakadt chunk a naplóból vagy a forrásából újraírható).

use super::pieces::{Buf, Piece, PieceTable};
use super::sidecar::{self, Fingerprint, Record, SidecarWriter};
use super::view::EditedSource;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Alapértelmezett chunk-méret.
pub const CHUNK: u64 = 64 * 1024 * 1024;
const SLOT_HEADER: u64 = 32;
const JOURNAL_MAGIC: u32 = 0x4853_564A; // "JVSH"

/// A farok-eltolás terve (a sidecarba is ez kerül, hogy megszakadás után folytatható legyen).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShiftPlan {
    /// Az első változó (régi = új) offset.
    pub p: u64,
    pub old_len: u64,
    pub new_len: u64,
    pub chunk: u64,
    /// A logikai dokumentum darabjai (Orig: régi offsetek, Add: az add buffer).
    pub pieces: Vec<Piece>,
}

/// Egy lépés a sidecarban: a `[t0, t1)` cél-chunk; `slot`: a naplógyűrű slotja (ha naplózott).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    pub t0: u64,
    pub t1: u64,
    pub slot: Option<u8>,
}

/// Írási forgalom-becslés a megerősítő ablakhoz.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Volume {
    /// A .json-ba írt bájtok (N − p).
    pub data: u64,
    /// A naplógyűrűbe írt bájtok (a forrással átfedő chunkok).
    pub journal: u64,
    /// Olvasás a .json-ból (a régi források).
    pub read: u64,
}

impl ShiftPlan {
    /// Terv a jelenlegi (a rövidülő szakaszok beírása UTÁNI) állapotból.
    pub fn new(src: &EditedSource, chunk: u64) -> Result<Self, String> {
        let spans = super::inplace::spans(src);
        let Some(&(_, _, p, _)) = spans.first() else {
            return Err("nincs függő módosítás".into());
        };
        let pieces = src.map.pieces.pieces().to_vec();
        let mut l = 0u64;
        for pc in &pieces {
            if pc.buf == Buf::Orig && l + pc.len > p && l < pc.start {
                return Err(
                    "van rövidült szakasz a növekedő után — előbb a helyben írható szakaszokat \
                     kell véglegesíteni"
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

    /// A lépések hátulról előre.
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

    /// Átfed-e a chunk forrása a céljával (akkor naplózni kell).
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

    /// A logikai `[t0, t1)` bájtjai (a régi forrásokból és az add bufferből).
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
                Buf::Add => out.extend_from_slice(
                    add.get(from as usize..(from + n) as usize)
                        .ok_or_else(|| io::Error::other("az add buffer rövidebb a vártnál"))?,
                ),
                Buf::Orig => {
                    let mut buf = vec![0u8; usize::try_from(n).unwrap_or(0)];
                    read_exact_at(f, &mut buf, from)?;
                    out.extend_from_slice(&buf);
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

/// A naplógyűrű helye.
pub fn journal_path(base: &Path) -> PathBuf {
    let mut s = base.as_os_str().to_owned();
    s.push(".jvshift");
    PathBuf::from(s)
}

/// A naplógyűrű: két slot (fejléc: magic, t0, hossz, CRC; utána az adat).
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
                "a naplógyűrű slotja nem ehhez a lépéshez tartozik",
            ));
        }
        let mut data = vec![0u8; usize::try_from(len).unwrap_or(0)];
        read_exact_at(&self.f, &mut data, off + SLOT_HEADER)?;
        if crc32fast::hash(&data) != crc {
            return Err(io::Error::other("a naplógyűrű slotja sérült"));
        }
        Ok(data)
    }
}

/// Írásra, KIZÁRÓLAGOS megosztással (az eltolás alatt más program olvasni sem tud — a fájl
/// közben érvénytelen JSON).
fn open_exclusive(path: &Path) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        o.share_mode(0);
    }
    retry_busy(|| o.open(path))
}

/// Egy épp leálló saját szál (az E2-véglegesítés háttérbeli `jv-unmap`-ja, egy leálló keresés)
/// még pár ms-ig tarthatja a fájlt: megosztási / zárolási hibánál rövid várakozás, újra (max. 5 s).
/// Csak olyan műveletre, amely hiba esetén semmit nem változtatott.
pub fn retry_busy<T>(mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    const BUSY: [i32; 3] = [5, 32, 33]; // ACCESS_DENIED (átnevezés), SHARING_VIOLATION, LOCK_VIOLATION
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

/// Megszakadt farok-eltolás a sidecarban (folytatandó, MIELŐTT a fájlt bárki olvasná).
#[derive(Clone, Debug)]
pub struct Resume {
    pub plan: ShiftPlan,
    pub add: Vec<u8>,
    /// Az utolsó naplózott lépés (lehet, hogy félbeszakadt).
    pub last: Option<Step>,
    pub sidecar: PathBuf,
}

/// Van-e a fájlhoz megszakadt farok-eltolás.
pub fn pending(base: &Path) -> Option<Resume> {
    let quick = File::open(base).and_then(|f| Fingerprint::quick(&f)).ok()?;
    let side = sidecar::find(base, &quick)?;
    pending_at(&side)
}

/// Mint a [`pending`], egy adott sidecarra.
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
        if let Record::Add { bytes, .. } = r {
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

/// A farok-eltolás végrehajtása (vagy folytatása). `progress`: a kész cél-bájtok száma.
/// `fail_after`: tesztekhez — ennyi lépés után „összeomlik” (a következő lépés felét írja).
/// Siker után a .json a logikai dokumentum; a hívó törli a sidecart és a naplót.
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
    let loaded = sidecar::read(side)?.ok_or_else(|| io::Error::other("a sidecar hiányzik"))?;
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
                // A félbeszakadt lépés újraírása: a naplóból, vagy (ha nem volt átfedés) a
                // forrásából, amely érintetlen.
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
            return Err(io::Error::other("szimulált összeomlás"));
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

/// A befejezett eltolás utáni takarítás: a sidecar (benne a terv és a lépések) és a napló törlése.
pub fn finish(base: &Path, side: &Path) -> io::Result<()> {
    std::fs::remove_file(side)?;
    let _ = std::fs::remove_file(journal_path(base));
    Ok(())
}

/// Meghajtó-fajta a becsült időhöz.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Drive {
    Nvme,
    Ssd,
    Hdd,
    Unknown,
}

impl Drive {
    /// Óvatos szekvenciális áteresztés (MB/s) — a becslés sávja ennek ~40–100 %-a.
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
            Self::Unknown => "ismeretlen meghajtó",
        }
    }
}

/// A fájlt tartó meghajtó fajtája (Windows: `IOCTL_STORAGE_QUERY_PROPERTY`).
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
    // SAFETY: nullával lezárt UTF-16 bemenet, a kimeneti puffer hossza helyesen megadva.
    if unsafe { GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
        return Drive::Unknown;
    }
    // `\\?\C:\` → `\\.\C:` (kötet-handle).
    let root: String = String::from_utf16_lossy(&root)
        .trim_end_matches('\0')
        .trim_start_matches(r"\\?\")
        .trim_end_matches('\\')
        .to_owned();
    if root.len() != 2 {
        return Drive::Unknown;
    }
    // 0 hozzáférési joggal nyitott kötet-handle csak lekérdezéshez (admin nem kell).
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
    // SAFETY: érvényes handle, a be- és kimeneti pufferek mérete helyesen megadva.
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
    // SAFETY: ugyanaz, a kimenet egy DEVICE_SEEK_PENALTY_DESCRIPTOR.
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
        // SAFETY: a puffer legalább STORAGE_DEVICE_DESCRIPTOR méretű; olvasás igazítás nélkül.
        unsafe { std::ptr::read_unaligned(dd.as_ptr().cast::<STORAGE_DEVICE_DESCRIPTOR>()) }.BusType
    });
    match (bus, ok_sp.then_some(sp.IncursSeekPenalty)) {
        (Some(b), _) if b == BusTypeNvme => Drive::Nvme,
        (_, Some(false)) => Drive::Ssd,
        (_, Some(true)) => Drive::Hdd,
        _ => Drive::Unknown,
    }
}

#[cfg(not(windows))]
pub fn drive_of(_: &Path) -> Drive {
    Drive::Unknown
}

/// Szabad hely a fájl kötetén (bájt).
#[cfg(windows)]
pub fn free_space(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let dir = std::fs::canonicalize(path).ok()?.parent()?.to_path_buf();
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0u64;
    // SAFETY: nullával lezárt útvonal; a nem kért kimenetek null-pointerek.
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

#[cfg(not(windows))]
pub fn free_space(_: &Path) -> Option<u64> {
    None
}

/// A napló (`.jvshift`) legnagyobb mérete: két blokk-hely.
pub fn journal_bytes(plan: &ShiftPlan) -> u64 {
    if plan.volume().journal > 0 {
        2 * plan.chunk
    } else {
        0
    }
}

/// Becsült idő-sáv (másodperc) az írási / olvasási forgalomból.
pub fn estimate_secs(v: &Volume, d: Drive) -> (f64, f64) {
    let bytes = (v.data + v.journal + v.read) as f64;
    let fast = bytes / (d.mb_per_s() * 1e6);
    (fast, fast / 0.4)
}

/// A terv szerinti végső tartalom (tesztekhez / ellenőrzéshez): `[0, p)` a fájlból, utána a
/// logikai darabok.
pub fn logical_bytes(plan: &ShiftPlan, base: &Path, add: &[u8]) -> io::Result<Vec<u8>> {
    let f = File::open(base)?;
    let t = plan.table();
    let mut head = vec![0u8; usize::try_from(plan.p).unwrap_or(0)];
    read_exact_at(&f, &mut head, 0)?;
    let mut tail = plan.read(&t, &f, add, plan.p, plan.new_len)?;
    head.append(&mut tail);
    Ok(head)
}
