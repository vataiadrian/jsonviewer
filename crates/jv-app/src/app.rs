use crate::doc::{CLIPBOARD_LIMIT, OpenDoc};
use crate::measure::Measure;
use crate::restore::Snapshot;
use crate::tree::{TreeAction, palette};
use crate::util::{group, human_bytes, memory};
use crate::watch::{FileState, FileWatch, WATCH_INTERVAL};
use eframe::egui::{self, Key, Modifiers, RichText, ThemePreference};
use jv_core::CoreError;
use jv_core::search::{SearchEvent, SearchHandle, SearchQuery, spawn_search};
use jv_core::source::{Content, Mode};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct Args {
    pub file: Option<PathBuf>,
    pub measure_out: Option<PathBuf>,
    pub measure_search: Option<String>,
    pub screenshot: Option<PathBuf>,
    /// `--no-mmap`: pread mód (F11) erre a futásra.
    pub no_mmap: bool,
}

/// Ennyi találat offsetjét tároljuk (80 KB); a darabszám tovább számolódik.
const MAX_HITS: usize = 10_000;

#[derive(Default)]
pub struct SearchUi {
    pub open: bool,
    pub text: String,
    pub case_insensitive: bool,
    pub handle: Option<SearchHandle>,
    pub query: Option<SearchQuery>,
    pub hits: Vec<u64>,
    pub total: u64,
    pub scanned: u64,
    pub done: bool,
    pub current: Option<usize>,
    pub started: Option<Instant>,
    pub first_hit_after: Option<Duration>,
    pub elapsed: Option<Duration>,
    pub focus: bool,
    pub has_focus: bool,
    pub message: Option<String>,
    /// Az aktuális találat környezete (előtte, találat, utána) — F10.
    pub context: Option<(String, String, String)>,
    /// Újratöltés után: a korábbi találatok (offsetek) elavultak, újra kell keresni.
    pub stale: bool,
}

/// A változásfigyelő jelzése (F5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeKind {
    Changed,
    Missing,
    Unreadable,
}

/// Érthető üzenet megnyitási hibára (zárolt / félig írt / eltűnt fájl).
pub fn describe_open_error(e: &CoreError) -> String {
    #[cfg(windows)]
    const LOCKED: &[i32] = &[32, 33]; // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION
    #[cfg(not(windows))]
    const LOCKED: &[i32] = &[];
    if let CoreError::Io(io) = e {
        if io.kind() == std::io::ErrorKind::NotFound {
            return "a fájl nem található (törölték vagy átnevezték?)".into();
        }
        if io.raw_os_error().is_some_and(|c| LOCKED.contains(&c)) {
            return "a fájlt egy másik program zárolja (mentés folyamatban?)".into();
        }
        if io.kind() == std::io::ErrorKind::PermissionDenied {
            return "hozzáférés megtagadva (zárolja egy másik program, vagy törlés alatt áll)"
                .into();
        }
    }
    e.to_string()
}

pub struct App {
    pub t0: Instant,
    ctx: egui::Context,
    pub first_frame_after: Option<Duration>,
    pub doc: Option<OpenDoc>,
    pub error: Option<String>,
    pub status: Option<(String, Instant)>,
    pub dark: bool,
    /// Felhasználói beállítás: pread mód mmap helyett (perzisztálva). A `--no-mmap` felülírja.
    pub prefer_pread: bool,
    force_pread: bool,
    pub search: SearchUi,
    pub measure: Option<Measure>,
    mem: Option<(u64, u64)>,
    peak_ws: u64,
    mem_at: Option<Instant>,
    pub last_frame_cpu: Duration,
    /// Az utoljára megnyitni próbált fájl — sikertelen újratöltés után is ezt próbálja az F5.
    last_path: Option<PathBuf>,
    /// Sikertelen újratöltésnél megőrzött nézet: a következő sikeres próbálkozás visszaállítja.
    pending_snapshot: Option<Snapshot>,
    watch: FileWatch,
    pub notice: Option<(NoticeKind, String)>,
    /// „Elrejtés”: az adott fajtájú jelzés a következő megnyitásig nem jön újra (aktív lognál
    /// különben 1,5 s-onként visszajönne).
    muted: Vec<NoticeKind>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, args: Args, t0: Instant) -> Self {
        let dark = cc
            .storage
            .and_then(|s| eframe::get_value::<bool>(s, "dark"))
            .unwrap_or(true);
        cc.egui_ctx.set_theme(if dark {
            ThemePreference::Dark
        } else {
            ThemePreference::Light
        });
        let mut app = Self {
            t0,
            ctx: cc.egui_ctx.clone(),
            first_frame_after: None,
            doc: None,
            error: None,
            status: None,
            dark,
            prefer_pread: cc
                .storage
                .and_then(|s| eframe::get_value::<bool>(s, "pread"))
                .unwrap_or(false),
            force_pread: args.no_mmap,
            search: SearchUi {
                case_insensitive: true,
                ..Default::default()
            },
            measure: args
                .measure_out
                .map(|out| Measure::new(out, args.measure_search, args.screenshot)),
            mem: None,
            peak_ws: 0,
            mem_at: None,
            last_frame_cpu: Duration::ZERO,
            last_path: None,
            pending_snapshot: None,
            watch: {
                let ctx = cc.egui_ctx.clone();
                FileWatch::spawn(WATCH_INTERVAL, move || ctx.request_repaint())
            },
            notice: None,
            muted: Vec::new(),
        };
        if let Some(f) = args.file {
            app.open(f);
        }
        app
    }

    pub fn open(&mut self, path: PathBuf) {
        self.search = SearchUi {
            case_insensitive: self.search.case_insensitive,
            ..Default::default()
        };
        self.open_with(path, None);
    }

    /// Megnyitás tiszta életciklussal: előbb MINDEN régi erőforrás elengedése (keresés és indexelő
    /// leállítása a cancel flaggel, a régi `Source` — mmap / pread handle — eldobása), csak utána
    /// az új megnyitás. Az mmap / pread beállítás a felhasználói beállításból jön, így újratöltéskor
    /// is megmarad.
    fn open_with(&mut self, path: PathBuf, snap: Option<Snapshot>) -> bool {
        self.search.handle = None; // Drop → cancel
        self.doc = None; // IndexHandle Drop → cancel; Source Drop → unmap / handle bezárása
        self.notice = None;
        self.muted.clear();
        self.last_path = Some(path.clone());
        self.watch.unwatch();
        let ctx = self.ctx.clone();
        let mode = if self.force_pread || self.prefer_pread {
            Mode::Pread
        } else {
            Mode::Mmap
        };
        match OpenDoc::open(&path, mode, Arc::new(move || ctx.request_repaint())) {
            Ok(mut d) => {
                if let Some(s) = snap {
                    d.set_restore(s);
                }
                self.watch.watch(d.path.clone(), d.stamp);
                self.doc = Some(d);
                self.error = None;
                self.pending_snapshot = None;
                true
            }
            Err(e) => {
                self.error = Some(format!(
                    "Nem sikerült megnyitni: {} — {}",
                    path.display(),
                    describe_open_error(&e)
                ));
                self.pending_snapshot = snap;
                false
            }
        }
    }

    /// F5: a fájl újraolvasása a nézet (kinyitott ágak, kijelölés, pozíció) megtartásával.
    pub fn reload(&mut self) {
        let Some(path) = self
            .doc
            .as_ref()
            .map(|d| d.path.clone())
            .or_else(|| self.last_path.clone())
        else {
            return;
        };
        let t = Instant::now();
        let snap = match &mut self.doc {
            Some(d) => Some(d.snapshot()),
            None => self.pending_snapshot.take(),
        };
        // A régi találatok offsetjei az új tartalomban értelmetlenek: töröljük, a szöveg marad.
        let s = &mut self.search;
        if s.query.is_some() || !s.hits.is_empty() || s.stale {
            s.handle = None;
            s.hits.clear();
            s.total = 0;
            s.scanned = 0;
            s.done = false;
            s.current = None;
            s.context = None;
            s.elapsed = None;
            s.first_hit_after = None;
            s.query = None;
            s.message = None;
            s.stale = true;
        }
        if self.open_with(path, snap) {
            self.flash(format!("Újratöltve ({} ms)", t.elapsed().as_millis()));
        }
    }

    /// A változásfigyelő szál jelzésének megjelenítése.
    fn on_file_state(&mut self, st: FileState) {
        let Some(d) = &self.doc else { return };
        let notice = match st {
            FileState::Unchanged => None,
            FileState::Modified(s) => {
                let how = match s.len.cmp(&d.stamp.len) {
                    std::cmp::Ordering::Greater => {
                        format!("+{}", human_bytes(s.len - d.stamp.len))
                    }
                    std::cmp::Ordering::Less => format!("−{}", human_bytes(d.stamp.len - s.len)),
                    std::cmp::Ordering::Equal => "azonos méret, új időbélyeg".to_owned(),
                };
                Some((
                    NoticeKind::Changed,
                    format!("A fájl megváltozott a lemezen ({how})."),
                ))
            }
            FileState::Missing => Some((
                NoticeKind::Missing,
                "A fájl törlődött vagy átnevezték a lemezen. A nézet a megnyitáskori tartalmat mutatja."
                    .to_owned(),
            )),
            FileState::Unreadable(e) => Some((
                NoticeKind::Unreadable,
                format!("A fájl jelenleg nem érhető el ({e})."),
            )),
        };
        self.notice = notice.filter(|(k, _)| !self.muted.contains(k));
    }

    fn flash(&mut self, msg: impl Into<String>) {
        self.status = Some((msg.into(), Instant::now()));
    }

    pub fn sample_memory(&mut self, force: bool) -> Option<(u64, u64)> {
        if force
            || self
                .mem_at
                .is_none_or(|t| t.elapsed() > Duration::from_millis(500))
        {
            self.mem = memory();
            self.mem_at = Some(Instant::now());
            if let Some((ws, _)) = self.mem {
                self.peak_ws = self.peak_ws.max(ws);
            }
        }
        self.mem
    }

    pub fn peak_ws(&self) -> u64 {
        self.peak_ws
    }

    pub fn start_search(&mut self) {
        let Some(d) = &self.doc else { return };
        let q = SearchQuery {
            text: self.search.text.clone(),
            case_insensitive: self.search.case_insensitive,
        };
        if q.text.is_empty() {
            return;
        }
        let s = &mut self.search;
        s.handle = None; // az előző keresés leáll
        s.hits.clear();
        s.total = 0;
        s.scanned = 0;
        s.done = false;
        s.current = None;
        s.message = None;
        s.context = None;
        s.first_hit_after = None;
        s.elapsed = None;
        s.stale = false;
        s.started = Some(Instant::now());
        let ctx = self.ctx.clone();
        match spawn_search(&d.path, d.src.len(), q.clone(), MAX_HITS, move || {
            ctx.request_repaint()
        }) {
            Ok(h) => {
                s.handle = Some(h);
                s.query = Some(q);
            }
            Err(e) => s.message = Some(e.to_string()),
        }
    }

    /// Keresési események átvétele (nem blokkol). Az első találatra automatikusan ráugrik.
    fn pump_search(&mut self) {
        let Some(h) = &self.search.handle else { return };
        let mut first_new = false;
        let mut finished = false;
        while let Ok(ev) = h.events.try_recv() {
            match ev {
                SearchEvent::Hits(v) => {
                    if self.search.hits.is_empty() && !v.is_empty() {
                        first_new = true;
                        self.search.first_hit_after = self.search.started.map(|t| t.elapsed());
                    }
                    self.search.total += v.len() as u64;
                    self.search.hits.extend(v);
                }
                SearchEvent::Progress { scanned } => self.search.scanned = scanned,
                SearchEvent::Done { total, elapsed } => {
                    self.search.total = total;
                    self.search.elapsed = Some(elapsed);
                    finished = true;
                }
                SearchEvent::Failed(e) => {
                    self.search.message = Some(e);
                    finished = true;
                }
            }
        }
        if finished {
            self.search.done = true;
            self.search.handle = None;
        }
        if first_new {
            self.goto_hit(0);
        }
    }

    pub fn goto_hit(&mut self, i: usize) {
        let Some(&off) = self.search.hits.get(i) else {
            return;
        };
        self.search.current = Some(i);
        if let Some(d) = &mut self.doc {
            self.search.message = d.jump_to_offset(off).err();
            // F10: a találat környezete — egy 50 MB-os string belsejében is látszik, mi talált.
            let len = self.search.query.as_ref().map_or(0, |q| {
                let probe = d.src.read_range(off, off + 64 * 1024);
                jv_core::search::match_len_at(&probe, q) as u64
            });
            self.search.context = Some(d.context_at(off, len, 40));
        }
    }

    fn next_hit(&mut self, forward: bool) {
        let n = self.search.hits.len();
        if n == 0 {
            return;
        }
        let i = match (self.search.current, forward) {
            (None, _) => 0,
            (Some(c), true) => (c + 1) % n,
            (Some(c), false) => (c + n - 1) % n,
        };
        self.goto_hit(i);
    }

    fn handle_actions(&mut self, ctx: &egui::Context, actions: Vec<TreeAction>) {
        for a in actions {
            let Some(d) = &mut self.doc else { return };
            match a {
                TreeAction::CopyPath(p) => {
                    if let Some(s) = d.json_path(&p) {
                        ctx.copy_text(s.clone());
                        self.flash(format!("Másolva: {s}"));
                    }
                }
                TreeAction::CopyValue(p) | TreeAction::CopySubtree(p) => {
                    let Some(info) = d.info_at(&p) else { continue };
                    match d.value_text(&info, CLIPBOARD_LIMIT) {
                        Some(t) => {
                            let n = t.len() as u64;
                            ctx.copy_text(t);
                            self.flash(format!("Vágólapra másolva ({})", human_bytes(n)));
                        }
                        None => self.save_subtree(&p),
                    }
                }
                TreeAction::ExpandAll(p) => {
                    let n = d.expand_all(&p, 10_000, 5);
                    self.flash(format!(
                        "{} konténer kinyitva (korlát: 10 000 / 5 szint)",
                        group(n as u64)
                    ));
                }
                TreeAction::CollapseSubtree(p) => d.collapse(&p),
            }
        }
    }

    /// 64 MiB feletti részfa: vágólap helyett fájlba mentés.
    fn save_subtree(&mut self, path: &[u64]) {
        let Some(d) = &self.doc else { return };
        let Some(info) = d.info_at(path) else { return };
        let (a, b) = d.subtree_range(&info);
        let Some(target) = rfd::FileDialog::new()
            .set_file_name("reszfa.json")
            .save_file()
        else {
            return;
        };
        // Darabonként írjuk (pread módban sem tölt be több GB-ot egyben).
        let res = std::fs::File::create(&target).and_then(|f| {
            let mut w = std::io::BufWriter::new(f);
            d.src.copy_range_to(a, b, &mut w)?;
            std::io::Write::flush(&mut w)
        });
        let msg = match res {
            Ok(()) => format!(
                "Részfa mentve: {} ({})",
                target.display(),
                human_bytes(b - a)
            ),
            Err(e) => format!("Mentési hiba: {e}"),
        };
        self.flash(msg);
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if ui.button("Megnyitás…").clicked()
                && let Some(p) = rfd::FileDialog::new()
                    .add_filter(
                        "JSON / NDJSON",
                        &["json", "jsonl", "ndjson", "ldjson", "txt", "log"],
                    )
                    .add_filter("Minden fájl", &["*"])
                    .pick_file()
            {
                self.open(p);
            }
            if ui
                .add_enabled(
                    self.last_path.is_some(),
                    egui::Button::new("🔄 Újratöltés"),
                )
                .on_hover_text("F5 — a fájl újraolvasása; a kinyitott ágak, a kijelölés és a pozíció megmarad")
                .clicked()
            {
                self.reload();
            }
            ui.separator();
            let has_doc = self.doc.is_some();
            if ui
                .add_enabled(has_doc, egui::Button::new("Kinyit"))
                .on_hover_text("A kijelölt (vagy a gyökér) alatt, max. 10 000 konténer / 5 szint")
                .clicked()
                && let Some(d) = &mut self.doc
            {
                let p = d.view.selected.clone().unwrap_or_else(|| vec![0]);
                let n = d.expand_all(&p, 10_000, 5);
                self.flash(format!("{} konténer kinyitva", group(n as u64)));
            }
            if ui
                .add_enabled(has_doc, egui::Button::new("Összecsuk"))
                .on_hover_text("Mindent összecsuk")
                .clicked()
                && let Some(d) = &mut self.doc
            {
                d.collapse_all();
            }
            if ui
                .add_enabled(has_doc, egui::Button::new("Keresés"))
                .on_hover_text("Ctrl/Cmd + F")
                .clicked()
            {
                self.search.open = true;
                self.search.focus = true;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = if self.dark {
                    "Világos téma"
                } else {
                    "Sötét téma"
                };
                if ui.button(label).clicked() {
                    self.dark = !self.dark;
                    ui.ctx().set_theme(if self.dark {
                        ThemePreference::Dark
                    } else {
                        ThemePreference::Light
                    });
                }
                // F11: pread mód (mmap nélkül) — a következő megnyitástól érvényes.
                let resp = ui
                    .add_enabled(!self.force_pread, egui::Checkbox::new(&mut self.prefer_pread, "mmap nélkül"))
                    .on_hover_text(
                        "Pozicionált olvasás kis lapcache-sel. A fájlt nem tartja mappelve: más program \
                         csonkíthatja / törölheti, hálózati meghajtón is megbízható. Kicsit lassabb navigáció. \
                         A következő megnyitástól érvényes (parancssorból: --no-mmap).",
                    );
                if resp.changed() {
                    self.flash("A beállítás a következő megnyitástól érvényes");
                }
            });
        });
    }

    fn search_bar(&mut self, ui: &mut egui::Ui) {
        let mut start = false;
        let mut nav: Option<bool> = None;
        let mut close = false;
        ui.horizontal(|ui| {
            ui.label("Keresés:");
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.search.text)
                    .desired_width(320.0)
                    .hint_text("kulcs vagy érték…"),
            );
            if self.search.focus {
                resp.request_focus();
                self.search.focus = false;
            }
            self.search.has_focus = resp.has_focus();
            if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                let same = self.search.query.as_ref().is_some_and(|q| {
                    q.text == self.search.text && q.case_insensitive == self.search.case_insensitive
                });
                if same && !self.search.hits.is_empty() {
                    nav = Some(!ui.input(|i| i.modifiers.shift));
                } else {
                    start = true;
                }
                self.search.focus = true;
            }
            ui.toggle_value(&mut self.search.case_insensitive, "Aa")
                .on_hover_text("ASCII kis/nagybetű-érzéketlen");
            if ui.button("Keres").clicked() {
                start = true;
            }
            if ui
                .add_enabled(!self.search.hits.is_empty(), egui::Button::new("< Előző"))
                .clicked()
            {
                nav = Some(false);
            }
            if ui
                .add_enabled(
                    !self.search.hits.is_empty(),
                    egui::Button::new("Következő >"),
                )
                .clicked()
            {
                nav = Some(true);
            }
            let s = &self.search;
            let info = if s.query.is_none() {
                String::new()
            } else {
                let cur = s.current.map_or("–".into(), |c| group(c as u64 + 1));
                let capped = if s.total > s.hits.len() as u64 {
                    format!(" (az első {} navigálható)", group(s.hits.len() as u64))
                } else {
                    String::new()
                };
                let progress = match (&self.doc, s.done) {
                    (Some(d), false) if !d.src.is_empty() => format!(
                        " · keresés… {:.0} %",
                        s.scanned as f64 * 100.0 / d.src.len() as f64
                    ),
                    _ => s
                        .elapsed
                        .map_or(String::new(), |e| format!(" · {} ms", e.as_millis())),
                };
                format!("{cur} / {} találat{capped}{progress}", group(s.total))
            };
            ui.label(info);
            if let Some(m) = &self.search.message {
                ui.colored_label(ui.visuals().warn_fg_color, m);
            }
            if self.search.stale {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    "A fájl újratöltődött — a korábbi találatok elavultak.",
                );
                if ui.button("Újrakeresés").clicked() {
                    start = true;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Bezár").on_hover_text("Esc").clicked() {
                    close = true;
                }
            });
        });
        // F10: a találat környezete saját sorban (keskeny ablakban se vágódjon le a találat).
        ui.horizontal(|ui| {
            if let Some((pre, hit, post)) = &self.search.context {
                let mono = egui::FontId::monospace(12.0);
                let dim = ui.visuals().weak_text_color();
                let mut job = egui::text::LayoutJob::default();
                let fmt = |color, bg| egui::TextFormat {
                    font_id: mono.clone(),
                    color,
                    background: bg,
                    ..Default::default()
                };
                job.append(
                    &format!("…{pre}"),
                    0.0,
                    fmt(dim, egui::Color32::TRANSPARENT),
                );
                job.append(
                    hit,
                    0.0,
                    fmt(
                        ui.visuals().strong_text_color(),
                        ui.visuals().selection.bg_fill,
                    ),
                );
                job.append(
                    &format!("{post}…"),
                    0.0,
                    fmt(dim, egui::Color32::TRANSPARENT),
                );
                ui.label(job)
                    .on_hover_text("A találat környezete a fájlban");
            }
        });
        if start {
            self.start_search();
        }
        if let Some(f) = nav {
            self.next_hit(f);
        }
        if close || (self.search.has_focus && ui.input(|i| i.key_pressed(Key::Escape))) {
            self.search.open = false;
            self.search.handle = None;
        }
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let mem = self.sample_memory(false);
        let peak = self.peak_ws;
        let mut jump_error: Option<u64> = None;
        ui.horizontal(|ui| {
            if let Some(d) = &self.doc {
                let name = d.path.file_name().map_or_else(|| d.path.display().to_string(), |n| n.to_string_lossy().into_owned());
                ui.label(RichText::new(name).strong());
                ui.label(human_bytes(d.src.len()));
                ui.label(match d.skel.format {
                    jv_core::Format::Json => "JSON",
                    jv_core::Format::Ndjson => "NDJSON",
                });
                let (mode, tip) = match (d.src.mode(), d.src.fallback_reason()) {
                    (Mode::Mmap, _) => ("mmap", "Memóriába mappelt fájl (alapértelmezett)".to_owned()),
                    (Mode::Pread, Some(r)) => ("pread (fallback)", r.to_owned()),
                    (Mode::Pread, None) => ("pread", "Pozicionált olvasás 4 MiB-os lapcache-sel (mmap nélkül)".to_owned()),
                };
                ui.label(RichText::new(mode).weak()).on_hover_text(tip);
                ui.separator();
                let root_n = d.skel.root().map_or(0, |r| r.child_count);
                let elems = if d.skel.format == jv_core::Format::Ndjson {
                    format!("{} sor", group(root_n))
                } else {
                    let top = d.skel.containers.get(1).filter(|c| c.parent == 0).map(|c| c.child_count);
                    top.map_or_else(|| format!("{} top-level érték", group(root_n)), |n| format!("{} elem a gyökérben", group(n)))
                };
                ui.label(elems);
                ui.separator();
                if d.indexing() {
                    let pct = d.skel.indexed_until as f64 * 100.0 / d.src.len().max(1) as f64;
                    ui.add(egui::ProgressBar::new((pct / 100.0) as f32).desired_width(120.0).text(format!("index {pct:.0} %")));
                } else if let Some(t) = d.indexed_after {
                    ui.label(format!("index kész: {:.2} s", t.as_secs_f64()));
                }
                if let Some(t) = d.first_rows_after {
                    ui.label(format!("első sorok: {} ms", t.as_millis()));
                }
                if let Some(e) = &d.index_error {
                    ui.colored_label(ui.visuals().error_fg_color, format!("index hiba: {e}"));
                }
                if d.skel.error_count > 0 {
                    let first = d.skel.errors.first().copied();
                    let label = format!("(!) {} hiba", group(d.skel.error_count));
                    let hover = first.map_or(String::new(), |e| {
                        let line = d.skel.line_of(&d.src, e.offset).map_or(String::new(), |l| format!("{}. sor, ", l + 1));
                        format!("Első: {}{} — kattints az ugráshoz", line, e)
                    });
                    if ui.add(egui::Button::new(RichText::new(label).color(ui.visuals().error_fg_color))).on_hover_text(hover).clicked() {
                        jump_error = first.map(|e| e.offset);
                    }
                }
            } else {
                ui.label("Húzz ide egy JSON / NDJSON fájlt, vagy nyomd meg a Megnyitás gombot.");
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some((ws, private)) = mem {
                    ui.label(format!("RAM: {} (csúcs {}) · privát {}", human_bytes(ws), human_bytes(peak), human_bytes(private)))
                        .on_hover_text("Working set / RSS: a mmap-elt fájl éppen érintett lapjait is tartalmazza (megosztott, az OS bármikor visszaveheti). Privát: a folyamat saját allokációi.");
                }
                ui.label(format!("UI: {:.1} ms", self.last_frame_cpu.as_secs_f64() * 1000.0)).on_hover_text("Az utolsó képkocka CPU-ideje (felület felépítése)");
                if let Some(t) = self.first_frame_after {
                    ui.label(format!("indulás: {} ms", t.as_millis())).on_hover_text("Folyamatindítástól az első képkockáig");
                }
                if let Some((m, at)) = &self.status
                    && at.elapsed() < Duration::from_secs(4) {
                        ui.label(RichText::new(m).italics());
                    }
            });
        });
        if let (Some(off), Some(d)) = (jump_error, &mut self.doc)
            && let Err(e) = d.jump_to_offset(off)
        {
            self.flash(e);
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let frame_start = Instant::now();
        let ctx = ui.ctx().clone();
        if self.first_frame_after.is_none() {
            self.first_frame_after = Some(self.t0.elapsed());
        }
        // Drag & drop
        let dropped: Option<PathBuf> =
            ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf()));
        if let Some(p) = dropped {
            self.open(p);
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::F)) && self.doc.is_some() {
            self.search.open = true;
            self.search.focus = true;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::O))
            && let Some(p) = rfd::FileDialog::new().pick_file()
        {
            self.open(p);
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F5)) {
            self.reload();
        }
        // Változásfigyelés: a szál fókuszban 1,5 s-onként ellenőriz, és csak változáskor ébreszt;
        // fókusz nélkül alszik. Itt csak a fókuszt közöljük és átvesszük az eredményt.
        self.watch.set_focused(ctx.input(|i| i.focused));
        if let Some(st) = self.watch.take() {
            self.on_file_state(st);
        }
        if self.search.open
            && !self.search.has_focus
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F3))
        {
            self.next_hit(true);
        }

        let mut busy = false;
        if let Some(d) = &mut self.doc {
            d.pump();
            busy |= d.indexing();
            if d.restoring() {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
        self.pump_search();
        busy |= self.search.handle.is_some();

        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(2.0);
            self.toolbar(ui);
            ui.add_space(2.0);
        });
        if let Some((kind, text)) = self.notice.clone() {
            let mut reload = false;
            let mut hide = false;
            egui::Panel::top("notice").show(ui, |ui| {
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    let color = match kind {
                        NoticeKind::Changed => ui.visuals().warn_fg_color,
                        _ => ui.visuals().error_fg_color,
                    };
                    ui.colored_label(color, text);
                    let label = match kind {
                        NoticeKind::Changed => "Újratöltés (F5)",
                        _ => "Újrapróbálás (F5)",
                    };
                    reload = ui.button(label).clicked();
                    hide = ui.button("Elrejtés").clicked();
                });
                ui.add_space(2.0);
            });
            if hide {
                self.notice = None;
                self.muted.push(kind);
            }
            if reload {
                self.reload();
            }
        }
        if self.search.open && self.doc.is_some() {
            egui::Panel::top("search").show(ui, |ui| {
                ui.add_space(2.0);
                self.search_bar(ui);
                ui.add_space(2.0);
            });
        }
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.add_space(2.0);
            self.status_bar(ui);
            ui.add_space(2.0);
        });
        let pal = palette(ui.visuals().dark_mode);
        let keyboard = !self.search.has_focus;
        let mut actions = Vec::new();
        egui::CentralPanel::default()
            // Kitöltés nélkül az eframe fix sötét törlőszíne látszana át világos témában is.
            .frame(egui::Frame::NONE.fill(ui.visuals().panel_fill))
            .show(ui, |ui| {
                if let Some(err) = &self.error {
                    let mut retry = false;
                    ui.horizontal(|ui| {
                        ui.colored_label(ui.visuals().error_fg_color, err);
                        if self.doc.is_none() && self.last_path.is_some() {
                            retry = ui.button("Újrapróbálás (F5)").clicked();
                        }
                    });
                    if retry {
                        self.reload();
                    }
                }
                match &mut self.doc {
                    // F2: nem szöveges (bináris / UTF-16) fájl — egyértelmű üzenet a 200 000 hiba helyett.
                    Some(d) if d.content != Content::Text && !d.indexing() && d.indexed_after.is_none() => {
                        let what = match d.content {
                            Content::Utf16Le => "UTF-16LE kódolású szöveg",
                            Content::Utf16Be => "UTF-16BE kódolású szöveg",
                            _ => "bináris tartalom (NUL-bájtok / vezérlőkarakterek)",
                        };
                        let mut start = false;
                        ui.vertical_centered(|ui| {
                            ui.add_space(ui.available_height() / 3.0);
                            ui.heading("Ez a fájl nem UTF-8 JSON");
                            ui.label(format!("Az első 8 KiB alapján: {what}."));
                            if matches!(d.content, Content::Utf16Le | Content::Utf16Be) {
                                ui.label("Konvertáld UTF-8-ra (pl. PowerShell: Get-Content x.json | Set-Content -Encoding utf8 y.json).");
                            }
                            ui.add_space(8.0);
                            start = ui.button("Megnyitás mégis (szövegként)").clicked();
                        });
                        if start && let Err(e) = d.start_index() {
                            self.error = Some(e.to_string());
                        }
                    }
                    Some(d) => actions = d.show_tree(ui, &pal, keyboard),
                    None => {
                        ui.centered_and_justified(|ui| {
                            ui.label(
                                RichText::new(
                                    "Húzz ide egy JSON / NDJSON fájlt (Ctrl/Cmd + O: megnyitás)",
                                )
                                .size(16.0)
                                .color(pal.dim),
                            );
                        });
                    }
                }
            });
        self.handle_actions(&ctx, actions);

        if let Some(mut m) = self.measure.take() {
            m.step(self, &ctx);
            self.measure = Some(m);
            ctx.request_repaint();
        } else if busy {
            // A háttérszálak minden eseménynél maguk ébresztik a UI-t; ez csak biztonsági szívverés.
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        self.last_frame_cpu = frame_start.elapsed();
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, "dark", &self.dark);
        eframe::set_value(storage, "pread", &self.prefer_pread);
    }

    /// Az ablak törlőszíne kövesse a témát (alapból fix sötét).
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        visuals.panel_fill.to_normalized_gamma_f32()
    }
}
