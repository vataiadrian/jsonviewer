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
use jv_core::edit::map::RowSplice;
use jv_core::edit::ops::{BatchOutcome, Op, Outcome, Planned};
use jv_core::edit::sidecar::{self, Fingerprint, Header, SidecarWriter};
use jv_core::index::Skeleton;
use jv_core::jq::edits;
use jv_core::nav::NodeRef;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Instant;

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
}

#[derive(Default)]
pub struct EditState {
    writer: Option<SidecarWriter>,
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
}

/// Summary of an in-place commit (E2).
#[derive(Clone, Debug, Default)]
pub struct CommitSummary {
    pub written: usize,
    pub bytes: u64,
    pub ms: f64,
    /// Spans left in the sidecar: (JSON Path, reason).
    pub remaining: Vec<(String, String)>,
}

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
        // On close the journal must be durable (also against power loss).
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
        let Ok(fp) = self.fingerprint() else { return };
        let loaded = match sidecar::read(&path) {
            Ok(Some(l)) => l,
            Ok(None) => {
                self.edit.conflict = Some(SidecarConflict {
                    path,
                    reason: "the sidecar header is corrupt or in an unknown format".into(),
                });
                return;
            }
            Err(e) => {
                self.edit.conflict = Some(SidecarConflict {
                    path,
                    reason: format!("the sidecar cannot be read: {e}"),
                });
                return;
            }
        };
        if loaded.header.base != fp || loaded.header.format != self.cfg.format {
            self.edit.conflict = Some(SidecarConflict {
                path,
                reason: "the .json has changed since the sidecar was created — the modifications \
                         cannot be applied to it safely"
                    .into(),
            });
            return;
        }
        let (n, err) = sidecar::replay(&mut self.src.map, &loaded.records);
        let torn = loaded.torn || err.is_some();
        if self.src.map.pending() == 0 {
            // Everything undone: nothing to keep.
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
                    reason: format!("the sidecar cannot be written: {e}"),
                });
                return;
            }
        }
        self.acquire_guard();
        self.edit.loaded = Some((self.src.map.pending(), torn));
        self.after_edit(&[]);
    }

    /// New sidecar with the current state (first commit, or a redo after everything was undone).
    fn open_session(&mut self) -> Result<(), String> {
        if self.edit.writer.is_some() {
            return Ok(());
        }
        let fp = self
            .fingerprint()
            .map_err(|e| format!("the base file cannot be read: {e}"))?;
        let header = Header {
            seq: 1,
            flags: 0,
            format: self.cfg.format,
            base: fp,
        };
        let w = sidecar::create_for(&self.path, &header)
            .map_err(|e| format!("the sidecar cannot be created: {e}"))?;
        self.edit.writer = Some(w);
        self.edit.header = Some(header);
        self.acquire_guard();
        Ok(())
    }

    /// Deletes the sidecar and releases the lock (no pending modifications left).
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
            return Err(format!("the sidecar cannot be written: {e}"));
        }
        self.after_edit(std::slice::from_ref(&out.rows));
        self.view.selected = Some(out.select.clone());
        Ok(out)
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
        let out = self.src.apply_planned(&self.cfg, planned)?;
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
            return Err(format!("the sidecar cannot be written: {e}"));
        }
        self.after_edit(&out.rows);
        Ok(out)
    }

    /// Undo. `Some(label)` if there was anything to undo.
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
        self.after_edit(&rows);
        Some(label)
    }

    /// Redo. `Some(label)` if there was anything to redo.
    pub fn redo_edit(&mut self) -> Option<String> {
        let fresh = self.edit.writer.is_none();
        let rows = self.src.redo()?;
        let t = self.src.map.applied().last().cloned()?;
        if fresh {
            // The sidecar was deleted when everything was undone: recreate it with this
            // transaction.
            if self.open_session().is_ok()
                && let Some(w) = self.edit.writer.as_mut()
            {
                let _ = w.log_txn(&self.src.map.add, &t);
            }
        } else if let Some(w) = self.edit.writer.as_mut() {
            let _ = w.log_redo(t.seq);
        }
        self.after_edit(&rows);
        Some(t.label)
    }

    /// Ctrl+S: makes the sidecar durable (`FlushFileBuffers`).
    pub fn flush_sidecar(&self) -> Result<bool, String> {
        match &self.edit.writer {
            Some(w) => w.sync().map(|()| true).map_err(|e| e.to_string()),
            None => Ok(false),
        }
    }

    /// "Discard sidecar": drops every uncommitted modification and releases the lock.
    /// On a conflict, sets the inapplicable sidecar aside as `.jvedit.bak`.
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
        self.after_edit(&[]);
        Ok(())
    }

    #[cfg(test)]
    pub fn mode_for_test(&self) -> jv_core::source::Mode {
        self.src.mode()
    }

    /// Why an in-place commit is not possible right now (`None`: go ahead).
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
    pub fn commit_in_place(&mut self) -> Result<CommitSummary, String> {
        if let Some(b) = self.commit_blocker() {
            return Err(b.into());
        }
        let header = self.edit.header.clone().ok_or("no active sidecar")?;
        // Human-readable locations of the remaining spans (in pre-commit coordinates).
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
        // New fingerprint of our own write: the change watcher compares against it (no "external
        // change").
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
        self.after_edit(&[]);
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

    /// Whether a value can be edited now (indexing doesn't block it, no unresolved conflict).
    pub fn edit_blocker(&self) -> Option<&'static str> {
        if self.edit.conflict.is_some() {
            return Some("the file's sidecar cannot be applied — decide about it first");
        }
        if self.content != jv_core::source::Content::Text {
            return Some("not a text file");
        }
        None
    }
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
            .ok_or("the sidecar header is corrupt")?;
        if l.header.base != fp {
            return Err(format!(
                "the .json has changed since the sidecar ({}) — cannot be applied",
                path.display()
            ));
        }
        if let (_, Some(e)) = sidecar::replay(&mut src.map, &l.records) {
            return Err(format!("the sidecar cannot be replayed: {e}"));
        }
    }
    let reader = src.reader(file).map_err(|e| e.to_string())?;
    if out == "-" {
        let stdout = std::io::stdout();
        let mut lock = stdout.lock();
        pipe_out(reader, &mut lock)
    } else {
        let target = std::path::Path::new(out);
        if std::fs::canonicalize(target).ok() == std::fs::canonicalize(file).ok() {
            return Err("you cannot export onto the original file".into());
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
            for value in ["\"s\"", "\"a string value much longer than the replaced object\""] {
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
        // Export (CLI path): exactly the logical content.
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
}
