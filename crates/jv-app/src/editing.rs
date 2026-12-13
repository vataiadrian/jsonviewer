//! Editing in the app (E1): sidecar session, operations, undo/redo, row-model adjustment.
//!
//! Lifecycle (ARCHITECTURE.md §10.4–10.5):
//! - the sidecar and the `BaseGuard` are created on the first valid commit;
//! - every commit / undo / redo goes to the journal immediately (`write`; `Ctrl+S` flushes);
//! - when no modifications remain (everything undone, or "Discard sidecar"), the sidecar is
//!   deleted and the lock is released IMMEDIATELY.

use crate::doc::OpenDoc;
use crate::mutate::{self, Preview};
use jv_core::IndexConfig;
use jv_core::edit::EditedSource;
use jv_core::edit::guard::{BaseGuard, GuardError};
use jv_core::edit::inplace::{self, Class, Lock};
use jv_core::edit::map::{Group, RowSplice, TextChange};
use jv_core::edit::ops::{BatchOutcome, Op, Outcome, Planned};
use jv_core::edit::sidecar::{self, Fingerprint, Header, SessionLock, SidecarWriter};
use jv_core::index::Skeleton;
use jv_core::jq::edits;
use jv_core::nav::NodeRef;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Edited bytes up to which "is the content back to the file's?" is checked.
const SAME_CHECK_LIMIT: u64 = 4 * 1024 * 1024;

/// Unsaved changes: the document differs from the file on disk. Undoing back to the saved
/// state clears it, and so does editing the text back to the file's bytes by hand (checked
/// when the document has the file's length and at most `SAME_CHECK_LIMIT` edited bytes; the
/// answer is kept per edit version).
pub fn is_dirty(d: &OpenDoc) -> bool {
    if !d.src.map.is_dirty() {
        return false;
    }
    let v = d.src.map.version;
    if let Some((at, same)) = d.edit.same_as_file.get()
        && at == v
    {
        return !same;
    }
    let same = d.src.same_as_base(SAME_CHECK_LIMIT) == Some(true);
    d.edit.same_as_file.set(Some((v, same)));
    !same
}

/// Whether the tree (and folds, breadcrumb, the formatted view) still matches the text.
pub use jv_core::edit::map::Structure;

pub fn structure(d: &OpenDoc) -> Structure {
    d.src.map.structure()
}

/// The save engine's input: the logical document as pieces over the file, the add bytes, and
/// the old-file ranges the undo history needs after the save.
pub fn save_input(d: &OpenDoc) -> crate::save_ui::engine::SaveInput {
    let (pieces, add) = d.src.snapshot(0, d.src.len());
    crate::save_ui::engine::SaveInput {
        path: d.path.clone(),
        base_len: d.src.base.len(),
        pieces,
        add: add.into(),
        preserve: d.src.map.preserve_ranges(),
        spill: d.src.spill_path().map(std::path::Path::to_path_buf),
        base_id: d.base_id,
    }
}

/// Logs a transaction; one with spilled pieces names the spill file and its spans first, so
/// the replay can read them.
fn log_step(
    w: &mut SidecarWriter,
    map: &jv_core::edit::EditMap,
    t: &jv_core::edit::map::Txn,
) -> std::io::Result<()> {
    if t.touches_spill() {
        let s = map
            .spill
            .as_ref()
            .ok_or_else(|| std::io::Error::other("spilled pieces without a spill file"))?;
        w.name_spill(s.path(), map.spill_spans())?;
    }
    w.log_txn(&map.add, t)
}

/// After a successful save and reopen: the undo history taken from the document before the
/// save moves onto the new file and the undo stash. `false`: the history is gone (no stash).
pub fn rebase_after_save(
    d: &mut OpenDoc,
    history: jv_core::edit::EditMap,
    out: &crate::save_ui::engine::SaveOutcome,
) -> bool {
    use jv_core::edit::map::{Rebased, SavedStash};
    d.src.map = history;
    // The save removed the sidecar: nothing on disk refers to the spill file any more, it goes
    // with the history (a new edit's sidecar keeps it again).
    d.src.map.keep_spill(false);
    let stash = out.undo_stash.as_ref().map(|s| SavedStash {
        path: s.path.clone(),
        ranges: s.ranges.iter().map(|r| (r.old, r.len, r.at)).collect(),
    });
    d.src.map.rebase_after_save(out.new_len, stash) == Rebased::Kept
}

/// Work done on another thread: a planned batch ([`OpenDoc::plan_batch`]) or a mutation
/// with its preview ([`OpenDoc::plan_mutation_preview`]).
pub struct Pending<T> {
    rx: std::sync::mpsc::Receiver<Result<T, String>>,
}

pub type PendingBatch = Pending<Planned>;

/// A planned whole-file mutation and its preview.
pub struct MutationPlan {
    pub planned: Planned,
    pub preview: Preview,
}

impl<T> Pending<T> {
    /// The result, once ready (`None` while the thread still works).
    pub fn try_take(&self) -> Option<Result<T, String>> {
        match self.rx.try_recv() {
            Ok(r) => Some(r),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err(
                "internal error: the planning thread ended without a result".into(),
            )),
        }
    }
}

/// A sidecar found at open time that CANNOT be applied (the base file has changed since).
#[derive(Clone, Debug)]
pub struct SidecarConflict {
    pub path: PathBuf,
    pub reason: String,
    /// Another window edits the file: its sidecar is live, not to be set aside.
    pub busy: bool,
    /// Only the base file's mtime differs (same size, identity and content samples), but its
    /// whole content cannot be compared: the file is over [`sidecar::CONTENT_HASH_MAX`] or the
    /// sidecar predates the content CRC. The user may load the modifications anyway.
    pub unverified: bool,
}

#[derive(Default)]
pub struct EditState {
    /// (edit version, the document has the file's bytes): [`is_dirty`]'s cache.
    same_as_file: std::cell::Cell<Option<(u64, bool)>>,
    writer: Option<SidecarWriter>,
    /// Steps up to this sequence number are not in the sidecar (made before it was started):
    /// undoing or redoing one starts it over ([`OpenDoc::restart_journal`]).
    floor: u64,
    /// The document differs from the file but no sidecar can describe it (a restart failed:
    /// spilled bytes, a full disk): edits are not journaled until it can be started over, as a
    /// sidecar holding only the later edits would restore a wrong document.
    unjournalable: bool,
    /// Held with the writer: no other window writes the same file's sidecar meanwhile.
    session: Option<SessionLock>,
    guard: Option<BaseGuard>,
    /// Fingerprint of the base file at open time (goes into the sidecar header).
    base: Option<Fingerprint>,
    pub conflict: Option<SidecarConflict>,
    /// The lock could not be acquired (another program holds the file for writing) — the sidecar
    /// still works.
    pub guard_error: Option<String>,
    /// Number of modifications restored from the sidecar at open time (and whether the tail was
    /// torn).
    pub loaded: Option<(usize, bool)>,
    /// Header of the active sidecar (with the base file's fingerprint) — needed for committing.
    header: Option<Header>,
    /// At open time an interrupted commit was rolled back (message).
    pub recovered: Option<String>,
    /// The base file cannot be opened for writing (read-only attribute, no write permission,
    /// read-only file system): editing is refused up front instead of at the commit. Checked at
    /// open and again whenever editor mode is switched on.
    pub read_only: bool,
    /// A save of this document runs: it is read-only until the save ends.
    pub saving: bool,
    /// Format Document runs on this document: it is read-only until the result is applied.
    pub formatting: bool,
    /// The user chose to load a sidecar whose base file differs in its mtime only and cannot be
    /// verified further ([`SidecarConflict::unverified`]). Consumed by the next load.
    trust_date: bool,
    /// The base file's content CRC, computed on another thread when a session starts (reading
    /// up to [`sidecar::CONTENT_HASH_MAX`] bytes would stall the first keystroke); written into
    /// the header when it arrives.
    content_crc: Option<std::sync::mpsc::Receiver<Option<u32>>>,
}

/// Summary of an in-place commit (E2).
#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub struct CommitSummary {
    pub written: usize,
    pub bytes: u64,
    pub ms: f64,
    /// Spans left in the sidecar: (JSON Path, reason). The path is empty past the first
    /// [`LABELLED`].
    pub remaining: Vec<(String, String)>,
}

/// How many remaining spans of a commit get a JSON Path (the note shows the first five).
#[cfg_attr(not(test), allow(dead_code))]
pub const LABELLED: usize = 16;

/// At open time, BEFORE the `Source` (and the mapping): if the sidecar ends with the intent record
/// of
/// an interrupted in-place write, roll the .json back from the pre-images (E2).
pub(crate) fn recover_before_open(path: &Path) -> Option<String> {
    let quick = File::open(path).and_then(|f| Fingerprint::quick(&f)).ok()?;
    let side = sidecar::find(path, &quick)?;
    // E3: roll forward a reflink swap past its commit point (or delete a half-finished .jvnew).
    match jv_core::edit::reflink::recover(path, &side) {
        Ok(true) => {
            return Some(
                "An interrupted reflink commit was completed — the .json now holds the modified content."
                    .into(),
            );
        }
        Ok(false) => {}
        Err(e) => {
            return Some(format!(
                "An interrupted reflink commit could not be completed ({e}) — the sidecar was left in place."
            ));
        }
    }
    match inplace::recover_interrupted(path, &side) {
        Ok(m) => m,
        Err(e) => Some(format!(
            "Recovering an interrupted commit failed ({e}) — the sidecar was left in place."
        )),
    }
}

/// The `BaseGuard` during a commit: released right before the write-open, reacquired afterwards
/// (if pending modifications remain).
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
        // The content CRC lets a later open accept the file after a mere touch: wait for it.
        self.take_content_crc(true);
        // On close the journal must be durable (also against power loss).
        if let Some(w) = &self.writer {
            let _ = w.sync();
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
impl EditState {
    /// The content CRC computed for a new session ([`OpenDoc::open_session`]), once it is
    /// ready (`wait`: block until it is): into the sidecar header.
    fn take_content_crc(&mut self, wait: bool) {
        let Some(rx) = &self.content_crc else {
            return;
        };
        let crc = if wait {
            rx.recv().ok().flatten()
        } else {
            match rx.try_recv() {
                Ok(c) => c,
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => None,
            }
        };
        self.content_crc = None;
        let (Some(crc), Some(w), Some(h)) = (crc, &mut self.writer, &mut self.header) else {
            return;
        };
        let mut next = h.clone();
        next.content = Some(crc);
        next.seq += 1;
        // Without it only the exact fingerprint matches a later open; not worth an error.
        if w.update_header(&next).is_ok() {
            *h = next;
        }
    }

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
            Err(e) => self.edit.guard_error = Some(format!("the file cannot be locked: {e}")),
        }
    }

    /// At open time: find, validate and replay an existing sidecar.
    pub(crate) fn load_sidecar(&mut self) {
        // Metadata only for the lookup; the content samples (64 × 4 KiB reads) are taken only if a
        // sidecar
        // actually exists — the open path does not slow down.
        let Ok(quick) = File::open(&self.path).and_then(|f| Fingerprint::quick(&f)) else {
            return;
        };
        let Some(path) = sidecar::find(&self.path, &quick) else {
            return;
        };
        // Another window holds the session: its sidecar is live — neither replayed nor resumed
        // here (two writers would interleave their records).
        let session = match SessionLock::acquire(&quick) {
            Ok(l) => l,
            Err(e) => {
                self.edit.conflict = Some(SidecarConflict {
                    path,
                    reason: format!("{e} — close it there, then reopen the file here"),
                    busy: true,
                    unverified: false,
                });
                return;
            }
        };
        let Ok(fp) = self.fingerprint() else { return };
        let loaded = match sidecar::read(&path) {
            Ok(Some(l)) => l,
            Ok(None) => {
                self.edit.conflict = Some(SidecarConflict {
                    reason: no_header(&path),
                    path,
                    busy: false,
                    unverified: false,
                });
                return;
            }
            Err(e) => {
                self.edit.conflict = Some(SidecarConflict {
                    path,
                    reason: format!("the sidecar cannot be read: {e}"),
                    busy: false,
                    unverified: false,
                });
                return;
            }
        };
        // A touch (or a failed save that rewrote nothing) moves only the mtime: the content
        // hash recorded in the header tells such a file apart from a really changed one.
        let same = File::open(&self.path)
            .map(|f| sidecar::base_matches(&loaded.header, &f, &fp))
            .unwrap_or(false);
        // Nothing but the date differs and the content cannot be compared as a whole (a large
        // file, an older sidecar): the user decides.
        let unverified = !same
            && loaded.header.content.is_none()
            && loaded.header.format == self.cfg.format
            && sidecar::only_mtime_differs(&loaded.header, &fp);
        let trusted = unverified && std::mem::take(&mut self.edit.trust_date);
        if (!same && !trusted) || loaded.header.format != self.cfg.format {
            self.edit.conflict = Some(SidecarConflict {
                path,
                reason: if unverified {
                    "only the .json's modification date has changed since the sidecar was \
                     created (its size, identity and 64 content samples match), but its whole \
                     content cannot be checked (a file over 512 MiB, or an older sidecar)"
                } else {
                    "the .json has changed since the sidecar was created — the modifications \
                     cannot be applied to it safely"
                }
                .into(),
                busy: false,
                unverified,
            });
            return;
        }
        // Cut exactly at a record boundary: what is left would replay as a shorter, valid
        // history — the later modifications would vanish without a trace.
        if loaded.missing > 0 {
            self.edit.conflict = Some(SidecarConflict {
                path,
                reason: incomplete(&loaded),
                busy: false,
                unverified: false,
            });
            return;
        }
        // The spill file the journal names stays on disk whatever comes of the replay (a
        // conflict keeps the sidecar for inspection, a resumed one refers to it).
        self.src.map.keep_spill(true);
        let (n, err) = sidecar::replay_beside(&mut self.src.map, &loaded.records, &self.path);
        let torn = loaded.torn || err.is_some();
        if self.src.map.pending() == 0 {
            // Only a journal that held a transaction can have had all its edits undone. One
            // without (nothing, or add-buffer bytes only) was cut short or never got its first
            // transaction: kept either way.
            if torn || !sidecar::has_history(&loaded.records) {
                // Nothing could be restored from a damaged journal: it is kept (to be set aside
                // or inspected), never deleted unread, and so is the spill file it names (a
                // read error may have been passing).
                self.src.map.reset();
                self.edit.conflict = Some(SidecarConflict {
                    path,
                    reason: if loaded.short {
                        "the sidecar is incomplete — it ends inside its header area (it was most \
                         likely cut short); none of its modifications could be restored"
                    } else if torn {
                        "the sidecar is damaged — none of its modifications could be restored"
                    } else {
                        "the sidecar holds no modifications at all — it may have been cut short"
                    }
                    .into(),
                    busy: false,
                    unverified: false,
                });
                return;
            }
            // Everything undone: nothing to keep.
            let _ = std::fs::remove_file(&path);
            self.src.map.keep_spill(false);
            return;
        }
        let add_logged = self.src.map.add.len() as u64;
        let valid_end = sidecar::end_of(&loaded, n);
        if torn {
            // Resuming cuts the damaged tail off: keep a copy of the journal as it was, so the
            // bytes past the cut can still be inspected or recovered.
            let note = match back_up(&path) {
                Ok(bak) => format!(
                    "The sidecar's tail was damaged and has been cut off; the original journal \
                     is kept as {}",
                    bak.display()
                ),
                Err(e) => format!(
                    "The sidecar's tail was damaged and has been cut off (no backup could be \
                     made: {e})"
                ),
            };
            self.edit.recovered = Some(match self.edit.recovered.take() {
                Some(prev) => format!("{prev}\n{note}"),
                None => note,
            });
        }
        let mut header = loaded.header.clone();
        match SidecarWriter::resume(&path, valid_end, add_logged) {
            Ok(mut w) => {
                if header.base != fp {
                    // Same content, new mtime: re-anchor the journal to the file as it is now.
                    header.seq += 1;
                    header.base = fp.clone();
                    if let Err(e) = w.update_header(&header) {
                        self.src.map.reset();
                        self.edit.conflict = Some(SidecarConflict {
                            path,
                            reason: format!("the sidecar cannot be written: {e}"),
                            busy: false,
                            unverified: false,
                        });
                        return;
                    }
                }
                self.edit.header = Some(header);
                // Logging must never wait for the disk on the UI thread.
                let _ = w.background();
                self.src.map.keep_spill(true);
                self.edit.writer = Some(w);
            }
            Err(e) => {
                self.src.map.reset();
                self.edit.conflict = Some(SidecarConflict {
                    path,
                    reason: format!("the sidecar cannot be written: {e}"),
                    busy: false,
                    unverified: false,
                });
                return;
            }
        }
        self.edit.session = Some(session);
        self.acquire_guard();
        self.edit.loaded = Some((self.src.map.pending(), torn));
        self.after_edit(&[]);
    }

    /// New sidecar with the current state (first commit, or a redo after everything was undone).
    /// Starts the sidecar if there is none, before an edit (`text`: one journaled as a text
    /// record, numbered by the replay). A document that is not the plain file any more (steps
    /// undone past a save, or kept after the last sidecar went) is journaled first as one step
    /// from the file: a step logged on its own could not be replayed on the file.
    fn open_session(&mut self, text: bool) -> Result<(), String> {
        if self.edit.writer.is_some() {
            return Ok(());
        }
        // A sidecar always starts from the document as it is: trying again after a failure is
        // safe.
        self.edit.unjournalable = false;
        let base = self.src.map.journal_base();
        let fp = self
            .fingerprint()
            .map_err(|e| format!("the base file cannot be read: {e}"))?;
        let session = SessionLock::acquire(&fp).map_err(|e| {
            format!("{e} — the modifications would overwrite each other; close it there first")
        })?;
        let header = Header {
            seq: 1,
            flags: 0,
            format: self.cfg.format,
            base: fp,
            content: None,
            records: None,
        };
        let w = sidecar::create_for(&self.path, &header).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                "a sidecar was created for this file since it was opened (another jsonviewer \
                 window?) — reopen the file to load its modifications"
                    .to_owned()
            } else {
                format!("the sidecar cannot be created: {e}")
            }
        })?;
        let mut w = w;
        let logged = match &base {
            Some(b) => log_step(&mut w, &self.src.map, b),
            // Its text edits are numbered as the document's (a replay starts at 1).
            None if text => w.log_seq(self.src.map.last_seq() + 1),
            None => Ok(()),
        };
        if let Err(e) = logged {
            let _ = w.delete();
            if base.is_some() {
                // A full disk or the like: no recovery for these changes (the next edit tries
                // again), rather than a wrong one.
                self.edit.unjournalable = true;
                return Ok(());
            }
            return Err(format!("the sidecar cannot be written: {e}"));
        }
        self.edit.floor = self.src.map.last_seq();
        // Logging must never wait for the disk on the UI thread.
        let _ = w.background();
        // The sidecar may refer to the spill file: it survives a close now.
        self.src.map.keep_spill(true);
        self.edit.writer = Some(w);
        self.edit.session = Some(session);
        self.edit.header = Some(header);
        let (tx, rx) = std::sync::mpsc::channel();
        let path = self.path.clone();
        let spawned = std::thread::Builder::new()
            .name("jv-content-crc".into())
            .spawn(move || {
                let crc = File::open(&path)
                    .ok()
                    .and_then(|f| sidecar::content_crc(&f));
                let _ = tx.send(crc);
            });
        self.edit.content_crc = spawned.is_ok().then_some(rx);
        self.acquire_guard();
        Ok(())
    }

    /// An edit was refused after its call started the sidecar: it goes again (a base step it
    /// may hold is journaled again by the next edit), so a crash leaves no empty one behind.
    fn drop_unused_session(&mut self, fresh: bool) {
        if fresh && self.edit.writer.is_some() {
            self.close_session();
        }
    }

    /// Journals the value-level step just applied. On a write error the step is taken back.
    fn journal_last(&mut self) -> Result<(), String> {
        let (Some(w), Some(t)) = (self.edit.writer.as_mut(), self.src.map.applied().last()) else {
            return Ok(());
        };
        if let Err(e) = log_step(w, &self.src.map, t) {
            self.src.map.retract();
            return Err(format!("the sidecar cannot be written: {e}"));
        }
        Ok(())
    }

    /// Leaving a document whose text is back to the file's bytes (edited back by hand, or an
    /// undo past a save then a redo): its sidecar would offer to restore nothing.
    pub fn drop_clean_session(&mut self) {
        if self.edit.writer.is_some() && !is_dirty(self) {
            self.close_session();
        }
    }

    /// Deletes the sidecar and releases the lock (no pending modifications left).
    fn close_session(&mut self) {
        if let Some(w) = self.edit.writer.take() {
            let _ = w.delete();
        }
        // No sidecar refers to it: it goes with the history.
        self.src.map.keep_spill(false);
        self.edit.floor = self.src.map.last_seq();
        self.edit.unjournalable = false;
        self.edit.session = None;
        self.edit.header = None;
        self.edit.content_crc = None;
        self.edit.guard = None;
        self.edit.guard_error = None;
    }

    fn apply_rows(&mut self, r: &RowSplice) {
        self.text.apply_splice(r);
        if let Some(p) = &r.collapse {
            self.rows.collapse(p);
        }
        self.rows
            .splice_children(&r.parent, r.at, r.removed, r.inserted);
        // Paths of growing big containers shift the same way.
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

    /// After every edit: apply its row splices (in order), drop the offset-dependent caches,
    /// refresh the root child count.
    fn after_edit(&mut self, rows: &[RowSplice]) {
        self.edit.take_content_crc(false);
        for r in rows {
            self.apply_rows(r);
        }
        self.refs.clear();
        self.refs.insert(Vec::new(), NodeRef::Big(0));
        let root_n = self.ix().root_children();
        self.rows.set_count(&[], root_n);
        self.restore = None;
        self.version += 1;
    }

    /// Executes and journals one edit operation.
    pub fn commit(&mut self, op: &Op) -> Result<Outcome, String> {
        if self.edit.conflict.is_some() {
            return Err("decide about the inapplicable sidecar first".into());
        }
        let fresh = self.edit.writer.is_none();
        self.open_session(false)?;
        let out = match self.src.edit(&self.skel, &self.cfg, op) {
            Ok(out) => out,
            Err(e) => {
                self.drop_unused_session(fresh);
                return Err(e);
            }
        };
        self.journal_last()?;
        self.after_edit(std::slice::from_ref(&out.rows));
        self.view.selected = Some(out.select.clone());
        Ok(out)
    }

    /// Executes and journals one text edit (raw text view): logical `[at, at + remove)` becomes
    /// `bytes`; a run of typing with the same `Group::Typing` id is one undo step.
    pub fn commit_text(
        &mut self,
        at: u64,
        remove: u64,
        bytes: &[u8],
        group: Group,
    ) -> Result<TextChange, String> {
        if let Some(b) = self.edit_blocker() {
            return Err(b.into());
        }
        let fresh = self.edit.writer.is_none();
        self.open_session(true)?;
        let ch = match self.src.splice_text(at, remove, bytes, group) {
            Ok(ch) => ch,
            Err(e) => {
                self.drop_unused_session(fresh);
                return Err(e.to_string());
            }
        };
        if let Some(w) = self.edit.writer.as_mut()
            && let Err(e) = w.log_text(&self.src.map.add, at, remove, ch.inserted, group)
        {
            // The step stays (it is on screen); only crash recovery lost it.
            self.after_edit(&[]);
            return Err(format!("the sidecar cannot be written: {e}"));
        }
        if self.src.map.pending() == 0 {
            // Typed and erased again: nothing left to keep, unless the document still differs
            // from the file (undone past a save earlier).
            self.restart_journal();
        }
        self.after_edit(&[]);
        Ok(ch)
    }

    /// An appender for big generated text (Format Document on a multi-GB file): the bytes go
    /// to `<file>.jvspill` beside the document, on any thread; then [`Self::commit_spill`].
    pub fn spill_appender(&mut self) -> Result<jv_core::edit::map::SpillAppender, String> {
        if let Some(b) = self.edit_blocker() {
            return Err(b.into());
        }
        let p = sidecar::spill_path_for(&self.path);
        self.src
            .map
            .attach_spill(&p)
            .and_then(|()| self.src.map.spill_appender())
            .map_err(|e| format!("the spill file cannot be written: {e}"))
    }

    /// Replaces logical `[at, at + remove)` with the spilled bytes `span` (one undo step) and
    /// journals a reference to them.
    pub fn commit_spill(
        &mut self,
        at: u64,
        remove: u64,
        span: &jv_core::edit::map::SpillSpan,
    ) -> Result<TextChange, String> {
        if let Some(b) = self.edit_blocker() {
            return Err(b.into());
        }
        let fresh = self.edit.writer.is_none();
        self.open_session(true)?;
        let ch = match self.src.map.splice_spill(at, remove, span) {
            Ok(ch) => ch,
            Err(e) => {
                self.drop_unused_session(fresh);
                return Err(e.to_string());
            }
        };
        let path = self.src.spill_path().map(std::path::Path::to_path_buf);
        if let (Some(w), Some(p)) = (self.edit.writer.as_mut(), path)
            && let Err(e) = w.log_spill(&p, at, remove, span)
        {
            self.after_edit(&[]);
            return Err(format!("the sidecar cannot be written: {e}"));
        }
        self.after_edit(&[]);
        Ok(ch)
    }

    /// Executes and journals several edits as one transaction (one Ctrl+Z), e.g. the leaf edits of
    /// a whole-file `jq` mutation. Nothing changes on error. Plans on this thread; large batches
    /// go through [`Self::plan_batch`] instead.
    // The whole-file jq mutation plans with a preview (`plan_mutation_preview`); these stay
    // for the tests and other batch callers.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn commit_batch(&mut self, ops: &[Op], label: &str) -> Result<BatchOutcome, String> {
        let planned = self.src.plan_many(&self.skel, &self.cfg, ops, label)?;
        self.commit_planned(planned)
    }

    /// Plans a batch on a background thread (a copy of the pending state over the base file
    /// opened again), so 10,000 edits spread over a huge array (~0.8 s) do not freeze the UI.
    /// `notify` wakes the UI when the plan is ready; [`Self::commit_planned`] then applies it
    /// (milliseconds), unless the document changed in between.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn plan_batch(&self, ops: Vec<Op>, label: String) -> Result<PendingBatch, String> {
        self.plan_with(label, move |_, _, _| Ok(ops))
    }

    /// [`Self::plan_batch`] for the edits file of an element-wise mutation over `target`
    /// (read, checked against the document and removed on the planning thread).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn plan_mutation(
        &self,
        target: edits::Target,
        file: PathBuf,
        label: String,
    ) -> Result<PendingBatch, String> {
        self.plan_with(label, move |src, skel, cfg| {
            let ops = edits::load(src, skel, cfg, &target, &file);
            let _ = std::fs::remove_file(&file);
            ops
        })
    }

    /// Plans the ops `make` builds from a private copy of the document, on another thread.
    fn plan_with(
        &self,
        label: String,
        make: impl FnOnce(&EditedSource, &Skeleton, &IndexConfig) -> Result<Vec<Op>, String>
        + Send
        + 'static,
    ) -> Result<PendingBatch, String> {
        if self.edit.conflict.is_some() {
            return Err("decide about the inapplicable sidecar first".into());
        }
        let copy = self.src.planning_copy();
        let (skel, cfg, notify) = (self.skel.clone(), self.cfg.clone(), self.notify.clone());
        let path = self.path.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("jv-plan-batch".into())
            .spawn(move || {
                let planned = copy.open(&path).and_then(|src| {
                    let ops = make(&src, &skel, &cfg)?;
                    src.plan_many(&skel, &cfg, &ops, &label)
                });
                let _ = tx.send(planned);
                notify();
            })
            .map_err(|e| format!("cannot start the planning thread: {e}"))?;
        Ok(Pending { rx })
    }

    /// [`Self::plan_mutation`] with a preview: the edit counts, the first edits by path, and
    /// what saving will take once they are applied (computed on the planning thread).
    pub fn plan_mutation_preview(
        &self,
        target: edits::Target,
        file: PathBuf,
        label: String,
    ) -> Result<Pending<MutationPlan>, String> {
        if self.edit.conflict.is_some() {
            return Err("decide about the inapplicable sidecar first".into());
        }
        let copy = self.src.planning_copy();
        let (skel, cfg, notify) = (self.skel.clone(), self.cfg.clone(), self.notify.clone());
        let path = self.path.clone();
        let dir = path
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("jv-plan-mutation".into())
            .spawn(move || {
                let r = copy.open(&path).and_then(|src| {
                    let ops = edits::load(&src, &skel, &cfg, &target, &file);
                    let _ = std::fs::remove_file(&file);
                    let ops = ops?;
                    let planned = src.plan_many(&skel, &cfg, &ops, &label)?;
                    let mut preview = mutate::preview(&src, &skel, &cfg, &ops, &planned);
                    preview.save = mutate::save_cost(src, &cfg, planned.clone(), &dir);
                    Ok(MutationPlan { planned, preview })
                });
                let _ = tx.send(r);
                notify();
            })
            .map_err(|e| format!("cannot start the planning thread: {e}"))?;
        Ok(Pending { rx })
    }

    /// Applies and journals a planned batch as one transaction. Nothing changes on error
    /// (including "the document changed while the edits were prepared").
    pub fn commit_planned(&mut self, planned: Planned) -> Result<BatchOutcome, String> {
        if self.edit.conflict.is_some() {
            return Err("decide about the inapplicable sidecar first".into());
        }
        let fresh = self.edit.writer.is_none();
        self.open_session(false)?;
        let out = match self.src.apply_planned(&self.cfg, planned) {
            Ok(out) => out,
            Err(e) => {
                self.drop_unused_session(fresh);
                return Err(e);
            }
        };
        self.journal_last()?;
        self.after_edit(&out.rows);
        Ok(out)
    }

    /// Undo. `Some(label)` if there was anything to undo.
    pub fn undo_edit(&mut self) -> Option<String> {
        let label = self.src.map.last_label().map(str::to_owned)?;
        let seq = self.src.map.applied().last().map(|t| t.seq)?;
        let rows = self.src.undo()?;
        if self.unjournaled(seq) {
            self.restart_journal();
        } else {
            if let Some(w) = self.edit.writer.as_mut() {
                let _ = w.log_undo(seq);
            }
            if self.src.map.pending() == 0 {
                // Everything undone: the sidecar goes, unless the document still differs
                // from the file (undone past a save earlier).
                self.restart_journal();
            }
        }
        self.after_edit(&rows);
        Some(label)
    }

    /// Whether the sidecar cannot replay an undo or redo of step `seq`: there is none, the
    /// step was made before it was started (it holds neither the step nor its undo), or before
    /// the last save (its bytes come from the undo stash, and the saved file may already hold
    /// it).
    fn unjournaled(&self, seq: u64) -> bool {
        self.edit.writer.is_none() || seq <= self.edit.floor || self.src.map.before_save(seq)
    }

    /// After an undo or redo the sidecar cannot replay: it starts over with the whole
    /// difference from the file as one step, or goes away when there is none. (Logging a
    /// pre-save step as it was recorded applied it a second time on recovery; a redo record
    /// for a step undone before the sidecar was started stopped the replay.)
    fn restart_journal(&mut self) {
        self.close_session();
        if !is_dirty(self) {
            // The next edit's sidecar starts from the document as it is (`open_session`).
            return;
        }
        if self.open_session(false).is_err() {
            self.edit.unjournalable = true;
        }
    }

    /// Redo. `Some(label)` if there was anything to redo.
    pub fn redo_edit(&mut self) -> Option<String> {
        let rows = self.src.redo()?;
        let t = self.src.map.applied().last().cloned()?;
        if self.unjournaled(t.seq) {
            self.restart_journal();
        } else if let Some(w) = self.edit.writer.as_mut() {
            let _ = w.log_redo(t.seq);
        }
        self.after_edit(&rows);
        Some(t.label)
    }

    /// Ctrl+S: makes the sidecar durable (`FlushFileBuffers`).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn flush_sidecar(&self) -> Result<bool, String> {
        if let Some(s) = &self.src.map.spill {
            s.sync().map_err(|e| e.to_string())?;
        }
        match &self.edit.writer {
            Some(w) => w.sync().map(|()| true).map_err(|e| e.to_string()),
            None => Ok(false),
        }
    }

    /// "Discard sidecar": drops every uncommitted modification and releases the lock.
    /// On a conflict, sets the inapplicable sidecar aside as `.jvedit.bak`.
    pub fn discard_sidecar(&mut self) -> Result<(), String> {
        if let Some(c) = self.edit.conflict.take() {
            if c.busy {
                let e = format!("{} is in use by another window", c.path.display());
                self.edit.conflict = Some(c);
                return Err(e);
            }
            return set_aside(&c.path).map(|_| ());
        }
        self.close_session();
        self.src.map.reset();
        self.edit.floor = self.src.map.last_seq();
        self.edit.loaded = None;
        self.after_edit(&[]);
        Ok(())
    }

    #[cfg(test)]
    pub fn mode_for_test(&self) -> jv_core::source::Mode {
        self.src.mode()
    }

    /// Why an in-place commit is not possible right now (`None`: go ahead).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn commit_blocker(&self) -> Option<&'static str> {
        if let Some(b) = self.edit_blocker() {
            return Some(b);
        }
        if self.src.map.pending() == 0 {
            return Some("no uncommitted modifications");
        }
        if self.indexing() || !self.skel.complete {
            return Some("indexing is still running — the .json can be written after it finishes");
        }
        if self.edit.header.is_none() {
            return Some("no active sidecar");
        }
        None
    }

    /// E2: writes the in-place-writable (class A / D) spans into the .json, with an undo journal.
    /// Spans that grew stay in the sidecar (E3); they are reported by JSON Path.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn commit_in_place(&mut self) -> Result<CommitSummary, String> {
        if let Some(b) = self.commit_blocker() {
            return Err(b.into());
        }
        let header = self.edit.header.clone().ok_or("no active sidecar")?;
        // Human-readable locations of the first remaining spans (in pre-commit coordinates). Only
        // a few are shown, and each costs a walk from the root: thousands of them froze the UI
        // for minutes on a big file (QA).
        let plan = inplace::plan(&self.src, self.cfg.format);
        let doc = self.doc();
        let labels: std::collections::HashMap<u64, String> = plan
            .spans
            .iter()
            .filter(|s| matches!(s.class, Class::Remains(_)))
            .take(LABELLED)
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
        // New fingerprint of our own write: the change watcher compares against it (no "external
        // change").
        if let Ok(s) = crate::watch::FileStamp::of(&self.path) {
            self.stamp = s;
        }
        self.base_id = jv_core::edit::save::BaseId::of_path(&self.path).ok();
        self.edit.base = None;
        self.edit.header = self
            .edit
            .writer
            .as_ref()
            .and_then(|w| {
                w.settle().ok()?;
                sidecar::read(w.path()).ok().flatten()
            })
            .map(|l| l.header);
        if !rep.pending_left {
            // No sidecar refers to the spill file any more: it goes with the history.
            self.src.map.keep_spill(false);
            self.edit.session = None;
            self.edit.guard = None;
            self.edit.guard_error = None;
            self.edit.loaded = None;
        }
        self.after_edit(&[]);
        Ok(CommitSummary {
            written: rep.written,
            bytes: rep.bytes,
            ms,
            remaining: rep
                .remaining
                .iter()
                .map(|(ls, why)| (labels.get(ls).cloned().unwrap_or_default(), why.clone()))
                .collect(),
        })
    }

    /// Whether a value can be edited now (indexing doesn't block it, no unresolved conflict).
    pub fn edit_blocker(&self) -> Option<&'static str> {
        if self.edit.conflict.is_some() {
            return Some("the file's sidecar cannot be applied — decide about it first");
        }
        if self.content != jv_core::source::Content::Text {
            return Some("not a text file");
        }
        if self.edit.saving {
            return Some("saving — wait for it to finish");
        }
        if self.edit.formatting {
            return Some("formatting — wait for it to finish (or abort it)");
        }
        if self.edit.read_only {
            return Some(
                "the file is read-only — clear its read-only attribute (or get write \
                 permission), then try again",
            );
        }
        None
    }

    /// "Load anyway" on an [`SidecarConflict::unverified`] sidecar: replays it, re-anchoring its
    /// header to the file as it is now. The caller reopens the file afterwards, which then loads
    /// the sidecar like any other. Errors if the conflict is not (or no longer) of that kind.
    pub fn load_trusting_date(&mut self) -> Result<(), String> {
        if !self.edit.conflict.as_ref().is_some_and(|c| c.unverified) {
            return Err("the sidecar is not one whose date alone has changed".into());
        }
        self.edit.conflict = None;
        self.src.map.reset();
        // The file as it is now, not as it was at open: it may have changed again since.
        self.edit.base = None;
        self.edit.trust_date = true;
        self.load_sidecar();
        self.edit.trust_date = false;
        match &self.edit.conflict {
            Some(c) => Err(c.reason.clone()),
            None => Ok(()),
        }
    }

    /// Checks again whether the base file is writable (see [`EditState::read_only`]).
    pub fn refresh_access(&mut self) {
        self.edit.read_only = read_only(&self.path);
    }
}

/// Whether `path` cannot be opened for writing. Only a refusal counts: a file another program
/// holds (sharing violation) is writable once it lets go, and the commit reports that itself.
pub(crate) fn read_only(path: &Path) -> bool {
    match std::fs::OpenOptions::new().write(true).open(path) {
        Ok(_) => false,
        Err(e) => matches!(
            e.kind(),
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
        ),
    }
}

/// Renames a sidecar to `.jvedit.bak`, or to `.jvedit.N.bak` if that exists already (an earlier
/// set-aside copy is never overwritten). Returns the new path.
fn set_aside(path: &Path) -> Result<PathBuf, String> {
    let bak = free_bak(path)?;
    std::fs::rename(path, &bak)
        .map(|()| bak)
        .map_err(|e| e.to_string())
}

/// Copies the sidecar to a free `.bak` name beside it (the original stays in place).
fn back_up(path: &Path) -> Result<PathBuf, String> {
    let bak = free_bak(path)?;
    std::fs::copy(path, &bak)
        .map(|_| bak)
        .map_err(|e| e.to_string())
}

/// Why a sidecar missing records at its end is not applied.
fn incomplete(l: &sidecar::Loaded) -> String {
    let tail = "(it may have been cut short); applying the rest would silently drop the later \
                modifications";
    if l.short {
        // Ends inside the second header slot: no record survived. The count comes from the
        // first slot, written before the last records: a lower bound only.
        return format!(
            "the sidecar is incomplete — it ends inside its header area (it was most likely cut \
             short); at least {} of its records are missing, none of its modifications can be read",
            l.missing
        );
    }
    if l.torn {
        // The count comes from the newest header still intact — after a cut into the header
        // area that is the older slot, written before the last records: a lower bound only.
        return format!(
            "the sidecar is damaged — at least {} of its records cannot be read {tail}",
            l.missing
        );
    }
    let all = l.records.len() as u64 + l.missing;
    format!(
        "the sidecar is incomplete — {} of its {all} records are missing {tail}",
        l.missing
    )
}

/// Why a sidecar with no readable header is not applied. One shorter than a header slot was
/// cut short (an interrupted copy), not written in a foreign format: say so.
fn no_header(path: &Path) -> String {
    match std::fs::metadata(path).map(|m| m.len()) {
        Ok(len) if len < sidecar::HEADER_LEN => format!(
            "the sidecar is incomplete — only {len} {} of its {}-byte header {} left (it was \
             most likely cut short); none of its modifications can be read",
            if len == 1 { "byte" } else { "bytes" },
            sidecar::HEADER_LEN,
            if len == 1 { "is" } else { "are" },
        ),
        _ => {
            let mut head = [0u8; 16];
            let read = std::fs::File::open(path)
                .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut head));
            match read.ok().and_then(|()| sidecar::foreign_version(&head)) {
                Some(v) if v < sidecar::VERSION => format!(
                    "the sidecar was written by an older build of the app (format v{v}), which \
                     this version cannot read"
                ),
                Some(v) => format!(
                    "the sidecar was written by a newer version of the app (format v{v}); open \
                     the file with that version to keep its modifications"
                ),
                None => "the sidecar header is corrupt or in an unknown format".into(),
            }
        }
    }
}

/// The first `.bak` / `.N.bak` name beside `path` that does not exist yet.
fn free_bak(path: &Path) -> Result<PathBuf, String> {
    for n in 0..1000u32 {
        let mut bak = path.as_os_str().to_owned();
        if n == 0 {
            bak.push(".bak");
        } else {
            bak.push(format!(".{n}.bak"));
        }
        let bak = PathBuf::from(bak);
        if !bak.exists() {
            return Ok(bak);
        }
    }
    Err("no free .bak name beside the sidecar".into())
}

/// Streams to a pipe. The reader closing early (`--export - | head -3`) is the reader's choice,
/// not a failure: `BrokenPipe` ends the export quietly (exit 0, nothing on stderr). Rust ignores
/// SIGPIPE, so on Unix the closed pipe arrives here as `EPIPE`; on Windows as `ERROR_NO_DATA`.
fn pipe_out(reader: impl std::io::Read, w: &mut impl std::io::Write) -> Result<u64, String> {
    match jv_core::edit::reader::pipe(reader, w) {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(0),
        r => r.map_err(|e| e.to_string()),
    }
}

/// `--export`: writes the logical content of the file + its (valid) sidecar to a file
/// (`.tmp` → rename), or to stdout for `-`. No GUI, pread mode.
pub fn export_cli(file: &std::path::Path, out: &std::ffi::OsStr) -> Result<u64, String> {
    use jv_core::edit::EditedSource;
    use jv_core::source::{Mode, Source};
    if jv_core::edit::shift::pending(file).is_some() {
        return Err(
            "the file's tail shift was interrupted earlier — open it in the GUI to resume".into(),
        );
    }
    // Recover an interrupted commit, as on GUI open.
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
            .ok_or_else(|| format!("{}: {}", path.display(), no_header(&path)))?;
        let same = File::open(file)
            .map(|f| sidecar::base_matches(&l.header, &f, &fp))
            .unwrap_or(false);
        if !same {
            return Err(format!(
                "the .json has changed since the sidecar ({}) — cannot be applied",
                path.display()
            ));
        }
        if l.missing > 0 {
            return Err(format!("{}: {}", path.display(), incomplete(&l)));
        }
        // An export reads the spill file; it stays for the sidecar that names it.
        src.map.keep_spill(true);
        if let (_, Some(e)) = sidecar::replay_beside(&mut src.map, &l.records, file) {
            return Err(format!("the sidecar cannot be replayed: {e}"));
        }
        if src.map.pending() == 0 && (l.torn || !sidecar::has_history(&l.records)) {
            // Nothing of it would reach the export: writing the plain file with exit 0 would
            // pass for a successful export of the edits.
            return Err(format!(
                "the sidecar ({}) is {} — none of its modifications can be read",
                path.display(),
                if l.short {
                    "incomplete (it ends inside its header area; it was most likely cut short)"
                } else if l.torn {
                    "damaged"
                } else {
                    "without a single modification (it may have been cut short)"
                }
            ));
        }
        if l.torn {
            eprintln!(
                "warning: the sidecar ({}) is damaged after byte {} — the modifications logged \
                 after that point are not in the export",
                path.display(),
                l.valid_end
            );
        }
    }
    let reader = src.reader(file).map_err(|e| e.to_string())?;
    if out == "-" {
        let stdout = std::io::stdout();
        let mut lock = stdout.lock();
        pipe_out(reader, &mut lock)
    } else {
        let target = std::path::Path::new(out);
        if let Some(why) = jv_core::edit::target::export_refusal(file, target) {
            return Err(why);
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

    /// Accepts `room` bytes, then behaves like a pipe whose reader has gone away.
    struct ClosingPipe {
        room: usize,
        got: usize,
    }

    impl std::io::Write for ClosingPipe {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.got >= self.room {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            let n = buf.len().min(self.room - self.got);
            self.got += n;
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn export_to_a_closed_pipe_is_not_an_error() {
        let data = vec![b'x'; 1 << 20];
        let mut w = ClosingPipe { room: 100, got: 0 };
        assert!(pipe_out(&data[..], &mut w).is_ok());
        assert_eq!(w.got, 100);
        // Other write errors still fail.
        struct Full;
        impl std::io::Write for Full {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("disk full"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        assert!(pipe_out(&data[..], &mut Full).is_err());
    }

    fn dir() -> PathBuf {
        let d = jv_core::scratch::root().join(format!("jv-app-edit-{}", std::process::id()));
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
            let original = users(20_000); // ~0.8 MiB: users is a big container
            std::fs::write(&p, &original).unwrap();
            let side = sidecar::beside(&p);
            let _ = std::fs::remove_file(&side);

            // Viewer mode: no sidecar, no lock.
            let mut d = open(&p, mode);
            assert!(!d.edit.active() && !d.edit.locked());
            #[cfg(windows)]
            assert!(!foreign_write_blocked(&p));

            // First edit: sidecar + lock.
            let out = d
                .commit(&Op::Replace {
                    path: vec![0, 1, 7, 1],
                    value: "\"uj@x.hu\"".into(),
                })
                .unwrap();
            assert_eq!(out.label, "$.users[7].email rewritten");
            assert_eq!(text_at(&d, &[0, 1, 7, 1]), "uj@x.hu");
            assert!(side.is_file() && d.edit.locked());
            #[cfg(windows)]
            assert!(foreign_write_blocked(&p));
            // Insert at the start of the big array: the old 7th is now the 8th.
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
                "the .json is untouched"
            );

            // Everything undone: the sidecar is deleted, the lock is released IMMEDIATELY.
            assert!(d.undo_edit().is_some());
            assert!(d.undo_edit().is_some());
            assert!(!side.exists() && !d.edit.locked());
            #[cfg(windows)]
            assert!(!foreign_write_blocked(&p));
            assert_eq!(text_at(&d, &[0, 1, 7, 1]), "u7@x.hu");

            // Redo: the sidecar is recreated; on reopen it is replayed.
            assert!(d.redo_edit().is_some());
            assert!(side.is_file() && d.edit.locked());
            d.flush_sidecar().unwrap();
            drop(d);
            #[cfg(windows)]
            assert!(
                !foreign_write_blocked(&p),
                "dropping the doc releases the lock"
            );
            let mut d = open(&p, mode);
            assert_eq!(d.edit.loaded, Some((1, false)));
            assert_eq!(text_at(&d, &[0, 1, 7, 1]), "uj@x.hu");
            assert!(d.edit.locked());

            // Discard: sidecar deleted, lock released, original content.
            d.discard_sidecar().unwrap();
            assert!(!side.exists() && !d.edit.locked());
            assert_eq!(text_at(&d, &[0, 1, 7, 1]), "u7@x.hu");
            drop(d);
            let _ = std::fs::remove_file(&p);
        }
    }

    /// A replayed sidecar changes the logical length, but the background index covers the file
    /// on disk: replacing an object with a shorter (or longer) string, then reopening, must not
    /// cut the index short (it reported "unexpected end of input" errors).
    #[test]
    fn reopen_with_sidecar_indexes_the_whole_file() {
        for mode in [Mode::Mmap, Mode::Pread] {
            for value in [
                "\"s\"",
                "\"a string value much longer than the replaced object\"",
            ] {
                let p = dir().join(format!("reopen-len-{mode:?}-{}.json", value.len()));
                let original = "{
  \"a\": {
    \"x\": 1,
    \"y\": [1, 2]
  },
  \"b\": 2
}
";
                std::fs::write(&p, original).unwrap();
                let side = sidecar::beside(&p);
                let _ = std::fs::remove_file(&side);
                let mut d = open(&p, mode);
                d.commit(&Op::Replace {
                    path: vec![0, 0],
                    value: value.into(),
                })
                .unwrap();
                d.flush_sidecar().unwrap();
                drop(d);
                let d = open(&p, mode);
                assert_eq!(d.edit.loaded, Some((1, false)));
                assert_eq!(d.skel.error_count, 0, "{:?}", d.skel.errors);
                assert_eq!(d.skel.indexed_until, original.len() as u64);
                assert_eq!(text_at(&d, &[0, 0]), value.trim_matches('"'));
                assert_eq!(text_at(&d, &[0, 1]), "2");
                drop(d);
                let _ = std::fs::remove_file(&side);
                let _ = std::fs::remove_file(&p);
            }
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
        std::fs::write(&p, "[1,2,4]").unwrap(); // same size, different content
        let mut d = open(&p, Mode::Pread);
        assert!(d.edit.conflict.is_some());
        assert!(d.edit_blocker().is_some());
        assert_eq!(text_at(&d, &[0, 0]), "1", "not applied");
        assert!(d.commit(&Op::Delete { path: vec![0, 0] }).is_err());
        d.discard_sidecar().unwrap(); // set aside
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
        assert!(d.rows.is_expanded(&[4]), "the expanded row moved up by one");
        let rows = d.visible(998, 5);
        assert_eq!(rows.last().map(|r| r.path.clone()), Some(vec![999]));
        assert_eq!(text_at(&d, &[999]), "{  \"n\": \"vég\" }");
        // Export (CLI path, reading the sidecar from disk): exactly the logical content. The
        // journal is written on its own thread: wait for it, as another process would.
        if let Some(w) = &d.edit.writer {
            w.settle().unwrap();
        }
        let out = dir().join("rows.out.ndjson");
        let n = export_cli(&p, out.as_os_str()).unwrap();
        let got = std::fs::read_to_string(&out).unwrap();
        assert_eq!(n, got.len() as u64);
        let mut want = s.replace("{\"n\":2}\n", "");
        want.push_str("{  \"n\": \"vég\" }\n");
        assert_eq!(got, want);
        // Search in the logical content (the hit is a logical offset).
        let h = jv_core::search::spawn_search_in(
            d.src.reader(&d.path).unwrap(),
            jv_core::search::SearchQuery {
                text: "vég".into(),
                case_insensitive: false,
                ..Default::default()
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

    /// Key=Value search on the logical content of an edited document: the hit jumps to the
    /// member's row, and the context highlights the matched value.
    #[test]
    fn pair_search_jumps_and_previews_in_an_edited_document() {
        use jv_core::search::{Scope, SearchEvent, SearchQuery, match_len_at, spawn_search_in};
        let p = dir().join("pair.ndjson");
        let mut s = String::new();
        for i in 0..500 {
            s.push_str(&format!("{{\"level\":\"info\",\"msg\":\"m{i} error\"}}\n"));
        }
        std::fs::write(&p, &s).unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let mut d = open(&p, Mode::Pread);
        d.commit(&Op::Replace {
            path: vec![321, 0],
            value: "\"error\"".into(),
        })
        .unwrap();
        d.commit(&Op::Insert {
            parent: vec![],
            at: 10,
            key: None,
            value: "{\"msg\": \"level error\", \"level\": \"warn\"}".into(),
        })
        .unwrap();
        let q = SearchQuery {
            text: "level".into(),
            case_insensitive: false,
            scope: Scope::Pair {
                value: "error".into(),
            },
        };
        let h = spawn_search_in(d.src.reader(&d.path).unwrap(), q.clone(), 10, || {}).unwrap();
        let mut hits = Vec::new();
        while let Ok(ev) = h.events.recv_timeout(Duration::from_secs(5)) {
            match ev {
                SearchEvent::Hits(v) => hits.extend(v),
                SearchEvent::Done { .. } => break,
                _ => {}
            }
        }
        assert_eq!(hits.len(), 1, "only the edited record, not the messages");
        let hit = hits[0];
        d.jump_to_offset(hit).unwrap();
        assert_eq!(d.view.selected, Some(vec![322, 0]));
        let len = match_len_at(&d.src.read_range(hit, hit + 64), &q) as u64;
        let (before, m, _) = d.context_at(hit, len, 40);
        assert_eq!(m, "error");
        assert!(before.ends_with("{\"level\":\""), "{before:?}");
        d.discard_sidecar().unwrap();
        drop(d);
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
        let d = jv_core::scratch::root().join(format!("jv-app-e2-{}", std::process::id()));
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

    /// Format Document's path: the output goes to the spill file, the edit references it; the
    /// sidecar brings it back after a close, Ctrl+Z restores the original, and the spill file
    /// goes away with the last edit.
    #[test]
    fn a_spilled_edit_survives_a_close() {
        let p = dir().join("spill-close.json");
        let original = b"[1,2,3]";
        std::fs::write(&p, original).unwrap();
        let spill = PathBuf::from(format!("{}.jvspill", p.display()));
        let pretty = b"[
  1,
  2,
  3
]";
        let mut d = open(&p, Mode::Pread);
        let mut a = d.spill_appender().unwrap();
        a.write(pretty).unwrap();
        let span = a.finish();
        d.commit_spill(0, original.len() as u64, &span).unwrap();
        assert_eq!(d.src.read_range(0, d.src.len()).as_ref(), pretty);
        drop(d);
        assert!(spill.exists(), "the sidecar refers to it");
        let mut d = open(&p, Mode::Pread);
        assert_eq!(d.src.read_range(0, d.src.len()).as_ref(), pretty);
        assert!(d.undo_edit().is_some());
        assert_eq!(d.src.read_range(0, d.src.len()).as_ref(), original);
        drop(d);
        assert!(!spill.exists(), "nothing refers to it any more");
        assert_eq!(std::fs::read(&p).unwrap(), original);
        let _ = std::fs::remove_file(&p);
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
            // On disk: valid JSON, file length unchanged, content equals the logical view.
            let disk = std::fs::read(&p).unwrap();
            assert_eq!(disk.len(), original.len());
            let v: serde_json::Value = serde_json::from_slice(&disk).unwrap();
            assert_eq!(v["users"][7]["email"], "r@x.hu");
            assert_eq!(v["users"][100]["id"], 101);
            assert_eq!(v["users"].as_array().map(Vec::len), Some(19_999));
            // No pending modifications left: sidecar deleted, lock released, no "external change".
            assert!(!sidecar::beside(&p).exists());
            assert!(!d.edit.locked() && d.src.map.pending() == 0);
            assert_eq!(compare(&p, &d.stamp), FileState::Unchanged);
            assert!(std::fs::OpenOptions::new().write(true).open(&p).is_ok());
            // Within the session, navigation is correct even with the old Skeleton.
            assert_eq!(text_at(&d, &[0, 1, 7, 1]), "r@x.hu");
            assert_eq!(text_at(&d, &[0, 1, 100, 0]), "101");
            assert_eq!(d.mode_for_test(), mode, "the mode is kept (remap / pread)");
            // Editable and committable again.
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

    /// E3 / class B: in a pretty-printed file a longer value is written in place using nearby
    /// whitespace.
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
        assert_eq!(
            disk.len(),
            original.len(),
            "the file length does not change"
        );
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
            "the longer one is not in the .json yet"
        );
        drop(d);
        // Reopened: the remainder comes from the sidecar, the written part from the .json.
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

    /// E3 / class C through the app: minified file (no whitespace to borrow) → the offer's numbers
    /// (tail, ≈ 2 × (N − p) traffic, extra space) → "crash" → resume instead of open (export
    /// refuses
    /// too) → completion on the background thread → reopen: no sidecar or journal, the .json holds
    /// the
    /// modified content.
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
        assert!(
            o.tail() < n / 3,
            "the tail is the end of the file (from item 1500)"
        );
        assert_eq!(o.growth(), d.src.len() - n);
        // Δ < block: every step is journaled → write traffic ≈ 2 × (N − p).
        assert_eq!(o.vol.journal, o.vol.data);
        assert_eq!(o.vol.data, d.src.len() - o.plan.p);
        assert_eq!(o.extra_space(), o.growth() + 2 * CHUNK);
        assert!(o.est.0 > 0.0 && o.est.1 > o.est.0);
        let want = d.src.read_range(0, d.src.len()).into_owned();
        drop(d); // mapping, lock, sidecar writer gone
        // "Crash" in the middle of the first step.
        let done = std::sync::atomic::AtomicU64::new(0);
        assert!(shift::run(&p, &side, &plan, &o.add, None, &done, Some(0)).is_err());
        let r = shift::pending(&p).expect("interrupted shift");
        assert!(export_cli(&p, std::ffi::OsStr::new("-")).is_err());
        let o = ShiftOffer::resuming(p.clone(), r);
        assert!(o.resume.is_some());
        let job = spawn(o, None, eframe::egui::Context::default()).unwrap();
        wait(&job).unwrap();
        assert!(shift::pending(&p).is_none());
        assert!(!side.exists() && !shift::journal_path(&p).exists());
        let disk = std::fs::read(&p).unwrap();
        assert_eq!(disk, want, "the disk is byte-for-byte the logical document");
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

    /// QA 10: the journal of an interrupted shift was deleted by hand. Resuming used to "restore"
    /// the step from a freshly created empty journal (short read, forever). Now the resume says
    /// the journal is missing, the dialog offers to redo the step from the file, and the shift
    /// completes: everything outside the interrupted step is the logical document.
    #[test]
    fn a_deleted_journal_does_not_loop_the_resume() {
        use crate::finalize::{ShiftOffer, spawn};
        use jv_core::edit::shift::{self, CHUNK, ShiftPlan};
        let p = dir().join("shift-lost.json");
        let original = minified(2000);
        std::fs::write(&p, &original).unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let mut d = open(&p, Mode::Mmap);
        d.commit(&Op::Replace {
            path: vec![0, 1, 1500, 0],
            value: "\"egy-jóval-hosszabb-cím@pelda.hu\"".into(),
        })
        .unwrap();
        d.commit_in_place().unwrap();
        let side = d.edit.sidecar_path().unwrap().to_path_buf();
        let plan = ShiftPlan::new(&d.src, CHUNK).unwrap();
        let add = d.src.map.add.clone();
        let want = d.src.read_range(0, d.src.len()).into_owned();
        drop(d);
        let done = std::sync::atomic::AtomicU64::new(0);
        assert!(shift::run(&p, &side, &plan, &add, None, &done, Some(0)).is_err());
        std::fs::remove_file(shift::journal_path(&p)).unwrap();
        let r = shift::pending(&p).expect("interrupted shift");
        let step = r.last.expect("a journaled step");
        assert!(step.slot.is_some() && r.journal_lost(&p));
        let e = shift::run(&p, &side, &plan, &add, Some(r.last), &done, None).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}");
        assert!(
            !shift::journal_path(&p).exists(),
            "no empty journal is left behind"
        );
        let o = ShiftOffer::resuming(p.clone(), r);
        assert!(o.journal_lost);
        let job = spawn(o, None, eframe::egui::Context::default()).unwrap();
        wait(&job).unwrap();
        assert!(shift::pending(&p).is_none());
        let disk = std::fs::read(&p).unwrap();
        assert_eq!(disk.len(), want.len());
        let (t0, t1) = (step.t0 as usize, step.t1 as usize);
        assert_eq!(disk[..t0], want[..t0]);
        assert_eq!(disk[t1..], want[t1..]);
        let _ = std::fs::remove_file(&p);
    }

    /// Uninterrupted run: the background thread finishes, the sidecar is deleted.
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

    /// A batch is one transaction: one sidecar record (K_BATCH, version 3), one Ctrl+Z; the rows
    /// of the expanded big array follow the deletes and inserts; a reopen replays it.
    #[test]
    fn batch_is_one_undo_step_and_replays() {
        let p = dir().join("batch.json");
        let original = users(3000);
        std::fs::write(&p, &original).unwrap();
        let side = sidecar::beside(&p);
        let _ = std::fs::remove_file(&side);
        let mut d = open(&p, Mode::Pread);
        d.expand(&[0]);
        d.expand(&[0, 1]);
        let rows = d.rows.row_count();
        let mut ops = Vec::new();
        for i in (0..3000).step_by(100) {
            ops.push(Op::Replace {
                path: vec![0, 1, i, 1],
                value: format!("\"batch-{i}@x.hu\""),
            });
        }
        for i in [7u64, 8, 9, 2997, 2998, 2999] {
            ops.push(Op::Delete {
                path: vec![0, 1, i],
            });
        }
        ops.push(Op::Insert {
            parent: vec![0, 1],
            at: 50,
            key: None,
            value: "{\"id\": -1}".into(),
        });
        let out = d.commit_batch(&ops, "jq: batch").unwrap();
        assert_eq!(out.rows.len(), ops.len());
        assert_eq!(d.rows.row_count(), rows - 5);
        assert_eq!(text_at(&d, &[0, 1, 0, 1]), "batch-0@x.hu");
        assert_eq!(
            text_at(&d, &[0, 1, 7]),
            "{\"id\": 10, \"email\": \"u10@pelda.hu\"}"
        );
        assert_eq!(text_at(&d, &[0, 1, 47]), "{\"id\": -1}");
        assert_eq!(d.src.map.applied().len(), 1);
        if let Some(w) = &d.edit.writer {
            w.settle().unwrap();
        }
        let loaded = sidecar::read(&side).unwrap().unwrap();
        assert_eq!(loaded.version, 3);
        drop(d);
        // Reopen: the batch replays from the sidecar, still one undo step.
        let mut d = open(&p, Mode::Mmap);
        assert_eq!(d.src.map.applied().len(), 1);
        assert_eq!(text_at(&d, &[0, 1, 47]), "{\"id\": -1}");
        let v: serde_json::Value =
            serde_json::from_slice(&d.src.read_range(0, d.src.len())).unwrap();
        assert_eq!(v["users"].as_array().map(Vec::len), Some(2995));
        assert_eq!(d.undo_edit().as_deref(), Some("jq: batch"));
        assert_eq!(
            d.src.read_range(0, d.src.len()).as_ref(),
            original.as_bytes()
        );
        assert!(!side.exists(), "everything undone: the sidecar is gone");
        assert!(d.undo_edit().is_none());
        drop(d);
        assert_eq!(
            std::fs::read(&p).unwrap(),
            original.as_bytes(),
            ".json untouched"
        );
        let _ = std::fs::remove_file(&p);
    }

    fn wait_plan(p: &PendingBatch) -> Result<Planned, String> {
        let t = Instant::now();
        loop {
            if let Some(r) = p.try_take() {
                return r;
            }
            assert!(t.elapsed() < Duration::from_secs(30), "planning hangs");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Where the time of a big mutation's planning goes (`cargo test --release -p jv-app
    /// measure_mutation_planning -- --ignored --nocapture`): 9,000 edits spread over a
    /// QA 9: only the first remaining spans of a commit get a JSON Path (each is a walk from the
    /// root; 9,000 of them froze the UI for minutes on a 216 MiB file).
    #[test]
    fn only_the_shown_remaining_spans_are_labelled() {
        let p = dir().join("labels.json");
        std::fs::write(&p, minified(2000)).unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let mut d = open(&p, Mode::Pread);
        let ops: Vec<Op> = (0..40u64)
            .map(|k| Op::Replace {
                path: vec![0, 1, k * 50, 0],
                value: "\"a-much-longer-address@pelda.hu\"".into(),
            })
            .collect();
        d.commit_batch(&ops, "m").unwrap();
        let s = d.commit_in_place().unwrap();
        assert_eq!(s.remaining.len(), 40);
        for (k, (path, _)) in s.remaining.iter().enumerate() {
            if k < LABELLED {
                assert_eq!(*path, format!("$.users[{}].email", k * 50));
            } else {
                assert!(path.is_empty());
            }
        }
        drop(d);
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let _ = std::fs::remove_file(&p);
    }

    /// QA 9: 9,000 lengthening edits spread over a big file, then Commit to .json: how long the
    /// UI thread is busy before the tail-shift offer (`commit_in_place` stops at the offer).
    #[test]
    #[ignore = "measurement"]
    fn measure_commit_of_many_lengthening_edits() {
        let p = dir().join("commitmeasure.json");
        let n = 300_000usize;
        std::fs::write(&p, minified(n)).unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let mut d = open(&p, Mode::Mmap);
        let ops: Vec<Op> = (0..n)
            .step_by(n / 9000)
            .take(9000)
            .map(|i| Op::Replace {
                path: vec![0, 1, i as u64, 0],
                value: format!("\"u{i}@x.hu EXTRA EXTRA EXTRA\""),
            })
            .collect();
        let t = Instant::now();
        d.commit_batch(&ops, "m").unwrap();
        println!("batch: {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
        let t = Instant::now();
        let s = d.commit_in_place();
        println!(
            "commit_in_place: {:.1} ms ({:?} remaining)",
            t.elapsed().as_secs_f64() * 1000.0,
            s.map(|s| s.remaining.len())
        );
        let t = Instant::now();
        let plan = jv_core::edit::shift::ShiftPlan::new(&d.src, jv_core::edit::shift::CHUNK);
        println!(
            "shift plan: {:.1} ms ({})",
            t.elapsed().as_secs_f64() * 1000.0,
            plan.is_ok()
        );
        drop(d);
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let _ = std::fs::remove_file(&p);
    }

    /// 300,000-element array, every phase of `plan_mutation_preview` timed on its own.
    #[test]
    #[ignore = "measurement"]
    fn measure_mutation_planning() {
        use jv_core::jq::edits::{self, RecordEdits};
        use jv_core::jq::elementwise::Edit;
        // `JV_PLAN_FILE`: a real `{"users": [...]}` file instead (left in place).
        let real = std::env::var_os("JV_PLAN_FILE").map(PathBuf::from);
        let p = real
            .clone()
            .unwrap_or_else(|| dir().join("planmeasure.json"));
        let mut n = 300_000u64;
        if real.is_none() {
            std::fs::write(&p, users(n as usize)).unwrap();
            let _ = std::fs::remove_file(sidecar::beside(&p));
        }
        for mode in [Mode::Mmap, Mode::Pread] {
            let d = open(&p, mode);
            let target = edits::target(&d.src, &d.skel, &d.cfg, &["users".into()]).unwrap();
            let doc = jv_core::nav::Doc::with_index(&d.src, d.src.index(&d.skel), &d.cfg);
            if real.is_some() {
                n = doc.resolve(&[0, 1]).unwrap().last().unwrap().n;
            }
            let records: Vec<RecordEdits> = (0..n)
                .step_by((n / 9000).max(1) as usize)
                .take(9000)
                .map(|i| RecordEdits {
                    ordinal: i,
                    offset: doc.resolve(&[0, 1, i]).unwrap().last().unwrap().start,
                    edits: vec![Edit::Replace {
                        path: vec![1],
                        text: format!("\"m{i}\""),
                    }],
                })
                .collect();
            let file = dir().join("planmeasure.edits");
            let mut b = Vec::new();
            edits::write_header(&mut b).unwrap();
            for r in &records {
                b.extend(edits::encode(r));
            }
            std::fs::write(&file, b).unwrap();
            let lap = |t: &mut Instant| {
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                *t = Instant::now();
                ms
            };
            let mut t = Instant::now();
            let src = d.src.planning_copy().open(&d.path).unwrap();
            let open_ms = lap(&mut t);
            let ops = edits::load(&src, &d.skel, &d.cfg, &target, &file).unwrap();
            let load_ms = lap(&mut t);
            let planned = src.plan_many(&d.skel, &d.cfg, &ops, "jq: m").unwrap();
            let plan_ms = lap(&mut t);
            let preview = crate::mutate::preview(&src, &d.skel, &d.cfg, &ops, &planned);
            let preview_ms = lap(&mut t);
            let dirp = p.parent().unwrap().to_owned();
            let save = crate::mutate::save_cost(src, &d.cfg, planned.clone(), &dirp);
            let save_ms = lap(&mut t);
            println!(
                "{mode:?}: {} edits · open {open_ms:.1} ms · load+verify {load_ms:.1} ms · \
                 plan {plan_ms:.1} ms · preview {preview_ms:.1} ms · save cost {save_ms:.1} ms \
                 ({save})",
                preview.edits
            );
            let _ = std::fs::remove_file(&file);
        }
        if real.is_none() {
            let _ = std::fs::remove_file(&p);
        }
    }

    /// A batch planned on a background thread applies as one transaction; a plan made before
    /// another edit is refused and changes nothing.
    #[test]
    fn background_plan_applies_or_refuses_when_stale() {
        let p = dir().join("bgplan.json");
        let original = users(3000);
        std::fs::write(&p, &original).unwrap();
        let side = sidecar::beside(&p);
        let _ = std::fs::remove_file(&side);
        let mut d = open(&p, Mode::Pread);
        let ops: Vec<Op> = (0..3000)
            .step_by(10)
            .map(|i| Op::Replace {
                path: vec![0, 1, i, 1],
                value: format!("\"bg-{i}@x.hu\""),
            })
            .collect();
        let pending = d.plan_batch(ops, "jq: bg".into()).unwrap();
        let planned = wait_plan(&pending).unwrap();
        assert_eq!(planned.len(), 300);
        let out = d.commit_planned(planned).unwrap();
        assert_eq!(out.rows.len(), 300);
        assert_eq!(text_at(&d, &[0, 1, 10, 1]), "bg-10@x.hu");
        assert_eq!(d.src.map.applied().len(), 1);

        let pending = d
            .plan_batch(
                vec![Op::Delete {
                    path: vec![0, 1, 5],
                }],
                "jq: stale".into(),
            )
            .unwrap();
        let planned = wait_plan(&pending).unwrap();
        d.commit(&Op::Replace {
            path: vec![0, 1, 0, 1],
            value: "\"z\"".into(),
        })
        .unwrap();
        let before = d.src.read_range(0, d.src.len()).into_owned();
        let err = d.commit_planned(planned).unwrap_err();
        assert!(err.contains("changed"), "{err}");
        assert_eq!(d.src.read_range(0, d.src.len()).as_ref(), before.as_slice());
        assert_eq!(d.src.map.applied().len(), 2);
        while d.undo_edit().is_some() {}
        assert_eq!(
            d.src.read_range(0, d.src.len()).as_ref(),
            original.as_bytes()
        );
        drop(d);
        let _ = std::fs::remove_file(&p);
    }

    /// The edits file of a mutation is read, checked and planned off the UI thread, and
    /// removed; a record that is no longer where the worker saw it refuses the whole batch.
    #[test]
    fn a_mutation_is_planned_from_its_edits_file() {
        use jv_core::jq::edits::{self, RecordEdits};
        use jv_core::jq::elementwise::Edit;
        let p = dir().join("bgmut.json");
        let original = users(2000);
        std::fs::write(&p, &original).unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let mut d = open(&p, Mode::Pread);
        let target = edits::target(&d.src, &d.skel, &d.cfg, &["users".into()]).unwrap();
        let records: Vec<RecordEdits> = {
            let doc = jv_core::nav::Doc::with_index(&d.src, d.src.index(&d.skel), &d.cfg);
            (0..2000)
                .step_by(100)
                .map(|i| RecordEdits {
                    ordinal: i,
                    offset: doc.resolve(&[0, 1, i]).unwrap().last().unwrap().start,
                    edits: vec![Edit::Replace {
                        path: vec![1],
                        text: format!("\"m{i}\""),
                    }],
                })
                .collect()
        };
        let write = |name: &str, recs: &[RecordEdits]| {
            let f = dir().join(name);
            let mut b = Vec::new();
            edits::write_header(&mut b).unwrap();
            for r in recs {
                b.extend(edits::encode(r));
            }
            std::fs::write(&f, b).unwrap();
            f
        };
        let file = write("bgmut.edits", &records);
        let pending = d
            .plan_mutation(target.clone(), file.clone(), "jq: m".into())
            .unwrap();
        let planned = wait_plan(&pending).unwrap();
        assert!(!file.exists(), "the edits file is removed");
        assert_eq!(planned.len(), 20);
        d.commit_planned(planned).unwrap();
        assert_eq!(text_at(&d, &[0, 1, 100, 1]), "m100");
        assert_eq!(text_at(&d, &[0, 1, 101, 1]), "u101@pelda.hu");

        let mut moved = records.clone();
        moved[3].offset += 1;
        let file = write("bgmut2.edits", &moved);
        let pending = d
            .plan_mutation(target, file.clone(), "jq: m2".into())
            .unwrap();
        let Err(err) = wait_plan(&pending) else {
            panic!("a moved record must refuse the batch")
        };
        assert!(err.contains("not where the query saw it"), "{err}");
        assert!(!file.exists());
        while d.undo_edit().is_some() {}
        assert_eq!(
            d.src.read_range(0, d.src.len()).as_ref(),
            original.as_bytes()
        );
        drop(d);
        let _ = std::fs::remove_file(&p);
    }

    fn replace(path: &[u64], value: &str) -> Op {
        Op::Replace {
            path: path.to_vec(),
            value: value.into(),
        }
    }

    /// QA 1: the open file is `<target>.tmp`. The export's scratch file must not be the open
    /// file: it was truncated, the export failed and the cleanup deleted the source.
    #[test]
    fn export_never_truncates_a_source_named_like_its_scratch_file() {
        let src = dir().join("qa1.json.tmp");
        let target = dir().join("qa1.json");
        let _ = std::fs::remove_file(&target);
        std::fs::write(&src, b"[1,2,3]").unwrap();
        assert_eq!(export_cli(&src, target.as_os_str()), Ok(7));
        assert_eq!(std::fs::read(&src).unwrap(), b"[1,2,3]");
        assert_eq!(std::fs::read(&target).unwrap(), b"[1,2,3]");
        assert!(!dir().join("qa1.json.1.tmp").exists());
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&target);
    }

    /// QA 3: an export onto the sidecar (or any of jsonviewer's own files) is refused, and so is
    /// one onto another name of the source (a hard link).
    #[test]
    fn export_refuses_jsonviewers_own_files_and_the_source() {
        let p = dir().join("qa3.json");
        std::fs::write(&p, users(10)).unwrap();
        let side = sidecar::beside(&p);
        let _ = std::fs::remove_file(&side);
        let mut d = open(&p, Mode::Pread);
        d.commit(&replace(&[0, 0, 0], "2")).unwrap();
        drop(d);
        let before = std::fs::read(&side).unwrap();
        for name in [
            "qa3.json.jvedit",
            "qa3.json.jvshift",
            "qa3.json.jvnew",
            "x.jvedit.bak",
        ] {
            let r = export_cli(&p, dir().join(name).as_os_str());
            assert!(
                r.as_ref().is_err_and(|e| e.contains("own files")),
                "{name}: {r:?}"
            );
        }
        assert_eq!(std::fs::read(&side).unwrap(), before);
        let link = dir().join("qa3-link.json");
        let _ = std::fs::remove_file(&link);
        std::fs::hard_link(&p, &link).unwrap();
        assert!(export_cli(&p, link.as_os_str()).is_err());
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&side);
        let _ = std::fs::remove_file(&p);
    }

    /// QA 2: the same file in two windows. The second one neither recreates nor appends to the
    /// first one's sidecar; after the first closes, the second must reopen to see its edits.
    #[test]
    fn a_second_window_never_overwrites_the_first_ones_sidecar() {
        let p = dir().join("qa2.json");
        std::fs::write(&p, users(10)).unwrap();
        let side = sidecar::beside(&p);
        let _ = std::fs::remove_file(&side);
        let mut a = open(&p, Mode::Pread);
        let mut b = open(&p, Mode::Pread);
        a.commit(&replace(&[0, 0, 0], "11")).unwrap();
        let err = b.commit(&replace(&[0, 0, 0], "22")).unwrap_err();
        assert!(err.contains("another jsonviewer window"), "{err}");
        assert_eq!(text_at(&b, &[0, 0, 0]), "1"); // rolled back
        // A third window sees the live sidecar as busy and leaves it alone.
        let mut c = open(&p, Mode::Pread);
        assert!(c.edit.conflict.as_ref().is_some_and(|c| c.busy));
        assert!(c.discard_sidecar().is_err());
        assert!(side.is_file());
        drop(c);
        // The first window closes with its edit pending: the sidecar stays, and the second
        // window (opened before it existed) must not replace it.
        drop(a);
        let err = b.commit(&replace(&[0, 0, 0], "22")).unwrap_err();
        assert!(err.contains("reopen the file"), "{err}");
        drop(b);
        let d = open(&p, Mode::Pread);
        assert_eq!(text_at(&d, &[0, 0, 0]), "11");
        assert!(d.edit.conflict.is_none());
        drop(d);
        let _ = std::fs::remove_file(&side);
        let _ = std::fs::remove_file(&p);
    }

    /// QA 7: a damaged first record used to leave nothing pending, and the sidecar was deleted
    /// unread. It is kept now and reported; the CLI refuses to export without it.
    #[test]
    fn a_damaged_first_record_keeps_the_sidecar() {
        let p = dir().join("qa7.json");
        std::fs::write(&p, users(10)).unwrap();
        let side = sidecar::beside(&p);
        let _ = std::fs::remove_file(&side);
        let mut d = open(&p, Mode::Pread);
        d.commit(&replace(&[0, 0, 0], "77")).unwrap();
        drop(d);
        let mut bytes = std::fs::read(&side).unwrap();
        let at = 8192 + 8; // first record's payload (records start after the two header slots)
        assert!(bytes.len() > at);
        bytes[at] ^= 0x40;
        std::fs::write(&side, &bytes).unwrap();
        let mut d = open(&p, Mode::Pread);
        let c = d.edit.conflict.clone().unwrap();
        assert!(!c.busy && c.reason.contains("damaged"), "{}", c.reason);
        assert!(side.is_file());
        assert!(export_cli(&p, std::ffi::OsStr::new("-")).is_err());
        // Set aside twice: the earlier copy is not overwritten.
        d.discard_sidecar().unwrap();
        std::fs::write(&side, &bytes).unwrap();
        drop(d);
        let mut d = open(&p, Mode::Pread);
        d.discard_sidecar().unwrap();
        let mut bak = side.as_os_str().to_owned();
        bak.push(".bak");
        let mut bak1 = side.as_os_str().to_owned();
        bak1.push(".1.bak");
        assert!(PathBuf::from(&bak).is_file() && PathBuf::from(&bak1).is_file());
        drop(d);
        let _ = std::fs::remove_file(&bak);
        let _ = std::fs::remove_file(&bak1);
        let _ = std::fs::remove_file(&p);
    }

    /// One pending edit on a fresh file; returns the base file and its sidecar.
    fn pending_edit(name: &str) -> (PathBuf, PathBuf) {
        let p = dir().join(name);
        std::fs::write(&p, users(10)).unwrap();
        let side = sidecar::beside(&p);
        let _ = std::fs::remove_file(&side);
        let mut d = open(&p, Mode::Pread);
        d.commit(&replace(&[0, 0, 0], "77")).unwrap();
        drop(d);
        assert!(side.is_file());
        (p, side)
    }

    fn bak_of(side: &Path) -> PathBuf {
        let mut b = side.as_os_str().to_owned();
        b.push(".bak");
        PathBuf::from(b)
    }

    /// QA round 2, 1: a sidecar cut short (an interrupted copy) lost its records with no torn
    /// tail to show for it, and was deleted as "everything undone". It is kept and reported now.
    #[test]
    fn a_truncated_sidecar_is_kept() {
        let (p, side) = pending_edit("trunc.json");
        let bytes = std::fs::read(&side).unwrap();
        // Inside the header slots; exactly at their end (both headers intact, no record); in the
        // middle of the first record (a valid Add record, the Txn cut — QA round 3).
        assert!(bytes.len() > 8300, "{}", bytes.len());
        for len in [5000, 8192, 8192 + 20, 8300] {
            std::fs::write(&side, &bytes[..len]).unwrap();
            let d = open(&p, Mode::Pread);
            let c = d.edit.conflict.clone().expect("conflict");
            assert!(
                c.reason.contains("damaged") || c.reason.contains("cut short"),
                "{len}: {}",
                c.reason
            );
            if len < 8192 {
                // Ends inside the second header slot: cut short, not damaged.
                assert!(
                    c.reason.contains("incomplete")
                        && c.reason.contains("cut short")
                        && !c.reason.contains("damaged"),
                    "{len}: {}",
                    c.reason
                );
            }
            drop(d);
            assert_eq!(std::fs::read(&side).unwrap().len(), len, "kept untouched");
            let e = export_cli(&p, std::ffi::OsStr::new("-")).unwrap_err();
            if len < 8192 {
                assert!(
                    e.contains("incomplete") && e.contains("cut short") && !e.contains("damaged"),
                    "{len}: {e}"
                );
            }
        }
        let _ = std::fs::remove_file(&side);
        let _ = std::fs::remove_file(&p);
    }

    /// Retest: a sidecar cut inside its first header slot was reported only as a corrupt
    /// header. It is reported as cut short now; still kept untouched, with no `.bak`. A
    /// full-length header that is damaged keeps the corrupt-header message.
    #[test]
    fn a_sidecar_cut_inside_its_header_is_reported_as_cut_short() {
        let (p, side) = pending_edit("shorthdr.json");
        let _ = std::fs::remove_file(bak_of(&side));
        let bytes = std::fs::read(&side).unwrap();
        for len in [0, 1, 100, sidecar::HEADER_LEN as usize - 1] {
            std::fs::write(&side, &bytes[..len]).unwrap();
            let d = open(&p, Mode::Pread);
            let c = d.edit.conflict.clone().expect("conflict");
            assert!(
                c.reason.contains("incomplete") && c.reason.contains("cut short"),
                "{len}: {}",
                c.reason
            );
            drop(d);
            assert_eq!(std::fs::read(&side).unwrap().len(), len, "kept untouched");
            assert!(!bak_of(&side).exists(), "{len}: no .bak");
            let e = export_cli(&p, std::ffi::OsStr::new("-")).unwrap_err();
            assert!(e.contains("cut short"), "{len}: {e}");
            assert_eq!(e.matches('—').count(), 1, "{len}: one dash only: {e}");
            if len == 1 {
                assert!(c.reason.contains("only 1 byte of") && c.reason.contains("is left"));
            } else {
                assert!(
                    c.reason.contains(&format!("only {len} bytes of")),
                    "{}",
                    c.reason
                );
            }
        }
        let mut bad = bytes.clone();
        bad[0] ^= 0xFF;
        bad[sidecar::HEADER_LEN as usize] ^= 0xFF;
        std::fs::write(&side, &bad).unwrap();
        let d = open(&p, Mode::Pread);
        let c = d.edit.conflict.clone().expect("conflict");
        assert!(c.reason.contains("corrupt"), "{}", c.reason);
        drop(d);
        let e = export_cli(&p, std::ffi::OsStr::new("-")).unwrap_err();
        assert!(e.contains("corrupt"), "{e}");
        let _ = std::fs::remove_file(&side);
        let _ = std::fs::remove_file(&p);
    }

    /// Pre-v0.4.0 retest: a sidecar from a build before v0.1.0 (format v1) was reported as
    /// corrupt. It is named as an older format now (and a newer one as newer), still kept.
    #[test]
    fn a_sidecar_in_another_format_version_says_so() {
        let (p, side) = pending_edit("oldfmt.json");
        let bytes = std::fs::read(&side).unwrap();
        for (v, word) in [(1u16, "older build"), (99, "newer version")] {
            let mut b = bytes.clone();
            // Both header slots: the version right after the magic.
            for slot in [0, sidecar::HEADER_LEN as usize] {
                b[slot + 8..slot + 10].copy_from_slice(&v.to_le_bytes());
            }
            std::fs::write(&side, &b).unwrap();
            let d = open(&p, Mode::Pread);
            let c = d.edit.conflict.clone().expect("conflict");
            assert!(
                c.reason.contains(word) && c.reason.contains(&format!("format v{v}")),
                "{v}: {}",
                c.reason
            );
            drop(d);
            assert_eq!(std::fs::read(&side).unwrap(), b, "kept untouched");
        }
        let _ = std::fs::remove_file(bak_of(&side));
        let _ = std::fs::remove_file(&side);
        let _ = std::fs::remove_file(&p);
    }

    /// QA round 4: cut exactly at a record boundary — after the first record (an Add, no
    /// transaction yet) or after a later transaction — the journal reads as a shorter valid
    /// history. Neither is deleted nor partially applied: a conflict in the GUI, an error in the
    /// CLI; the whole journal still loads.
    #[test]
    fn a_sidecar_cut_at_a_record_boundary_is_kept() {
        let p = dir().join("bound.json");
        std::fs::write(&p, users(10)).unwrap();
        let side = sidecar::beside(&p);
        let _ = std::fs::remove_file(&side);
        let mut d = open(&p, Mode::Pread);
        for v in ["77", "78", "79"] {
            d.commit(&replace(&[0, 0, 0], v)).unwrap();
        }
        drop(d);
        let bytes = std::fs::read(&side).unwrap();
        let ends = sidecar::read(&side).unwrap().unwrap().ends;
        assert!(ends.len() >= 4, "{ends:?}");
        for &end in &ends[..ends.len() - 1] {
            let end = end as usize;
            std::fs::write(&side, &bytes[..end]).unwrap();
            let d = open(&p, Mode::Pread);
            let c = d.edit.conflict.clone().expect("conflict");
            assert!(c.reason.contains("incomplete"), "{end}: {}", c.reason);
            assert_eq!(d.src.map.pending(), 0);
            drop(d);
            assert_eq!(std::fs::read(&side).unwrap().len(), end, "kept untouched");
            let e = export_cli(&p, std::ffi::OsStr::new("-")).unwrap_err();
            assert!(e.contains("incomplete"), "{e}");
        }
        // Cut inside the second header slot: the older slot's count is all that is left — the
        // message must not present it as the total (QA round 5: "4 of its 4" for 6 records).
        std::fs::write(&side, &bytes[..6000]).unwrap();
        let d = open(&p, Mode::Pread);
        let c = d.edit.conflict.clone().expect("conflict");
        assert!(
            c.reason.contains("at least") && !c.reason.contains("of its 4 records"),
            "{}",
            c.reason
        );
        drop(d);
        let e = export_cli(&p, std::ffi::OsStr::new("-")).unwrap_err();
        assert!(e.contains("at least"), "{e}");
        std::fs::write(&side, &bytes).unwrap();
        let d = open(&p, Mode::Pread);
        assert!(d.edit.conflict.is_none());
        assert_eq!(d.edit.loaded, Some((3, false)));
        drop(d);
        let _ = std::fs::remove_file(&side);
        let _ = std::fs::remove_file(&p);
    }

    /// QA round 2, 2: a new mtime alone (touch, backup tools, a failed save) no longer strands
    /// the pending edits: the content hash in the header proves the file is the same.
    #[test]
    fn a_touched_file_keeps_its_pending_edits() {
        let (p, side) = pending_edit("touch.json");
        let later = std::time::SystemTime::now() + Duration::from_secs(3600);
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.set_modified(later).unwrap();
        drop(f);
        let d = open(&p, Mode::Pread);
        assert!(
            d.edit.conflict.is_none(),
            "{:?}",
            d.edit.conflict.as_ref().map(|c| &c.reason)
        );
        assert_eq!(d.src.map.pending(), 1);
        drop(d);
        // The header was re-anchored: a second open matches on the fingerprint alone.
        let l = sidecar::read(&side).unwrap().unwrap();
        let fp = Fingerprint::of(&File::open(&p).unwrap()).unwrap();
        assert!(l.header.base == fp);
        assert!(export_cli(&p, std::ffi::OsStr::new("-")).is_ok());
        // The same size and a new mtime, but a different byte: still a conflict.
        let mut s = std::fs::read(&p).unwrap();
        let at = s.len() - 10;
        s[at] = if s[at] == b'1' { b'2' } else { b'1' };
        std::fs::write(&p, &s).unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.set_modified(later + Duration::from_secs(60)).unwrap();
        drop(f);
        let d = open(&p, Mode::Pread);
        assert!(d.edit.conflict.is_some());
        drop(d);
        assert!(export_cli(&p, std::ffi::OsStr::new("-")).is_err());
        let _ = std::fs::remove_file(&side);
        let _ = std::fs::remove_file(&p);
    }

    /// New-user test, #2 for large files: a touched file whose content cannot be checked as a
    /// whole (no content CRC in the header: over 512 MiB, or an older sidecar) is a conflict the
    /// user may override with "Load anyway"; the header is then re-anchored.
    #[test]
    fn a_touched_file_without_a_content_crc_can_be_loaded_anyway() {
        let (p, side) = pending_edit("touch-nocrc.json");
        // Drop the content CRC, as a file over CONTENT_HASH_MAX would have it.
        let d = open(&p, Mode::Pread);
        let add = d.src.map.add.len() as u64;
        drop(d);
        let l = sidecar::read(&side).unwrap().unwrap();
        let mut w =
            SidecarWriter::resume(&side, sidecar::end_of(&l, l.records.len()), add).unwrap();
        let mut h = l.header.clone();
        h.seq += 1;
        h.content = None;
        w.update_header(&h).unwrap();
        drop(w);
        let later = std::time::SystemTime::now() + Duration::from_secs(3600);
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.set_modified(later).unwrap();
        drop(f);
        let mut d = open(&p, Mode::Pread);
        assert!(d.edit.conflict.as_ref().is_some_and(|c| c.unverified));
        assert_eq!(d.src.map.pending(), 0);
        assert!(export_cli(&p, std::ffi::OsStr::new("-")).is_err());
        // Changed again (another size) between the conflict and "Load anyway": refused, and the
        // sidecar is not re-anchored to the stale fingerprint.
        let original = std::fs::read(&p).unwrap();
        let mut grown = original.clone();
        grown.push(b' ');
        std::fs::write(&p, &grown).unwrap();
        assert!(d.load_trusting_date().is_err());
        assert_eq!(d.src.map.pending(), 0);
        drop(d);
        std::fs::write(&p, &original).unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.set_modified(later + Duration::from_secs(30)).unwrap();
        drop(f);
        let mut d = open(&p, Mode::Pread);
        assert!(d.edit.conflict.as_ref().is_some_and(|c| c.unverified));
        d.load_trusting_date().unwrap();
        drop(d);
        let d = open(&p, Mode::Pread);
        assert!(d.edit.conflict.is_none());
        assert_eq!(d.src.map.pending(), 1);
        assert_eq!(text_at(&d, &[0, 0, 0]), "77");
        drop(d);
        // A really changed file (another size) is never offered "Load anyway".
        let mut s = std::fs::read(&p).unwrap();
        s.push(b' ');
        std::fs::write(&p, &s).unwrap();
        let mut d = open(&p, Mode::Pread);
        assert!(d.edit.conflict.as_ref().is_some_and(|c| !c.unverified));
        assert!(d.load_trusting_date().is_err());
        assert_eq!(d.src.map.pending(), 0);
        drop(d);
        let _ = std::fs::remove_file(&side);
        let _ = std::fs::remove_file(&p);
    }

    /// New-user test, minor: a read-only file refuses editor mode up front instead of at the
    /// commit; clearing the attribute makes it editable again.
    #[test]
    fn a_read_only_file_refuses_editing_up_front() {
        let p = dir().join("readonly.json");
        let _ = set_read_only(&p, false);
        std::fs::write(&p, users(3)).unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        set_read_only(&p, true).unwrap();
        let mut d = open(&p, Mode::Pread);
        let root_can_write = std::fs::OpenOptions::new().write(true).open(&p).is_ok();
        if !root_can_write {
            assert!(d.edit_blocker().is_some_and(|b| b.contains("read-only")));
            assert!(d.commit_blocker().is_some_and(|b| b.contains("read-only")));
        }
        set_read_only(&p, false).unwrap();
        d.refresh_access();
        assert!(d.edit_blocker().is_none());
        drop(d);
        let _ = std::fs::remove_file(&p);
    }

    fn set_read_only(p: &Path, on: bool) -> std::io::Result<()> {
        let mut perm = std::fs::metadata(p)?.permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            perm.set_mode(if on { 0o444 } else { 0o644 });
        }
        #[cfg(not(unix))]
        perm.set_readonly(on);
        std::fs::set_permissions(p, perm)
    }

    /// QA round 2, minor: a damaged tail is cut off on resume — the journal as it was is copied
    /// to a `.bak` first, and the open reports it in a note that stays.
    #[test]
    fn a_torn_tail_is_backed_up_before_the_cut() {
        let (p, side) = pending_edit("tail.json");
        let _ = std::fs::remove_file(bak_of(&side));
        let mut bytes = std::fs::read(&side).unwrap();
        bytes.extend_from_slice(b"garbage appended by something else");
        std::fs::write(&side, &bytes).unwrap();
        let d = open(&p, Mode::Pread);
        assert!(d.edit.conflict.is_none());
        assert_eq!(d.edit.loaded, Some((1, true)));
        let note = d.edit.recovered.clone().unwrap_or_default();
        assert!(note.contains(".bak"), "{note}");
        drop(d);
        assert_eq!(std::fs::read(bak_of(&side)).unwrap(), bytes);
        assert!(std::fs::read(&side).unwrap().len() < bytes.len());
        let _ = std::fs::remove_file(bak_of(&side));
        let _ = std::fs::remove_file(&side);
        let _ = std::fs::remove_file(&p);
    }
}

#[cfg(test)]
mod qa_restart_tests {
    use super::*;
    use jv_core::edit::map::Group;
    use jv_core::edit::ops::Op;
    use jv_core::source::Mode;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn dir() -> PathBuf {
        let d = jv_core::scratch::root().join(format!("jv-app-qa-restart-{}", std::process::id()));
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

    fn all(d: &OpenDoc) -> Vec<u8> {
        d.src.read_range(0, d.src.len()).into_owned()
    }

    /// A spilled step (Format Document) redone after everything was undone: the restart cannot
    /// journal Spill pieces, so the sidecar is left deleted while the document differs from the
    /// file. The next text edit must not open a fresh sidecar holding only itself (the crash
    /// recovery would restore the file + that edit, without the formatting).
    #[test]
    fn qa_spill_redo_then_typing_is_recovered() {
        let p = dir().join("qa-spill-redo.json");
        let original = b"[1,2,3]";
        std::fs::write(&p, original).unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let pretty = b"[\n  1,\n  2,\n  3\n]";
        let mut d = open(&p, Mode::Pread);
        let mut a = d.spill_appender().unwrap();
        a.write(pretty).unwrap();
        let span = a.finish();
        d.commit_spill(0, original.len() as u64, &span).unwrap();
        assert!(d.undo_edit().is_some());
        assert!(
            !sidecar::beside(&p).exists(),
            "everything undone: no sidecar"
        );
        assert!(d.redo_edit().is_some());
        assert_eq!(all(&d), pretty);
        eprintln!(
            "QA after redo of the spilled step: sidecar exists {}, dirty {}",
            sidecar::beside(&p).exists(),
            is_dirty(&d)
        );
        d.commit_text(0, 0, b" ", Group::New).unwrap();
        let want = all(&d);
        d.flush_sidecar().unwrap();
        drop(d);
        let d = open(&p, Mode::Pread);
        let got = all(&d);
        // The redone spilled step is journaled again (the sidecar names the spill file).
        assert_ne!(want, original);
        assert_eq!(
            String::from_utf8_lossy(&got),
            String::from_utf8_lossy(&want),
            "conflict {:?}",
            d.edit.conflict.as_ref().map(|c| c.reason.clone())
        );
    }

    /// Value-level edits and a batch, undone all and redone (restart via writer None and
    /// via floor), plus a further value edit, then a crash.
    #[test]
    fn qa_value_edits_and_batch_restart_then_crash() {
        let p = dir().join("qa-value.json");
        let original = "{\"a\": 1, \"b\": [1, 2, 3], \"c\": \"x\"}";
        std::fs::write(&p, original).unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let mut d = open(&p, Mode::Pread);
        d.commit(&Op::Replace {
            path: vec![0, 0],
            value: "42".into(),
        })
        .unwrap();
        d.commit_batch(
            &[
                Op::Replace {
                    path: vec![0, 1, 0],
                    value: "10".into(),
                },
                Op::Replace {
                    path: vec![0, 1, 2],
                    value: "30".into(),
                },
            ],
            "batch",
        )
        .unwrap();
        d.commit_text(0, 0, b" ", Group::New).unwrap();
        // Undo all (sidecar deleted), redo all (restart, then floor restarts).
        while d.undo_edit().is_some() {}
        assert!(!sidecar::beside(&p).exists());
        assert!(d.redo_edit().is_some());
        assert!(d.redo_edit().is_some());
        // Undo one journaled-under-floor step, then a new value edit.
        assert!(d.undo_edit().is_some());
        assert!(d.redo_edit().is_some());
        d.commit(&Op::Replace {
            path: vec![0, 2],
            value: "\"y\"".into(),
        })
        .unwrap();
        assert!(d.undo_edit().is_some());
        assert!(d.redo_edit().is_some());
        let want = all(&d);
        d.flush_sidecar().unwrap();
        drop(d);
        let mut d = open(&p, Mode::Pread);
        assert_eq!(
            String::from_utf8_lossy(&all(&d)),
            String::from_utf8_lossy(&want)
        );
        // The restored steps undo back to the file.
        while d.undo_edit().is_some() {}
        assert_eq!(all(&d), original.as_bytes());
        assert!(!sidecar::beside(&p).exists());
    }

    /// discard_sidecar leaves `floor` at the old last seq while reset() starts seqs at 1 again:
    /// later steps count as unjournaled, every undo / redo restarts the sidecar.
    #[test]
    fn qa_floor_after_discard() {
        let p = dir().join("qa-floor-discard.json");
        std::fs::write(&p, "[1]").unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let mut d = open(&p, Mode::Pread);
        for i in 0..5 {
            d.commit_text(0, 0, format!("{i}").as_bytes(), Group::New)
                .unwrap();
        }
        d.discard_sidecar().unwrap();
        eprintln!(
            "QA after discard: floor {} last_seq {}",
            d.edit.floor,
            d.src.map.last_seq()
        );
        d.commit_text(0, 0, b"a", Group::New).unwrap();
        d.commit_text(0, 0, b"b", Group::New).unwrap();
        let seq = d.src.map.applied().last().unwrap().seq;
        eprintln!(
            "QA new step seq {seq}, floor {}, unjournaled {}",
            d.edit.floor,
            d.unjournaled(seq)
        );
        assert!(!d.unjournaled(seq), "the floor is reset with the history");
        assert!(d.undo_edit().is_some());
        let want = all(&d);
        drop(d);
        let d = open(&p, Mode::Pread);
        assert_eq!(all(&d), want);
    }

    /// Cost: a few MB pasted, a small step after it, everything undone, then Ctrl+Y / Ctrl+Z
    /// toggling over steps under `floor`: every toggle rewrites the whole add buffer.
    #[test]
    fn qa_restart_cost_big_paste() {
        let p = dir().join("qa-cost.json");
        std::fs::write(&p, "[1]").unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let side = sidecar::beside(&p);
        let mut d = open(&p, Mode::Pread);
        let mb = 8usize;
        let big = vec![b' '; mb << 20];
        d.commit_text(1, 0, &big, Group::New).unwrap();
        d.commit_text(0, 0, b"x", Group::New).unwrap();
        while d.undo_edit().is_some() {}
        d.redo_edit().unwrap();
        let t = Instant::now();
        let mut written = 0u64;
        let n = 20;
        for i in 0..n {
            let t1 = Instant::now();
            if i % 2 == 0 {
                d.redo_edit().unwrap();
            } else {
                d.undo_edit().unwrap();
            }
            let len = std::fs::metadata(&side).map(|m| m.len()).unwrap_or(0);
            written += len;
            eprintln!(
                "QA toggle {i}: {:?} sidecar {len} bytes, add {} bytes",
                t1.elapsed(),
                d.src.map.add.len()
            );
        }
        eprintln!(
            "QA {n} toggles: {:?}, ~{} MB of sidecar rewritten",
            t.elapsed(),
            written >> 20
        );
    }
}

#[cfg(test)]
mod qa2_tests {
    use super::*;
    use jv_core::edit::map::Group;
    use jv_core::edit::ops::Op;
    use jv_core::source::Mode;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn dir() -> PathBuf {
        let d = jv_core::scratch::root().join(format!("jv-app-qa2-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn open(p: &std::path::Path) -> OpenDoc {
        let mut d = OpenDoc::open(p, Mode::Pread, Arc::new(|| {})).unwrap();
        let t = Instant::now();
        while d.indexing() && t.elapsed() < Duration::from_secs(10) {
            d.pump();
            std::thread::sleep(Duration::from_millis(2));
        }
        d
    }

    fn all(d: &OpenDoc) -> String {
        String::from_utf8_lossy(&d.src.read_range(0, d.src.len())).into_owned()
    }

    fn version_of(side: &std::path::Path) -> u16 {
        let b = std::fs::read(side).unwrap();
        // Both header slots; the newer one counts, the max is a fair proxy.
        let v0 = u16::from_le_bytes([b[8], b[9]]);
        let slot = (sidecar_records_at() / 2) as usize;
        let v1 = b
            .get(slot + 8..slot + 10)
            .map_or(0, |x| u16::from_le_bytes([x[0], x[1]]));
        v0.max(v1)
    }

    fn sidecar_records_at() -> u64 {
        // RECORDS_AT = 2 * SLOT; find SLOT from a fresh sidecar's length.
        let p = dir().join("qa2-slot.json");
        std::fs::write(&p, "[1]").unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let mut d = open(&p);
        d.commit(&Op::Replace {
            path: vec![0, 0],
            value: "2".into(),
        })
        .unwrap();
        d.flush_sidecar().unwrap();
        let w = d.edit.writer.as_ref().unwrap();
        let _ = w.settle();
        let len = std::fs::metadata(sidecar::beside(&p)).unwrap().len();
        drop(d);
        let _ = std::fs::remove_file(sidecar::beside(&p));
        // Records are small: round down to a power of two.
        let mut s = 1u64;
        while s * 2 <= len {
            s *= 2;
        }
        s
    }

    /// In-place commit leaving pending changes rewrites the sidecar as add + snapshot, with no
    /// K_SEQ, while the document keeps numbering its steps. A text edit after it is replayed
    /// as step 1; its undo record carries the document's number: the replay stops there and the
    /// undone edit comes back.
    #[test]
    fn qa2_text_undo_after_partial_in_place_commit() {
        let p = dir().join("qa2-inplace-text.json");
        let body = "{\"a\":\"u\",\"b\":\"v\"}";
        std::fs::write(&p, body).unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let mut d = open(&p);
        // Grows: stays in the sidecar.
        d.commit(&Op::Replace {
            path: vec![0, 0],
            value: "\"much-longer-value\"".into(),
        })
        .unwrap();
        // Same length: written in place.
        d.commit(&Op::Replace {
            path: vec![0, 1],
            value: "\"w\"".into(),
        })
        .unwrap();
        let s = d.commit_in_place().unwrap();
        eprintln!(
            "QA2 commit: written {} remaining {} pending {} last_seq {}",
            s.written,
            s.remaining.len(),
            d.src.map.pending(),
            d.src.map.last_seq()
        );
        assert!(d.src.map.pending() > 0, "the grown value stays pending");
        d.commit_text(0, 0, b" ", Group::New).unwrap();
        assert!(d.undo_edit().is_some());
        let want = all(&d);
        d.flush_sidecar().unwrap();
        drop(d);
        let d = open(&p);
        let got = all(&d);
        assert_eq!(
            got,
            want,
            "conflict {:?} recovered {:?}",
            d.edit.conflict.as_ref().map(|c| c.reason.clone()),
            d.edit.recovered
        );
    }

    /// Same, with a redo: the redo record does not match either.
    #[test]
    fn qa2_text_undo_redo_after_partial_in_place_commit() {
        let p = dir().join("qa2-inplace-text-redo.json");
        let body = "{\"a\":\"u\",\"b\":\"v\"}";
        std::fs::write(&p, body).unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let mut d = open(&p);
        d.commit(&Op::Replace {
            path: vec![0, 0],
            value: "\"much-longer-value\"".into(),
        })
        .unwrap();
        d.commit(&Op::Replace {
            path: vec![0, 1],
            value: "\"w\"".into(),
        })
        .unwrap();
        d.commit_in_place().unwrap();
        d.commit_text(0, 0, b" ", Group::New).unwrap();
        d.commit_text(0, 0, b"\n", Group::New).unwrap();
        assert!(d.undo_edit().is_some());
        assert!(d.undo_edit().is_some());
        assert!(d.redo_edit().is_some());
        let want = all(&d);
        d.flush_sidecar().unwrap();
        drop(d);
        let d = open(&p);
        assert_eq!(
            all(&d),
            want,
            "conflict {:?} recovered {:?}",
            d.edit.conflict.as_ref().map(|c| c.reason.clone()),
            d.edit.recovered
        );
    }

    /// Format compatibility: a first sidecar of plain text edits stays below v6; one started
    /// after earlier steps is v6. A value edit (its Txn carries its own seq) after earlier
    /// steps is written as v6 although it needs no K_SEQ.
    #[test]
    fn qa2_sidecar_versions() {
        let p = dir().join("qa2-version.json");
        std::fs::write(&p, "[1, 2]").unwrap();
        let side = sidecar::beside(&p);
        let _ = std::fs::remove_file(&side);
        let mut d = open(&p);
        d.commit_text(0, 0, b" ", Group::New).unwrap();
        d.flush_sidecar().unwrap();
        let v_text = version_of(&side);
        // Everything undone (sidecar goes), a value edit after it.
        assert!(d.undo_edit().is_some());
        assert!(!side.exists());
        d.commit(&Op::Replace {
            path: vec![0, 0],
            value: "7".into(),
        })
        .unwrap();
        d.flush_sidecar().unwrap();
        let v_value = version_of(&side);
        eprintln!("QA2 versions: first text {v_text}, value edit after an undone step {v_value}");
        drop(d);
        let d = open(&p);
        assert_eq!(all(&d), "[7, 2]");
        assert!(
            v_text < 6,
            "a first plain text sidecar stays readable by v5 builds"
        );
    }

    fn lcg(s: &mut u64) -> usize {
        *s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (*s >> 33) as usize
    }

    /// Random text edits (typing groups and new steps), value edits, batches, undo / redo and
    /// partial in-place commits, then a crash: the reopened document equals the one before.
    #[test]
    fn qa2_fuzz_value_and_text() {
        let n: u64 = std::env::var("QA_N")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(60);
        let seed0: u64 = std::env::var("QA_SEED")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(1);
        let inplace = std::env::var("QA_INPLACE").map_or(true, |v| v != "0");
        let mut fails = Vec::new();
        for case in 0..n {
            let mut s = seed0.wrapping_add(case).wrapping_mul(0x9E3779B97F4A7C15) | 1;
            let p = dir().join(format!("qa2-fuzz-{seed0}-{case}.json"));
            let body = "{\"a\": \"u\", \"b\": [1, 2, 3], \"c\": \"xy\"}";
            std::fs::write(&p, body).unwrap();
            let _ = std::fs::remove_file(sidecar::beside(&p));
            let mut d = open(&p);
            let len = 3 + lcg(&mut s) % 16;
            let mut log = Vec::new();
            for _ in 0..len {
                let k = lcg(&mut s) % 11;
                let r = match k {
                    0..=2 => {
                        let l = d.src.len();
                        let at = lcg(&mut s) as u64 % (l + 1);
                        let rm = (lcg(&mut s) as u64 % 3).min(l - at);
                        let ins: &[u8] = [&b"x"[..], b" ", b"", b"7"][lcg(&mut s) % 4];
                        let g = if lcg(&mut s).is_multiple_of(2) {
                            Group::Typing(1)
                        } else {
                            Group::New
                        };
                        log.push(format!("text({at},{rm},{:?},{g:?})", ins));
                        d.commit_text(at, rm, ins, g).map(|_| ())
                    }
                    3 | 4 => {
                        let path = match lcg(&mut s) % 3 {
                            0 => vec![0, 0],
                            1 => vec![0, 1, (lcg(&mut s) % 3) as u64],
                            _ => vec![0, 2],
                        };
                        let v =
                            ["\"u\"", "9", "\"longer-text\"", "12345", "\"q\""][lcg(&mut s) % 5];
                        log.push(format!("value({path:?},{v})"));
                        d.commit(&Op::Replace {
                            path,
                            value: v.into(),
                        })
                        .map(|_| ())
                    }
                    5 => {
                        log.push("batch".into());
                        d.commit_batch(
                            &[
                                Op::Replace {
                                    path: vec![0, 1, 0],
                                    value: "5".into(),
                                },
                                Op::Replace {
                                    path: vec![0, 1, 2],
                                    value: "66".into(),
                                },
                            ],
                            "batch",
                        )
                        .map(|_| ())
                    }
                    6 | 7 => {
                        log.push("undo".into());
                        d.undo_edit();
                        Ok(())
                    }
                    8 | 9 => {
                        log.push("redo".into());
                        d.redo_edit();
                        Ok(())
                    }
                    _ => {
                        if inplace && d.commit_blocker().is_none() {
                            log.push("inplace".into());
                            d.commit_in_place().map(|_| ())
                        } else {
                            Ok(())
                        }
                    }
                };
                if let Err(e) = r {
                    log.push(format!("  err {e}"));
                }
            }
            let want = all(&d);
            let dirty = is_dirty(&d);
            let side = sidecar::beside(&p).exists();
            let _ = d.flush_sidecar();
            drop(d);
            let file = String::from_utf8_lossy(&std::fs::read(&p).unwrap()).into_owned();
            let mut d = open(&p);
            let got = all(&d);
            let mut err = None;
            if got != want {
                err = Some(format!(
                    "restored {got:?} want {want:?} file {file:?} conflict {:?} recovered {:?}",
                    d.edit.conflict.as_ref().map(|c| c.reason.clone()),
                    d.edit.recovered
                ));
            } else if dirty && !side {
                err = Some(format!("dirty but no sidecar (restored ok?) {want:?}"));
            } else if d.edit.recovered.is_some() {
                err = Some(format!("restored with a note: {:?}", d.edit.recovered));
            } else {
                let mut k = 0;
                while k < 200 && d.undo_edit().is_some() {
                    k += 1;
                }
                for _ in 0..k {
                    d.redo_edit();
                }
                if all(&d) != want {
                    err = Some(format!(
                        "undo {k} + redo {k} after reopen gives {:?} want {want:?}",
                        all(&d)
                    ));
                }
            }
            drop(d);
            let _ = std::fs::remove_file(sidecar::beside(&p));
            let _ = std::fs::remove_file(&p);
            if let Some(e) = err {
                eprintln!("QA2 FAIL case {case}: {e}\n  {}", log.join("\n  "));
                fails.push(case);
            }
        }
        assert!(fails.is_empty(), "{} of {n} failed: {fails:?}", fails.len());
    }
}

#[cfg(test)]
mod qa2_min {
    use super::*;
    use jv_core::edit::map::Group;
    use jv_core::edit::ops::Op;
    use jv_core::source::Mode;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn open(p: &std::path::Path) -> OpenDoc {
        let mut d = OpenDoc::open(p, Mode::Pread, Arc::new(|| {})).unwrap();
        let t = Instant::now();
        while d.indexing() && t.elapsed() < Duration::from_secs(10) {
            d.pump();
            std::thread::sleep(Duration::from_millis(2));
        }
        d
    }

    fn all(d: &OpenDoc) -> String {
        String::from_utf8_lossy(&d.src.read_range(0, d.src.len())).into_owned()
    }

    fn fresh(name: &str) -> PathBuf {
        let d = jv_core::scratch::root().join(format!("jv-app-qa2m-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join(name);
        std::fs::write(&p, "{\"a\": \"u\", \"b\": [1, 2, 3], \"c\": \"xy\"}").unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        p
    }

    fn crash_check(d: OpenDoc, p: &std::path::Path) {
        let want = all(&d);
        d.flush_sidecar().unwrap();
        eprintln!("QA2 before crash: sidecar {}", sidecar::beside(p).exists());
        drop(d);
        let d = open(p);
        assert_eq!(
            all(&d),
            want,
            "conflict {:?} recovered {:?}",
            d.edit.conflict.as_ref().map(|c| c.reason.clone()),
            d.edit.recovered
        );
    }

    /// A step that leaves the bytes as they were (a value replaced by itself), undone and
    /// redone: the redo's restart finds the document clean and starts no sidecar, but its pieces
    /// now hold that step's add-buffer bytes. A later value edit's Txn removes those pieces; the
    /// fresh sidecar holds only that Txn, which the replay refuses: nothing is restored.
    #[test]
    fn qa2m_noop_value_undo_redo_then_value_edit() {
        let p = fresh("qa2m-noop.json");
        let mut d = open(&p);
        d.commit(&Op::Replace {
            path: vec![0, 0],
            value: "\"u\"".into(),
        })
        .unwrap();
        assert!(d.undo_edit().is_some());
        assert!(d.redo_edit().is_some());
        d.commit(&Op::Replace {
            path: vec![0, 0],
            value: "\"q\"".into(),
        })
        .unwrap();
        crash_check(d, &p);
    }

    /// The same without undo / redo: text typed over itself (clean, pending > 0), then the
    /// sidecar is dropped as clean (leaving the document for another file, perform()).
    #[test]
    fn qa2m_same_bytes_text_then_drop_clean_then_value_edit() {
        let p = fresh("qa2m-dropclean.json");
        let mut d = open(&p);
        // Replace the `u` by `u`.
        d.commit_text(7, 1, b"u", Group::New).unwrap();
        assert!(!is_dirty(&d));
        d.drop_clean_session();
        d.commit(&Op::Replace {
            path: vec![0, 0],
            value: "\"q\"".into(),
        })
        .unwrap();
        crash_check(d, &p);
    }

    /// Fuzz case 410 (QA_SEED=1).
    #[test]
    fn qa2m_case_410() {
        let p = fresh("qa2m-410.json");
        let mut d = open(&p);
        d.undo_edit();
        d.commit_text(33, 1, b"x", Group::New).unwrap();
        d.redo_edit();
        d.redo_edit();
        d.undo_edit();
        let _ = d.commit_text(25, 0, b"", Group::New);
        d.redo_edit();
        eprintln!(
            "QA2 after redo: {:?} side {}",
            all(&d),
            sidecar::beside(&p).exists()
        );
        d.commit(&Op::Replace {
            path: vec![0, 2],
            value: "\"longer-text\"".into(),
        })
        .unwrap();
        crash_check(d, &p);
    }
}

#[cfg(test)]
mod qa2_unjournalable {
    use super::*;
    use jv_core::edit::map::Group;
    use jv_core::source::Mode;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn open(p: &std::path::Path) -> OpenDoc {
        let mut d = OpenDoc::open(p, Mode::Pread, Arc::new(|| {})).unwrap();
        let t = Instant::now();
        while d.indexing() && t.elapsed() < Duration::from_secs(10) {
            d.pump();
            std::thread::sleep(Duration::from_millis(2));
        }
        d
    }

    /// After a redone spilled step, the user replaces the whole text by hand and keeps typing:
    /// the sidecar stays.
    #[test]
    fn qa2u_unjournalable_outlives_the_spill_pieces() {
        let d0 = jv_core::scratch::root().join(format!("jv-app-qa2u-{}", std::process::id()));
        std::fs::create_dir_all(&d0).unwrap();
        let p = d0.join("qa2u.json");
        let original = b"[1,2,3]";
        std::fs::write(&p, original).unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let mut d = open(&p);
        let mut a = d.spill_appender().unwrap();
        a.write(b"[\n  1,\n  2,\n  3\n]").unwrap();
        let span = a.finish();
        d.commit_spill(0, original.len() as u64, &span).unwrap();
        assert!(d.undo_edit().is_some());
        assert!(d.redo_edit().is_some());
        assert!(!d.edit.unjournalable, "a redone spilled step is journaled");
        assert!(sidecar::beside(&p).exists());
        let l = d.src.len();
        d.commit_text(0, l, b"[1,2,3,4]", Group::New).unwrap();
        d.commit_text(0, 0, b" ", Group::New).unwrap();
        eprintln!(
            "QA2U dirty {} sidecar {} unjournalable {}",
            is_dirty(&d),
            sidecar::beside(&p).exists(),
            d.edit.unjournalable
        );
        assert!(
            sidecar::beside(&p).exists(),
            "dirty, nothing spilled any more, but no sidecar"
        );
    }
}

#[cfg(test)]
mod qa3_tests {
    use super::*;
    use jv_core::edit::map::Group;
    use jv_core::edit::ops::Op;
    use jv_core::source::Mode;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn dir() -> PathBuf {
        let d = jv_core::scratch::root().join(format!("jv-app-qa3-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn fresh(name: &str, body: &[u8]) -> PathBuf {
        let p = dir().join(name);
        std::fs::write(&p, body).unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let _ = std::fs::remove_file(sidecar::beside(&p).with_extension("jvedit.bak"));
        p
    }

    fn open(p: &std::path::Path) -> OpenDoc {
        let mut d = OpenDoc::open(p, Mode::Pread, Arc::new(|| {})).unwrap();
        let t = Instant::now();
        while d.indexing() && t.elapsed() < Duration::from_secs(10) {
            d.pump();
            std::thread::sleep(Duration::from_millis(2));
        }
        d
    }

    fn all(d: &OpenDoc) -> String {
        String::from_utf8_lossy(&d.src.read_range(0, d.src.len())).into_owned()
    }

    fn conflict(d: &OpenDoc) -> Option<String> {
        d.edit.conflict.as_ref().map(|c| c.reason.clone())
    }

    fn version(p: &std::path::Path) -> u16 {
        sidecar::read(&sidecar::beside(p)).unwrap().unwrap().version
    }

    fn text_at(d: &OpenDoc, path: &[u64]) -> Option<String> {
        let info = d.info_at(path)?;
        d.value_text(&info, 1 << 20)
    }

    /// A value edit that fails validation on a clean document: the sidecar opened for it stays
    /// (empty); a crash then reopens with a "holds no modifications" conflict for nothing.
    #[test]
    fn qa3_failed_value_edit_leaves_no_sidecar() {
        let p = fresh("qa3-bad-value.json", b"{\"a\": 1}");
        let mut d = open(&p);
        let r = d.commit(&Op::Replace {
            path: vec![0, 0],
            value: "{bad".into(),
        });
        assert!(r.is_err(), "invalid JSON is refused");
        let side = sidecar::beside(&p).exists();
        assert!(!is_dirty(&d));
        drop(d);
        let d = open(&p);
        assert_eq!(conflict(&d), None, "sidecar left: {side}");
        assert!(!side, "a refused edit leaves no sidecar behind");
    }

    /// The same with a path that does not exist.
    #[test]
    fn qa3_failed_value_edit_bad_path_leaves_no_sidecar() {
        let p = fresh("qa3-bad-path.json", b"{\"a\": 1}");
        let mut d = open(&p);
        let r = d.commit(&Op::Replace {
            path: vec![0, 7],
            value: "2".into(),
        });
        assert!(r.is_err());
        let side = sidecar::beside(&p).exists();
        drop(d);
        let d = open(&p);
        assert_eq!(conflict(&d), None, "sidecar left: {side}");
        assert!(!side);
    }

    /// A text edit out of range.
    #[test]
    fn qa3_failed_text_edit_leaves_no_sidecar() {
        let p = fresh("qa3-bad-text.json", b"[1]");
        let mut d = open(&p);
        let r = d.commit_text(99, 0, b"x", Group::New);
        assert!(r.is_err(), "out of range");
        let side = sidecar::beside(&p).exists();
        drop(d);
        let d = open(&p);
        assert_eq!(conflict(&d), None, "sidecar left: {side}");
        assert!(!side);
    }

    /// A planned batch rejected as stale on a clean document (an edit and its undo happened
    /// while it was planned).
    #[test]
    fn qa3_stale_batch_leaves_no_sidecar() {
        let p = fresh("qa3-stale.json", b"[1, 2, 3]");
        let mut d = open(&p);
        let pend = d
            .plan_batch(
                vec![Op::Replace {
                    path: vec![0, 0],
                    value: "9".into(),
                }],
                "b".into(),
            )
            .unwrap();
        let t = Instant::now();
        let planned = loop {
            if let Some(r) = pend.try_take() {
                break r.unwrap();
            }
            assert!(t.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(2));
        };
        d.commit_text(0, 0, b" ", Group::New).unwrap();
        assert!(d.undo_edit().is_some());
        assert!(!sidecar::beside(&p).exists());
        let r = d.commit_planned(planned);
        assert!(r.is_err(), "stale");
        let side = sidecar::beside(&p).exists();
        drop(d);
        let d = open(&p);
        assert_eq!(conflict(&d), None, "sidecar left: {side}");
        assert!(!side);
    }

    /// A refused value edit while the document holds a base step only (a restart): the sidecar
    /// is fine; but if the refused edit comes after an undo of everything to a document that
    /// equals the file, nothing should be left.
    #[test]
    fn qa3_failed_value_edit_after_undo_all() {
        let p = fresh("qa3-bad-after-undo.json", b"{\"a\": 1}");
        let mut d = open(&p);
        d.commit(&Op::Replace {
            path: vec![0, 0],
            value: "2".into(),
        })
        .unwrap();
        assert!(d.undo_edit().is_some());
        assert!(!sidecar::beside(&p).exists());
        assert!(
            d.commit(&Op::Replace {
                path: vec![0, 0],
                value: "[".into(),
            })
            .is_err()
        );
        let side = sidecar::beside(&p).exists();
        drop(d);
        let d = open(&p);
        assert_eq!(all(&d), "{\"a\": 1}");
        assert_eq!(conflict(&d), None, "sidecar left: {side}");
    }

    /// Base step (redo of a step under `floor`), crash: undo label, undo to the file, redo.
    #[test]
    fn qa3_base_step_label_and_undo() {
        let p = fresh("qa3-base.json", b"[1]");
        let mut d = open(&p);
        d.commit_text(1, 0, b"a", Group::New).unwrap();
        d.commit_text(1, 0, b"b", Group::New).unwrap();
        assert!(d.undo_edit().is_some());
        assert!(d.undo_edit().is_some());
        assert!(d.redo_edit().is_some());
        let want = all(&d);
        d.flush_sidecar().unwrap();
        let v = version(&p);
        drop(d);
        let mut d = open(&p);
        assert_eq!(all(&d), want, "{:?}", conflict(&d));
        eprintln!("QA3 base: version {v}, label {:?}", d.src.map.last_label());
        assert_eq!(d.src.map.last_label(), Some("Changes since the last save"));
        assert!(d.undo_edit().is_some());
        assert_eq!(all(&d), "[1]");
        assert!(!sidecar::beside(&p).exists());
        assert!(d.redo_edit().is_some());
        assert_eq!(all(&d), want);
        assert!(
            sidecar::beside(&p).exists(),
            "redo after reopen journals again"
        );
        drop(d);
        let d = open(&p);
        assert_eq!(all(&d), want);
    }

    /// journal_base on an empty file.
    #[test]
    fn qa3_base_step_on_empty_file() {
        let p = fresh("qa3-empty.json", b"");
        let mut d = open(&p);
        let r1 = d.commit_text(0, 0, b"[", Group::New);
        eprintln!("QA3 empty: first edit {:?}", r1.as_ref().err());
        if r1.is_err() {
            return;
        }
        d.commit_text(1, 0, b"]", Group::New).unwrap();
        assert!(d.undo_edit().is_some());
        assert!(d.undo_edit().is_some());
        assert!(d.redo_edit().is_some());
        let want = all(&d);
        assert_eq!(want, "[");
        d.flush_sidecar().unwrap();
        drop(d);
        let mut d = open(&p);
        assert_eq!(all(&d), want, "{:?}", conflict(&d));
        assert!(d.undo_edit().is_some());
        assert_eq!(all(&d), "");
    }

    /// Base step then value edits: the structure after the replay answers like a fresh index
    /// of the same text.
    #[test]
    fn qa3_base_step_then_value_edits_structure() {
        let body = b"{\"a\": [1, 2, 3], \"b\": {\"c\": \"x\", \"d\": [4, 5]}, \"e\": 6}";
        let p = fresh("qa3-struct.json", body);
        let mut d = open(&p);
        d.commit(&Op::Replace {
            path: vec![0, 0, 1],
            value: "[7, 8, 9, 10]".into(),
        })
        .unwrap();
        d.commit(&Op::Replace {
            path: vec![0, 1, 1],
            value: "{\"z\": 1}".into(),
        })
        .unwrap();
        while d.undo_edit().is_some() {}
        assert!(d.redo_edit().is_some());
        // Base step now; value edits on top.
        d.commit(&Op::Replace {
            path: vec![0, 2],
            value: "\"long string value\"".into(),
        })
        .unwrap();
        d.commit(&Op::Replace {
            path: vec![0, 0, 1, 2],
            value: "{\"k\": [1]}".into(),
        })
        .unwrap();
        d.commit_text(0, 0, b" ", Group::New).unwrap();
        let want = all(&d);
        d.flush_sidecar().unwrap();
        drop(d);
        let d = open(&p);
        assert_eq!(all(&d), want, "{:?}", conflict(&d));
        let q = fresh("qa3-struct-ref.json", want.as_bytes());
        let r = open(&q);
        let paths: Vec<Vec<u64>> = vec![
            vec![0],
            vec![0, 0],
            vec![0, 0, 0],
            vec![0, 0, 1],
            vec![0, 0, 1, 2],
            vec![0, 0, 1, 2, 0],
            vec![0, 0, 1, 3],
            vec![0, 0, 2],
            vec![0, 1],
            vec![0, 1, 0],
            vec![0, 1, 1],
            vec![0, 1, 1, 0],
            vec![0, 2],
        ];
        for path in paths {
            assert_eq!(text_at(&d, &path), text_at(&r, &path), "at {path:?}");
        }
        assert_eq!(d.ix().root_children(), r.ix().root_children());
    }

    /// Plain text sessions stay v4; value-only v3 or lower; v6 only with K_SEQ.
    #[test]
    fn qa3_versions() {
        let p = fresh("qa3-v-text.json", b"[1, 2]");
        let mut d = open(&p);
        d.commit_text(0, 0, b" ", Group::New).unwrap();
        d.commit_text(0, 0, b"x", Group::Typing(1)).unwrap();
        d.flush_sidecar().unwrap();
        let v_text = version(&p);
        drop(d);
        let p = fresh("qa3-v-value.json", b"[1, 2]");
        let mut d = open(&p);
        d.commit(&Op::Replace {
            path: vec![0, 0],
            value: "3".into(),
        })
        .unwrap();
        d.flush_sidecar().unwrap();
        let v_value = version(&p);
        // Undo all (sidecar goes), then a value edit: needs no K_SEQ.
        assert!(d.undo_edit().is_some());
        d.commit(&Op::Replace {
            path: vec![0, 1],
            value: "4".into(),
        })
        .unwrap();
        d.flush_sidecar().unwrap();
        let v_value2 = version(&p);
        // Undo all, then text: K_SEQ, v6.
        assert!(d.undo_edit().is_some());
        d.commit_text(0, 0, b" ", Group::New).unwrap();
        d.flush_sidecar().unwrap();
        let v_text2 = version(&p);
        drop(d);
        eprintln!(
            "QA3 versions: text {v_text} value {v_value} value-after-undo {v_value2} text-after-undo {v_text2}"
        );
        assert_eq!(v_text, 4);
        assert!(v_value <= 3);
        assert!(
            v_value2 <= 3,
            "a value edit after an undo-all needs no K_SEQ"
        );
        assert_eq!(v_text2, 6);
    }

    /// Spill, undo, type, redo-less: typing after an undone spill, then crash.
    #[test]
    fn qa3_spill_mixes() {
        let original = b"[1,2,3]";
        let pretty = b"[\n  1,\n  2,\n  3\n]";
        let seqs: &[&[&str]] = &[
            &["spill", "t", "crash"],
            &["spill", "u", "t", "crash"],
            &["t", "spill", "u", "crash"],
            &["t", "spill", "u", "u", "r", "crash"],
            &["t", "spill", "u", "u", "r", "r", "t", "crash"],
            &["spill", "u", "r", "u", "t", "crash"],
            &["spill", "u", "r", "u", "r", "crash"],
            &["t", "u", "spill", "t", "u", "u", "r", "crash"],
            &["spill", "t", "u", "u", "r", "crash"],
        ];
        let mut fails = Vec::new();
        for (i, seq) in seqs.iter().enumerate() {
            let p = fresh(&format!("qa3-spill-{i}.json"), original);
            let _ = std::fs::remove_file(p.with_extension("json.jvspill"));
            let mut d = open(&p);
            for s in *seq {
                match *s {
                    "spill" => {
                        let l = d.src.len();
                        let mut a = d.spill_appender().unwrap();
                        a.write(pretty).unwrap();
                        let span = a.finish();
                        d.commit_spill(0, l, &span).unwrap();
                    }
                    "t" => {
                        d.commit_text(0, 0, b" ", Group::New).unwrap();
                    }
                    "u" => {
                        d.undo_edit();
                    }
                    "r" => {
                        d.redo_edit();
                    }
                    _ => {}
                }
            }
            let want = all(&d);
            let dirty = is_dirty(&d);
            let side = sidecar::beside(&p).exists();
            let unj = d.edit.unjournalable;
            let _ = d.flush_sidecar();
            drop(d);
            let d = open(&p);
            let got = all(&d);
            let ok = got == want || (unj && got == String::from_utf8_lossy(original));
            eprintln!(
                "QA3 spill {seq:?}: dirty {dirty} side {side} unjournalable {unj} got {got:?} want {want:?} conflict {:?}",
                conflict(&d)
            );
            if !ok || conflict(&d).is_some() {
                fails.push(format!("{seq:?}"));
            }
        }
        assert!(fails.is_empty(), "{fails:?}");
    }

    /// In-place commit, then text/value edits, undo/redo, crash.
    #[test]
    fn qa3_in_place_then_mixes() {
        let body = "{\"a\": \"u\", \"b\": \"v\", \"c\": [1, 2]}";
        let seqs: &[&[&str]] = &[
            &["vlong", "vsame", "C", "t", "u", "u", "r"],
            &["vsame", "C", "t", "u", "u"],
            &["vsame", "C", "u", "t"],
            &["vsame", "C", "u", "r", "t", "u"],
            &["vlong", "vsame", "C", "u", "u", "r", "r", "t"],
            &["vlong", "C", "t", "C"],
            &["t", "vsame", "C"],
            &["vlong", "vsame", "C", "vsame2", "C", "u", "u", "t"],
            &["vlong", "vsame", "C", "t", "vsame2", "u", "u", "u", "r"],
        ];
        let mut fails = Vec::new();
        for (i, seq) in seqs.iter().enumerate() {
            let p = fresh(&format!("qa3-ip-{i}.json"), body.as_bytes());
            let mut d = open(&p);
            let mut log = Vec::new();
            for s in *seq {
                let r = match *s {
                    "vlong" => d
                        .commit(&Op::Replace {
                            path: vec![0, 0],
                            value: "\"a much longer value\"".into(),
                        })
                        .map(|_| ()),
                    "vsame" => d
                        .commit(&Op::Replace {
                            path: vec![0, 1],
                            value: "\"w\"".into(),
                        })
                        .map(|_| ()),
                    "vsame2" => d
                        .commit(&Op::Replace {
                            path: vec![0, 2, 0],
                            value: "7".into(),
                        })
                        .map(|_| ()),
                    "C" => {
                        if d.commit_blocker().is_none() {
                            d.commit_in_place().map(|_| ())
                        } else {
                            Ok(())
                        }
                    }
                    "t" => d.commit_text(0, 0, b" ", Group::New).map(|_| ()),
                    "u" => {
                        d.undo_edit();
                        Ok(())
                    }
                    "r" => {
                        d.redo_edit();
                        Ok(())
                    }
                    _ => Ok(()),
                };
                log.push(format!("{s}->{:?} {:?}", r.err(), all(&d)));
            }
            let want = all(&d);
            let dirty = is_dirty(&d);
            let side = sidecar::beside(&p).exists();
            let _ = d.flush_sidecar();
            drop(d);
            let file = String::from_utf8_lossy(&std::fs::read(&p).unwrap()).into_owned();
            let mut d = open(&p);
            let got = all(&d);
            let mut bad = None;
            if got != want || conflict(&d).is_some() {
                bad = Some(format!(
                    "got {got:?} want {want:?} file {file:?} conflict {:?}",
                    conflict(&d)
                ));
            } else if dirty && !side {
                bad = Some("dirty without sidecar".into());
            } else {
                let mut k = 0;
                while k < 50 && d.undo_edit().is_some() {
                    k += 1;
                }
                // Pending changes an in-place commit left are a snapshot, not undoable steps:
                // undo stops there (by design), redo must come back.
                for _ in 0..k {
                    d.redo_edit();
                }
                if bad.is_none() && all(&d) != want {
                    bad = Some(format!("redo all gives {:?}", all(&d)));
                }
            }
            if let Some(b) = bad {
                eprintln!("QA3 IP FAIL {seq:?}: {b}\n  {}", log.join("\n  "));
                fails.push(format!("{seq:?}"));
            }
        }
        assert!(fails.is_empty(), "{fails:?}");
    }

    fn lcg(s: &mut u64) -> usize {
        *s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (*s >> 33) as usize
    }

    /// Value / text / batch / spill / in-place / undo / redo with crashes in the middle.
    #[test]
    fn qa3_fuzz_multi_crash() {
        let n: u64 = std::env::var("QA_N")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(60);
        let seed0: u64 = std::env::var("QA_SEED")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(1);
        let spill_on = std::env::var("QA_SPILL").map_or(true, |v| v != "0");
        let mut fails = Vec::new();
        for case in 0..n {
            let mut s = seed0.wrapping_add(case).wrapping_mul(0x9E3779B97F4A7C15) | 1;
            let body = "{\"a\": \"u\", \"b\": [1, 2, 3], \"c\": \"xy\"}";
            let p = fresh(&format!("qa3-fz-{seed0}-{case}.json"), body.as_bytes());
            let _ = std::fs::remove_file(p.with_extension("json.jvspill"));
            let mut d = open(&p);
            let len = 4 + lcg(&mut s) % 20;
            let mut log = Vec::new();
            let mut err = None;
            let mut spilled = false;
            for _ in 0..len {
                let mut k = lcg(&mut s) % 14;
                if (3..=5).contains(&k)
                    && std::env::var("QA_NOVSPILL").is_ok()
                    && d.src.map.has_spill_pieces()
                {
                    k = 6;
                }
                let r: Result<(), String> = match k {
                    0..=2 => {
                        let l = d.src.len();
                        let at = lcg(&mut s) as u64 % (l + 1);
                        let rm = (lcg(&mut s) as u64 % 3).min(l - at);
                        let ins: &[u8] = [&b"x"[..], b" ", b"", b"7"][lcg(&mut s) % 4];
                        let g = if lcg(&mut s).is_multiple_of(2) {
                            Group::Typing(1)
                        } else {
                            Group::New
                        };
                        log.push(format!(
                            "text({at},{rm},{:?},{g:?})",
                            String::from_utf8_lossy(ins)
                        ));
                        d.commit_text(at, rm, ins, g).map(|_| ())
                    }
                    3 | 4 => {
                        let path = match lcg(&mut s) % 3 {
                            0 => vec![0, 0],
                            1 => vec![0, 1, (lcg(&mut s) % 3) as u64],
                            _ => vec![0, 2],
                        };
                        let v = [
                            "\"u\"",
                            "9",
                            "\"longer-text\"",
                            "12345",
                            "\"q\"",
                            "[1, {\"z\": 2}]",
                        ][lcg(&mut s) % 6];
                        log.push(format!("value({path:?},{v})"));
                        d.commit(&Op::Replace {
                            path,
                            value: v.into(),
                        })
                        .map(|_| ())
                    }
                    5 => {
                        log.push("batch".into());
                        d.commit_batch(
                            &[
                                Op::Replace {
                                    path: vec![0, 1, 0],
                                    value: "5".into(),
                                },
                                Op::Replace {
                                    path: vec![0, 1, 2],
                                    value: "66".into(),
                                },
                            ],
                            "batch",
                        )
                        .map(|_| ())
                    }
                    6 | 7 => {
                        log.push("undo".into());
                        d.undo_edit();
                        Ok(())
                    }
                    8 | 9 => {
                        log.push("redo".into());
                        d.redo_edit();
                        Ok(())
                    }
                    10 => {
                        if d.commit_blocker().is_none() {
                            log.push("inplace".into());
                            d.commit_in_place().map(|_| ())
                        } else {
                            Ok(())
                        }
                    }
                    11 if spill_on => {
                        log.push("spill".into());
                        spilled = true;
                        let txt = all(&d);
                        let l = d.src.len();
                        match d.spill_appender() {
                            Ok(mut a) => {
                                a.write(format!("{txt}\n").as_bytes()).unwrap();
                                let span = a.finish();
                                d.commit_spill(0, l, &span).map(|_| ())
                            }
                            Err(e) => Err(e),
                        }
                    }
                    _ => {
                        log.push("CRASH".into());
                        let want = all(&d);
                        let unj = d.edit.unjournalable;
                        let dirty = is_dirty(&d);
                        let side = sidecar::beside(&p).exists();
                        let _ = d.flush_sidecar();
                        drop(d);
                        d = open(&p);
                        let got = all(&d);
                        if conflict(&d).is_some() || (got != want && !unj) {
                            err = Some(format!(
                                "restored {got:?} want {want:?} dirty {dirty} side {side} unj {unj} conflict {:?} recovered {:?}",
                                conflict(&d),
                                d.edit.recovered
                            ));
                            break;
                        }
                        if dirty && !side && !unj {
                            err = Some("dirty without sidecar".into());
                            break;
                        }
                        Ok(())
                    }
                };
                if let Err(e) = r {
                    log.push(format!("  err {e}"));
                }
            }
            if err.is_none() {
                let want = all(&d);
                let unj = d.edit.unjournalable;
                let _ = d.flush_sidecar();
                drop(d);
                let d2 = open(&p);
                let got = all(&d2);
                if conflict(&d2).is_some() || (got != want && !unj) {
                    err = Some(format!(
                        "final: restored {got:?} want {want:?} unj {unj} conflict {:?}",
                        conflict(&d2)
                    ));
                }
            }
            let _ = std::fs::remove_file(sidecar::beside(&p));
            if let Some(e) = err {
                eprintln!(
                    "QA3 FZ FAIL case {case} (spill {spilled}): {e}\n  {}",
                    log.join("\n  ")
                );
                fails.push(case);
            }
        }
        assert!(fails.is_empty(), "{} of {n} failed: {fails:?}", fails.len());
    }

    /// A value edit after Format Document spilled the text, then a text edit and its
    /// undo, then a crash.
    #[test]
    fn qa3_value_edit_after_spill_then_text_undo() {
        let body = b"{\"a\": 1, \"b\": 2}";
        let p = fresh("qa3-spill-value.json", body);
        let _ = std::fs::remove_file(p.with_extension("json.jvspill"));
        let mut d = open(&p);
        let l = d.src.len();
        let mut a = d.spill_appender().unwrap();
        a.write(b"{\n  \"a\": 1,\n  \"b\": 2\n}").unwrap();
        let span = a.finish();
        d.commit_spill(0, l, &span).unwrap();
        let r = d.commit(&Op::Replace {
            path: vec![0, 0],
            value: "5".into(),
        });
        eprintln!("QA3 value edit on the spilled text: {:?}", r.as_ref().err());
        d.commit_text(0, 0, b" ", Group::New).unwrap();
        d.commit_text(0, 0, b"x", Group::New).unwrap();
        assert!(d.undo_edit().is_some());
        assert!(r.is_ok(), "a value edit on spilled text is not refused");
        let want = all(&d);
        assert_ne!(want.as_bytes(), body);
        let _ = d.flush_sidecar();
        drop(d);
        // The value edit touches spilled bytes: the sidecar names the spill file first.
        let d = open(&p);
        assert_eq!(
            all(&d),
            want,
            "conflict {:?} recovered {:?}",
            conflict(&d),
            d.edit.recovered
        );
        assert!(conflict(&d).is_none());
        assert!(d.edit.recovered.is_none(), "{:?}", d.edit.recovered);
    }
}

/// Crash recovery of edits on spilled text (Format Document on a big file): the sidecar names
/// the spill file and its spans before a transaction with spilled pieces.
#[cfg(test)]
mod spill_journal_tests {
    use super::*;
    use jv_core::edit::ops::Op;
    use jv_core::source::Mode;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn fresh(name: &str, body: &[u8]) -> PathBuf {
        let d =
            jv_core::scratch::root().join(format!("jv-app-spilljournal-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join(name);
        std::fs::write(&p, body).unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let _ = std::fs::remove_file(p.with_extension("json.jvspill"));
        p
    }

    fn open(p: &std::path::Path) -> OpenDoc {
        let mut d = OpenDoc::open(p, Mode::Pread, Arc::new(|| {})).unwrap();
        let t = Instant::now();
        while d.indexing() && t.elapsed() < Duration::from_secs(10) {
            d.pump();
            std::thread::sleep(Duration::from_millis(2));
        }
        d
    }

    fn all(d: &OpenDoc) -> String {
        String::from_utf8_lossy(&d.src.read_range(0, d.src.len())).into_owned()
    }

    fn conflict(d: &OpenDoc) -> Option<String> {
        d.edit.conflict.as_ref().map(|c| c.reason.clone())
    }

    /// Formats `{"a": 1, "b": 2}` through the spill file.
    fn format(d: &mut OpenDoc) {
        let l = d.src.len();
        let mut a = d.spill_appender().unwrap();
        a.write(b"{\n  \"a\": 1,\n  \"b\": 2\n}").unwrap();
        let span = a.finish();
        d.commit_spill(0, l, &span).unwrap();
    }

    fn set(d: &mut OpenDoc, i: u64, v: &str) {
        d.commit(&Op::Replace {
            path: vec![0, i],
            value: v.into(),
        })
        .unwrap();
    }

    /// Reopens (after a crash) and checks the document and that nothing conflicts.
    fn reopen(p: &std::path::Path, want: &str) -> OpenDoc {
        let d = open(p);
        assert_eq!(all(&d), want, "conflict {:?}", conflict(&d));
        assert!(conflict(&d).is_none());
        d
    }

    #[test]
    fn value_edits_on_formatted_text_survive_a_crash() {
        let body = b"{\"a\": 1, \"b\": 2}";
        let p = fresh("values.json", body);
        let mut d = open(&p);
        format(&mut d);
        set(&mut d, 0, "5");
        assert!(d.undo_edit().is_some());
        assert!(d.redo_edit().is_some());
        set(&mut d, 1, "7");
        let want = all(&d);
        assert_eq!(want, "{\n  \"a\": 5,\n  \"b\": 7\n}");
        drop(d);
        let mut d = reopen(&p, &want);
        while d.undo_edit().is_some() {}
        assert_eq!(all(&d).as_bytes(), body, "undo all gives the file");
    }

    #[test]
    fn crash_recover_edit_crash_again() {
        let p = fresh("twice.json", b"{\"a\": 1, \"b\": 2}");
        let mut d = open(&p);
        format(&mut d);
        set(&mut d, 0, "5");
        let want = all(&d);
        drop(d);
        let mut d = reopen(&p, &want);
        set(&mut d, 1, "8");
        assert!(d.undo_edit().is_some());
        set(&mut d, 1, "9");
        let want = all(&d);
        drop(d);
        reopen(&p, &want);
    }

    /// Everything undone (the sidecar goes), then redone: the sidecar starts from a document
    /// with spilled pieces.
    #[test]
    fn undo_all_redo_all_then_crash() {
        let body = b"{\"a\": 1, \"b\": 2}";
        let p = fresh("redo.json", body);
        let mut d = open(&p);
        format(&mut d);
        set(&mut d, 0, "5");
        while d.undo_edit().is_some() {}
        assert!(!sidecar::beside(&p).exists());
        while d.redo_edit().is_some() {}
        set(&mut d, 1, "6");
        let want = all(&d);
        drop(d);
        reopen(&p, &want);
    }

    /// Reopened under another spelling of its path (Windows: case): Format Document works
    /// again, and the recovery reads the spill file the journal names.
    #[cfg(windows)]
    #[test]
    fn another_spelling_of_the_path_keeps_the_spill_file() {
        let p = fresh("spelling.json", b"{\"a\": 1, \"b\": 2}");
        let mut d = open(&p);
        format(&mut d);
        set(&mut d, 0, "5");
        let want = all(&d);
        drop(d);
        let upper = p.with_file_name("SPELLING.JSON");
        let mut d = reopen(&upper, &want);
        format(&mut d);
        set(&mut d, 1, "6");
        let want = all(&d);
        drop(d);
        reopen(&p, &want);
    }

    /// The document, its sidecar and spill file moved together: the recovery reads the spill
    /// file beside the document.
    #[test]
    fn moved_with_its_sidecar_and_spill_file() {
        let p = fresh("before-move.json", b"{\"a\": 1, \"b\": 2}");
        let mut d = open(&p);
        format(&mut d);
        set(&mut d, 0, "5");
        let want = all(&d);
        drop(d);
        let q = fresh("after-move.json", b"");
        std::fs::rename(&p, &q).unwrap();
        std::fs::rename(sidecar::beside(&p), sidecar::beside(&q)).unwrap();
        std::fs::rename(sidecar::spill_path_for(&p), sidecar::spill_path_for(&q)).unwrap();
        let mut d = reopen(&q, &want);
        set(&mut d, 1, "6");
        let want = all(&d);
        drop(d);
        reopen(&q, &want);
        assert!(
            !sidecar::spill_path_for(&p).exists(),
            "no empty file at the old place"
        );
    }

    /// `--export` of a document with spilled edits leaves the spill file for its sidecar.
    #[test]
    fn an_export_keeps_the_spill_file() {
        let p = fresh("export.json", b"{\"a\": 1, \"b\": 2}");
        let mut d = open(&p);
        format(&mut d);
        set(&mut d, 0, "5");
        let want = all(&d);
        drop(d);
        let out = p.with_file_name("export-out.json");
        export_cli(&p, out.as_os_str()).unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), want);
        assert!(sidecar::spill_path_for(&p).exists());
        reopen(&p, &want);
    }

    // ---- QA probes ----

    /// Formats any document through the spill file with other bytes than [`format`].
    fn format_other(d: &mut OpenDoc) {
        let l = d.src.len();
        let mut a = d.spill_appender().unwrap();
        a.write(
            br#"{
    "a": 3,
    "b": 4
}"#,
        )
        .unwrap();
        let span = a.finish();
        d.commit_spill(0, l, &span).unwrap();
    }

    fn move_all(p: &std::path::Path, q: &std::path::Path) {
        std::fs::rename(p, q).unwrap();
        std::fs::rename(sidecar::beside(p), sidecar::beside(q)).unwrap();
        std::fs::rename(sidecar::spill_path_for(p), sidecar::spill_path_for(q)).unwrap();
    }

    /// Moved with its files, then a new document is formatted at the old name: the moved
    /// document's recovery must read its own spill file, not the new one at the recorded path.
    #[test]
    fn qa_moved_then_new_doc_at_old_name() {
        let p = fresh("qa-old1.json", b"{\"a\": 1, \"b\": 2}");
        let mut d = open(&p);
        format(&mut d);
        set(&mut d, 0, "5");
        let want_q = all(&d);
        drop(d);
        let q = fresh("qa-moved1.json", b"");
        move_all(&p, &q);
        std::fs::write(&p, b"{\"a\": 3, \"b\": 4}").unwrap();
        let mut d = open(&p);
        format_other(&mut d);
        set(&mut d, 1, "9");
        drop(d);
        reopen(&q, &want_q);
    }

    /// Same, with a value edit before Format: the moved document resumes partially holding
    /// the new document's spill file; undoing everything there deletes it.
    #[test]
    fn qa_moved_doc_deletes_new_docs_spill_file() {
        let p = fresh("qa-old2.json", b"{\"a\": 1, \"b\": 2}");
        let mut d = open(&p);
        set(&mut d, 0, "5");
        format(&mut d);
        drop(d);
        let q = fresh("qa-moved2.json", b"");
        move_all(&p, &q);
        std::fs::write(&p, b"{\"a\": 3, \"b\": 4}").unwrap();
        let mut d = open(&p);
        format_other(&mut d);
        set(&mut d, 1, "9");
        let want_p = all(&d);
        drop(d);
        let mut d = open(&q);
        eprintln!(
            "moved doc: conflict {:?} recovered {:?} pending {} spill {:?}",
            conflict(&d),
            d.edit.recovered,
            d.src.map.pending(),
            d.src.map.spill.as_ref().map(|s| s.path().to_path_buf())
        );
        while d.undo_edit().is_some() {}
        drop(d);
        assert!(
            sidecar::spill_path_for(&p).exists(),
            "the other document's spill file was deleted"
        );
        reopen(&p, &want_p);
    }

    /// The spill file is lost: neither an open nor an export should leave an empty one.
    #[test]
    fn qa_lost_spill_file_no_empty_file_left() {
        let p = fresh("qa-lost.json", b"{\"a\": 1, \"b\": 2}");
        let mut d = open(&p);
        format(&mut d);
        set(&mut d, 0, "5");
        drop(d);
        let s = sidecar::spill_path_for(&p);
        std::fs::remove_file(&s).unwrap();
        let out = p.with_file_name("qa-lost-out.json");
        let r = export_cli(&p, out.as_os_str());
        eprintln!("export: {r:?}");
        assert!(r.is_err());
        let after_export = s.exists();
        let d = open(&p);
        eprintln!("open: conflict {:?}", conflict(&d));
        drop(d);
        assert!(!after_export, "export left an empty spill file");
        assert!(!s.exists(), "open left an empty spill file");
    }

    /// Reopen under `other`, Format again, value edit, crash, reopen as `p`.
    fn spelling_roundtrip(p: &std::path::Path, other: &std::path::Path) {
        let mut d = open(p);
        format(&mut d);
        set(&mut d, 0, "5");
        let want = all(&d);
        drop(d);
        let mut d = reopen(other, &want);
        format(&mut d);
        set(&mut d, 1, "6");
        format_other(&mut d);
        set(&mut d, 0, "7");
        let want = all(&d);
        drop(d);
        let mut d = reopen(p, &want);
        set(&mut d, 1, "8");
        let want = all(&d);
        drop(d);
        reopen(other, &want);
    }

    #[test]
    fn qa_spelling_dotdot() {
        let p = fresh("qa-dotdot.json", b"{\"a\": 1, \"b\": 2}");
        let dir = p.parent().unwrap();
        let other = dir
            .join("..")
            .join(dir.file_name().unwrap())
            .join("qa-dotdot.json");
        spelling_roundtrip(&p, &other);
    }

    #[cfg(windows)]
    #[test]
    fn qa_spelling_verbatim() {
        let p = fresh("qa-verbatim.json", b"{\"a\": 1, \"b\": 2}");
        let other = std::fs::canonicalize(&p).unwrap();
        assert!(other.as_os_str().to_string_lossy().starts_with(r"\\?\"));
        spelling_roundtrip(&p, &other);
    }

    #[cfg(windows)]
    #[test]
    fn qa_spelling_junction() {
        let p = fresh("qa-junction.json", b"{\"a\": 1, \"b\": 2}");
        let dir = p.parent().unwrap().to_path_buf();
        let link = dir.with_file_name(format!("jv-qa-junction-{}", std::process::id()));
        let _ = std::fs::remove_dir(&link);
        use std::os::windows::process::CommandExt;
        let st = std::process::Command::new("cmd")
            .raw_arg(format!(
                "/c mklink /J \"{}\" \"{}\"",
                link.display(),
                dir.display()
            ))
            .output()
            .unwrap();
        assert!(st.status.success(), "{st:?}");
        spelling_roundtrip(&p, &link.join("qa-junction.json"));
        let _ = std::fs::remove_dir(&link);
    }

    #[cfg(windows)]
    #[test]
    fn qa_spelling_short_name() {
        let p = fresh("qa-a-rather-long-file-name.json", b"{\"a\": 1, \"b\": 2}");
        use std::os::windows::process::CommandExt;
        let o = std::process::Command::new("cmd")
            .raw_arg(format!("/c for %I in (\"{}\") do @echo %~sI", p.display()))
            .output()
            .unwrap();
        let short = String::from_utf8_lossy(&o.stdout).trim().to_owned();
        eprintln!("short: {short}");
        let other = PathBuf::from(&short);
        if other.file_name() == p.file_name() {
            eprintln!("no 8.3 names here: skipped");
            return;
        }
        spelling_roundtrip(&p, &other);
    }

    /// A spill file cut short after the crash: the recovery reports it, never wrong bytes.
    #[test]
    fn a_torn_spill_file_is_not_read_as_the_document() {
        let body = b"{\"a\": 1, \"b\": 2}";
        let p = fresh("torn.json", body);
        let mut d = open(&p);
        format(&mut d);
        let start = d.src.map.spill_spans()[0].0;
        set(&mut d, 0, "5");
        let want = all(&d);
        drop(d);
        let spill = p.with_extension("json.jvspill");
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(&spill)
            .unwrap();
        f.set_len(start + 3).unwrap();
        drop(f);
        let d = open(&p);
        let got = all(&d);
        assert_ne!(got, want);
        assert!(
            got.as_bytes() == body || conflict(&d).is_some() || d.edit.recovered.is_some(),
            "restored {got:?} without a word"
        );
        assert!(
            !got.contains('\0'),
            "zeros from a short spill file: {got:?}"
        );
    }

    // ---- QA round 2 ----

    /// Moves the document and its sidecar, but not its spill file.
    fn move_without_spill(p: &std::path::Path, q: &std::path::Path) {
        std::fs::rename(p, q).unwrap();
        std::fs::rename(sidecar::beside(p), sidecar::beside(q)).unwrap();
    }

    /// Borrowed spill file: Format Document again on the moved document.
    #[test]
    fn qa2_borrowed_spill_then_format() {
        let p = fresh("qa2-b1.json", b"{\"a\": 1, \"b\": 2}");
        let mut d = open(&p);
        format(&mut d);
        set(&mut d, 0, "5");
        let want = all(&d);
        drop(d);
        let q = fresh("qa2-b1-moved.json", b"");
        move_without_spill(&p, &q);
        let borrowed = sidecar::spill_path_for(&p);
        let len0 = std::fs::metadata(&borrowed).unwrap().len();
        let mut d = reopen(&q, &want);
        let r = d.spill_appender().map(|_| ());
        eprintln!("format after borrow: {r:?}");
        assert_eq!(
            std::fs::metadata(&borrowed).unwrap().len(),
            len0,
            "appended to a borrowed file"
        );
        // Moved without its spill file: the recovered edits read the old one (never written
        // from here); Format Document asks for a save first.
        assert!(r.as_ref().is_err_and(|e| e.contains("save first")), "{r:?}");
    }

    /// The spill file beside the document is stale (CRC mismatch), the recorded one is right.
    #[test]
    fn qa2_stale_own_spill_file_hides_the_right_one() {
        let p = fresh("qa2-b3.json", b"{\"a\": 1, \"b\": 2}");
        let mut d = open(&p);
        format(&mut d);
        set(&mut d, 0, "5");
        let want = all(&d);
        drop(d);
        let q = fresh("qa2-b3-moved.json", b"");
        move_without_spill(&p, &q);
        let len = std::fs::metadata(sidecar::spill_path_for(&p))
            .unwrap()
            .len();
        std::fs::write(sidecar::spill_path_for(&q), vec![b'x'; len as usize]).unwrap();
        let d = open(&q);
        eprintln!(
            "conflict {:?} recovered {:?}",
            conflict(&d),
            d.edit.recovered
        );
        assert_eq!(all(&d), want, "conflict {:?}", conflict(&d));
    }

    /// Borrowed spill file, then a full in-place save: the borrowed file is not deleted and no
    /// sidecar is left naming it.
    #[test]
    fn qa2_borrowed_spill_then_save() {
        let p = fresh("qa2-b4.json", b"{\"a\": 1, \"b\": 2}");
        let mut d = open(&p);
        format(&mut d);
        set(&mut d, 0, "5");
        let want = all(&d);
        drop(d);
        let q = fresh("qa2-b4-moved.json", b"");
        move_without_spill(&p, &q);
        let mut d = reopen(&q, &want);
        while d.undo_edit().is_some() {}
        drop(d);
        assert!(
            sidecar::spill_path_for(&p).exists(),
            "borrowed file deleted"
        );
        assert!(!sidecar::beside(&q).exists());
    }

    /// A file whose name ends in a dot (only reachable as a verbatim path) next to the file
    /// without the dot: the open must read the file it was given.
    #[cfg(windows)]
    #[test]
    fn qa2_trailing_dot_name_opens_the_named_file() {
        let plain = fresh("qa2-dot.json", b"[1]");
        let dir = std::fs::canonicalize(plain.parent().unwrap()).unwrap();
        let dotted = dir.join("qa2-dot.json.");
        std::fs::write(&dotted, b"[2, 2]").unwrap();
        assert_eq!(std::fs::read(&dotted).unwrap(), b"[2, 2]");
        let d = open(&dotted);
        let got = all(&d);
        let path = d.path.clone();
        drop(d);
        let _ = std::fs::remove_file(&dotted);
        assert_eq!(got, "[2, 2]", "opened {} instead", path.display());
    }

    // ---- QA round 3 ----

    /// Two spill records (Format twice), moved without the spill file.
    fn two_spills_moved(name: &str) -> (PathBuf, PathBuf, String) {
        let p = fresh(&format!("{name}.json"), b"{\"a\": 1, \"b\": 2}");
        let mut d = open(&p);
        format(&mut d);
        set(&mut d, 0, "5");
        format_other(&mut d);
        set(&mut d, 1, "9");
        let want = all(&d);
        drop(d);
        let q = fresh(&format!("{name}-moved.json"), b"");
        move_without_spill(&p, &q);
        (p, q, want)
    }

    /// A stale spill file beside the moved document that cannot be overwritten (read-only):
    /// the copy fails, the recorded one is borrowed; the second spill record must still go.
    #[test]
    fn qa3_readonly_stale_own_two_spill_records() {
        let (p, q, want) = two_spills_moved("qa3-ro");
        let own = sidecar::spill_path_for(&q);
        let len = std::fs::metadata(sidecar::spill_path_for(&p))
            .unwrap()
            .len();
        std::fs::write(&own, vec![b'x'; len as usize]).unwrap();
        let mut perm = std::fs::metadata(&own).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(&own, perm.clone()).unwrap();
        let d = open(&q);
        let got = all(&d);
        let c = conflict(&d);
        let rec = d.edit.recovered.clone();
        drop(d);
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        let _ = std::fs::set_permissions(&own, perm);
        eprintln!("conflict {c:?} recovered {rec:?}");
        assert_eq!(got, want, "conflict {c:?} recovered {rec:?}");
    }

    /// Same, the stale own file held open without sharing by another process.
    #[cfg(windows)]
    #[test]
    fn qa3_locked_stale_own_two_spill_records() {
        use std::os::windows::fs::OpenOptionsExt;
        let (p, q, want) = two_spills_moved("qa3-lock");
        let own = sidecar::spill_path_for(&q);
        let len = std::fs::metadata(sidecar::spill_path_for(&p))
            .unwrap()
            .len();
        std::fs::write(&own, vec![b'x'; len as usize]).unwrap();
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&own)
            .unwrap();
        let d = open(&q);
        let got = all(&d);
        let c = conflict(&d);
        let rec = d.edit.recovered.clone();
        drop(d);
        drop(lock);
        eprintln!("conflict {c:?} recovered {rec:?}");
        assert_eq!(got, want, "conflict {c:?} recovered {rec:?}");
    }

    /// Restart journal (K_SPILL_FILE first), then a second Format: moved without spill file,
    /// stale own file.
    #[test]
    fn qa3_spill_file_record_then_spill_stale_own() {
        let p = fresh("qa3-sf.json", b"{\"a\": 1, \"b\": 2}");
        let mut d = open(&p);
        format(&mut d);
        set(&mut d, 0, "5");
        while d.undo_edit().is_some() {}
        while d.redo_edit().is_some() {}
        format_other(&mut d);
        set(&mut d, 1, "9");
        let want = all(&d);
        drop(d);
        let q = fresh("qa3-sf-moved.json", b"");
        move_without_spill(&p, &q);
        let len = std::fs::metadata(sidecar::spill_path_for(&p))
            .unwrap()
            .len();
        std::fs::write(sidecar::spill_path_for(&q), vec![b'x'; len as usize]).unwrap();
        let mut d = reopen(&q, &want);
        set(&mut d, 0, "6");
        let want = all(&d);
        drop(d);
        reopen(&q, &want);
    }

    /// `--export` copies the spill file beside the document as a side effect.
    #[test]
    fn qa3_export_writes_a_copy() {
        let (_p, q, want) = two_spills_moved("qa3-exp");
        let out = q.with_file_name("qa3-exp-out.json");
        export_cli(&q, out.as_os_str()).unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), want);
        assert!(
            !sidecar::spill_path_for(&q).exists(),
            "an export wrote a {}-byte spill file beside the document",
            std::fs::metadata(sidecar::spill_path_for(&q))
                .unwrap()
                .len()
        );
    }

    /// A set-aside sidecar (.bak) of q names q's own spill file; a moved-in journal whose
    /// spill file is elsewhere then overwrites it.
    #[test]
    fn qa3_copy_overwrites_spill_of_set_aside_journal() {
        // q's own history, set aside.
        let q = fresh("qa3-bak.json", b"{\"a\": 1, \"b\": 2}");
        let mut d = open(&q);
        format_other(&mut d);
        set(&mut d, 0, "7");
        drop(d);
        let own = sidecar::spill_path_for(&q);
        let before = std::fs::read(&own).unwrap();
        let bak = set_aside(&sidecar::beside(&q)).unwrap();
        // Another document with the same base bytes, moved over q without its spill file.
        let p = fresh("qa3-bak-src.json", b"{\"a\": 1, \"b\": 2}");
        let mut d = open(&p);
        format(&mut d);
        set(&mut d, 0, "5");
        let want = all(&d);
        drop(d);
        std::fs::remove_file(&q).unwrap();
        move_without_spill(&p, &q);
        drop(reopen(&q, &want));
        let after = std::fs::read(&own).unwrap_or_default();
        let _ = std::fs::remove_file(&bak);
        assert!(
            after.starts_with(&before),
            "the spill bytes the set-aside sidecar {} names were overwritten",
            bak.display()
        );
    }

    /// The recorded spill file is read-only (restored from read-only media): the copy carries
    /// the attribute over.
    #[test]
    fn qa3_readonly_recorded_spill_file() {
        let (p, q, want) = two_spills_moved("qa3-rorec");
        let rec = sidecar::spill_path_for(&p);
        let mut perm = std::fs::metadata(&rec).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(&rec, perm.clone()).unwrap();
        let d = open(&q);
        let got = all(&d);
        let c = conflict(&d);
        let r = d.edit.recovered.clone();
        drop(d);
        let own = sidecar::spill_path_for(&q);
        let own_ro = std::fs::metadata(&own).map(|m| m.permissions().readonly());
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        let _ = std::fs::set_permissions(&rec, perm.clone());
        let _ = std::fs::set_permissions(&own, perm);
        eprintln!("conflict {c:?} recovered {r:?} own read-only {own_ro:?}");
        assert_eq!(got, want, "conflict {c:?} recovered {r:?}");
        assert!(
            own_ro.is_err(),
            "a read-only copy was left beside the document"
        );
    }

    /// Device-like and trailing-dot names on a UNC path: the open reads the named file.
    #[cfg(windows)]
    #[test]
    fn qa3_unc_trailing_dot_name_opens_the_named_file() {
        let plain = fresh("qa3-unc.json", b"[1]");
        let dir = std::fs::canonicalize(plain.parent().unwrap()).unwrap();
        let s = dir.to_string_lossy().into_owned();
        let rest = s.strip_prefix(r"\\?\").unwrap();
        let drive = &rest[..1];
        let unc = PathBuf::from(format!(r"\\?\UNC\localhost\{drive}$\{}", &rest[3..]));
        let dotted = unc.join("qa3-unc.json.");
        std::fs::write(&dotted, b"[2, 2]").unwrap();
        let d = open(&dotted);
        let got = all(&d);
        let path = d.path.clone();
        drop(d);
        let _ = std::fs::remove_file(&dotted);
        assert_eq!(got, "[2, 2]", "opened {} instead", path.display());
    }

    /// Reserved names the list misses: the stripped path must still name the same file.
    #[cfg(windows)]
    #[test]
    fn qa3_device_names_not_in_list() {
        let plain = fresh("qa3-dev.json", b"[1]");
        let dir = std::fs::canonicalize(plain.parent().unwrap()).unwrap();
        let mut bad = Vec::new();
        for name in [
            "CONIN$",
            "CONOUT$",
            "conin$.json",
            "COM0",
            "LPT0",
            "COM\u{b9}",
            "LPT\u{b2}.json",
            "con.json",
            "nul.txt",
            "aux.tar.gz",
            "CLOCK$",
            "con .json",
        ] {
            let f = dir.join(name);
            if std::fs::write(&f, b"[7]").is_err() {
                eprintln!("{name}: cannot create");
                continue;
            }
            let lp = crate::doc::long_path(&f);
            let read = std::fs::read(&lp);
            eprintln!(
                "{name}: long_path {} read {:?}",
                lp.display(),
                read.as_ref().map(|v| v.len())
            );
            if read.ok().as_deref() != Some(&b"[7]"[..]) {
                bad.push(format!("{name} -> {}", lp.display()));
            }
            let _ = std::fs::remove_file(&f);
        }
        assert!(bad.is_empty(), "{bad:?}");
    }

    /// 259..=262-char plain paths: long_path keeps a path every Win32 API takes.
    #[cfg(windows)]
    #[test]
    fn qa3_long_path_boundary() {
        let plain = fresh("qa3-len.json", b"[1]");
        let dir = std::fs::canonicalize(plain.parent().unwrap()).unwrap();
        let base = dir.to_string_lossy().trim_start_matches(r"\\?\").len();
        for total in [258usize, 259, 260, 261] {
            let n = total - base - 1;
            let name = format!("{}.json", "a".repeat(n - 5));
            let f = dir.join(&name);
            std::fs::write(&f, b"[3]").unwrap();
            let lp = crate::doc::long_path(&f);
            eprintln!("{total}: {}", lp.to_string_lossy().len());
            let d = open(&lp);
            assert_eq!(all(&d), "[3]");
            drop(d);
            let _ = std::fs::remove_file(&f);
        }
    }
}

/// QA probe: crash recovery of edits on spilled text.
#[cfg(test)]
mod qa_spill_probe {
    use super::*;
    use jv_core::source::Mode;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn fresh(name: &str, body: &[u8]) -> PathBuf {
        let d = jv_core::scratch::root().join(format!("jv-app-qasp-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join(name);
        std::fs::write(&p, body).unwrap();
        let _ = std::fs::remove_file(sidecar::beside(&p));
        let _ = std::fs::remove_file(spill(&p));
        p
    }
    fn spill(p: &Path) -> PathBuf {
        p.with_extension("json.jvspill")
    }
    fn open(p: &Path) -> OpenDoc {
        let mut d = OpenDoc::open(p, Mode::Pread, Arc::new(|| {})).unwrap();
        let t = Instant::now();
        while d.indexing() && t.elapsed() < Duration::from_secs(10) {
            d.pump();
            std::thread::sleep(Duration::from_millis(2));
        }
        d
    }
    fn all(d: &OpenDoc) -> String {
        String::from_utf8_lossy(&d.src.read_range(0, d.src.len())).into_owned()
    }
    fn conflict(d: &OpenDoc) -> Option<String> {
        d.edit.conflict.as_ref().map(|c| c.reason.clone())
    }
    fn fmt(d: &mut OpenDoc, text: &str) {
        let l = d.src.len();
        let mut a = d.spill_appender().unwrap();
        a.write(text.as_bytes()).unwrap();
        let span = a.finish();
        d.commit_spill(0, l, &span).unwrap();
    }
    fn set(d: &mut OpenDoc, i: u64, v: &str) {
        d.commit(&Op::Replace {
            path: vec![0, i],
            value: v.into(),
        })
        .unwrap();
    }
    fn crash(d: OpenDoc, p: &Path) -> OpenDoc {
        let want = all(&d);
        let _ = d.flush_sidecar();
        drop(d);
        let d = open(p);
        assert_eq!(
            all(&d),
            want,
            "conflict {:?} recovered {:?}",
            conflict(&d),
            d.edit.recovered
        );
        assert!(conflict(&d).is_none(), "{:?}", conflict(&d));
        d
    }
    fn version(p: &Path) -> u16 {
        sidecar::read(&sidecar::beside(p)).unwrap().unwrap().version
    }

    /// Several Format Document runs (several spans), partial undo, value edits, crash twice.
    #[test]
    fn p1_several_spans_partial_undo_crash_twice() {
        let body = b"{\"a\": 1, \"b\": 2}";
        let p = fresh("p1.json", body);
        let mut d = open(&p);
        fmt(&mut d, "{\n  \"a\": 1,\n  \"b\": 2\n}");
        set(&mut d, 0, "5");
        let t = all(&d);
        fmt(&mut d, &format!("{t}\n"));
        set(&mut d, 1, "7");
        assert!(d.undo_edit().is_some());
        assert!(d.undo_edit().is_some());
        assert!(d.redo_edit().is_some());
        set(&mut d, 1, "8");
        let mut d = crash(d, &p);
        set(&mut d, 0, "9");
        let t = all(&d);
        fmt(&mut d, &t.replace(": ", ":   "));
        assert!(d.undo_edit().is_some());
        set(&mut d, 0, "10");
        let t = all(&d);
        fmt(&mut d, &t.replace(",", " ,"));
        set(&mut d, 1, "11");
        let mut d = crash(d, &p);
        let mut d2 = {
            set(&mut d, 0, "12");
            crash(d, &p)
        };
        while d2.undo_edit().is_some() {}
        assert_eq!(all(&d2).as_bytes(), body);
        assert!(spill(&p).exists() || !sidecar::beside(&p).exists());
    }

    /// Everything undone, redo (restart: K_SPILL_FILE first record), crash immediately.
    #[test]
    fn p2_crash_right_after_restart() {
        let body = b"{\"a\": 1, \"b\": 2}";
        let p = fresh("p2.json", body);
        let mut d = open(&p);
        fmt(&mut d, "{\n  \"a\": 1,\n  \"b\": 2\n}");
        set(&mut d, 0, "5");
        while d.undo_edit().is_some() {}
        assert!(d.redo_edit().is_some());
        assert!(d.redo_edit().is_some());
        let mut d = crash(d, &p);
        set(&mut d, 1, "6");
        let d = crash(d, &p);
        drop(d);
    }

    /// A spill file replaced by same-length different bytes: never read silently.
    fn replaced(first_record_spill_file: bool) {
        let body = b"{\"a\": 1, \"b\": 2}";
        let p = fresh(&format!("p3-{first_record_spill_file}.json"), body);
        let mut d = open(&p);
        fmt(&mut d, "{\n  \"a\": 1,\n  \"b\": 2\n}");
        set(&mut d, 0, "5");
        if first_record_spill_file {
            while d.undo_edit().is_some() {}
            while d.redo_edit().is_some() {}
        }
        let want = all(&d);
        let _ = d.flush_sidecar();
        drop(d);
        let mut bytes = std::fs::read(spill(&p)).unwrap();
        let i = bytes.iter().rposition(|&b| b == b'2').unwrap();
        bytes[i] = b'3';
        std::fs::write(spill(&p), &bytes).unwrap();
        let d = open(&p);
        let got = all(&d);
        assert_ne!(got, want.replace('2', "3"), "wrong bytes read silently");
        assert!(
            got.as_bytes() == body || conflict(&d).is_some() || d.edit.recovered.is_some(),
            "{got:?}"
        );
        eprintln!(
            "P3 {first_record_spill_file}: got {got:?} conflict {:?} recovered {:?} sidecar {} spill {}",
            conflict(&d),
            d.edit.recovered,
            sidecar::beside(&p).exists(),
            spill(&p).exists()
        );
        drop(d);
        eprintln!(
            "P3 after close: sidecar {} spill {}",
            sidecar::beside(&p).exists(),
            spill(&p).exists()
        );
    }
    #[test]
    fn p3_replaced_spill_kspill() {
        replaced(false);
    }
    #[test]
    fn p3_replaced_spill_kspillfile() {
        replaced(true);
    }

    /// Missing spill file on reopen.
    #[test]
    fn p4_missing_spill_file() {
        let body = b"{\"a\": 1, \"b\": 2}";
        let p = fresh("p4.json", body);
        let mut d = open(&p);
        fmt(&mut d, "{\n  \"a\": 1,\n  \"b\": 2\n}");
        set(&mut d, 0, "5");
        while d.undo_edit().is_some() {}
        while d.redo_edit().is_some() {}
        let _ = d.flush_sidecar();
        drop(d);
        std::fs::remove_file(spill(&p)).unwrap();
        let d = open(&p);
        eprintln!(
            "P4 got {:?} conflict {:?} sidecar {} spill {}",
            all(&d),
            conflict(&d),
            sidecar::beside(&p).exists(),
            spill(&p).exists()
        );
        assert!(all(&d).as_bytes() == body);
        assert!(conflict(&d).is_some());
    }

    /// In-place commit with spilled pieces pending, crash, edit, crash.
    #[test]
    fn p5_inplace_commit_then_crashes() {
        let body = b"{\"a\": 1, \"b\": 2}";
        let p = fresh("p5.json", body);
        let mut d = open(&p);
        fmt(&mut d, "{\n  \"a\": 1,\n  \"b\": 2\n}");
        set(&mut d, 0, "5");
        let r = d.commit_in_place();
        eprintln!(
            "P5 inplace {:?} pending {}",
            r.as_ref().map(|s| s.written),
            d.src.map.pending()
        );
        set(&mut d, 1, "6");
        let mut d = crash(d, &p);
        set(&mut d, 0, "7");
        let r = d.commit_in_place();
        eprintln!("P5 inplace2 {:?}", r.as_ref().map(|s| s.written));
        let mut d = crash(d, &p);
        set(&mut d, 1, "8");
        let d = crash(d, &p);
        drop(d);
    }

    /// Version: text edits stay below 7; a resumed older sidecar gets upgraded by name_spill.
    #[test]
    fn p6_versions() {
        let body = b"{\"a\": 1, \"b\": 2}";
        let p = fresh("p6.json", body);
        let mut d = open(&p);
        d.commit_text(0, 0, b" ", Group::New).unwrap();
        set(&mut d, 0, "3");
        let _ = d.flush_sidecar();
        assert!(version(&p) < 7, "{}", version(&p));
        fmt(&mut d, "{\n  \"a\": 3,\n  \"b\": 2\n}");
        set(&mut d, 1, "4");
        let _ = d.flush_sidecar();
        eprintln!("P6 after spill + value in one writer: v{}", version(&p));
        let mut d = crash(d, &p);
        set(&mut d, 0, "5");
        let _ = d.flush_sidecar();
        eprintln!(
            "P6 resumed + value: v{} touches {:?}",
            version(&p),
            d.src.map.applied().last().map(|t| t.touches_spill())
        );
        for r in &sidecar::read(&sidecar::beside(&p))
            .unwrap()
            .unwrap()
            .records
        {
            let s = format!("{r:?}");
            eprintln!("P6 rec {}", &s[..s.len().min(90)]);
        }
        let d = crash(d, &p);
        drop(d);
    }

    /// Two windows/paths: reopen through a differently spelled path, then format again.
    #[test]
    fn p7_reopen_other_spelling_then_format() {
        let body = b"{\"a\": 1, \"b\": 2}";
        let p = fresh("p7.json", body);
        let mut d = open(&p);
        fmt(&mut d, "{\n  \"a\": 1,\n  \"b\": 2\n}");
        set(&mut d, 0, "5");
        let _ = d.flush_sidecar();
        drop(d);
        let q = PathBuf::from(p.to_string_lossy().to_uppercase());
        let mut d = open(&q);
        assert!(conflict(&d).is_none(), "{:?}", conflict(&d));
        let l = d.src.len();
        let r = d.spill_appender().map(|_| ());
        eprintln!("P7 appender via other spelling: {r:?} len {l}");
        drop(d);
    }

    #[test]
    fn p5b_inplace_all_written_spill_lifecycle() {
        let body = b"{\"a\": 1, \"b\": 2}";
        let p = fresh("p5b.json", body);
        let mut d = open(&p);
        fmt(&mut d, "{\n  \"a\": 1,\n  \"b\": 2\n}");
        set(&mut d, 0, "5");
        d.commit_in_place().unwrap();
        eprintln!(
            "P5B pending {} sidecar {} spill {}",
            d.src.map.pending(),
            sidecar::beside(&p).exists(),
            spill(&p).exists()
        );
        drop(d);
        eprintln!(
            "P5B closed: sidecar {} spill {}",
            sidecar::beside(&p).exists(),
            spill(&p).exists()
        );
    }

    fn lcg(s: &mut u64) -> usize {
        *s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (*s >> 33) as usize
    }

    /// Strict fuzz: spill-heavy, no tolerance for unjournalable, spill file present whenever a
    /// sidecar refers to it.
    #[test]
    fn p8_fuzz_strict() {
        let n: u64 = std::env::var("QA_N")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(300);
        let seed0: u64 = std::env::var("QA_SEED")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(7);
        let mut fails = Vec::new();
        for case in 0..n {
            let mut s = seed0.wrapping_add(case).wrapping_mul(0x9E3779B97F4A7C15) | 1;
            let body = "{\"a\": \"u\", \"b\": [1, 2, 3], \"c\": \"xy\"}";
            let p = fresh(&format!("p8-{seed0}-{case}.json"), body.as_bytes());
            let mut d = open(&p);
            let mut log: Vec<String> = Vec::new();
            let mut err = None;
            for _ in 0..(4 + lcg(&mut s) % 24) {
                let k = lcg(&mut s) % 13;
                let r: Result<(), String> = match k {
                    0 => {
                        let l = d.src.len();
                        let at = lcg(&mut s) as u64 % (l + 1);
                        log.push(format!("text({at})"));
                        d.commit_text(at, 0, b" ", Group::New).map(|_| ())
                    }
                    1..=3 => {
                        let path = match lcg(&mut s) % 3 {
                            0 => vec![0, 0],
                            1 => vec![0, 1, (lcg(&mut s) % 3) as u64],
                            _ => vec![0, 2],
                        };
                        let v =
                            ["\"u\"", "9", "\"longer-text\"", "[1, {\"z\": 2}]"][lcg(&mut s) % 4];
                        log.push(format!("value({path:?},{v})"));
                        d.commit(&Op::Replace {
                            path,
                            value: v.into(),
                        })
                        .map(|_| ())
                    }
                    4 | 5 => {
                        log.push("undo".into());
                        d.undo_edit();
                        Ok(())
                    }
                    6 if lcg(&mut s).is_multiple_of(2) => {
                        log.push("batch".into());
                        d.commit_batch(
                            &[
                                Op::Replace {
                                    path: vec![0, 1, 0],
                                    value: "5".into(),
                                },
                                Op::Replace {
                                    path: vec![0, 1, 2],
                                    value: "66".into(),
                                },
                                Op::Replace {
                                    path: vec![0, 0],
                                    value: "\"bb\"".into(),
                                },
                            ],
                            "batch",
                        )
                        .map(|_| ())
                    }
                    6 => {
                        log.push("redo".into());
                        d.redo_edit();
                        Ok(())
                    }
                    7 | 8 => {
                        let txt = all(&d);
                        let v = match lcg(&mut s) % 3 {
                            0 => format!("{txt}\n"),
                            1 => txt.replace(", ", ",\n "),
                            _ => format!(" {txt}"),
                        };
                        log.push("spill".into());
                        let l = d.src.len();
                        match d.spill_appender() {
                            Ok(mut a) => {
                                a.write(v.as_bytes()).unwrap();
                                let span = a.finish();
                                d.commit_spill(0, l, &span).map(|_| ())
                            }
                            Err(e) => Err(e),
                        }
                    }
                    9 => {
                        if d.commit_blocker().is_none() {
                            log.push("inplace".into());
                            d.commit_in_place().map(|_| ())
                        } else {
                            Ok(())
                        }
                    }
                    _ => {
                        log.push("CRASH".into());
                        let want = all(&d);
                        let unj = d.edit.unjournalable;
                        let dirty = is_dirty(&d);
                        let side = sidecar::beside(&p).exists();
                        let _ = d.flush_sidecar();
                        drop(d);
                        let sp = spill(&p).exists();
                        let side2 = sidecar::beside(&p).exists();
                        d = open(&p);
                        let got = all(&d);
                        if conflict(&d).is_some() || got != want || unj {
                            err = Some(format!(
                                "restored {got:?} want {want:?} dirty {dirty} side {side} spill-after-close {sp} unj {unj} conflict {:?}",
                                conflict(&d)
                            ));
                            break;
                        }
                        if side2 && !sp && d.src.map.has_spill_pieces() {
                            err = Some("sidecar without spill".into());
                            break;
                        }
                        if dirty && !side {
                            err = Some("dirty without sidecar".into());
                            break;
                        }
                        if !log.iter().any(|l| l == "inplace") {
                            let mut k = 0;
                            while d.undo_edit().is_some() {
                                k += 1;
                            }
                            let file =
                                String::from_utf8_lossy(&std::fs::read(&p).unwrap()).into_owned();
                            let u = all(&d);
                            for _ in 0..k {
                                d.redo_edit();
                            }
                            let r = all(&d);
                            if u != file || r != want {
                                err = Some(format!(
                                    "undo all {u:?} file {file:?} redo all {r:?} want {want:?}"
                                ));
                                break;
                            }
                        }
                        Ok(())
                    }
                };
                if let Err(e) = r {
                    log.push(format!("  err {e}"));
                }
            }
            drop(d);
            let _ = std::fs::remove_file(sidecar::beside(&p));
            let _ = std::fs::remove_file(spill(&p));
            if let Some(e) = err {
                eprintln!("P8 FAIL case {case}: {e}\n  {}", log.join("\n  "));
                fails.push(case);
            }
        }
        assert!(fails.is_empty(), "{} of {n} failed: {fails:?}", fails.len());
    }

    #[test]
    fn p5c_inplace_format_only_spill_lifecycle() {
        let body = b"{\"a\": 1, \"b\": 2}";
        let p = fresh("p5c.json", body);
        let mut d = open(&p);
        fmt(&mut d, "{\n  \"a\": 1,\n  \"b\": 2\n}");
        let r = d.commit_in_place();
        eprintln!(
            "P5C inplace {:?} pending {} sidecar {} spill {}",
            r.map(|s| s.written),
            d.src.map.pending(),
            sidecar::beside(&p).exists(),
            spill(&p).exists()
        );
        drop(d);
        let sp = spill(&p).exists();
        eprintln!(
            "P5C closed: sidecar {} spill {}",
            sidecar::beside(&p).exists(),
            sp
        );
        assert!(
            !sp,
            "orphan spill file after in-place commit left nothing pending"
        );
    }

    /// In-place commit leaving a grown spilled section pending (snapshot with Spill pieces).
    #[test]
    fn p9_inplace_leaves_spilled_section() {
        let mut body = String::from("{\"a\": 1, \"b\": 2, \"pad\": \"");
        body.push_str(&"x".repeat(5000));
        body.push_str("\"}");
        let p = fresh("p9.json", body.as_bytes());
        let mut d = open(&p);
        let at = body.find('1').unwrap() as u64;
        let big = format!("[{}1]", "1,".repeat(40000));
        let mut a = d.spill_appender().unwrap();
        a.write(big.as_bytes()).unwrap();
        let span = a.finish();
        d.commit_spill(at, 1, &span).unwrap();
        set(&mut d, 1, "3");
        let r = d.commit_in_place();
        eprintln!(
            "P9 inplace {:?} pending {} spill pieces {} sidecar {}",
            r.as_ref().map(|s| (s.written, s.remaining.len())),
            d.src.map.pending(),
            d.src.map.has_spill_pieces(),
            sidecar::beside(&p).exists()
        );
        if let Some(l) = sidecar::read(&sidecar::beside(&p)).ok().flatten() {
            eprintln!("P9 v{} records {}", l.version, l.records.len());
            for r in &l.records {
                let s = format!("{r:?}");
                eprintln!("P9 rec {}", &s[..s.len().min(100)]);
            }
        }
        let mut d = crash(d, &p);
        set(&mut d, 0, "[7]");
        let mut d = crash(d, &p);
        d.commit_text(0, 0, b" ", Group::New).unwrap();
        let d = crash(d, &p);
        drop(d);
    }

    #[test]
    fn p9b_inplace_then_undo_redo_crash() {
        for variant in 0..4 {
            let mut body = String::from("{\"a\": 1, \"b\": 2, \"pad\": \"");
            body.push_str(&"x".repeat(5000));
            body.push_str("\"}");
            let p = fresh(&format!("p9b-{variant}.json"), body.as_bytes());
            let mut d = open(&p);
            let at = body.find('1').unwrap() as u64;
            let big = format!("[{}1]", "1,".repeat(40000));
            let mut a = d.spill_appender().unwrap();
            a.write(big.as_bytes()).unwrap();
            let span = a.finish();
            d.commit_spill(at, 1, &span).unwrap();
            set(&mut d, 1, "3");
            d.commit_in_place().unwrap();
            let u1 = d.undo_edit();
            if variant >= 1 {
                d.undo_edit();
            }
            if variant >= 2 {
                d.redo_edit();
            }
            if variant >= 3 {
                d.redo_edit();
                set(&mut d, 1, "4");
            }
            eprintln!(
                "P9B {variant}: undo {u1:?} pending {} sidecar {}",
                d.src.map.pending(),
                sidecar::beside(&p).exists()
            );
            let mut d = crash(d, &p);
            set(&mut d, 1, "5");
            let d = crash(d, &p);
            drop(d);
        }
    }

    /// A transient read failure of an intact spill file during the replay: the spill file must
    /// not be deleted (the sidecar is kept and would replay fine later).
    #[test]
    fn p10_transient_spill_read_error_deletes_spill() {
        let body = b"{\"a\": 1, \"b\": 2}";
        let p = fresh("p10.json", body);
        let mut d = open(&p);
        fmt(&mut d, "{\n  \"a\": 1,\n  \"b\": 2\n}");
        set(&mut d, 0, "5");
        while d.undo_edit().is_some() {}
        while d.redo_edit().is_some() {}
        let want = all(&d);
        let _ = d.flush_sidecar();
        drop(d);
        let lk = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(spill(&p))
            .unwrap();
        lk.lock().unwrap();
        let d = open(&p);
        eprintln!(
            "P10 while locked: got {:?} conflict {:?}",
            all(&d),
            conflict(&d)
        );
        drop(d);
        lk.unlock().unwrap();
        drop(lk);
        let exists = spill(&p).exists();
        eprintln!(
            "P10 after: sidecar {} spill {}",
            sidecar::beside(&p).exists(),
            exists
        );
        let d = open(&p);
        eprintln!(
            "P10 reopen later: got {:?} conflict {:?}",
            all(&d),
            conflict(&d)
        );
        assert!(
            exists,
            "intact spill file deleted after a transient read error"
        );
        assert_eq!(all(&d), want);
    }
    /// A transient read failure of an intact spill file during the replay: the spill file must
    /// not be deleted (the sidecar is kept and would replay fine later).
    #[test]
    fn p10b_format_only_transient() {
        let body = b"{\"a\": 1, \"b\": 2}";
        let p = fresh("p10b.json", body);
        let mut d = open(&p);
        fmt(&mut d, "{\n  \"a\": 1,\n  \"b\": 2\n}");
        let want = all(&d);
        let _ = d.flush_sidecar();
        drop(d);
        let lk = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(spill(&p))
            .unwrap();
        lk.lock().unwrap();
        let d = open(&p);
        eprintln!(
            "P10 while locked: got {:?} conflict {:?}",
            all(&d),
            conflict(&d)
        );
        drop(d);
        lk.unlock().unwrap();
        drop(lk);
        let exists = spill(&p).exists();
        eprintln!(
            "P10 after: sidecar {} spill {}",
            sidecar::beside(&p).exists(),
            exists
        );
        let d = open(&p);
        eprintln!(
            "P10 reopen later: got {:?} conflict {:?}",
            all(&d),
            conflict(&d)
        );
        assert!(
            exists,
            "intact spill file deleted after a transient read error"
        );
        assert_eq!(all(&d), want);
    }
}
