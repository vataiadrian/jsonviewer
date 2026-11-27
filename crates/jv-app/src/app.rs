use crate::doc::{CLIPBOARD_LIMIT, OpenDoc};
use crate::measure::Measure;
use crate::tree::{TreeAction, palette};
use crate::util::{group, human_bytes, memory};
use eframe::egui::{self, Key, Modifiers, RichText, ThemePreference};
use jv_core::search::{SearchEvent, SearchHandle, SearchQuery, spawn_search};
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub struct Args {
    pub file: Option<PathBuf>,
    pub measure_out: Option<PathBuf>,
    pub measure_search: Option<String>,
    pub screenshot: Option<PathBuf>,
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
}

pub struct App {
    pub t0: Instant,
    ctx: egui::Context,
    pub first_frame_after: Option<Duration>,
    pub doc: Option<OpenDoc>,
    pub error: Option<String>,
    pub status: Option<(String, Instant)>,
    pub dark: bool,
    pub search: SearchUi,
    pub measure: Option<Measure>,
    mem: Option<(u64, u64)>,
    peak_ws: u64,
    mem_at: Option<Instant>,
    pub last_frame_cpu: Duration,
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
        self.doc = None; // a régi indexelő a handle drop-jával leáll
        let ctx = self.ctx.clone();
        match OpenDoc::open(&path, move || ctx.request_repaint()) {
            Ok(d) => {
                self.doc = Some(d);
                self.error = None;
            }
            Err(e) => self.error = Some(format!("{}: {e}", path.display())),
        }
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
        s.first_hit_after = None;
        s.elapsed = None;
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
        let bytes = usize::try_from(a)
            .ok()
            .zip(usize::try_from(b).ok())
            .and_then(|(a, b)| d.src.bytes().get(a..b));
        let msg = match bytes.map(|s| std::fs::write(&target, s)) {
            Some(Ok(())) => format!(
                "Részfa mentve: {} ({})",
                target.display(),
                human_bytes(b - a)
            ),
            Some(Err(e)) => format!("Mentési hiba: {e}"),
            None => "A részfa tartománya érvénytelen".into(),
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
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Bezár").on_hover_text("Esc").clicked() {
                    close = true;
                }
            });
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
                        let line = d.skel.line_of(d.src.bytes(), e.offset).map_or(String::new(), |l| format!("{}. sor, ", l + 1));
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
        }
        self.pump_search();
        busy |= self.search.handle.is_some();

        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(2.0);
            self.toolbar(ui);
            ui.add_space(2.0);
        });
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
                    ui.colored_label(ui.visuals().error_fg_color, err);
                }
                match &mut self.doc {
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
    }

    /// Az ablak törlőszíne kövesse a témát (alapból fix sötét).
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        visuals.panel_fill.to_normalized_gamma_f32()
    }
}
