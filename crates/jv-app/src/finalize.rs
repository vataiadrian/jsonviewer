//! E3 in the UI: committing grown (class C) spans into the .json.
//!
//! - Fast path: if the volume supports block cloning (runtime probe), reflink splice — no prompt,
//!   no large write.
//! - Last resort (NTFS, minified file, large growth): tail shift, but ONLY after the confirmation
//!   dialog, which shows the tail size, the extra space, the write volume (`≈ 2 × (N − p)` when
//!   journaling is needed), the estimated time and the risks. Runs on a background thread with a
//!   progress dialog and close protection; if interrupted, the next open resumes it.

use crate::restore::Snapshot;
use crate::util::human_bytes;
use eframe::egui::{self, RichText};
use jv_core::edit::shift::{self, Drive, Resume, ShiftPlan, Step, Volume};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// The shift offer (nothing has happened yet) — or the resumption of an interrupted shift.
pub struct ShiftOffer {
    pub path: PathBuf,
    pub side: PathBuf,
    pub plan: ShiftPlan,
    pub add: Vec<u8>,
    pub vol: Volume,
    pub drive: Drive,
    /// Estimated time range (s).
    pub est: (f64, f64),
    pub free: Option<u64>,
    /// `Some`: resumption (with the last journaled step).
    pub resume: Option<Option<Step>>,
    /// Resuming, the interrupted step's journal copy is gone: Continue redoes it from the file
    /// as it is (that range may be damaged) — the dialog says so.
    pub journal_lost: bool,
    /// How many spans require it (for a new offer).
    pub spans: usize,
}

impl ShiftOffer {
    pub fn new(path: PathBuf, side: PathBuf, plan: ShiftPlan, add: Vec<u8>, spans: usize) -> Self {
        let vol = plan.volume();
        let drive = shift::drive_of(&path);
        let est = shift::estimate_secs(&vol, drive);
        let free = shift::free_space(&path);
        Self {
            path,
            side,
            plan,
            add,
            vol,
            drive,
            est,
            free,
            resume: None,
            journal_lost: false,
            spans,
        }
    }

    pub fn resuming(path: PathBuf, r: Resume) -> Self {
        let lost = r.journal_lost(&path);
        let last = if lost {
            // Only reachable through the dialog that explains it: the step is redone from the
            // file (no slot), the shift completes.
            r.last.map(|s| Step { slot: None, ..s })
        } else {
            r.last
        };
        let mut o = Self::new(path, r.sidecar, r.plan, r.add, 0);
        o.resume = Some(last);
        o.journal_lost = lost;
        o
    }

    /// The tail to shift: `N − p`.
    pub fn tail(&self) -> u64 {
        self.plan.old_len - self.plan.p
    }

    pub fn growth(&self) -> u64 {
        self.plan.new_len.saturating_sub(self.plan.old_len)
    }

    /// Extra disk space during the operation: the growth + the journal (deleted at the end).
    pub fn extra_space(&self) -> u64 {
        self.growth() + shift::journal_bytes(&self.plan)
    }
}

/// The confirmation dialog's decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OfferChoice {
    None,
    Start,
    Keep,
    SaveAs,
}

pub fn secs(s: f64) -> String {
    let s = s.max(0.0);
    if s < 1.0 {
        "< 1 s".into()
    } else if s < 90.0 {
        format!("{s:.0} s")
    } else if s < 5400.0 {
        format!("{:.0} min", s / 60.0)
    } else {
        format!("{:.1} h", s / 3600.0)
    }
}

fn row(ui: &mut egui::Ui, k: &str, v: impl Into<RichText>) {
    ui.label(k);
    ui.label(v.into());
    ui.end_row();
}

/// How strongly the file is locked during the shift differs by platform (`shift::open_exclusive`).
#[cfg(windows)]
const LOCK_WARNING: &str = "Meanwhile the .json is exclusively locked: no other program can read \
     or write it; its contents are temporarily inconsistent (invalid JSON) until the operation \
     completes.";
#[cfg(not(windows))]
const LOCK_WARNING: &str = "Meanwhile the .json has only an advisory lock (flock): it stops \
     programs that also use flock, but others can still read it — seeing temporarily inconsistent \
     (invalid JSON) content — or even write it. Leave the file alone until the operation completes.";
#[cfg(windows)]
const PROGRESS_NOTE: &str = "The .json is exclusively locked and inconsistent until the operation \
     ends. When done it reopens automatically and the view is preserved.";
#[cfg(not(windows))]
const PROGRESS_NOTE: &str = "The .json is inconsistent until the operation ends (advisory lock \
     only — don't open it elsewhere). When done it reopens automatically and the view is preserved.";

/// The confirmation dialog (modal, centered). When resuming, only "Continue" / "Not now" are
/// offered.
pub fn show_offer(ctx: &egui::Context, o: &ShiftOffer) -> OfferChoice {
    let mut choice = OfferChoice::None;
    let resume = o.resume.is_some();
    let title = if resume {
        "Interrupted tail shift — resume"
    } else {
        "Writing to the .json requires a tail shift"
    };
    egui::Window::new(title)
        .collapsible(false)
        .resizable(false)
        .max_width(620.0)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            let warn = ui.visuals().warn_fg_color;
            if o.journal_lost {
                let (t0, t1) = o
                    .resume
                    .flatten()
                    .map_or((0, 0), |s| (s.t0, s.t1));
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    format!(
                        "The tail shift of {} was interrupted earlier, and its journal ({}) has \
                         been deleted since. The original bytes of the interrupted step cannot be \
                         restored: Continue completes the shift and redoes that step from the file \
                         as it is now, so bytes {}–{} may be damaged; the rest of the file comes out \
                         intact. If you have a backup of the file, restoring it is the safer choice.",
                        o.path.display(),
                        shift::journal_path(&o.path).display(),
                        crate::util::group(t0),
                        crate::util::group(t1)
                    ),
                );
            } else if resume {
                ui.label(format!(
                    "The tail shift of {} was interrupted earlier (power loss, exit or error). The \
                     file's contents are now INCONSISTENT: it cannot be opened until the operation \
                     completes. It resumes from the journal (sidecar + .jvshift) where it left off — \
                     no data is lost.",
                    o.path.display()
                ));
            } else {
                ui.label(format!(
                    "{} grew longer with not enough whitespace nearby to borrow. The part of \
                     the .json after byte {} (the \"tail\") has to be shifted back by {}. \
                     Whatever could be written in place has already been written.",
                    crate::util::count(o.spans as u64, "section"),
                    crate::util::group(o.plan.p),
                    human_bytes(o.growth())
                ));
            }
            ui.add_space(6.0);
            egui::Grid::new("shift-facts")
                .num_columns(2)
                .spacing([16.0, 4.0])
                .show(ui, |ui| {
                    let n = o.plan.old_len.max(1);
                    row(
                        ui,
                        "Tail to shift (N − p):",
                        RichText::new(format!(
                            "{} ({:.0}% of the file)",
                            human_bytes(o.tail()),
                            o.tail() as f64 * 100.0 / n as f64
                        ))
                        .strong(),
                    );
                    row(
                        ui,
                        "File size:",
                        format!(
                            "{} → {} (+{})",
                            human_bytes(o.plan.old_len),
                            human_bytes(o.plan.new_len),
                            human_bytes(o.growth())
                        ),
                    );
                    let free = o
                        .free
                        .map_or(String::new(), |f| format!(" — free: {}", human_bytes(f)));
                    row(
                        ui,
                        "Extra disk space:",
                        format!(
                            "≤ {}{} — NO full file copy{free}",
                            human_bytes(o.extra_space()),
                            match shift::journal_bytes(&o.plan) {
                                0 => String::new(),
                                j => format!(
                                    " ({} growth + ≤ {} journal, deleted at the end)",
                                    human_bytes(o.growth()),
                                    human_bytes(j)
                                ),
                            }
                        ),
                    );
                    let w = o.vol.data + o.vol.journal;
                    // Δ < block: (almost) every block is journaled → ≈ 2 × (N − p).
                    let traffic = if o.vol.journal == 0 {
                        format!("≈ 1 × (N − p) = {}", human_bytes(w))
                    } else if o.vol.journal * 10 >= o.vol.data * 9 {
                        format!(
                            "≈ 2 × (N − p) = {} ({} data + {} journal)",
                            human_bytes(w),
                            human_bytes(o.vol.data),
                            human_bytes(o.vol.journal)
                        )
                    } else {
                        format!(
                            "{} (data) + {} (journal) = {}",
                            human_bytes(o.vol.data),
                            human_bytes(o.vol.journal),
                            human_bytes(w)
                        )
                    };
                    row(ui, "Write traffic:", RichText::new(traffic).strong());
                    row(ui, "Read:", human_bytes(o.vol.read));
                    row(
                        ui,
                        "Estimated time:",
                        RichText::new(format!(
                            "{} – {} ({}, based on ~{:.0} MB/s)",
                            secs(o.est.0),
                            secs(o.est.1),
                            o.drive.label(),
                            o.drive.mb_per_s()
                        ))
                        .strong(),
                    );
                });
            ui.add_space(4.0);
            if o.vol.journal > 0 {
                ui.label(
                    RichText::new(format!(
                        "Why double? The shift (Δ = {}) is smaller than a {} block, so each block's \
                         source and destination overlap: writing would overwrite data still to be \
                         read. Every such block is written to the journal (.jvshift) FIRST and only \
                         then to its place — so it can resume exactly even after an interruption.",
                        human_bytes(o.growth()),
                        human_bytes(o.plan.chunk)
                    )),
                );
            } else {
                ui.label(
                    RichText::new(
                        "The shift is at least one block, so block sources and destinations don't \
                         overlap: it can resume safely even without a journal.",
                    ),
                );
            }
            ui.add_space(6.0);
            ui.colored_label(warn, "Warning:");
            for w in [
                "Don't turn off the computer or let the battery run out during the operation. If \
                 it is interrupted anyway, it resumes from the journal on the next open.",
                LOCK_WARNING,
                "Closing the window during the operation requires confirmation; the back-to-front \
                 write is durable block by block.",
            ] {
                ui.label(RichText::new(format!("• {w}")).color(warn));
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if resume {
                    let label = if o.journal_lost {
                        "Continue without the journal"
                    } else {
                        "Continue"
                    };
                    if ui.button(RichText::new(label).strong()).clicked() {
                        choice = OfferChoice::Start;
                    }
                    if ui
                        .button("Not now")
                        .on_hover_text("The file won't open; you'll be asked again on the next open")
                        .clicked()
                    {
                        choice = OfferChoice::Keep;
                    }
                } else {
                    let room = o.free.is_none_or(|f| f >= o.extra_space());
                    if ui
                        .add_enabled(room, egui::Button::new(RichText::new("Start").strong()))
                        .on_hover_text("Start the tail shift on a background thread, with progress")
                        .on_disabled_hover_text("Not enough free space on the volume for the growth and the journal")
                        .clicked()
                    {
                        choice = OfferChoice::Start;
                    }
                    if ui
                        .button("Keep in sidecar")
                        .on_hover_text(
                            "The .json is left untouched; the longer values stay in the sidecar \
                             permanently (can be committed or exported any time)",
                        )
                        .clicked()
                    {
                        choice = OfferChoice::Keep;
                    }
                    if ui
                        .button("Save to new file…")
                        .on_hover_text(format!(
                            "The full modified content goes to a new file ({} written); the original .json is untouched",
                            human_bytes(o.plan.new_len)
                        ))
                        .clicked()
                    {
                        choice = OfferChoice::SaveAs;
                    }
                }
            });
        });
    if choice == OfferChoice::None
        && !resume
        && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
    {
        choice = OfferChoice::Keep;
    }
    choice
}

/// The running shift.
pub struct ShiftJob {
    pub path: PathBuf,
    pub total: u64,
    pub done: Arc<AtomicU64>,
    pub start_done: u64,
    pub rx: std::sync::mpsc::Receiver<Result<(), String>>,
    pub started: Instant,
    pub snap: Option<Snapshot>,
    pub est: (f64, f64),
    /// The user tried to close the window (confirmation is showing).
    pub close_asked: bool,
}

/// Starts on a background thread (panic-isolated). On success the sidecar and the journal are
/// deleted.
pub fn spawn(
    o: ShiftOffer,
    snap: Option<Snapshot>,
    ctx: egui::Context,
) -> Result<ShiftJob, String> {
    let total = o.plan.new_len - o.plan.p;
    let start_done = match o.resume {
        Some(Some(s)) => o.plan.new_len - s.t0,
        _ => 0,
    };
    let done = Arc::new(AtomicU64::new(start_done));
    let (tx, rx) = std::sync::mpsc::channel();
    let done2 = Arc::clone(&done);
    let est = o.est;
    let path = o.path.clone();
    std::thread::Builder::new()
        .name("jv-shift".into())
        .spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // A sharing violation caused by one of our own threads that is just shutting down
                // is waited out by
                // `shift::run`'s exclusive open itself (`retry_busy`) — nothing is written before
                // that.
                shift::run(&o.path, &o.side, &o.plan, &o.add, o.resume, &done2, None)
                    .and_then(|()| shift::finish(&o.path, &o.side))
            }));
            let r = match r {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(e.to_string()),
                Err(_) => Err("the tail-shift thread panicked".to_owned()),
            };
            let _ = tx.send(r);
            ctx.request_repaint();
        })
        .map_err(|e| e.to_string())?;
    Ok(ShiftJob {
        path,
        total,
        done,
        start_done,
        rx,
        started: Instant::now(),
        snap,
        est,
        close_asked: false,
    })
}

/// The progress dialog. `true`: the user closes the window anyway, after the confirmation.
pub fn show_progress(ctx: &egui::Context, job: &mut ShiftJob) -> bool {
    let n = job.done.load(Ordering::Relaxed);
    let frac = n as f64 / job.total.max(1) as f64;
    let secs_run = job.started.elapsed().as_secs_f64().max(0.001);
    let rate = n.saturating_sub(job.start_done) as f64 / secs_run;
    let left = if rate > 0.0 {
        job.total.saturating_sub(n) as f64 / rate
    } else {
        job.est.1
    };
    let mut force_close = false;
    egui::Window::new("Tail shift — don't turn off the computer")
        .collapsible(false)
        .resizable(false)
        .min_width(460.0)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            let warn = ui.visuals().warn_fg_color;
            ui.label(job.path.display().to_string());
            ui.add(
                egui::ProgressBar::new(frac as f32)
                    .desired_width(420.0)
                    .text(format!(
                        "{:.1}% · {:.0} MB/s · time left: ~{}",
                        frac * 100.0,
                        rate / 1e6,
                        secs(left)
                    )),
            );
            ui.label(format!(
                "{} / {} done (back to front, durable block by block)",
                human_bytes(n),
                human_bytes(job.total)
            ));
            ui.label(RichText::new(PROGRESS_NOTE));
            if job.close_asked {
                ui.add_space(6.0);
                ui.colored_label(
                    warn,
                    "Close? The operation would be interrupted now; the file stays inconsistent \
                     until the next open, when it can resume from the journal. Waiting for it to \
                     finish is recommended.",
                );
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("I'll wait").strong()).clicked() {
                        job.close_asked = false;
                    }
                    force_close = ui.button("Close anyway").clicked();
                });
            }
        });
    ctx.request_repaint_after(Duration::from_millis(250));
    force_close
}
