//! Szerkesztés az appban (E1): sidecar-munkamenet, műveletek, undo/redo, sor-modell igazítás.
//!
//! Életciklus (EDITING-PLAN §5 + a jóváhagyás kiegészítései):
//! - a sidecar és a `BaseGuard` az első érvényes commitnál jön létre;
//! - minden commit / undo / redo azonnal a naplóba kerül (`write`; a `Ctrl+S` flush-öl);
//! - ha a módosítások elfogynak (mindent visszavontak, vagy „Sidecar elvetése”), a sidecar
//!   törlődik, és a zár AZONNAL elenged.

use crate::doc::OpenDoc;
use jv_core::edit::guard::{BaseGuard, GuardError};
use jv_core::edit::inplace::{self, Class, Lock};
use jv_core::edit::map::RowSplice;
use jv_core::edit::ops::{Op, Outcome};
use jv_core::edit::sidecar::{self, Fingerprint, Header, SidecarWriter};
use jv_core::nav::NodeRef;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Megnyitáskor talált, de NEM alkalmazható sidecar (az alapfájl azóta megváltozott).
#[derive(Clone, Debug)]
pub struct SidecarConflict {
    pub path: PathBuf,
    pub reason: String,
}

#[derive(Default)]
pub struct EditState {
    writer: Option<SidecarWriter>,
    guard: Option<BaseGuard>,
    /// Az alapfájl ujjlenyomata a megnyitáskor (a sidecar-fejlécbe kerül).
    base: Option<Fingerprint>,
    pub conflict: Option<SidecarConflict>,
    /// A zár nem szerezhető meg (más program írásra tartja) — a sidecar ettől még működik.
    pub guard_error: Option<String>,
    /// Megnyitáskor a sidecarból visszaállított módosítások száma (és a csonkolt farok).
    pub loaded: Option<(usize, bool)>,
    /// Az aktív sidecar fejléce (az alapfájl ujjlenyomatával) — a véglegesítéshez.
    header: Option<Header>,
    /// Megnyitáskor egy megszakadt véglegesítés visszagörgetése történt (üzenet).
    pub recovered: Option<String>,
}

/// Egy helyben véglegesítés összefoglalója (E2).
#[derive(Clone, Debug, Default)]
pub struct CommitSummary {
    pub written: usize,
    pub bytes: u64,
    pub ms: f64,
    /// A sidecarban maradt szakaszok: (JSON Path, ok).
    pub remaining: Vec<(String, String)>,
}

/// Megnyitáskor, MÉG a `Source` (és a leképezés) előtt: ha a sidecar egy félbeszakadt helyben
/// írás szándékával végződik, a .json visszagörgetése a pre-image-ekből (E2).
pub(crate) fn recover_before_open(path: &Path) -> Option<String> {
    let quick = File::open(path).and_then(|f| Fingerprint::quick(&f)).ok()?;
    let side = sidecar::find(path, &quick)?;
    // E3: egy commit-pont utáni reflink-csere előregörgetése (vagy egy félkész .jvnew törlése).
    match jv_core::edit::reflink::recover(path, &side) {
        Ok(true) => {
            return Some(
                "Egy megszakadt reflink-véglegesítés befejeződött — a .json a módosított tartalom."
                    .into(),
            );
        }
        Ok(false) => {}
        Err(e) => {
            return Some(format!(
                "Egy megszakadt reflink-véglegesítés nem fejezhető be ({e}) — a sidecar a helyén maradt."
            ));
        }
    }
    match inplace::recover_interrupted(path, &side) {
        Ok(m) => m,
        Err(e) => Some(format!(
            "Egy megszakadt véglegesítés helyreállítása nem sikerült ({e}) — a sidecar a helyén maradt."
        )),
    }
}

/// A `BaseGuard` a véglegesítés idejére: elengedés közvetlenül az írási megnyitás előtt,
/// visszavétel utána (ha maradt függő módosítás).
struct GuardLock<'a> {
    guard: &'a mut Option<BaseGuard>,
    error: &'a mut Option<String>,
    path: &'a Path,
}

impl Lock for GuardLock<'_> {
    fn release(&mut self) {
        *self.guard = None;
    }
    fn acquire(&mut self) {
        match BaseGuard::acquire(self.path) {
            Ok(g) => {
                *self.guard = Some(g);
                *self.error = None;
            }
            Err(e) => *self.error = Some(e.to_string()),
        }
    }
}

impl Drop for EditState {
    fn drop(&mut self) {
        // Bezáráskor a napló tartós legyen (áramkimaradás ellen is).
        if let Some(w) = &self.writer {
            let _ = w.sync();
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
impl EditState {
    pub fn active(&self) -> bool {
        self.writer.is_some()
    }

    pub fn sidecar_path(&self) -> Option<&std::path::Path> {
        self.writer.as_ref().map(|w| w.path())
    }

    pub fn locked(&self) -> bool {
        self.guard.is_some()
    }
}

impl OpenDoc {
    fn fingerprint(&mut self) -> std::io::Result<Fingerprint> {
        if let Some(f) = &self.edit.base {
            return Ok(f.clone());
        }
        let f = Fingerprint::of(&File::open(&self.path)?)?;
        self.edit.base = Some(f.clone());
        Ok(f)
    }

    fn acquire_guard(&mut self) {
        if self.edit.guard.is_some() {
            return;
        }
        match BaseGuard::acquire(&self.path) {
            Ok(g) => {
                self.edit.guard = Some(g);
                self.edit.guard_error = None;
            }
            Err(e @ GuardError::Busy) => self.edit.guard_error = Some(e.to_string()),
            Err(e) => self.edit.guard_error = Some(format!("a fájl nem zárolható: {e}")),
        }
    }

    /// Megnyitáskor: meglévő sidecar keresése, ellenőrzése és újrajátszása.
    pub(crate) fn load_sidecar(&mut self) {
        // Csak metaadat a kereséshez; a tartalmi mintákat (64 × 4 KiB olvasás) csak akkor
        // vesszük, ha tényleg van sidecar — a megnyitási út nem lassul.
        let Ok(quick) = File::open(&self.path).and_then(|f| Fingerprint::quick(&f)) else {
            return;
        };
        let Some(path) = sidecar::find(&self.path, &quick) else {
            return;
        };
        let Ok(fp) = self.fingerprint() else { return };
        let loaded = match sidecar::read(&path) {
            Ok(Some(l)) => l,
            Ok(None) => {
                self.edit.conflict = Some(SidecarConflict {
                    path,
                    reason: "a sidecar fejléce sérült vagy ismeretlen formátumú".into(),
                });
                return;
            }
            Err(e) => {
                self.edit.conflict = Some(SidecarConflict {
                    path,
                    reason: format!("a sidecar nem olvasható: {e}"),
                });
                return;
            }
        };
        if loaded.header.base != fp || loaded.header.format != self.cfg.format {
            self.edit.conflict = Some(SidecarConflict {
                path,
                reason: "a .json megváltozott a sidecar létrehozása óta — a módosítások nem \
                         alkalmazhatók rá biztonságosan"
                    .into(),
            });
            return;
        }
        let (n, err) = sidecar::replay(&mut self.src.map, &loaded.records);
        let torn = loaded.torn || err.is_some();
        if self.src.map.pending() == 0 {
            // Minden visszavonva: nincs mit őrizni.
            let _ = std::fs::remove_file(&path);
            return;
        }
        let add_logged = self.src.map.add.len() as u64;
        self.edit.header = Some(loaded.header.clone());
        match SidecarWriter::resume(&path, sidecar::end_of(&loaded, n), add_logged) {
            Ok(w) => self.edit.writer = Some(w),
            Err(e) => {
                self.src.map.reset();
                self.edit.conflict = Some(SidecarConflict {
                    path,
                    reason: format!("a sidecar nem írható: {e}"),
                });
                return;
            }
        }
        self.acquire_guard();
        self.edit.loaded = Some((self.src.map.pending(), torn));
        self.after_edit(None);
    }

    /// Új sidecar a jelenlegi állapottal (első commit, vagy a teljes visszavonás utáni redo).
    fn open_session(&mut self) -> Result<(), String> {
        if self.edit.writer.is_some() {
            return Ok(());
        }
        let fp = self
            .fingerprint()
            .map_err(|e| format!("az alapfájl nem olvasható: {e}"))?;
        let header = Header {
            seq: 1,
            flags: 0,
            format: self.cfg.format,
            base: fp,
        };
        let w = sidecar::create_for(&self.path, &header)
            .map_err(|e| format!("a sidecar nem hozható létre: {e}"))?;
        self.edit.writer = Some(w);
        self.edit.header = Some(header);
        self.acquire_guard();
        Ok(())
    }

    /// A sidecar törlése és a zár elengedése (nincs több függő módosítás).
    fn close_session(&mut self) {
        if let Some(w) = self.edit.writer.take() {
            let _ = w.delete();
        }
        self.edit.header = None;
        self.edit.guard = None;
        self.edit.guard_error = None;
    }

    fn apply_rows(&mut self, r: &RowSplice) {
        if let Some(p) = &r.collapse {
            self.rows.collapse(p);
        }
        self.rows
            .splice_children(&r.parent, r.at, r.removed, r.inserted);
        // A növekvő nagy konténerek útvonalai ugyanígy csúsznak.
        let d = r.parent.len();
        self.growing.retain_mut(|(p, _)| {
            if p.len() <= d || !p.starts_with(&r.parent) {
                return true;
            }
            let Some(o) = p.get_mut(d) else { return true };
            if *o >= r.at && *o < r.at + r.removed {
                return false;
            }
            if *o >= r.at + r.removed {
                *o = *o - r.removed + r.inserted;
            }
            true
        });
    }

    /// Minden szerkesztés után: az offset-függő cache-ek eldobása, a gyökér-gyerekszám frissítése.
    fn after_edit(&mut self, rows: Option<&RowSplice>) {
        if let Some(r) = rows {
            self.apply_rows(r);
        }
        self.refs.clear();
        self.refs.insert(Vec::new(), NodeRef::Big(0));
        let root_n = self.ix().root_children();
        self.rows.set_count(&[], root_n);
        self.restore = None;
        self.version += 1;
    }

    /// Egy szerkesztési művelet végrehajtása és naplózása.
    pub fn commit(&mut self, op: &Op) -> Result<Outcome, String> {
        if self.edit.conflict.is_some() {
            return Err("előbb dönts a nem alkalmazható sidecarról".into());
        }
        let out = self.src.edit(&self.skel, &self.cfg, op)?;
        if let Err(e) = self.open_session() {
            self.src.map.undo();
            self.src.map.forget_redo();
            return Err(e);
        }
        let logged = match (self.edit.writer.as_mut(), self.src.map.applied().last()) {
            (Some(w), Some(t)) => w.log_txn(&self.src.map.add, t),
            _ => Ok(()),
        };
        if let Err(e) = logged {
            self.src.map.undo();
            self.src.map.forget_redo();
            return Err(format!("a sidecar nem írható: {e}"));
        }
        self.after_edit(Some(&out.rows));
        self.view.selected = Some(out.select.clone());
        Ok(out)
    }

    /// Visszavonás. `Some(címke)`, ha volt mit.
    pub fn undo_edit(&mut self) -> Option<String> {
        let label = self.src.map.last_label().map(str::to_owned)?;
        let seq = self.src.map.applied().last().map(|t| t.seq)?;
        let rows = self.src.undo()?;
        if let Some(w) = self.edit.writer.as_mut() {
            let _ = w.log_undo(seq);
        }
        if self.src.map.pending() == 0 {
            self.close_session();
        }
        self.after_edit(Some(&rows));
        Some(label)
    }

    /// Újra végrehajtás. `Some(címke)`, ha volt mit.
    pub fn redo_edit(&mut self) -> Option<String> {
        let fresh = self.edit.writer.is_none();
        let rows = self.src.redo()?;
        let t = self.src.map.applied().last().cloned()?;
        if fresh {
            // A sidecar a teljes visszavonáskor törlődött: újra létrehozzuk ezzel a tranzakcióval.
            if self.open_session().is_ok()
                && let Some(w) = self.edit.writer.as_mut()
            {
                let _ = w.log_txn(&self.src.map.add, &t);
            }
        } else if let Some(w) = self.edit.writer.as_mut() {
            let _ = w.log_redo(t.seq);
        }
        self.after_edit(Some(&rows));
        Some(t.label)
    }

    /// Ctrl+S: a sidecar tartóssá tétele (`FlushFileBuffers`).
    pub fn flush_sidecar(&self) -> Result<bool, String> {
        match &self.edit.writer {
            Some(w) => w.sync().map(|()| true).map_err(|e| e.to_string()),
            None => Ok(false),
        }
    }

    /// „Sidecar elvetése”: minden nem véglegesített módosítás eldobása, a zár elengedése.
    /// Ütközésnél a nem alkalmazható sidecart `.jvedit.bak` néven félreteszi.
    pub fn discard_sidecar(&mut self) -> Result<(), String> {
        if let Some(c) = self.edit.conflict.take() {
            let mut bak = c.path.as_os_str().to_owned();
            bak.push(".bak");
            std::fs::rename(&c.path, &bak).map_err(|e| e.to_string())?;
            return Ok(());
        }
        self.close_session();
        self.src.map.reset();
        self.edit.loaded = None;
        self.after_edit(None);
        Ok(())
    }

    #[cfg(test)]
    pub fn mode_for_test(&self) -> jv_core::source::Mode {
        self.src.mode()
    }

    /// Miért nem véglegesíthető most helyben (`None`: mehet).
    pub fn commit_blocker(&self) -> Option<&'static str> {
        if let Some(b) = self.edit_blocker() {
            return Some(b);
        }
        if self.src.map.pending() == 0 {
            return Some("nincs nem véglegesített módosítás");
        }
        if self.indexing() || !self.skel.complete {
            return Some("az indexelés még fut — utána lehet a .json-ba írni");
        }
        if self.edit.header.is_none() {
            return Some("nincs aktív sidecar");
        }
        None
    }

    /// E2: a helyben írható (A / D osztályú) szakaszok beírása a .json-ba, undo-naplóval.
    /// A hosszabb lett szakaszok a sidecarban maradnak (E3); ezeket JSON Path-szal jelentjük.
    pub fn commit_in_place(&mut self) -> Result<CommitSummary, String> {
        if let Some(b) = self.commit_blocker() {
            return Err(b.into());
        }
        let header = self.edit.header.clone().ok_or("nincs aktív sidecar")?;
        // A maradó szakaszok helye emberi nyelven (még a véglegesítés előtti koordinátákban).
        let plan = inplace::plan(&self.src, self.cfg.format);
        let doc = self.doc();
        let labels: Vec<(u64, String)> = plan
            .spans
            .iter()
            .filter(|s| matches!(s.class, Class::Remains(_)))
            .map(|s| {
                let at = doc.locate(s.ls);
                let path = if at.is_empty() {
                    "$".to_owned()
                } else {
                    doc.json_path(&at)
                };
                (s.ls, path)
            })
            .collect();
        let t = Instant::now();
        let mut lock = GuardLock {
            guard: &mut self.edit.guard,
            error: &mut self.edit.guard_error,
            path: &self.path,
        };
        let rep = inplace::commit(
            &mut self.src,
            &self.path,
            &mut self.edit.writer,
            &header,
            &mut lock,
            None,
        )
        .map_err(|e| e.to_string())?;
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        // A saját írás új ujjlenyomata: a változásfigyelő ehhez hasonlít (nincs „külső változás”).
        if let Ok(s) = crate::watch::FileStamp::of(&self.path) {
            self.stamp = s;
        }
        self.edit.base = None;
        self.edit.header = self
            .edit
            .writer
            .as_ref()
            .and_then(|w| sidecar::read(w.path()).ok().flatten())
            .map(|l| l.header);
        if !rep.pending_left {
            self.edit.guard = None;
            self.edit.guard_error = None;
            self.edit.loaded = None;
        }
        self.after_edit(None);
        Ok(CommitSummary {
            written: rep.written,
            bytes: rep.bytes,
            ms,
            remaining: rep
                .remaining
                .iter()
                .map(|(ls, why)| {
                    let path = labels
                        .iter()
                        .find(|(l, _)| l == ls)
                        .map_or_else(|| "$".to_owned(), |(_, p)| p.clone());
                    (path, why.clone())
                })
                .collect(),
        })
    }

    /// Szerkeszthető-e most egy érték (az indexelés nem fogja, nincs feloldatlan ütközés).
    pub fn edit_blocker(&self) -> Option<&'static str> {
        if self.edit.conflict.is_some() {
            return Some("a fájlhoz tartozó sidecar nem alkalmazható — előbb dönts róla");
        }
        if self.content != jv_core::source::Content::Text {
            return Some("nem szöveges fájl");
        }
        None
    }
}

/// `--export`: a fájl + a hozzá tartozó (érvényes) sidecar logikai tartalmának kiírása fájlba
/// (`.tmp` → rename) vagy `-` esetén stdoutra. GUI nélkül, pread módban.
pub fn export_cli(file: &std::path::Path, out: &std::ffi::OsStr) -> Result<u64, String> {
    use jv_core::edit::EditedSource;
    use jv_core::source::{Mode, Source};
    if jv_core::edit::shift::pending(file).is_some() {
        return Err(
            "a fájl farok-eltolása korábban megszakadt — nyisd meg a GUI-ban a folytatáshoz".into(),
        );
    }
    // Egy megszakadt véglegesítés helyreállítása, mint a GUI-megnyitásnál.
    if let Some(msg) = recover_before_open(file) {
        eprintln!("{msg}");
    }
    let base = Source::open(file, Mode::Pread).map_err(|e| e.to_string())?;
    let mut src = EditedSource::new(base);
    let fp = Fingerprint::of(&File::open(file).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    if let Some(path) = sidecar::find(file, &fp) {
        let l = sidecar::read(&path)
            .map_err(|e| e.to_string())?
            .ok_or("a sidecar fejléce sérült")?;
        if l.header.base != fp {
            return Err(format!(
                "a .json megváltozott a sidecar ({}) óta — nem alkalmazható",
                path.display()
            ));
        }
        if let (_, Some(e)) = sidecar::replay(&mut src.map, &l.records) {
            return Err(format!("a sidecar nem játszható vissza: {e}"));
        }
    }
    let reader = src.reader(file).map_err(|e| e.to_string())?;
    if out == "-" {
        let stdout = std::io::stdout();
        let mut lock = stdout.lock();
        jv_core::edit::reader::pipe(reader, &mut lock).map_err(|e| e.to_string())
    } else {
        let target = std::path::Path::new(out);
        if std::fs::canonicalize(target).ok() == std::fs::canonicalize(file).ok() {
            return Err("az eredeti fájlra nem exportálhatsz".into());
        }
        let cancel = std::sync::atomic::AtomicBool::new(false);
        jv_core::edit::reader::export(reader, target, &cancel, |_| {}).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jv_core::edit::ops::Op;
    use jv_core::source::Mode;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("jv-app-edit-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn open(p: &std::path::Path, mode: Mode) -> OpenDoc {
        let mut d = OpenDoc::open(p, mode, Arc::new(|| {})).unwrap();
        let t = Instant::now();
        while d.indexing() && t.elapsed() < Duration::from_secs(10) {
            d.pump();
            std::thread::sleep(Duration::from_millis(2));
        }
        d
    }

    fn users(n: usize) -> String {
        let mut s = String::from("{\"meta\":{\"v\":1},\"users\":[\n");
        for i in 0..n {
            if i > 0 {
                s.push_str(",\n");
            }
            s.push_str(&format!("  {{\"id\": {i}, \"email\": \"u{i}@x.hu\"}}"));
        }
        s.push_str("\n]}");
        s
    }

    fn text_at(d: &OpenDoc, path: &[u64]) -> String {
        let info = d.info_at(path).unwrap();
        d.value_text(&info, 1 << 20).unwrap()
    }

    #[cfg(windows)]
    fn foreign_write_blocked(p: &std::path::Path) -> bool {
        std::fs::OpenOptions::new()
            .write(true)
            .open(p)
            .is_err_and(|e| e.raw_os_error() == Some(32))
    }

    #[test]
    fn sidecar_lifecycle_lock_release_and_replay() {
        for mode in [Mode::Mmap, Mode::Pread] {
            let p = dir().join(format!("life-{mode:?}.json"));
            let original = users(20_000); // ~0,8 MiB: a users nagy konténer
            std::fs::write(&p, &original).unwrap();
            let side = sidecar::beside(&p);
            let _ = std::fs::remove_file(&side);

            // Olvasó mód: nincs sidecar, nincs zár.
            let mut d = open(&p, mode);
            assert!(!d.edit.active() && !d.edit.locked());
            #[cfg(windows)]
            assert!(!foreign_write_blocked(&p));

            // Első szerkesztés: sidecar + zár.
            let out = d
                .commit(&Op::Replace {
                    path: vec![0, 1, 7, 1],
                    value: "\"uj@x.hu\"".into(),
                })
                .unwrap();
            assert_eq!(out.label, "$.users[7].email átírva");
            assert_eq!(text_at(&d, &[0, 1, 7, 1]), "uj@x.hu");
            assert!(side.is_file() && d.edit.locked());
            #[cfg(windows)]
            assert!(foreign_write_blocked(&p));
            // Beszúrás a nagy tömb elejére: a régi 7. most a 8.
            d.commit(&Op::Insert {
                parent: vec![0, 1],
                at: 0,
                key: None,
                value: "{\"id\": -1}".into(),
            })
            .unwrap();
            assert_eq!(text_at(&d, &[0, 1, 8, 1]), "uj@x.hu");
            assert_eq!(d.info_at(&[0, 1]).unwrap().n, 20_001);
            assert_eq!(
                std::fs::read_to_string(&p).unwrap(),
                original,
                "a .json érintetlen"
            );

            // Mindent visszavonva: a sidecar törlődik, a zár AZONNAL elenged.
            assert!(d.undo_edit().is_some());
            assert!(d.undo_edit().is_some());
            assert!(!side.exists() && !d.edit.locked());
            #[cfg(windows)]
            assert!(!foreign_write_blocked(&p));
            assert_eq!(text_at(&d, &[0, 1, 7, 1]), "u7@x.hu");

            // Redo: a sidecar újra létrejön; újranyitva visszajátszódik.
            assert!(d.redo_edit().is_some());
            assert!(side.is_file() && d.edit.locked());
            d.flush_sidecar().unwrap();
            drop(d);
            #[cfg(windows)]
            assert!(
                !foreign_write_blocked(&p),
                "a doc eldobása elengedi a zárat"
            );
            let mut d = open(&p, mode);
            assert_eq!(d.edit.loaded, Some((1, false)));
            assert_eq!(text_at(&d, &[0, 1, 7, 1]), "uj@x.hu");
            assert!(d.edit.locked());

            // Elvetés: sidecar törölve, zár elengedve, eredeti tartalom.
            d.discard_sidecar().unwrap();
            assert!(!side.exists() && !d.edit.locked());
            assert_eq!(text_at(&d, &[0, 1, 7, 1]), "u7@x.hu");
            drop(d);
            let _ = std::fs::remove_file(&p);
        }
    }

    #[test]
    fn changed_base_makes_sidecar_inapplicable_until_set_aside() {
        let p = dir().join("conflict.json");
        std::fs::write(&p, "[1,2,3]").unwrap();
        let side = sidecar::beside(&p);
        let _ = std::fs::remove_file(&side);
        let mut d = open(&p, Mode::Pread);
        d.commit(&Op::Replace {
            path: vec![0, 0],
            value: "10".into(),
        })
        .unwrap();
        drop(d);
        std::fs::write(&p, "[1,2,4]").unwrap(); // azonos méret, más tartalom
        let mut d = open(&p, Mode::Pread);
        assert!(d.edit.conflict.is_some());
        assert!(d.edit_blocker().is_some());
        assert_eq!(text_at(&d, &[0, 0]), "1", "nem alkalmazzuk");
        assert!(d.commit(&Op::Delete { path: vec![0, 0] }).is_err());
        d.discard_sidecar().unwrap(); // félretétel
        let mut bak = side.as_os_str().to_owned();
        bak.push(".bak");
        assert!(std::path::Path::new(&bak).is_file() && !side.exists());
        assert!(d.edit_blocker().is_none());
        let _ = std::fs::remove_file(&bak);
        drop(d);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn ndjson_rows_follow_edits_and_export_materializes() {
        let p = dir().join("rows.ndjson");
        let mut s = String::new();
        for i in 0..1000 {
            s.push_str(&format!("{{\"n\":{i}}}\n"));
        }
        std::fs::write(&p, &s).unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let mut d = open(&p, Mode::Mmap);
        assert_eq!(d.rows.row_count(), 1000);
        d.toggle(&[5]);
        assert_eq!(d.rows.row_count(), 1001);
        d.commit(&Op::Delete { path: vec![2] }).unwrap();
        d.commit(&Op::Insert {
            parent: vec![],
            at: 999,
            key: None,
            value: "{\n \"n\": \"vég\"\n}".into(),
        })
        .unwrap();
        assert_eq!(d.rows.row_count(), 1001);
        assert!(
            d.rows.is_expanded(&[4]),
            "a kinyitott sor eggyel feljebb csúszott"
        );
        let rows = d.visible(998, 5);
        assert_eq!(rows.last().map(|r| r.path.clone()), Some(vec![999]));
        assert_eq!(text_at(&d, &[999]), "{  \"n\": \"vég\" }");
        // Export (CLI-út): pontosan a logikai tartalom.
        let out = dir().join("rows.out.ndjson");
        let n = export_cli(&p, out.as_os_str()).unwrap();
        let got = std::fs::read_to_string(&out).unwrap();
        assert_eq!(n, got.len() as u64);
        let mut want = s.replace("{\"n\":2}\n", "");
        want.push_str("{  \"n\": \"vég\" }\n");
        assert_eq!(got, want);
        // Keresés a logikai tartalomban (a találat logikai offset).
        let h = jv_core::search::spawn_search_in(
            d.src.reader(&d.path).unwrap(),
            jv_core::search::SearchQuery {
                text: "vég".into(),
                case_insensitive: false,
            },
            10,
            || {},
        )
        .unwrap();
        let mut hits = Vec::new();
        while let Ok(ev) = h.events.recv_timeout(Duration::from_secs(5)) {
            match ev {
                jv_core::search::SearchEvent::Hits(v) => hits.extend(v),
                jv_core::search::SearchEvent::Done { .. } => break,
                _ => {}
            }
        }
        assert_eq!(hits, vec![want.find("vég").unwrap() as u64]);
        d.discard_sidecar().unwrap();
        drop(d);
        let _ = std::fs::remove_file(&out);
        let _ = std::fs::remove_file(&p);
    }
}

#[cfg(test)]
mod e2_tests {
    use super::*;
    use crate::watch::{FileState, compare};
    use jv_core::edit::ops::Op;
    use jv_core::source::Mode;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("jv-app-e2-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn open(p: &Path, mode: Mode) -> OpenDoc {
        let mut d = OpenDoc::open(p, mode, Arc::new(|| {})).unwrap();
        let t = Instant::now();
        while d.indexing() && t.elapsed() < Duration::from_secs(10) {
            d.pump();
            std::thread::sleep(Duration::from_millis(2));
        }
        d
    }

    fn users(n: usize) -> String {
        let mut s = String::from("{\n  \"meta\": {\"v\": 1},\n  \"users\": [\n");
        for i in 0..n {
            if i > 0 {
                s.push_str(",\n");
            }
            s.push_str(&format!(
                "    {{\"id\": {i}, \"email\": \"u{i}@pelda.hu\"}}"
            ));
        }
        s.push_str("\n  ]\n}\n");
        s
    }

    fn text_at(d: &OpenDoc, path: &[u64]) -> String {
        let info = d.info_at(path).unwrap();
        d.value_text(&info, 1 << 20).unwrap()
    }

    #[test]
    fn commit_writes_in_place_and_releases_the_lock() {
        for mode in [Mode::Mmap, Mode::Pread] {
            let p = dir().join(format!("commit-{mode:?}.json"));
            let original = users(20_000);
            std::fs::write(&p, &original).unwrap();
            let _ = std::fs::remove_file(sidecar::beside(&p));
            let mut d = open(&p, mode);
            d.commit(&Op::Replace {
                path: vec![0, 1, 7, 1],
                value: "\"r@x.hu\"".into(),
            })
            .unwrap();
            d.commit(&Op::Delete {
                path: vec![0, 1, 100],
            })
            .unwrap();
            assert!(d.commit_blocker().is_none());
            let s = d.commit_in_place().unwrap();
            assert_eq!((s.written, s.remaining.len()), (2, 0));
            // A lemezen: érvényes JSON, a fájl hossza nem változott, a tartalom a logikai nézet.
            let disk = std::fs::read(&p).unwrap();
            assert_eq!(disk.len(), original.len());
            let v: serde_json::Value = serde_json::from_slice(&disk).unwrap();
            assert_eq!(v["users"][7]["email"], "r@x.hu");
            assert_eq!(v["users"][100]["id"], 101);
            assert_eq!(v["users"].as_array().map(Vec::len), Some(19_999));
            // Nincs több függő módosítás: sidecar törölve, zár feloldva, nincs „külső változás”.
            assert!(!sidecar::beside(&p).exists());
            assert!(!d.edit.locked() && d.src.map.pending() == 0);
            assert_eq!(compare(&p, &d.stamp), FileState::Unchanged);
            assert!(std::fs::OpenOptions::new().write(true).open(&p).is_ok());
            // Munkameneten belül a navigáció a régi Skeletonnal is helyes.
            assert_eq!(text_at(&d, &[0, 1, 7, 1]), "r@x.hu");
            assert_eq!(text_at(&d, &[0, 1, 100, 0]), "101");
            assert_eq!(d.mode_for_test(), mode, "a mód megmarad (remap / pread)");
            // Újra szerkeszthető és véglegesíthető.
            d.commit(&Op::Replace {
                path: vec![0, 1, 0, 1],
                value: "\"z\"".into(),
            })
            .unwrap();
            d.commit_in_place().unwrap();
            let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
            assert_eq!(v["users"][0]["email"], "z");
            drop(d);
            let _ = std::fs::remove_file(&p);
        }
    }

    /// E3 / B osztály: pretty fájlban a hosszabb érték a közeli whitespace-ből helyben íródik.
    #[test]
    fn growth_borrows_nearby_whitespace() {
        let p = dir().join("borrow.json");
        let original = users(50);
        std::fs::write(&p, &original).unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let mut d = open(&p, Mode::Mmap);
        d.commit(&Op::Replace {
            path: vec![0, 1, 3, 1],
            value: "\"sokkal-hosszabb-cim@pelda.hu\"".into(),
        })
        .unwrap();
        let s = d.commit_in_place().unwrap();
        assert_eq!((s.written, s.remaining.len()), (1, 0));
        assert!(!sidecar::beside(&p).exists() && !d.edit.locked());
        let disk = std::fs::read(&p).unwrap();
        assert_eq!(disk.len(), original.len(), "a fájl hossza nem változik");
        let v: serde_json::Value = serde_json::from_slice(&disk).unwrap();
        assert_eq!(v["users"][3]["email"], "sokkal-hosszabb-cim@pelda.hu");
        assert_eq!(text_at(&d, &[0, 1, 3, 1]), "sokkal-hosszabb-cim@pelda.hu");
        assert_eq!(text_at(&d, &[0, 1, 49, 1]), "u49@pelda.hu");
        drop(d);
        let d = open(&p, Mode::Pread);
        assert_eq!(text_at(&d, &[0, 1, 3, 1]), "sokkal-hosszabb-cim@pelda.hu");
        drop(d);
        let _ = std::fs::remove_file(&p);
    }

    fn minified(n: usize) -> String {
        let v: serde_json::Value = serde_json::from_str(&users(n)).unwrap();
        serde_json::to_string(&v).unwrap()
    }

    #[test]
    fn growth_stays_in_sidecar_and_is_reported_by_path() {
        let p = dir().join("grow.json");
        std::fs::write(&p, minified(50)).unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let mut d = open(&p, Mode::Pread);
        d.commit(&Op::Replace {
            path: vec![0, 1, 3, 0],
            value: "\"sokkal-hosszabb-cim@pelda.hu\"".into(),
        })
        .unwrap();
        d.commit(&Op::Replace {
            path: vec![0, 1, 9, 0],
            value: "\"r\"".into(),
        })
        .unwrap();
        let s = d.commit_in_place().unwrap();
        assert_eq!(s.written, 1);
        assert_eq!(s.remaining.len(), 1);
        assert_eq!(s.remaining[0].0, "$.users[3].email");
        assert!(sidecar::beside(&p).is_file() && d.edit.locked());
        assert_eq!(d.src.map.pending(), 1);
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        assert_eq!(v["users"][9]["email"], "r");
        assert_eq!(
            v["users"][3]["email"], "u3@pelda.hu",
            "a hosszabb még nincs a .json-ban"
        );
        drop(d);
        // Újranyitva: a maradék a sidecarból jön, a beírt rész a .json-ból.
        let d = open(&p, Mode::Mmap);
        assert_eq!(d.edit.loaded.map(|l| l.0), Some(1));
        assert_eq!(text_at(&d, &[0, 1, 3, 0]), "sokkal-hosszabb-cim@pelda.hu");
        assert_eq!(text_at(&d, &[0, 1, 9, 0]), "r");
        drop(d);
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let _ = std::fs::remove_file(&p);
    }

    fn wait(job: &crate::finalize::ShiftJob) -> Result<(), String> {
        job.rx
            .recv_timeout(Duration::from_secs(30))
            .unwrap_or_else(|e| Err(e.to_string()))
    }

    /// E3 / C osztály az app útján: minifikált fájl (nincs ellopható whitespace) → az ajánlat
    /// számai (farok, ≈ 2 × (N − p) forgalom, többlethely) → „összeomlás” → a megnyitás helyett
    /// folytatás (az export is elutasítja) → háttérszálas befejezés → újranyitás: sidecar és
    /// napló nincs, a .json a módosított tartalom.
    #[test]
    fn tail_shift_offer_crash_resume_and_reopen() {
        use crate::finalize::{ShiftOffer, spawn};
        use jv_core::edit::shift::{self, CHUNK, ShiftPlan};
        let p = dir().join("shift.json");
        let original = minified(2000);
        std::fs::write(&p, &original).unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let mut d = open(&p, Mode::Mmap);
        let long = "\"egy-jóval-hosszabb-cím@pelda.hu\"";
        d.commit(&Op::Replace {
            path: vec![0, 1, 1500, 0],
            value: long.into(),
        })
        .unwrap();
        let s = d.commit_in_place().unwrap();
        assert_eq!(s.remaining.len(), 1);
        assert_eq!(s.remaining[0].0, "$.users[1500].email");
        let side = d.edit.sidecar_path().unwrap().to_path_buf();
        let plan = ShiftPlan::new(&d.src, CHUNK).unwrap();
        let o = ShiftOffer::new(
            p.clone(),
            side.clone(),
            plan.clone(),
            d.src.map.add.clone(),
            1,
        );
        let n = original.len() as u64;
        assert_eq!(o.tail(), n - o.plan.p);
        assert!(o.tail() < n / 3, "a farok a fájl vége (a 1500. elemtől)");
        assert_eq!(o.growth(), d.src.len() - n);
        // Δ < blokk: minden lépés naplózott → az írási forgalom ≈ 2 × (N − p).
        assert_eq!(o.vol.journal, o.vol.data);
        assert_eq!(o.vol.data, d.src.len() - o.plan.p);
        assert_eq!(o.extra_space(), o.growth() + 2 * CHUNK);
        assert!(o.est.0 > 0.0 && o.est.1 > o.est.0);
        let want = d.src.read_range(0, d.src.len()).into_owned();
        drop(d); // leképezés, zár, sidecar-író el
        // „Összeomlás” az első lépés közepén.
        let done = std::sync::atomic::AtomicU64::new(0);
        assert!(shift::run(&p, &side, &plan, &o.add, None, &done, Some(0)).is_err());
        let r = shift::pending(&p).expect("megszakadt eltolás");
        assert!(export_cli(&p, std::ffi::OsStr::new("-")).is_err());
        let o = ShiftOffer::resuming(p.clone(), r);
        assert!(o.resume.is_some());
        let job = spawn(o, None, eframe::egui::Context::default()).unwrap();
        wait(&job).unwrap();
        assert!(shift::pending(&p).is_none());
        assert!(!side.exists() && !shift::journal_path(&p).exists());
        let disk = std::fs::read(&p).unwrap();
        assert_eq!(disk, want, "a lemez bájtra a logikai dokumentum");
        let d = open(&p, Mode::Pread);
        assert!(d.edit.loaded.is_none() && !d.edit.locked());
        assert_eq!(
            text_at(&d, &[0, 1, 1500, 0]),
            "egy-jóval-hosszabb-cím@pelda.hu"
        );
        assert_eq!(text_at(&d, &[0, 1, 1999, 1]), "1999");
        drop(d);
        let _ = std::fs::remove_file(&p);
    }

    /// Megszakítás nélküli futás: a háttérszál végez, a sidecar törlődik.
    #[test]
    fn tail_shift_runs_in_background_to_completion() {
        use crate::finalize::{ShiftOffer, spawn};
        use jv_core::edit::shift::{CHUNK, ShiftPlan};
        let p = dir().join("shift2.json");
        std::fs::write(&p, minified(300)).unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let mut d = open(&p, Mode::Pread);
        for i in [5u64, 250] {
            d.commit(&Op::Replace {
                path: vec![0, 1, i, 0],
                value: format!("\"hosszabb-{i}@pelda.hu\""),
            })
            .unwrap();
        }
        d.commit_in_place().unwrap();
        let side = d.edit.sidecar_path().unwrap().to_path_buf();
        let plan = ShiftPlan::new(&d.src, CHUNK).unwrap();
        let o = ShiftOffer::new(p.clone(), side.clone(), plan, d.src.map.add.clone(), 2);
        drop(d);
        let job = spawn(o, None, eframe::egui::Context::default()).unwrap();
        wait(&job).unwrap();
        assert!(!side.exists());
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        assert_eq!(v["users"][5]["email"], "hosszabb-5@pelda.hu");
        assert_eq!(v["users"][250]["email"], "hosszabb-250@pelda.hu");
        assert_eq!(v["users"].as_array().map(Vec::len), Some(300));
        let _ = std::fs::remove_file(&p);
    }
}
