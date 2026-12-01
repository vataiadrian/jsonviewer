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
            spans,
        }
    }

    pub fn resuming(path: PathBuf, r: Resume) -> Self {
        let mut o = Self::new(path, r.sidecar, r.plan, r.add, 0);
        o.resume = Some(r.last);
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
        format!("{:.0} perc", s / 60.0)
    } else {
        format!("{:.1} óra", s / 3600.0)
    }
}

fn row(ui: &mut egui::Ui, k: &str, v: impl Into<RichText>) {
    ui.label(k);
    ui.label(v.into());
    ui.end_row();
}

/// The confirmation dialog (modal, centered). When resuming, only „Folytatás” ("Continue") /
/// „Most nem” ("Not now") are offered.
pub fn show_offer(ctx: &egui::Context, o: &ShiftOffer) -> OfferChoice {
    let mut choice = OfferChoice::None;
    let resume = o.resume.is_some();
    let title = if resume {
        "Megszakadt farok-eltolás — folytatás"
    } else {
        "A .json-ba írás farok-eltolást igényel"
    };
    egui::Window::new(title)
        .collapsible(false)
        .resizable(false)
        .max_width(620.0)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            let warn = ui.visuals().warn_fg_color;
            if resume {
                ui.label(format!(
                    "{} farok-eltolása korábban megszakadt (áramszünet, kilépés vagy hiba). A fájl \
                     belseje most INKONZISZTENS: amíg a művelet be nem fejeződik, nem nyitható meg. \
                     A naplóból (sidecar + .jvshift) ott folytatódik, ahol abbamaradt — adat nem vész el.",
                    o.path.display()
                ));
            } else {
                ui.label(format!(
                    "{} szakasz hosszabb lett, és mellette nincs elég ellopható whitespace. A .json \
                     {}. bájtja utáni részt (a „farkat”) {}-tal hátrébb kell tolni. Ami helyben \
                     írható volt, már beíródott.",
                    o.spans,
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
                        "Eltolandó farok (N − p):",
                        RichText::new(format!(
                            "{} (a fájl {:.0} %-a)",
                            human_bytes(o.tail()),
                            o.tail() as f64 * 100.0 / n as f64
                        ))
                        .strong(),
                    );
                    row(
                        ui,
                        "Fájlméret:",
                        format!(
                            "{} → {} (+{})",
                            human_bytes(o.plan.old_len),
                            human_bytes(o.plan.new_len),
                            human_bytes(o.growth())
                        ),
                    );
                    let free = o
                        .free
                        .map_or(String::new(), |f| format!(" — szabad: {}", human_bytes(f)));
                    row(
                        ui,
                        "Többlet lemezhely:",
                        format!(
                            "≤ {}{} — NINCS teljes fájlmásolat{free}",
                            human_bytes(o.extra_space()),
                            match shift::journal_bytes(&o.plan) {
                                0 => String::new(),
                                j => format!(
                                    " ({} növekedés + ≤ {} napló, ami a végén törlődik)",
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
                            "≈ 2 × (N − p) = {} ({} adat + {} napló)",
                            human_bytes(w),
                            human_bytes(o.vol.data),
                            human_bytes(o.vol.journal)
                        )
                    } else {
                        format!(
                            "{} (adat) + {} (napló) = {}",
                            human_bytes(o.vol.data),
                            human_bytes(o.vol.journal),
                            human_bytes(w)
                        )
                    };
                    row(ui, "Írási forgalom:", RichText::new(traffic).strong());
                    row(ui, "Olvasás:", human_bytes(o.vol.read));
                    row(
                        ui,
                        "Becsült idő:",
                        RichText::new(format!(
                            "{} – {} ({}, ~{:.0} MB/s alapján)",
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
                        "Miért kétszeres? Az eltolás (Δ = {}) kisebb, mint egy {}-os blokk, ezért a \
                         blokk forrása és célja átfed: írás közben felülírnánk, amit még olvasni kell. \
                         Minden ilyen blokk ELŐBB a naplóba (.jvshift) íródik, és csak utána a helyére — \
                         így egy megszakadás után is pontosan folytatható.",
                        human_bytes(o.growth()),
                        human_bytes(o.plan.chunk)
                    )),
                );
            } else {
                ui.label(
                    RichText::new(
                        "Az eltolás legalább egy blokknyi, a blokkok forrása és célja nem fed át: napló \
                         nélkül is biztonságosan folytatható.",
                    ),
                );
            }
            ui.add_space(6.0);
            ui.colored_label(warn, "Figyelem:");
            for w in [
                "A művelet alatt ne kapcsold ki a gépet, és ne merüljön le az akku. Ha mégis \
                 megszakad, a következő megnyitáskor a naplóból folytatódik.",
                "A .json közben kizárólagosan zárolt: más program nem olvashatja és nem írhatja; a \
                 belseje időlegesen inkonzisztens (érvénytelen JSON), amíg a művelet be nem fejeződik.",
                "Az ablak bezárását a művelet alatt megerősítéshez kötjük; a hátulról előre haladó \
                 írás blokkonként tartós.",
            ] {
                ui.label(RichText::new(format!("• {w}")).color(warn));
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if resume {
                    if ui.button(RichText::new("Folytatás").strong()).clicked() {
                        choice = OfferChoice::Start;
                    }
                    if ui
                        .button("Most nem")
                        .on_hover_text("A fájl nem nyílik meg; a következő megnyitáskor újra kérdezzük")
                        .clicked()
                    {
                        choice = OfferChoice::Keep;
                    }
                } else {
                    let room = o.free.is_none_or(|f| f >= o.extra_space());
                    if ui
                        .add_enabled(room, egui::Button::new(RichText::new("Indítás").strong()))
                        .on_hover_text("A farok-eltolás indítása háttérszálon, haladásjelzéssel")
                        .on_disabled_hover_text("Nincs elég szabad hely a köteten a növekedéshez és a naplóhoz")
                        .clicked()
                    {
                        choice = OfferChoice::Start;
                    }
                    if ui
                        .button("Maradjon a Sidecarban")
                        .on_hover_text(
                            "A .json-hoz nem nyúlunk tovább; a hosszabb értékek tartósan a sidecarban \
                             maradnak (bármikor véglegesíthető vagy exportálható)",
                        )
                        .clicked()
                    {
                        choice = OfferChoice::Keep;
                    }
                    if ui
                        .button("Mentés új fájlba…")
                        .on_hover_text(format!(
                            "A teljes módosított tartalom új fájlba ({} írás); az eredeti .json érintetlen",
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
                Err(_) => Err("a farok-eltolás szála pánikolt".to_owned()),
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
    egui::Window::new("Farok-eltolás — ne kapcsold ki a gépet")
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
                        "{:.1} % · {:.0} MB/s · hátralévő idő: ~{}",
                        frac * 100.0,
                        rate / 1e6,
                        secs(left)
                    )),
            );
            ui.label(format!(
                "{} / {} kész (hátulról előre, blokkonként tartósan)",
                human_bytes(n),
                human_bytes(job.total)
            ));
            ui.label(
                RichText::new(
                    "A .json kizárólagosan zárolt és a művelet végéig inkonzisztens. Befejezés után \
                     automatikusan újra megnyílik, a nézet megmarad.",
                ),
            );
            if job.close_asked {
                ui.add_space(6.0);
                ui.colored_label(
                    warn,
                    "Bezárnád? A művelet most megszakadna; a fájl a következő megnyitásig \
                     inkonzisztens marad, és akkor a naplóból folytatható. Ajánlott megvárni a végét.",
                );
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("Megvárom").strong()).clicked() {
                        job.close_asked = false;
                    }
                    force_close = ui.button("Bezárás mégis").clicked();
                });
            }
        });
    ctx.request_repaint_after(Duration::from_millis(250));
    force_close
}
