//! Every user-facing action in one table: the command palette (Ctrl+Shift+P), the shortcut sheet
//! (F1), the toolbar tooltips and the app-wide key handler all read [`ACTIONS`], so a shortcut
//! shown anywhere is the one that works.
//!
//! Keys a view or a field handles itself (tree arrows, Ctrl+G in the text view, Ctrl+Enter in
//! the jq panel) are listed too, with `global: false`: they are shown, not dispatched from here.

use eframe::egui::{
    self, Align2, Key, KeyboardShortcut, ModifierNames, Modifiers, RichText, Sense,
};

/// A command the palette can run (and, for global keys, the key handler dispatches).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cmd {
    Open,
    Reload,
    TreeView,
    TextView,
    InlineArrays,
    Theme,
    ExpandAll,
    CollapseAll,
    CopyValue,
    CopyPath,
    CopySubtree,
    GoToLine,
    Search,
    NextHit,
    PrevHit,
    Query,
    JqHelp,
    JqManual,
    Formatted,
    Undo,
    Redo,
    Save,
    FormatDocument,
    Palette,
    Shortcuts,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    File,
    View,
    Tree,
    Copy,
    Text,
    Search,
    Query,
    Edit,
    Help,
}

impl Group {
    pub const ALL: [Self; 9] = [
        Self::File,
        Self::View,
        Self::Tree,
        Self::Copy,
        Self::Text,
        Self::Search,
        Self::Query,
        Self::Edit,
        Self::Help,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::File => "File",
            Self::View => "View",
            Self::Tree => "Tree view",
            Self::Copy => "Copy",
            Self::Text => "Text view",
            Self::Search => "Search",
            Self::Query => "Query (jq)",
            Self::Edit => "Editing",
            Self::Help => "Help",
        }
    }
}

pub struct Action {
    /// What the palette runs; `None`: a key that only its view handles (shown in the sheet).
    pub cmd: Option<Cmd>,
    pub group: Group,
    pub name: &'static str,
    pub keys: &'static [KeyboardShortcut],
    /// `keys` are taken by the app-wide handler (else by a view or field, see the module doc).
    pub global: bool,
    /// Keys written out, after `keys` (arrows, mouse gestures).
    pub extra: &'static str,
    pub help: &'static str,
}

const fn ks(modifiers: Modifiers, logical_key: Key) -> KeyboardShortcut {
    KeyboardShortcut {
        modifiers,
        logical_key,
    }
}
const CMD: Modifiers = Modifiers::COMMAND;
const CMD_SHIFT: Modifiers = Modifiers::COMMAND.plus(Modifiers::SHIFT);
const NONE: Modifiers = Modifiers::NONE;
const SHIFT: Modifiers = Modifiers::SHIFT;
const SHIFT_ALT: Modifiers = Modifiers::SHIFT.plus(Modifiers::ALT);

const WORD_DELETE: &str = if cfg!(target_os = "macos") {
    "Option+Backspace / Delete"
} else {
    "Ctrl+Backspace / Delete"
};

const WORD_MOVE: &str = if cfg!(target_os = "macos") {
    "Option+← / →"
} else {
    "Ctrl+← / →"
};

/// The jq manual of the engine the app runs (jaq; it lists where jaq and jq differ).
pub const JQ_MANUAL: &str = "https://gedenkt.at/jaq/manual/";

const fn act(
    cmd: Option<Cmd>,
    group: Group,
    name: &'static str,
    keys: &'static [KeyboardShortcut],
    global: bool,
    help: &'static str,
) -> Action {
    Action {
        cmd,
        group,
        name,
        keys,
        global,
        extra: "",
        help,
    }
}

const fn local(
    group: Group,
    name: &'static str,
    extra: &'static str,
    help: &'static str,
) -> Action {
    Action {
        cmd: None,
        group,
        name,
        keys: &[],
        global: false,
        extra,
        help,
    }
}

#[rustfmt::skip]
pub static ACTIONS: &[Action] = &[
    // ---- File
    act(Some(Cmd::Open), Group::File, "Open file…", &[ks(CMD, Key::O)], true,
        "Open a JSON or NDJSON file; dropping one on the window works too"),
    act(Some(Cmd::Reload), Group::File, "Reload", &[ks(NONE, Key::F5)], true,
        "Re-read the file; expanded branches, selection and position are kept"),
    // ---- View
    act(Some(Cmd::TreeView), Group::View, "Tree view", &[ks(CMD, Key::Num1)], true,
        "The document as an expandable tree"),
    act(Some(Cmd::TextView), Group::View, "Text view", &[ks(CMD, Key::Num2)], true,
        "The document as text, like in an editor: fold, go to line, select and copy"),
    act(Some(Cmd::InlineArrays), Group::View, "Short arrays on one line", &[], false,
        "Text view: arrays and objects of a few plain values (up to 120 bytes) on one line"),
    act(Some(Cmd::Theme), Group::View, "Toggle light / dark theme", &[], false,
        "Switch between the dark and the light theme"),
    // ---- Tree
    local(Group::Tree, "Move the selection", "↑ ↓ PgUp PgDn Home End", "Also in the text view, where it moves the cursor"),
    local(Group::Tree, "Expand / collapse", "→ / ←", "← on a collapsed row jumps to the parent"),
    local(Group::Tree, "Toggle the node", "Enter / Space", "Expand or collapse the selected container"),
    act(Some(Cmd::ExpandAll), Group::Tree, "Expand under the selection", &[], false,
        "Up to 10,000 containers / 5 levels under the selection (or the root)"),
    act(Some(Cmd::CollapseAll), Group::Tree, "Collapse all", &[], false,
        "Collapse every branch of the tree"),
    // ---- Copy
    act(Some(Cmd::CopyValue), Group::Copy, "Copy value", &[ks(CMD, Key::C)], false,
        "The selected value (the selected text, if any, in the text view)"),
    act(Some(Cmd::CopyPath), Group::Copy, "Copy JSON Path", &[], false,
        "The path of the selected node, e.g. $.users[3].name; also on the right-click menu"),
    act(Some(Cmd::CopySubtree), Group::Copy, "Copy subtree (JSON)", &[], false,
        "The selected node with everything under it, as JSON; also on the right-click menu"),
    // ---- Text
    act(Some(Cmd::GoToLine), Group::Text, "Go to line…", &[ks(CMD, Key::G)], false,
        "Jump to a line, or line:column"),
    act(Some(Cmd::Formatted), Group::Text, "Formatted", &[], false,
        "On: the document pretty-printed and read-only. Off: the file's real bytes, editable. A one-line (minified) file opens formatted"),
    act(None, Group::Text, "Fold / unfold", &[ks(CMD_SHIFT, Key::OpenBracket), ks(CMD_SHIFT, Key::CloseBracket)], false,
        "The container at the cursor; the arrows in the margin fold too"),
    act(None, Group::Text, "Select all", &[ks(CMD, Key::A)], false, "The whole document"),
    local(Group::Text, "Move by word", WORD_MOVE, "Add Shift to select"),
    local(Group::Text, "Delete a word", WORD_DELETE, "Editable text view: the word before / after the cursor"),
    local(Group::Text, "Indent / outdent", "Tab / Shift+Tab",
        "Editable text view: the selected lines, or spaces to the next indentation stop"),
    local(Group::Text, "Move lines up / down", "Alt+↑ / ↓", "Editable text view: the cursor's line or the selected lines"),
    local(Group::Text, "Copy lines up / down", "Shift+Alt+↑ / ↓", "Editable text view: duplicates the cursor's line or the selected lines"),
    local(Group::Text, "Wrap the selection", "\" [ {",
        "Editable text view: typing a quote or an opening bracket over a selection puts it around the selection"),
    local(Group::Text, "Select a token / a line", "Double / triple click", "Esc clears the selection"),
    // ---- Search
    act(Some(Cmd::Search), Group::Search, "Search", &[ks(CMD, Key::F)], true,
        "Find text in keys, values or both, or a key = value pair"),
    act(Some(Cmd::NextHit), Group::Search, "Next hit", &[ks(NONE, Key::F3)], true,
        "Enter in the search field does the same"),
    act(Some(Cmd::PrevHit), Group::Search, "Previous hit", &[], false,
        "Shift+Enter in the search field"),
    local(Group::Search, "Close the search bar", "Esc", "While the search field has the focus"),
    // ---- Query
    act(Some(Cmd::Query), Group::Query, "Query (jq) panel", &[ks(CMD, Key::J)], true,
        "Run a jq filter on the selected node, or on every NDJSON record / array element"),
    act(None, Group::Query, "Run the filter", &[ks(CMD, Key::Enter)], false,
        "While the filter field has the focus"),
    act(Some(Cmd::JqHelp), Group::Query, "jq examples and syntax", &[], false,
        "Ready-made filters with a one-line explanation, and a short syntax guide"),
    act(Some(Cmd::JqManual), Group::Query, "Open the jq manual", &[], false,
        "The manual of jaq, the jq engine of this app (in the browser)"),
    local(Group::Query, "Close the panel", "Esc", "While the filter field has the focus"),
    // ---- Edit
    act(None, Group::Edit, "Edit the selected value", &[ks(NONE, Key::F2)], false,
        "Tree, or the cursor's node in the text view; double-clicking a value works too"),
    act(None, Group::Edit, "New item after the selection", &[ks(NONE, Key::Insert)], false, "Tree, or the cursor's node in the text view"),
    act(None, Group::Edit, "New item at the start of the container", &[ks(SHIFT, Key::Insert)], false, "Tree, or the cursor's node in the text view"),
    act(None, Group::Edit, "Delete the selected value", &[ks(NONE, Key::Delete)], false, "Tree, or a whole node selected in the text view"),
    act(None, Group::Edit, "Apply the edit dialog", &[ks(CMD, Key::Enter)], false, "Esc cancels"),
    // Ctrl+Shift+Z first: Ctrl+Z also matches it (egui ignores an extra Shift).
    act(Some(Cmd::Redo), Group::Edit, "Redo", &[ks(CMD, Key::Y), ks(CMD_SHIFT, Key::Z)], true, "Redo the last undone change"),
    act(Some(Cmd::Undo), Group::Edit, "Undo", &[ks(CMD, Key::Z)], true, "Undo the last change"),
    act(Some(Cmd::Save), Group::Edit, "Save", &[ks(CMD, Key::S)], true,
        "Write every unsaved change into the file. Until then the file on disk is unchanged; closing or opening another file asks first"),
    act(Some(Cmd::FormatDocument), Group::Edit, "Format Document", &[ks(SHIFT_ALT, Key::F)], true,
        "Pretty-print the whole document (2-space indent, the file's own line ends) as one edit: Ctrl+Z undoes it, Ctrl+S writes it into the file"),
    // ---- Help
    act(Some(Cmd::Palette), Group::Help, "Command palette", &[ks(CMD_SHIFT, Key::P)], true,
        "Every command, searchable by name"),
    act(Some(Cmd::Shortcuts), Group::Help, "Keyboard shortcuts", &[ks(NONE, Key::F1)], true,
        "This list"),
];

pub fn action(cmd: Cmd) -> Option<&'static Action> {
    ACTIONS.iter().find(|a| a.cmd == Some(cmd))
}

/// "Ctrl+Shift+[": egui's own `format` spells brackets out ("OpenBracket"), and its arrow
/// symbols are not in every font, so arrows keep their names.
fn format(k: &KeyboardShortcut) -> String {
    let mac = cfg!(target_os = "macos");
    let key = match k.logical_key {
        Key::ArrowUp | Key::ArrowDown | Key::ArrowLeft | Key::ArrowRight => k.logical_key.name(),
        other => other.symbol_or_name(),
    };
    let mods = ModifierNames::NAMES.format(&k.modifiers, mac);
    if mods.is_empty() {
        key.to_owned()
    } else {
        format!("{mods}+{key}")
    }
}

impl Action {
    /// "Ctrl+Y / Ctrl+Shift+Z", then `extra`; empty without keys.
    pub fn keys_text(&self) -> String {
        let mut parts: Vec<String> = self.keys.iter().map(format).collect();
        if !self.extra.is_empty() {
            parts.push(self.extra.to_owned());
        }
        parts.join(" / ")
    }
}

/// The first shortcut of `cmd`, e.g. "Ctrl+J".
pub fn shortcut(cmd: Cmd) -> Option<String> {
    action(cmd).and_then(|a| a.keys.first()).map(format)
}

/// Opens the links clicked this frame (the jq manual) in the default browser.
///
/// eframe does this only with its `links` feature, which pulls in `webbrowser` and the `url` /
/// ICU stack (~28 crates) for one link; the platform's own opener does the same job. Only
/// http(s) URLs are opened, and the URL is one argument (no shell parses it).
pub fn open_links(ctx: &egui::Context) -> Vec<String> {
    let urls = ctx.output_mut(|o| {
        let mut urls = Vec::new();
        o.commands.retain(|c| match c {
            egui::OutputCommand::OpenUrl(u) => {
                urls.push(u.url.clone());
                false
            }
            _ => true,
        });
        urls
    });
    for url in &urls {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            continue;
        }
        if let Err(e) = launch(url) {
            eprintln!("cannot open {url}: {e}");
        }
    }
    urls
}

#[cfg(not(test))]
fn launch(url: &str) -> std::io::Result<()> {
    use std::process::{Command, Stdio};
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    } else if cfg!(target_os = "macos") {
        Command::new("open")
    } else {
        Command::new("xdg-open")
    };
    cmd.arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
}

/// Tests record the URL instead of starting a browser.
#[cfg(test)]
fn launch(url: &str) -> std::io::Result<()> {
    OPENED.with(|o| o.borrow_mut().push(url.to_owned()));
    Ok(())
}

#[cfg(test)]
thread_local! {
    pub static OPENED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The text view's fold keys: "Ctrl+Shift+[ / Ctrl+Shift+]".
pub fn fold_keys() -> String {
    ACTIONS
        .iter()
        .find(|a| a.group == Group::Text && a.name == "Fold / unfold")
        .map_or_else(String::new, Action::keys_text)
}

/// Tooltip text: "Ctrl+J — help".
pub fn tip(cmd: Cmd) -> String {
    let Some(a) = action(cmd) else {
        return String::new();
    };
    match a.keys_text() {
        k if k.is_empty() => a.help.to_owned(),
        k => format!("{k} — {}", a.help),
    }
}

/// The global shortcuts pressed this frame, most specific first (Ctrl+Shift+Z before Ctrl+Z).
/// `live(cmd)`: whether the app-wide handler takes `cmd`'s keys now (else they stay for the
/// focused field or view).
pub fn pressed(ctx: &egui::Context, live: impl Fn(Cmd) -> bool) -> Vec<Cmd> {
    let mut keys: Vec<(Cmd, &KeyboardShortcut)> = ACTIONS
        .iter()
        .filter(|a| a.global)
        .filter_map(|a| a.cmd.map(|c| (c, a)))
        .filter(|(c, _)| live(*c))
        .flat_map(|(c, a)| a.keys.iter().map(move |k| (c, k)))
        .collect();
    let weight = |m: Modifiers| u8::from(m.shift) + u8::from(m.alt) + u8::from(m.command || m.ctrl);
    keys.sort_by_key(|(_, k)| std::cmp::Reverse(weight(k.modifiers)));
    let mut out = Vec::new();
    ctx.input_mut(|i| {
        for (c, k) in keys {
            if i.consume_shortcut(k) && !out.contains(&c) {
                out.push(c);
            }
        }
    });
    out
}

/// Fuzzy match of `query` in `text`: every query character in order, case ignored. Higher is
/// better: consecutive characters and word starts score more. `None`: no match.
pub fn fuzzy(query: &str, text: &str) -> Option<i32> {
    let q: Vec<char> = query
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect();
    if q.is_empty() {
        return Some(0);
    }
    let t: Vec<char> = text.chars().flat_map(char::to_lowercase).collect();
    let mut score = 0;
    let mut qi = 0;
    let mut prev: Option<usize> = None;
    for (ti, &c) in t.iter().enumerate() {
        let Some(&want) = q.get(qi) else { break };
        if c != want {
            continue;
        }
        let word_start = ti == 0 || t.get(ti - 1).is_some_and(|p| !p.is_alphanumeric());
        score += 1;
        if word_start {
            score += 8;
        }
        if prev.is_some_and(|p| p + 1 == ti) {
            score += 5;
        }
        prev = Some(ti);
        qi += 1;
    }
    (qi == q.len()).then(|| score - i32::try_from(t.len() / 8).unwrap_or(0))
}

/// The palette's entries for `query`, best first (table order on equal score).
pub fn palette_matches(query: &str) -> Vec<&'static Action> {
    let mut hits: Vec<(i32, usize, &'static Action)> = ACTIONS
        .iter()
        .enumerate()
        .filter(|(_, a)| a.cmd.is_some() && a.cmd != Some(Cmd::Palette))
        .filter_map(|(i, a)| {
            // The name counts most; the group and the keys find "jq", "ctrl+j" too.
            let by_name = fuzzy(query, a.name).map(|s| s + 20);
            let by_rest = fuzzy(query, &format!("{} {}", a.group.title(), a.keys_text()));
            by_name.max(by_rest).map(|s| (s, i, a))
        })
        .collect();
    hits.sort_by(|x, y| y.0.cmp(&x.0).then(x.1.cmp(&y.1)));
    hits.into_iter().map(|(_, _, a)| a).collect()
}

#[derive(Default)]
pub struct Palette {
    pub open: bool,
    pub text: String,
    pub selected: usize,
    focus: bool,
}

impl Palette {
    pub fn toggle(&mut self) {
        self.open = !self.open;
        self.text.clear();
        self.selected = 0;
        self.focus = self.open;
    }

    /// Draws the palette; returns the command picked (Enter or click). `avail(cmd)`: `Err(why)`
    /// greys the entry out.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        avail: impl Fn(Cmd) -> Result<(), &'static str>,
    ) -> Option<Result<Cmd, &'static str>> {
        if !self.open {
            return None;
        }
        let list = palette_matches(&self.text);
        self.selected = self.selected.min(list.len().saturating_sub(1));
        // Keys before the field: it would take Enter and the arrows.
        let (down, up, enter, esc) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::NONE, Key::ArrowDown),
                i.consume_key(Modifiers::NONE, Key::ArrowUp),
                i.consume_key(Modifiers::NONE, Key::Enter),
                i.consume_key(Modifiers::NONE, Key::Escape),
            )
        });
        if down && !list.is_empty() {
            self.selected = (self.selected + 1) % list.len();
        }
        if up && !list.is_empty() {
            self.selected = (self.selected + list.len() - 1) % list.len();
        }
        let mut picked = None;
        if enter && let Some(a) = list.get(self.selected) {
            picked = a.cmd;
        }
        let id = egui::Id::unique("jv-palette");
        let area = egui::Modal::default_area(id).anchor(Align2::CENTER_TOP, [0.0, 48.0]);
        let resp = egui::Modal::new(id).area(area).show(ctx, |ui| {
            ui.set_width(520.0_f32.min(ctx.content_rect().width() - 40.0));
            let field = ui.add(
                egui::TextEdit::singleline(&mut self.text)
                    .desired_width(f32::INFINITY)
                    .hint_text("Type a command…"),
            );
            crate::a11y::name(&field, "Command palette");
            if self.focus {
                field.request_focus();
                self.focus = false;
            }
            if field.changed() {
                self.selected = 0;
            }
            ui.add_space(4.0);
            if list.is_empty() {
                ui.weak("No matching command");
            }
            egui::ScrollArea::vertical()
                .max_height(ctx.content_rect().height() * 0.6)
                .show(ui, |ui| {
                    for (i, a) in list.iter().enumerate() {
                        let Some(cmd) = a.cmd else { continue };
                        let ok = avail(cmd);
                        let row = palette_row(ui, a, i == self.selected, ok.is_ok());
                        if i == self.selected && (down || up) {
                            row.scroll_to_me(None);
                        }
                        let row = match ok {
                            Err(why) => row.on_hover_text(why),
                            Ok(()) => row.on_hover_text(a.help),
                        };
                        if row.clicked() {
                            picked = Some(cmd);
                        }
                    }
                });
        });
        if esc || resp.backdrop_response.clicked() {
            self.open = false;
        }
        let cmd = picked?;
        self.open = false;
        Some(avail(cmd).map(|()| cmd))
    }
}

fn palette_row(ui: &mut egui::Ui, a: &Action, selected: bool, enabled: bool) -> egui::Response {
    let h = ui.spacing().interact_size.y + 4.0;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), h), Sense::click());
    let v = ui.visuals();
    if selected || resp.hovered() {
        ui.painter().rect_filled(
            rect,
            3.0,
            v.selection
                .bg_fill
                .gamma_multiply(if selected { 1.0 } else { 0.5 }),
        );
    }
    let color = if enabled {
        v.text_color()
    } else {
        v.weak_text_color()
    };
    let font = egui::TextStyle::Body.resolve(ui.style());
    let left = rect.left_center() + egui::vec2(8.0, 0.0);
    ui.painter().text(
        left,
        Align2::LEFT_CENTER,
        format!("{}: {}", a.group.title(), a.name),
        font.clone(),
        color,
    );
    let keys = a.keys_text();
    if !keys.is_empty() {
        ui.painter().text(
            rect.right_center() - egui::vec2(8.0, 0.0),
            Align2::RIGHT_CENTER,
            &keys,
            font,
            v.weak_text_color(),
        );
    }
    let label = if keys.is_empty() {
        a.name.to_owned()
    } else {
        format!("{} ({keys})", a.name)
    };
    resp.widget_info(|| {
        let mut info = egui::WidgetInfo::labeled(egui::Role::Button, enabled, &label);
        info.selected = Some(selected);
        info
    });
    resp
}

/// The F1 sheet: every action by group. Returns `false` once closed.
pub fn show_shortcuts(ctx: &egui::Context) -> bool {
    let id = egui::Id::unique("jv-shortcuts");
    let mut close = false;
    let r = ctx.content_rect();
    // Anchored at the top with a fixed width: centred, a first frame of unknown size put the
    // sheet half off-screen.
    let area = egui::Modal::default_area(id).anchor(Align2::CENTER_TOP, [0.0, 24.0]);
    // Shown last frame too? A fresh sheet starts at the top: egui keeps (and persists between
    // runs) the scroll offset, so it used to open wherever it was left.
    let frame = ctx.cumulative_frame_nr();
    let fresh = ctx.data_mut(|d| {
        let last = d.get_temp::<u64>(id);
        d.insert_temp(id, frame);
        last.is_none_or(|l| l + 1 < frame)
    });
    let resp = egui::Modal::new(id).area(area).show(ctx, |ui| {
        let width = (r.width() - 48.0).clamp(300.0, 900.0);
        ui.set_width(width);
        ui.set_max_width(width);
        ui.horizontal(|ui| {
            ui.heading("Keyboard shortcuts");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                close = ui.button("Close").on_hover_text("Esc / F1").clicked();
            });
        });
        let mac = if cfg!(target_os = "macos") {
            " (Cmd on macOS)"
        } else {
            ""
        };
        ui.weak(format!(
            "{} finds any command by name{mac}.",
            shortcut(Cmd::Palette).unwrap_or_default()
        ));
        ui.separator();
        let height = (r.height() - 150.0).max(120.0);
        // A solid bar: the default floating one is invisible until hovered.
        ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
        let mut scroll = egui::ScrollArea::vertical()
            .id_salt("jv-shortcuts-scroll")
            // A long list whose end is off-screen: the bar shows there is more.
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
            .max_height(height)
            .min_scrolled_height(height)
            .auto_shrink([false, true]);
        if fresh {
            scroll = scroll.vertical_scroll_offset(0.0);
        }
        scroll.show(ui, |ui| {
            // Fixed key and name columns, so every group lines up; the help wraps.
            let key_w = (width * 0.26).min(220.0);
            let name_w = (width * 0.27).min(240.0);
            for g in Group::ALL {
                ui.add_space(4.0);
                ui.label(RichText::new(g.title()).strong());
                for a in ACTIONS.iter().filter(|a| a.group == g) {
                    let keys = a.keys_text();
                    ui.horizontal_top(|ui| {
                        ui.allocate_ui(egui::vec2(key_w, 0.0), |ui| {
                            ui.set_min_width(key_w);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(if keys.is_empty() { "—" } else { &keys })
                                        .monospace(),
                                )
                                .wrap(),
                            );
                        });
                        ui.allocate_ui(egui::vec2(name_w, 0.0), |ui| {
                            ui.set_min_width(name_w);
                            ui.add(egui::Label::new(a.name).wrap());
                        });
                        ui.add(egui::Label::new(RichText::new(a.help).weak()).wrap());
                    });
                }
            }
        });
    });
    let f1 = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F1));
    !(close || f1 || resp.should_close())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_command_is_in_the_table_once() {
        let mut seen = std::collections::HashSet::new();
        for a in ACTIONS.iter().filter_map(|a| a.cmd) {
            assert!(seen.insert(a), "{a:?} twice");
        }
        assert_eq!(
            seen.len(),
            25,
            "a Cmd variant without a row (or a new one: update the count)"
        );
    }

    #[test]
    fn no_global_key_is_bound_twice() {
        let mut seen = Vec::new();
        for a in ACTIONS.iter().filter(|a| a.global) {
            for k in a.keys {
                assert!(!seen.contains(k), "{} bound twice", format(k));
                seen.push(*k);
            }
        }
    }

    #[test]
    fn shortcuts_read_like_the_docs() {
        let cmd = if cfg!(target_os = "macos") {
            "Cmd"
        } else {
            "Ctrl"
        };
        assert_eq!(shortcut(Cmd::Query).as_deref(), Some(&*format!("{cmd}+J")));
        assert_eq!(
            shortcut(Cmd::Palette).as_deref(),
            Some(&*format!("{cmd}+Shift+P"))
        );
        assert_eq!(shortcut(Cmd::Shortcuts).as_deref(), Some("F1"));
        if !cfg!(target_os = "macos") {
            assert_eq!(
                shortcut(Cmd::FormatDocument).as_deref(),
                Some("Alt+Shift+F")
            );
        }
        assert_eq!(
            shortcut(Cmd::TextView).as_deref(),
            Some(&*format!("{cmd}+2"))
        );
        let fold = action_named("Fold / unfold").keys_text();
        assert_eq!(fold, format!("{cmd}+Shift+[ / {cmd}+Shift+]"));
    }

    fn action_named(name: &str) -> &'static Action {
        ACTIONS.iter().find(|a| a.name == name).unwrap()
    }

    #[test]
    fn fuzzy_prefers_word_starts_and_runs() {
        assert!(
            fuzzy("tv", "Text view").unwrap()
                > fuzzy("tv", "Short arrays on one line").unwrap_or(-99)
        );
        assert_eq!(fuzzy("xyz", "Reload"), None);
        assert_eq!(fuzzy("", "Reload"), Some(0));
        assert_eq!(
            palette_matches("reload").first().map(|a| a.cmd),
            Some(Some(Cmd::Reload))
        );
        assert_eq!(
            palette_matches("jq").first().map(|a| a.group),
            Some(Group::Query)
        );
        assert_eq!(
            palette_matches("undo").first().map(|a| a.cmd),
            Some(Some(Cmd::Undo))
        );
        // The palette does not list itself.
        assert!(
            palette_matches("")
                .iter()
                .all(|a| a.cmd != Some(Cmd::Palette))
        );
    }
}
