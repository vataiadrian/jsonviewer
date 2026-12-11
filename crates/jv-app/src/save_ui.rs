//! Saving (Ctrl+S) on a background thread, its progress in the status bar, and the
//! "Save changes?" prompt before an action that would drop unsaved changes (close, open another
//! file, F5, drag and drop).
//!
//! The save engine itself lives in `jv_core::edit::save`; [`engine`] mirrors its API so the UI
//! can be built and tested before it lands.

use crate::restore::Snapshot;
use crate::util::human_bytes;
use eframe::egui::{self, Key, Modifiers, RichText};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Stand-in for `jv_core::edit::save` with the same types and functions.
///
/// TODO(v0.5 integration): replace this module with `pub use jv_core::edit::save as engine;`
/// once the save engine is merged. The stub always takes the full-copy route: the logical
/// document is written to a scratch file beside the original, which replaces it at the end
/// (cancellable until that rename). It is byte-exact, but slower than the in-place tail rewrite
/// and needs the file's size in free space.
#[allow(dead_code)]
pub mod engine {
    use jv_core::edit::Piece;
    use jv_core::edit::reader::PieceReader;
    use std::io::{Read, Write};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    pub struct SaveInput {
        pub path: PathBuf,
        pub base_len: u64,
        pub pieces: Vec<Piece>,
        pub add: Arc<[u8]>,
        /// Old-file ranges the undo history still needs after the save.
        pub preserve: Vec<(u64, u64)>,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum SaveRoute {
        InPlace,
        TailRewrite { from: u64 },
        CloneRewrite { from: u64 },
        FullCopy,
    }

    #[derive(Clone, Copy, Debug)]
    pub struct SavePlan {
        pub route: SaveRoute,
        pub bytes_written: u64,
        pub extra_space: u64,
        /// The undo history from before this save would need over 1 GiB: it is dropped, and
        /// the user is asked first.
        pub undo_dropped: bool,
    }

    #[derive(Clone, Copy, Debug, Default)]
    pub struct Progress {
        pub done: u64,
        pub total: u64,
        /// Cancel still possible: the original file has not been touched yet.
        pub cancellable: bool,
    }

    /// Bytes the undo history keeps after the save (opaque to the app).
    pub struct UndoStash;

    pub struct SaveOutcome {
        pub new_len: u64,
        pub undo_stash: Option<UndoStash>,
    }

    #[derive(Debug)]
    pub enum SaveError {
        Cancelled,
        NoSpace {
            need: u64,
            free: u64,
        },
        Io {
            err: std::io::Error,
            original_intact: bool,
        },
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Recovered {
        Nothing,
        RolledForward,
        Discarded,
    }

    pub fn plan(input: &SaveInput, prefer_atomic: bool) -> Result<SavePlan, SaveError> {
        let _ = prefer_atomic;
        let total: u64 = input.pieces.iter().map(|p| p.len).sum();
        Ok(SavePlan {
            route: SaveRoute::FullCopy,
            bytes_written: total,
            extra_space: total,
            undo_dropped: false,
        })
    }

    pub fn execute(
        input: &SaveInput,
        plan: &SavePlan,
        progress: &dyn Fn(Progress),
        cancel: &AtomicBool,
    ) -> Result<SaveOutcome, SaveError> {
        let intact = |err| SaveError::Io {
            err,
            original_intact: true,
        };
        let total = plan.bytes_written;
        let file = std::fs::File::open(&input.path).map_err(intact)?;
        let mut reader =
            PieceReader::from_parts(file, input.pieces.clone(), input.add.as_ref().to_vec());
        let (tmp, out) = jv_core::edit::target::create_scratch(&input.path).map_err(intact)?;
        let res = (|| {
            let mut w = std::io::BufWriter::with_capacity(4 << 20, out);
            let mut buf = vec![0u8; 4 << 20];
            let mut done = 0u64;
            progress(Progress {
                done,
                total,
                cancellable: true,
            });
            loop {
                if cancel.load(Ordering::Relaxed) {
                    return Err(SaveError::Cancelled);
                }
                let n = reader.read(&mut buf).map_err(intact)?;
                if n == 0 {
                    break;
                }
                w.write_all(buf.get(..n).unwrap_or(&[])).map_err(intact)?;
                done += n as u64;
                progress(Progress {
                    done,
                    total,
                    cancellable: true,
                });
            }
            let f = w.into_inner().map_err(|e| intact(e.into_error()))?;
            f.sync_all().map_err(intact)?;
            drop(f);
            // The base file's handle closes before the rename replaces it.
            drop(reader);
            if cancel.load(Ordering::Relaxed) {
                return Err(SaveError::Cancelled);
            }
            std::fs::rename(&tmp, &input.path).map_err(intact)?;
            Ok(SaveOutcome {
                new_len: done,
                undo_stash: None,
            })
        })();
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        res
    }

    /// Called before the file is opened (mapped): finishes or rolls back a save that was
    /// interrupted (power loss, crash) while it rewrote the file in place.
    pub fn recover(path: &Path) -> Result<Recovered, SaveError> {
        let _ = path;
        Ok(Recovered::Nothing)
    }
}

use engine::{Progress, SaveError, SaveInput, SaveOutcome, SavePlan};

/// What to do once the unsaved changes are saved or dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum After {
    Nothing,
    Close,
    Open(PathBuf),
    Reload,
}

/// The answer to "Save changes to X?".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    Save,
    DontSave,
    Cancel,
}

/// A save running on a background thread. The document is closed meanwhile (its mapping and
/// lock would stand in the engine's way); it is reopened when the save ends.
pub struct SaveJob {
    pub path: PathBuf,
    pub total: u64,
    pub done: Arc<AtomicU64>,
    pub cancellable: Arc<AtomicBool>,
    pub cancel: Arc<AtomicBool>,
    rx: std::sync::mpsc::Receiver<Result<SaveOutcome, SaveError>>,
    pub started: Instant,
    /// Runs after a successful save (a close or open that asked first).
    pub after: After,
    /// The view to restore when the file is reopened.
    pub snap: Option<Snapshot>,
    /// The crash-recovery sidecar: deleted once the file holds the changes.
    pub sidecar: Option<PathBuf>,
}

impl SaveJob {
    /// Starts `engine::execute` on its own thread.
    pub fn spawn(
        input: SaveInput,
        plan: SavePlan,
        after: After,
        snap: Option<Snapshot>,
        sidecar: Option<PathBuf>,
        ctx: egui::Context,
    ) -> Result<Self, String> {
        let path = input.path.clone();
        let total = plan.bytes_written;
        Self::spawn_with(
            path,
            total,
            after,
            snap,
            sidecar,
            ctx,
            move |progress, cancel| engine::execute(&input, &plan, progress, cancel),
        )
    }

    /// [`Self::spawn`] with the work given as a closure (tests drive the progress by hand).
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_with(
        path: PathBuf,
        total: u64,
        after: After,
        snap: Option<Snapshot>,
        sidecar: Option<PathBuf>,
        ctx: egui::Context,
        work: impl FnOnce(&dyn Fn(Progress), &AtomicBool) -> Result<SaveOutcome, SaveError>
        + Send
        + 'static,
    ) -> Result<Self, String> {
        let done = Arc::new(AtomicU64::new(0));
        let cancellable = Arc::new(AtomicBool::new(true));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let (done2, cancellable2, cancel2) = (
            Arc::clone(&done),
            Arc::clone(&cancellable),
            Arc::clone(&cancel),
        );
        let started = Instant::now();
        std::thread::Builder::new()
            .name("jv-save".into())
            .spawn(move || {
                // Milliseconds since the start at the last repaint request.
                let last = AtomicU64::new(0);
                let progress = |p: Progress| {
                    done2.store(p.done, Ordering::Relaxed);
                    cancellable2.store(p.cancellable, Ordering::Relaxed);
                    let ms = started.elapsed().as_millis() as u64;
                    if ms.saturating_sub(last.load(Ordering::Relaxed)) >= 100 {
                        last.store(ms, Ordering::Relaxed);
                        ctx.request_repaint();
                    }
                };
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    work(&progress, &cancel2)
                }));
                let r = r.unwrap_or_else(|_| {
                    Err(SaveError::Io {
                        err: std::io::Error::other("the save thread panicked"),
                        original_intact: false,
                    })
                });
                let _ = tx.send(r);
                ctx.request_repaint();
            })
            .map_err(|e| format!("cannot start the save: {e}"))?;
        Ok(Self {
            path,
            total,
            done,
            cancellable,
            cancel,
            rx,
            started,
            after,
            snap,
            sidecar,
        })
    }

    /// The result, once the thread is done.
    pub fn try_take(&self) -> Option<Result<SaveOutcome, SaveError>> {
        match self.rx.try_recv() {
            Ok(r) => Some(r),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err(SaveError::Io {
                err: std::io::Error::other("the save thread ended without a result"),
                original_intact: false,
            })),
        }
    }

    pub fn name(&self) -> String {
        file_name(&self.path)
    }

    /// "Saving 45% · 120 MB/s · 3 s left".
    pub fn progress_text(&self) -> String {
        progress_text(
            self.done.load(Ordering::Relaxed),
            self.total,
            self.started.elapsed(),
        )
    }

    pub fn fraction(&self) -> f32 {
        self.done.load(Ordering::Relaxed) as f32 / self.total.max(1) as f32
    }
}

/// The file name of `path`, or the whole path if it has none.
pub fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// "Saving 45% · 120 MB/s · 3 s left"; the rate and the time left only once they mean something.
pub fn progress_text(done: u64, total: u64, elapsed: Duration) -> String {
    let pct = done as f64 * 100.0 / total.max(1) as f64;
    let secs = elapsed.as_secs_f64();
    let mut s = format!("Saving {pct:.0}%");
    if secs >= 0.25 && done > 0 {
        let rate = done as f64 / secs;
        s.push_str(&format!(" · {:.0} MB/s", rate / 1e6));
        let left = total.saturating_sub(done) as f64 / rate;
        s.push_str(&format!(" · {} left", crate::finalize::secs(left)));
    }
    s
}

/// The message for a failed save; `None` for a cancel (not an error).
pub fn describe_error(e: &SaveError) -> Option<String> {
    match e {
        SaveError::Cancelled => None,
        SaveError::NoSpace { need, free } => Some(format!(
            "Not enough free space: saving needs {} more, {} is free. The file on disk is \
             unchanged and your changes are kept. Free up space, or use \"Save as…\" to write \
             to another drive.",
            human_bytes(*need),
            human_bytes(*free)
        )),
        SaveError::Io {
            err,
            original_intact: true,
        } => Some(format!(
            "Saving failed: {err}. The file on disk is unchanged and your changes are kept."
        )),
        SaveError::Io {
            err,
            original_intact: false,
        } => Some(format!(
            "Saving failed while the file was being rewritten: {err}. It was repaired from the \
             save journal when it was reopened; check its content before you continue."
        )),
    }
}

/// "Save changes to X?" — Save / Don't save / Cancel. Esc cancels. `None` while open.
pub fn show_prompt(ctx: &egui::Context, name: &str) -> Option<Choice> {
    let mut choice = None;
    egui::Window::new("Unsaved changes")
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            ui.label(RichText::new(format!("Save changes to {name}?")).strong());
            ui.label("Your changes are lost if you don't save them.");
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.button("Save").clicked() {
                    choice = Some(Choice::Save);
                }
                if ui.button("Don't save").clicked() {
                    choice = Some(Choice::DontSave);
                }
                if ui.button("Cancel").clicked() {
                    choice = Some(Choice::Cancel);
                }
            });
        });
    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
        choice = Some(Choice::Cancel);
    }
    choice
}

/// Asked before a save that drops the undo history (> 1 GiB to keep). `Some(true)`: save.
pub fn show_undo_warning(ctx: &egui::Context) -> Option<bool> {
    let mut go = None;
    egui::Window::new("Save and drop the undo history?")
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            ui.label(
                "Undoing the changes made before this save would need more than 1 GiB of the \
                 file's old content to be kept aside. Saving drops that undo history: after the \
                 save, Ctrl+Z cannot go back past it.",
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.button("Save anyway").clicked() {
                    go = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    go = Some(false);
                }
            });
        });
    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
        go = Some(false);
    }
    go
}

/// A failed save, until "OK". `true`: dismissed.
pub fn show_error(ctx: &egui::Context, msg: &str) -> bool {
    let mut ok = false;
    egui::Window::new("Save failed")
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            ui.set_max_width(460.0);
            ui.colored_label(ui.visuals().error_fg_color, msg);
            ui.add_space(4.0);
            ok = ui.button("OK").clicked();
        });
    ok || ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
}

/// "5 min ago": how long ago `t` was, for the restore bar.
pub fn ago(t: std::time::SystemTime) -> String {
    let s = t.elapsed().map_or(0, |d| d.as_secs());
    match s {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", s / 60),
        3600..86_400 => format!("{} h ago", s / 3600),
        _ => {
            let d = s / 86_400;
            format!("{d} {} ago", if d == 1 { "day" } else { "days" })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_reads_like_a_status_line() {
        assert_eq!(
            progress_text(0, 1000, Duration::from_millis(10)),
            "Saving 0%"
        );
        let s = progress_text(50_000_000, 100_000_000, Duration::from_secs(1));
        assert!(s.starts_with("Saving 50% · 50 MB/s · "), "{s}");
        assert!(s.ends_with(" left"), "{s}");
    }

    #[test]
    fn ago_rounds_down() {
        let now = std::time::SystemTime::now();
        assert_eq!(ago(now), "just now");
        assert_eq!(ago(now - Duration::from_secs(300)), "5 min ago");
        assert_eq!(ago(now - Duration::from_secs(86_400)), "1 day ago");
    }

    #[test]
    fn a_cancel_is_not_an_error_and_errors_say_whether_the_file_is_intact() {
        assert!(describe_error(&SaveError::Cancelled).is_none());
        let m = describe_error(&SaveError::Io {
            err: std::io::Error::other("disk gone"),
            original_intact: true,
        })
        .unwrap();
        assert!(m.contains("unchanged"), "{m}");
        let m = describe_error(&SaveError::NoSpace { need: 10, free: 1 }).unwrap();
        assert!(m.contains("free space"), "{m}");
    }

    /// The stub engine writes the logical bytes exactly and leaves no scratch file behind;
    /// a cancel leaves the original untouched.
    #[test]
    fn the_stub_engine_saves_byte_exact_and_cancels_cleanly() {
        use jv_core::edit::{Buf, Piece};
        let dir = std::env::temp_dir().join(format!("jv-save-ui-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("s.json");
        std::fs::write(&p, b"[1,2,3]").unwrap();
        let input = SaveInput {
            path: p.clone(),
            base_len: 7,
            pieces: vec![
                Piece {
                    buf: Buf::Orig,
                    start: 0,
                    len: 3,
                },
                Piece {
                    buf: Buf::Add,
                    start: 0,
                    len: 4,
                },
                Piece {
                    buf: Buf::Orig,
                    start: 3,
                    len: 4,
                },
            ],
            add: Arc::from(&b"42, "[..]),
            preserve: Vec::new(),
        };
        let plan = engine::plan(&input, false).unwrap();
        let cancel = AtomicBool::new(true);
        let r = engine::execute(&input, &plan, &|_| {}, &cancel);
        assert!(matches!(r, Err(SaveError::Cancelled)));
        assert_eq!(std::fs::read(&p).unwrap(), b"[1,2,3]");
        let cancel = AtomicBool::new(false);
        let out = engine::execute(&input, &plan, &|_| {}, &cancel).unwrap();
        assert_eq!(out.new_len, 11);
        assert_eq!(std::fs::read(&p).unwrap(), b"[1,42, 2,3]");
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }
}
