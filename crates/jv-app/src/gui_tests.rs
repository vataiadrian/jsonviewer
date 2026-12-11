//! Headless GUI tests: the whole `App` runs in an `egui_kittest` harness (no window, no GPU),
//! widgets are found by their AccessKit label and clicked / typed into like a user would.
//! Background work (indexing, search) runs on real threads, so `settle` steps frames until
//! the app reaches the state under test.
//!
//! When a query fails, `dump` prints the AccessKit tree: every widget with its role, label
//! and rect, so a failure is readable without a screenshot.

use super::*;
use egui::Rect;
use egui_kittest::Harness;
use egui_kittest::kittest::{AccessKitNode, NodeT, Queryable};

/// This run's folder for fixtures, emptied first: Windows reuses process ids, and an earlier
/// run's sidecar next to a fixture would be picked up as pending edits.
fn fixture_dir() -> &'static std::path::Path {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("jv-gui-tests-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    })
}

/// A JSON file of its own for one test (tests run in parallel).
fn fixture(name: &str, body: &str) -> PathBuf {
    let dir = fixture_dir();
    let p = dir.join(name);
    std::fs::write(&p, body).unwrap();
    p
}

fn harness(file: Option<PathBuf>) -> Harness<'static, App> {
    harness_with(file, false)
}

/// `no_mmap`: read with pread, so the test can rewrite the file while it is open (Windows
/// refuses to write a mapped file).
fn harness_with(file: Option<PathBuf>, no_mmap: bool) -> Harness<'static, App> {
    let args = Args {
        file,
        measure_out: None,
        measure_search: None,
        measure_mutate: None,
        screenshot: None,
        no_mmap,
        mmap: false,
        export: None,
    };
    Harness::builder()
        .with_size([1100.0, 760.0])
        // The app draws symbols (↶, ✔) from system fonts loaded on demand; the harness has only
        // egui's bundled fonts and would panic on them.
        .allow_missing_glyphs()
        .build_eframe(move |cc| App::new(cc, args, Instant::now()))
}

/// Steps frames until `done` holds (background threads get real time), then lets the UI settle.
#[track_caller]
fn settle(h: &mut Harness<'_, App>, what: &str, done: impl Fn(&App) -> bool) {
    let t = Instant::now();
    while !done(h.state()) {
        assert!(
            t.elapsed() < Duration::from_secs(20),
            "timed out waiting for: {what}\n{}",
            dump(h)
        );
        h.step();
        std::thread::sleep(Duration::from_millis(2));
    }
    // The last state change may still need a frame or two to show.
    h.run_steps(3);
}

fn indexed(a: &App) -> bool {
    a.doc.as_ref().is_some_and(|d| !d.indexing())
}

/// The AccessKit tree as text, one line per named widget: `Role "label" = value (x,y wxh)`.
fn dump(h: &Harness<'_, App>) -> String {
    fn walk(n: &AccessKitNode<'_>, depth: usize, out: &mut String) {
        let label = n.label().unwrap_or_default();
        let value = n.value().unwrap_or_default();
        // A label's TextRun child repeats its text.
        let run = n.role() == egui::accesskit::Role::TextRun;
        if !run && (!label.is_empty() || !value.is_empty()) {
            let (x, y, w, hh) = n.bounding_box().map_or((0.0, 0.0, 0.0, 0.0), |r| {
                (
                    (r.x0 + r.x1) / 2.0,
                    (r.y0 + r.y1) / 2.0,
                    r.width(),
                    r.height(),
                )
            });
            out.push_str(&format!(
                "{:indent$}{:?} {label:?}{}{} ({x:.0},{y:.0} {w:.0}x{hh:.0})\n",
                "",
                n.role(),
                if value.is_empty() {
                    String::new()
                } else {
                    format!(" = {value:?}")
                },
                if n.is_disabled() { " disabled" } else { "" },
                indent = depth.min(12) * 2,
            ));
        }
        for c in n.children() {
            walk(&c, depth + 1, out);
        }
    }
    let mut out = String::new();
    walk(&h.root().accesskit_node(), 0, &mut out);
    out
}

/// Any widget whose label or value contains `text`.
fn shows(h: &Harness<'_, App>, text: &str) -> bool {
    h.query_all_by(|n| {
        n.label().is_some_and(|l| l.contains(text)) || n.value().is_some_and(|v| v.contains(text))
    })
    .next()
    .is_some()
}

#[test]
fn opening_a_file_shows_it_and_the_view_buttons_switch_views() {
    let f = fixture("views.json", r#"{"hello":"világ","n":[1,2,3]}"#);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    assert!(h.state().error.is_none(), "{:?}", h.state().error);

    h.get_by_label("Tree").click();
    h.run_steps(3);
    assert!(!h.state().text_view);
    // Tree-only toolbar buttons appear, the text view's checkbox goes.
    h.get_by_label("Expand");
    assert!(h.query_by_label("Short arrays on one line").is_none());

    h.get_by_label("Text").click();
    h.run_steps(3);
    assert!(h.state().text_view);
    h.get_by_label("Short arrays on one line");
}

#[test]
fn ctrl_1_and_ctrl_2_switch_views() {
    let f = fixture("keys.json", r#"[1,2,3]"#);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);

    h.key_press_modifiers(Modifiers::COMMAND, Key::Num1);
    h.run_steps(3);
    assert!(!h.state().text_view);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num2);
    h.run_steps(3);
    assert!(h.state().text_view);
}

#[test]
fn ctrl_f_typing_and_enter_finds_the_hit() {
    let f = fixture(
        "search.json",
        r#"{"a":{"name":"alpha"},"b":{"name":"beta"},"c":{"name":"alphabet"}}"#,
    );
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);

    h.key_press_modifiers(Modifiers::COMMAND, Key::F);
    h.run_steps(3);
    assert!(h.state().search.open, "Ctrl+F opens the search bar");
    // The search field has the focus: typing goes there.
    h.get_by_role(egui::accesskit::Role::TextInput)
        .type_text("alpha");
    h.run_steps(2);
    h.key_press(Key::Enter);
    settle(&mut h, "search finished", |a| {
        a.search.query.is_some() && a.search.done
    });
    assert_eq!(h.state().search.total, 2, "alpha + alphabet");
    // The bar reports it as a user reads it.
    assert!(shows(&h, "2 hits"), "no hit count label:\n{}", dump(&h));
    // Next > walks the hits.
    h.get_by_label("Next >").click();
    h.run_steps(3);
    assert!(h.state().search.current.is_some());
    // The bar's Close button hides it.
    h.get_by_label("Close").click();
    h.run_steps(3);
    assert!(!h.state().search.open);
}

#[test]
fn a_missing_file_shows_an_error_not_a_panic() {
    let f = std::env::temp_dir().join("jv-gui-tests-does-not-exist.json");
    let mut h = harness(Some(f));
    h.run_steps(5);
    assert!(h.state().doc.is_none());
    let e = h.state().error.clone().unwrap_or_default();
    assert!(e.starts_with("Could not open"), "{e}");
}

/// Tree view, editor mode, select the `row`-th row (1 = first child of the root) and edit its
/// value to `value` through F2 and the dialog's "Save to sidecar", as a user would.
#[track_caller]
fn edit_value(h: &mut Harness<'_, App>, row: usize, value: &str) {
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num1);
    h.run_steps(2);
    if !h.state().editing {
        h.key_press_modifiers(Modifiers::COMMAND, Key::E);
        h.run_steps(3);
    }
    assert!(
        h.state().editing,
        "Ctrl+E: editor mode
{}",
        dump(h)
    );
    // The first Down selects the root row, each further one the next row.
    for _ in 0..=row {
        h.key_press(Key::ArrowDown);
        h.run_steps(2);
    }
    h.key_press(Key::F2);
    h.run_steps(3);
    assert!(
        h.state().dialog.is_some(),
        "F2 opens the edit dialog
{}",
        dump(h)
    );
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    h.run_steps(1);
    h.get_by(|n| n.role() == egui::accesskit::Role::MultilineTextInput || n.is_focused())
        .type_text(value);
    h.run_steps(2);
    h.get_by_label("Save to sidecar").click();
    h.run_steps(3);
    assert!(h.state().dialog.is_none(), "{}", dump(h));
}

fn pending(a: &App) -> usize {
    a.doc.as_ref().map_or(0, |d| d.src.map.pending())
}

fn sidecar_of(f: &std::path::Path) -> PathBuf {
    jv_core::edit::sidecar::beside(f)
}

/// Retest "edit + commit": tree, editor mode, F2 on a value, new value, save to the sidecar,
/// Commit to .json; the file on disk has the new value and the sidecar is gone.
#[test]
fn editing_a_value_and_committing_writes_the_file() {
    let f = fixture("edit.json", r#"{"version": 41, "name": "x"}"#);
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);
    edit_value(&mut h, 1, "42");
    assert_eq!(pending(h.state()), 1);
    assert!(sidecar_of(&f).exists(), "the edit is kept in the sidecar");

    h.get_by_label("Commit to .json").click();
    settle(&mut h, "commit finished", |a| pending(a) == 0);
    let on_disk = std::fs::read_to_string(&f).unwrap();
    let v: serde_json::Value = serde_json::from_str(&on_disk).unwrap();
    assert_eq!(v["version"], 42, "{on_disk}");
    assert_eq!(v["name"], "x");
    assert!(
        !sidecar_of(&f).exists(),
        "the sidecar is removed after the commit"
    );
}

/// Steps until the UI map file contains every one of `needles` (it is rewritten at most every
/// 100 ms), and returns it.
#[track_caller]
fn map_with(h: &mut Harness<'_, App>, path: &std::path::Path, needles: &[&str]) -> String {
    let t = Instant::now();
    loop {
        h.step();
        let s = std::fs::read_to_string(path).unwrap_or_default();
        if needles.iter().all(|n| s.contains(n)) {
            return s;
        }
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "map lacks {needles:?}:\n{s}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// `JV_UI_MAP`: toolbar widgets come from AccessKit, tree rows and text lines from the views'
/// own painting; the file is valid JSON and a driver finds things in it by name.
#[test]
fn the_ui_map_lists_widgets_tree_rows_and_text_lines() {
    let f = fixture("map.json", r#"{"hello":"világ","n":[1,2,3]}"#);
    let map = f.with_extension("map.json");
    let mut h = harness(Some(f));
    let ctx = h.ctx.clone();
    h.state_mut().ui_map = Some(crate::ui_map::UiMap::to_file(&ctx, map.clone()));
    settle(&mut h, "index finished", indexed);

    h.key_press_modifiers(Modifiers::COMMAND, Key::Num1);
    let s = map_with(&mut h, &map, &["\"kind\":\"row\"", "hello"]);
    let v: serde_json::Value = serde_json::from_str(&s).unwrap_or_else(|e| panic!("{e}: {s}"));
    let widgets = v["widgets"].as_array().unwrap();
    let open = widgets
        .iter()
        .find(|w| w["name"] == "Open…")
        .unwrap_or_else(|| panic!("no Open… button: {s}"));
    assert_eq!(open["role"], "Button");
    let r = open["rect"].as_array().unwrap();
    assert_eq!(r.len(), 4);
    assert!(r[2].as_f64().unwrap() > 0.0 && r[3].as_f64().unwrap() > 0.0);
    assert!(widgets.iter().any(|w| w["name"] == "Tree"), "{s}");
    let rows: Vec<&str> = v["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["kind"] == "row")
        .filter_map(|c| c["name"].as_str())
        .collect();
    assert!(
        rows.iter()
            .any(|r| r.contains("hello") && r.contains("világ")),
        "{rows:?}"
    );

    h.key_press_modifiers(Modifiers::COMMAND, Key::Num2);
    let s = map_with(&mut h, &map, &["\"kind\":\"line\"", "\"1: {"]);
    assert!(!s.contains("\"kind\":\"row\""), "the tree is gone: {s}");
    let _ = std::fs::remove_file(&map);
}

/// Every clickable widget's name and rect, from the AccessKit tree.
fn clickables(h: &Harness<'_, App>) -> Vec<(String, Rect)> {
    use egui::accesskit::Role;
    h.query_all_by(|n| {
        matches!(
            n.role(),
            Role::Button | Role::CheckBox | Role::Switch | Role::RadioButton | Role::ComboBox
        )
    })
    .filter_map(|n| {
        let n = n.accesskit_node();
        let b = n.bounding_box()?;
        let name = n.label().or(n.value()).unwrap_or_default();
        Some((
            name,
            Rect::from_min_max(
                egui::pos2(b.x0 as f32, b.y0 as f32),
                egui::pos2(b.x1 as f32, b.y1 as f32),
            ),
        ))
    })
    .collect()
}

/// Retest "toolbar at 840 px": no two buttons of the toolbar or the search bar overlap or
/// stick out of the window, in either view, editor mode on or off.
#[test]
fn toolbar_buttons_never_overlap_in_a_narrow_window() {
    let f = fixture("narrow.json", r#"{"a":[1,2,3],"b":{"c":"d"}}"#);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    h.key_press_modifiers(Modifiers::COMMAND, Key::F);
    h.run_steps(3);
    for width in [1100.0, 840.0] {
        h.set_size(egui::vec2(width, 760.0));
        for (view, editing) in [
            (Key::Num1, false),
            (Key::Num2, false),
            (Key::Num1, true),
            (Key::Num2, true),
        ] {
            h.key_press_modifiers(Modifiers::COMMAND, view);
            h.run_steps(2);
            if h.state().editing != editing {
                h.key_press_modifiers(Modifiers::COMMAND, Key::E);
            }
            h.run_steps(4);
            let bars: Vec<(String, Rect)> = clickables(&h)
                .into_iter()
                .filter(|(_, r)| r.center().y < 90.0 && r.is_positive())
                .collect();
            assert!(bars.len() >= 5, "{width}: toolbar not found\n{}", dump(&h));
            for (i, (an, a)) in bars.iter().enumerate() {
                assert!(
                    a.right() <= width + 0.5,
                    "{width} px, {view:?}, editing {editing}: {an:?} sticks out ({a:?})\n{}",
                    dump(&h)
                );
                for (bn, b) in &bars[i + 1..] {
                    let o = a.intersect(*b);
                    assert!(
                        !(o.width() > 1.0 && o.height() > 1.0),
                        "{width} px, {view:?}, editing {editing}: {an:?} {a:?} overlaps {bn:?} {b:?}"
                    );
                }
            }
        }
    }
}

/// QA "same file in two windows": the second window sees the first one's live sidecar as
/// busy, cannot set it aside or edit, and the first window's edit commits untouched.
#[test]
fn a_second_window_on_the_same_file_leaves_the_first_ones_edits_alone() {
    let f = fixture("two.json", r#"{"v": 1, "w": 2}"#);
    let mut a = harness(Some(f.clone()));
    settle(&mut a, "A indexed", indexed);
    edit_value(&mut a, 1, "11");
    assert_eq!(pending(a.state()), 1);

    let mut b = harness(Some(f.clone()));
    settle(&mut b, "B indexed", indexed);
    let busy = b
        .state()
        .doc
        .as_ref()
        .and_then(|d| d.edit.conflict.as_ref())
        .is_some_and(|c| c.busy);
    assert!(busy, "B sees a busy sidecar\n{}", dump(&b));
    assert!(shows(&b, "cannot be applied"), "{}", dump(&b));
    assert!(
        b.query_by_label("Set sidecar aside (.bak)").is_none(),
        "a live sidecar is never set aside"
    );
    b.key_press_modifiers(Modifiers::COMMAND, Key::E);
    b.run_steps(3);
    assert!(!b.state().editing, "{:?}", b.state().status);
    drop(b);

    a.get_by_label("Commit to .json").click();
    settle(&mut a, "A committed", |s| pending(s) == 0);
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
    assert_eq!(v["v"], 11);
    assert_eq!(v["w"], 2);
}

/// New-user test: a read-only file refuses editor mode up front, with the reason on screen.
#[test]
fn a_read_only_file_refuses_editor_mode_with_the_reason() {
    let f = fixture("ro.json", r#"{"a": 1}"#);
    let mut perm = std::fs::metadata(&f).unwrap().permissions();
    perm.set_readonly(true);
    std::fs::set_permissions(&f, perm.clone()).unwrap();
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);
    h.key_press_modifiers(Modifiers::COMMAND, Key::E);
    h.run_steps(3);
    let editing = h.state().editing;
    let on_screen = shows(&h, "read-only");
    let tree = dump(&h);
    #[allow(clippy::permissions_set_readonly_false)]
    perm.set_readonly(false);
    std::fs::set_permissions(&f, perm).unwrap();
    // As root (some Linux containers) the file stays writable: nothing to refuse then.
    if editing && std::fs::OpenOptions::new().write(true).open(&f).is_ok() && cfg!(unix) {
        return;
    }
    assert!(!editing, "editor mode refused");
    assert!(on_screen, "the reason is on screen\n{tree}");
}

/// Ctrl+Z on the only edit: the sidecar is deleted, the banner goes, the file is untouched.
#[test]
fn undoing_the_only_edit_removes_the_sidecar() {
    let body = r#"{"a": 1, "b": 2}"#;
    let f = fixture("undo.json", body);
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);
    edit_value(&mut h, 2, "3");
    assert_eq!(pending(h.state()), 1);
    assert!(shows(&h, "uncommitted modification"), "{}", dump(&h));
    h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    settle(&mut h, "undone", |a| pending(a) == 0);
    assert!(!sidecar_of(&f).exists());
    assert!(!shows(&h, "uncommitted modification"), "{}", dump(&h));
    assert_eq!(std::fs::read_to_string(&f).unwrap(), body);
}

/// Retest "Ctrl+1 from the text cursor": Ctrl+G to a line in the text view, then Ctrl+1
/// selects that line's node in the tree.
#[test]
fn ctrl_g_then_ctrl_1_selects_the_text_cursors_node_in_the_tree() {
    let f = fixture(
        "goto.json",
        "{\n  \"a\": 1,\n  \"b\": {\n    \"c\": 2,\n    \"d\": 3\n  }\n}\n",
    );
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num2);
    h.run_steps(3);
    // Every value on its own line, as in the file (the default puts {"c": 2, "d": 3} on one).
    if h.state().inline {
        h.get_by_label("Short arrays on one line").click();
        h.run_steps(3);
    }
    assert!(!h.state().inline);
    h.key_press_modifiers(Modifiers::COMMAND, Key::G);
    h.run_steps(3);
    h.get_by_role(egui::accesskit::Role::TextInput)
        .type_text("5");
    h.run_steps(2);
    h.key_press(Key::Enter);
    h.run_steps(4);
    let line = h.state().doc.as_ref().map(|d| d.text.cursor.line);
    assert_eq!(line, Some(4), "Ctrl+G 5: cursor on line 5\n{}", dump(&h));
    assert!(shows(&h, "Ln 5"), "{}", dump(&h));

    h.key_press_modifiers(Modifiers::COMMAND, Key::Num1);
    h.run_steps(4);
    let sel = h.state().doc.as_ref().and_then(|d| d.view.selected.clone());
    // Root, then "b" (child 1), then "d" (child 1).
    assert_eq!(sel, Some(vec![0, 1, 1]), "{}", dump(&h));
}

// ---------------- Discoverability: palette, F1 sheet, welcome, jq examples ----------------

#[test]
fn the_palette_finds_and_runs_a_command_and_keeps_the_arrows_from_the_view() {
    let f = fixture("palette.json", r#"{"a":[1,2,3],"b":{"c":"d"}}"#);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num2);
    h.run_steps(2);
    let cursor = h.state().doc.as_ref().map(|d| d.text.cursor);

    h.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::P);
    h.run_steps(3);
    assert!(h.state().palette.open, "Ctrl+Shift+P opens the palette");
    // The arrows move the palette's selection, not the text cursor under it.
    h.key_press(Key::ArrowDown);
    h.run_steps(2);
    assert_eq!(h.state().palette.selected, 1);
    assert_eq!(h.state().doc.as_ref().map(|d| d.text.cursor), cursor);

    h.get_by_label("Command palette").type_text("tree vi");
    h.run_steps(3);
    assert_eq!(
        h.state().palette.selected,
        0,
        "typing starts from the best match"
    );
    // The row shows the shortcut next to the name.
    assert!(
        shows(&h, "Tree view (Ctrl+1)") || cfg!(target_os = "macos"),
        "{}",
        dump(&h)
    );
    h.key_press(Key::Enter);
    h.run_steps(3);
    assert!(!h.state().palette.open);
    assert!(!h.state().text_view, "the palette ran Tree view");

    // Esc closes it without running anything.
    h.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::P);
    h.run_steps(3);
    h.key_press(Key::Escape);
    h.run_steps(3);
    assert!(!h.state().palette.open);
    assert!(!h.state().text_view);
}

#[test]
fn the_palette_greys_out_what_cannot_run_and_says_why() {
    let mut h = harness(None);
    h.run_steps(3);
    h.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::P);
    h.run_steps(3);
    h.get_by_label("Command palette").type_text("undo");
    h.run_steps(3);
    let undo = h
        .query_all_by(|n| n.label().is_some_and(|l| l.starts_with("Undo (")))
        .next()
        .unwrap_or_else(|| panic!("no Undo row\n{}", dump(&h)));
    assert!(
        undo.accesskit_node().is_disabled(),
        "Undo without a file is greyed out"
    );
    h.key_press(Key::Enter);
    h.run_steps(3);
    assert!(!h.state().palette.open);
    let status = h.state().status.as_ref().map(|(m, _)| m.clone());
    assert_eq!(
        status.as_deref(),
        Some("Turn on editor mode first (Ctrl+E)")
    );
}

#[test]
fn f1_lists_every_action_with_its_keys() {
    let mut h = harness(None);
    h.run_steps(3);
    h.key_press(Key::F1);
    h.run_steps(3);
    assert!(h.state().shortcuts_open, "F1 opens the sheet");
    for a in crate::actions::ACTIONS {
        assert!(shows(&h, a.name), "{:?} missing from the sheet", a.name);
        let keys = a.keys_text();
        assert!(keys.is_empty() || shows(&h, &keys), "{keys:?} missing");
    }
    // F1 again (or Esc) closes it.
    h.key_press(Key::F1);
    h.run_steps(3);
    assert!(!h.state().shortcuts_open);
    h.key_press(Key::F1);
    h.run_steps(3);
    h.key_press(Key::Escape);
    h.run_steps(3);
    assert!(!h.state().shortcuts_open);
}

#[test]
fn the_empty_window_teaches_the_first_keys() {
    let mut h = harness(None);
    h.run_steps(3);
    for what in [
        "every command, searchable by name",
        "all keyboard shortcuts",
        "jq filters",
        "Open a file…",
    ] {
        assert!(
            shows(&h, what),
            "{what:?} not on the welcome screen\n{}",
            dump(&h)
        );
    }
    h.query_all_by(|n| {
        n.label()
            .is_some_and(|l| l.contains("all keyboard shortcuts"))
    })
    .next()
    .unwrap()
    .click();
    h.run_steps(3);
    assert!(h.state().shortcuts_open, "the tip is a button too");
}

#[test]
fn jq_examples_fill_the_filter_and_the_help_box_links_the_manual() {
    let f = fixture(
        "jq.json",
        r#"[{"status":"error","id":1},{"status":"ok","id":2}]"#,
    );
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    h.key_press_modifiers(Modifiers::COMMAND, Key::J);
    h.run_steps(3);
    h.get_by_label("jq examples").click();
    h.run_steps(3);
    let first = &crate::query::EXAMPLES[0];
    h.get_by_label(&format!("{} — {}", first.label, first.what))
        .click();
    h.run_steps(3);
    assert_eq!(h.state().query.text, first.code);

    h.get_by_label("jq syntax help").click();
    h.run_steps(3);
    assert!(shows(&h, "jq in short"), "{}", dump(&h));
    assert!(shows(&h, "jq manual"));
    h.get_by_label("Hide").click();
    h.run_steps(3);
    assert!(!h.state().query.help);
}

#[test]
fn redo_still_wins_over_undo_on_ctrl_shift_z() {
    let f = fixture("redo.json", r#"{"v": 1}"#);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    assert!(h.state().cmd_available(Cmd::Undo).is_err());
    // Both chords map to distinct commands; the more specific one is consumed first.
    let redo = crate::actions::action(Cmd::Redo).unwrap();
    let undo = crate::actions::action(Cmd::Undo).unwrap();
    assert!(
        redo.keys
            .iter()
            .any(|k| k.modifiers.shift && k.logical_key == Key::Z)
    );
    assert!(undo.keys.iter().all(|k| !k.modifiers.shift));
}

/// QA: "the jq manual link opened nothing" (eframe opens links only with its `links` feature).
#[test]
fn the_jq_manual_link_and_command_open_the_browser() {
    let f = fixture("manual.json", r#"[{"id":1}]"#);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    crate::actions::OPENED.with(|o| o.borrow_mut().clear());
    h.key_press_modifiers(Modifiers::COMMAND, Key::J);
    h.run_steps(3);
    h.get_by_label("jq syntax help").click();
    h.run_steps(3);
    h.get_by_label("jq manual").click();
    h.run_steps(3);
    let opened = crate::actions::OPENED.with(|o| o.borrow().clone());
    assert_eq!(opened, [crate::actions::JQ_MANUAL], "the link click");

    h.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::P);
    h.run_steps(3);
    h.get_by_label("Command palette").type_text("jq manual");
    h.run_steps(3);
    h.key_press(Key::Enter);
    h.run_steps(3);
    let opened = crate::actions::OPENED.with(|o| o.borrow().clone());
    assert_eq!(opened.len(), 2, "the palette command: {opened:?}");
}

/// QA "Close cut off": in a narrow window the jq panel's buttons wrap onto a second row, and
/// every one of them (Close included) stays inside the window.
#[test]
fn the_jq_panel_buttons_stay_inside_a_narrow_window() {
    let f = fixture("narrowjq.json", r#"[{"id":1}]"#);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    h.key_press_modifiers(Modifiers::COMMAND, Key::J);
    h.run_steps(3);
    for width in [1100.0, 840.0, 620.0] {
        h.set_size(egui::vec2(width, 760.0));
        h.run_steps(4);
        for name in ["Close", "Run", "jq examples", "Whole-file mutation…"] {
            let r = h
                .query_all_by(|n| n.label().is_some_and(|l| l == name))
                .filter_map(|n| n.accesskit_node().bounding_box())
                .find(|r| r.y0 > 200.0)
                .unwrap_or_else(|| panic!("{width}: no {name:?}\n{}", dump(&h)));
            assert!(
                r.x1 <= f64::from(width) + 0.5,
                "{width} px: {name:?} sticks out ({r:?})\n{}",
                dump(&h)
            );
        }
    }
}

// ---------------- Pre-v0.4.0 retest findings ----------------

fn status(a: &App) -> String {
    a.status
        .as_ref()
        .map(|(m, _)| m.clone())
        .unwrap_or_default()
}

#[test]
fn ctrl_c_right_after_opening_copies_the_cursors_node() {
    let f = fixture("copy-fresh.json", r#"{"a": 1, "b": [1, 2]}"#);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    assert!(h.state().text_view);
    h.event(egui::Event::Copy);
    h.run_steps(1);
    let copied: Vec<_> = h
        .output()
        .platform_output
        .commands
        .iter()
        .filter_map(|c| match c {
            egui::OutputCommand::CopyText(t) => Some(t.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(copied.len(), 1, "one copy, the root: {copied:?}");
    assert!(copied[0].contains("\"b\""), "{copied:?}");
    assert!(
        status(h.state()).starts_with("Copied"),
        "{}",
        status(h.state())
    );
}

#[test]
fn delete_in_the_text_view_removes_the_cursors_value() {
    let f = fixture("del-text.json", "{\n  \"a\": 1,\n  \"b\": 2\n}\n");
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    assert!(h.state().text_view);
    h.key_press_modifiers(Modifiers::COMMAND, Key::E);
    h.run_steps(3);
    assert!(h.state().editing, "{}", status(h.state()));
    if h.state().inline {
        h.get_by_label("Short arrays on one line").click();
        h.run_steps(3);
    }
    h.key_press(Key::ArrowDown);
    h.run_steps(2);
    h.key_press(Key::Delete);
    settle(&mut h, "the delete is pending", |a| {
        pending(a) == 1 || status(a).starts_with("Cannot")
    });
    assert_eq!(pending(h.state()), 1, "{}", status(h.state()));
    assert!(status(h.state()).contains("undo"), "{}", status(h.state()));
}

/// The top edge of the widget labelled exactly `label` (the first one).
fn top_of(h: &Harness<'_, App>, label: &str) -> f64 {
    h.query_all_by(|n| n.label() == Some(label.into()) || n.value() == Some(label.into()))
        .find_map(|n| n.accesskit_node().bounding_box())
        .map_or(f64::NAN, |r| r.y0)
}

#[test]
fn the_shortcut_sheet_opens_at_the_top_even_after_scrolling() {
    // A file open, so no welcome text repeats the group names.
    let mut h = harness(Some(fixture("sheet.json", "[1]")));
    settle(&mut h, "index finished", indexed);
    // A short window: the sheet scrolls.
    h.set_size(egui::vec2(900.0, 420.0));
    h.run_steps(3);
    h.key_press(Key::F1);
    h.run_steps(3);
    let top = top_of(&h, "File");
    assert!(
        top > 0.0 && top < 200.0,
        "File group at the top: {top}\n{}",
        dump(&h)
    );
    // Scrolled down, closed, reopened: at the top again.
    h.event(egui::Event::PointerMoved(egui::pos2(450.0, 250.0)));
    for _ in 0..20 {
        h.event(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, -5.0),
            modifiers: Modifiers::NONE,
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
        });
        h.run_steps(1);
    }
    h.run_steps(10);
    assert!(
        top_of(&h, "File") < top - 50.0,
        "the wheel scrolled the sheet"
    );
    h.key_press(Key::F1);
    h.run_steps(3);
    h.key_press(Key::F1);
    h.run_steps(3);
    let again = top_of(&h, "File");
    assert!(
        (again - top).abs() < 1.0,
        "reopened at {again}, first at {top}"
    );
}

/// Every named widget in the band `y0..y1`: label (or value) and rect.
fn widgets_in(h: &Harness<'_, App>, y0: f32, y1: f32) -> Vec<(String, Rect)> {
    use egui::accesskit::Role;
    h.query_all_by(|n| {
        n.role() != Role::TextRun
            && (n.label().is_some_and(|l| !l.is_empty())
                || n.value().is_some_and(|v| !v.is_empty()))
    })
    .filter_map(|n| {
        let n = n.accesskit_node();
        let b = n.bounding_box()?;
        let r = Rect::from_min_max(
            egui::pos2(b.x0 as f32, b.y0 as f32),
            egui::pos2(b.x1 as f32, b.y1 as f32),
        );
        let name = n
            .label()
            .filter(|l| !l.is_empty())
            .or(n.value())
            .unwrap_or_default();
        (r.center().y > y0 && r.center().y < y1 && r.is_positive()).then_some((name, r))
    })
    .collect()
}

#[track_caller]
fn assert_apart(h: &Harness<'_, App>, what: &str, width: f32, items: &[(String, Rect)]) {
    for (i, (an, a)) in items.iter().enumerate() {
        assert!(
            a.left() >= -0.5 && a.right() <= width + 0.5,
            "{what}: {an:?} sticks out ({a:?})\n{}",
            dump(h)
        );
        for (bn, b) in &items[i + 1..] {
            let o = a.intersect(*b);
            assert!(
                !(o.width() > 1.0 && o.height() > 1.0),
                "{what}: {an:?} {a:?} overlaps {bn:?} {b:?}"
            );
        }
    }
}

#[test]
fn a_380_px_window_keeps_the_toolbar_status_bar_and_jq_help_usable() {
    let f = fixture("w380.json", r#"{"a":[1,2,3],"b":{"c":"d"}}"#);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    let (width, height) = (380.0, 700.0);
    h.set_size(egui::vec2(width, height));
    for (view, editing) in [(Key::Num2, false), (Key::Num1, false), (Key::Num2, true)] {
        h.key_press_modifiers(Modifiers::COMMAND, view);
        h.run_steps(2);
        if h.state().editing != editing {
            h.key_press_modifiers(Modifiers::COMMAND, Key::E);
        }
        h.run_steps(4);
        let what = format!("{view:?}, editing {editing}");
        // Every toolbar button there and inside the window (on a second row if need be).
        let bar: Vec<_> = clickables(&h)
            .into_iter()
            .filter(|(_, r)| r.center().y < 110.0 && r.is_positive())
            .collect();
        for name in [
            "Open…",
            "Search",
            "Query (jq)",
            "Edit",
            "Light theme",
            "No mmap",
        ] {
            assert!(
                bar.iter().any(|(n, _)| n == name),
                "{what}: no {name:?} in the toolbar\n{}",
                dump(&h)
            );
        }
        assert_apart(&h, &format!("toolbar, {what}"), width, &bar);
        // The status bar: nothing overlaps, nothing runs off the edge.
        let status = widgets_in(&h, height - 26.0, height);
        assert!(!status.is_empty(), "{what}: no status bar\n{}", dump(&h));
        assert_apart(&h, &format!("status bar, {what}"), width, &status);
    }
    // A message in the status bar, then the jq panel and its help box.
    h.event(egui::Event::Copy);
    h.run_steps(2);
    let status = widgets_in(&h, height - 26.0, height);
    assert!(
        status.iter().any(|(n, _)| n.starts_with("Copied")),
        "{}",
        dump(&h)
    );
    assert_apart(&h, "status bar with a message", width, &status);
    h.key_press_modifiers(Modifiers::COMMAND, Key::J);
    h.run_steps(4);
    if !shows(&h, "jq in short") {
        h.get_by_label("jq syntax help").click();
        h.run_steps(3);
    }
    assert!(shows(&h, "jq in short"), "{}", dump(&h));
    for name in ["Hide", "Close", "Run"] {
        let r = h
            .query_all_by(|n| n.label().is_some_and(|l| l == name))
            .filter_map(|n| n.accesskit_node().bounding_box())
            .next()
            .unwrap_or_else(|| panic!("no {name:?}\n{}", dump(&h)));
        assert!(
            r.x1 <= f64::from(width) + 0.5,
            "{name:?} sticks out ({r:?})\n{}",
            dump(&h)
        );
    }
    for (code, _) in crate::query::SYNTAX {
        let r = h
            .query_all_by(|n| {
                n.value().is_some_and(|v| v == *code) || n.label().is_some_and(|l| l == *code)
            })
            .filter_map(|n| n.accesskit_node().bounding_box())
            .next()
            .unwrap_or_else(|| panic!("no {code:?}\n{}", dump(&h)));
        assert!(
            r.x1 <= f64::from(width) + 0.5,
            "{code:?} sticks out ({r:?})"
        );
    }
}

/// The selected text of the text view (its whole lines as shown, then the columns).
fn text_selection(h: &Harness<'_, App>) -> Option<(u64, usize, usize)> {
    let t = &h.state().doc.as_ref()?.text;
    let a = t.anchor?;
    (a.line == t.cursor.line).then_some((a.line, a.col.min(t.cursor.col), a.col.max(t.cursor.col)))
}

#[test]
fn a_search_hit_is_selected_in_its_line() {
    let f = fixture(
        "hit.json",
        "{\n  \"id\": 1,\n  \"name\": \"xyzabc\",\n  \"abc-key\": \"é abc\"\n}\n",
    );
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    assert!(h.state().text_view);
    h.key_press_modifiers(Modifiers::COMMAND, Key::F);
    h.run_steps(3);
    h.get_by_role(egui::accesskit::Role::TextInput)
        .type_text("abc");
    h.run_steps(2);
    h.key_press(Key::Enter);
    settle(&mut h, "search finished", |a| {
        a.search.query.is_some() && a.search.done
    });
    assert_eq!(
        h.state().search.total,
        3,
        "in a value, in a key, after an é"
    );
    h.run_steps(3);
    // Short containers on one line (the default): the root is `{"id": 1, "name": "xyzabc", …`.
    assert!(h.state().inline);
    assert_eq!(text_selection(&h), Some((0, 22, 25)), "{}", dump(&h));
    // Every value on its own line.
    h.get_by_label("Short arrays on one line").click();
    h.run_steps(3);
    let next = |h: &mut Harness<'_, App>| {
        h.get_by_label("Next >").click();
        h.run_steps(4);
        text_selection(h)
    };
    // `  "abc-key": "é abc"`: in the key, column 3.
    assert_eq!(next(&mut h), Some((3, 3, 6)));
    // After `"é ` in the value: characters, not bytes.
    assert_eq!(next(&mut h), Some((3, 16, 19)));
    // `  "name": "xyzabc",`: the value's quote at column 10, "abc" at 14..17.
    assert_eq!(next(&mut h), Some((2, 14, 17)));
    // Ctrl+C copies the match.
    h.event(egui::Event::Copy);
    h.run_steps(1);
    assert!(
        status(h.state()).starts_with("Copied"),
        "{}",
        status(h.state())
    );
}

// ---------------- v0.4.0 confirmation retest: Ctrl+C on a big node ----------------

/// `{"users": [ ... ], "small": {...}}` with `users` a little over `mib` MiB of JSON.
fn big_users(name: &str, mib: usize) -> PathBuf {
    let rec = r#"{"id":1234567,"name":"Example User","email":"user@example.com","tags":["a","b"]}"#;
    let n = mib * 1024 * 1024 / (rec.len() + 1) + 1;
    let mut body = String::with_capacity(n * (rec.len() + 1) + 64);
    body.push_str("{\"users\":[");
    for i in 0..n {
        if i > 0 {
            body.push(',');
        }
        body.push_str(rec);
    }
    body.push_str("],\"small\":{\"a\":1}}");
    fixture(name, &body)
}

/// What the last frames put on the clipboard.
fn copied(h: &Harness<'_, App>) -> Vec<String> {
    h.output()
        .platform_output
        .commands
        .iter()
        .filter_map(|c| match c {
            egui::OutputCommand::CopyText(t) => Some(t.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn ctrl_c_on_a_node_over_the_limit_says_so_in_the_tree_and_the_text_view() {
    let f = big_users("big-copy.json", 17);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    // The exact repro: tree view, the "users" row selected, Ctrl+C.
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num1);
    h.run_steps(3);
    // Nothing selected yet: a reason, not silence.
    h.state_mut().doc.as_mut().unwrap().view.selected = None;
    h.run_steps(1);
    h.event(egui::Event::Copy);
    h.run_steps(1);
    assert!(
        status(h.state()).starts_with("Nothing copied"),
        "{}",
        status(h.state())
    );
    h.state_mut().doc.as_mut().unwrap().view.selected = Some(vec![0, 0]);
    h.run_steps(2);
    h.event(egui::Event::Copy);
    h.run_steps(1);
    assert!(copied(&h).is_empty(), "nothing copied");
    let msg = status(h.state());
    assert!(
        msg.starts_with("Not copied: the value is about 17.") && msg.contains("16.0 MiB"),
        "{msg}"
    );
    // The window keeps working (it used to wait on a Save dialog).
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num2);
    h.run_steps(3);
    assert!(h.state().text_view);
    // Text view right after opening: the cursor on the root.
    let f = big_users("big-copy-text.json", 17);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    assert!(h.state().text_view);
    h.event(egui::Event::Copy);
    h.run_steps(1);
    assert!(copied(&h).is_empty());
    assert!(
        status(h.state()).starts_with("Not copied"),
        "{}",
        status(h.state())
    );
}

#[test]
fn one_limit_for_every_copy_a_12_mib_node_copies_a_17_mib_selection_does_not() {
    let f = big_users("mid-copy.json", 12);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    h.state_mut().doc.as_mut().unwrap().view.selected = Some(vec![0, 0]);
    h.run_steps(2);
    h.event(egui::Event::Copy);
    h.run_steps(1);
    let c = copied(&h);
    assert_eq!(c.len(), 1);
    assert!(c[0].len() > 12 << 20, "{}", c[0].len());
    assert!(
        status(h.state()).starts_with("Copied"),
        "{}",
        status(h.state())
    );
    // The whole 12 MiB document selected is under the limit too; a 17 MiB one is not.
    let f = big_users("sel-copy.json", 17);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    h.run_steps(1);
    h.event(egui::Event::Copy);
    h.run_steps(1);
    assert!(copied(&h).is_empty());
    let msg = status(h.state());
    assert!(
        msg.starts_with("Not copied: the selection is about 17.") && msg.contains("16.0 MiB"),
        "{msg}"
    );
}

/// Opens the jq panel on `f`, types `filter` and runs it (the worker is the app built next to
/// the test binary), then waits for the run to end.
fn jq_run(h: &mut Harness<'_, App>, filter: &str) {
    if !h.state().query.open {
        h.key_press_modifiers(Modifiers::COMMAND, Key::J);
        h.run_steps(3);
    }
    h.state_mut().query.text.clear();
    // The field takes the keys once it has the focus again (the panel gives it after a run).
    h.state_mut().query.focus = true;
    h.run_steps(2);
    h.get_by_label("jq filter").type_text(filter);
    h.run_steps(2);
    assert_eq!(h.state().query.text, filter);
    h.query_all_by(|n| n.label().is_some_and(|l| l == "Run"))
        .last()
        .unwrap_or_else(|| panic!("no Run button\n{}", dump(h)))
        .click();
    h.run_steps(2);
    settle(h, "the jq run ends", |a| a.query.outcome.is_some());
}

fn jq_outputs(a: &App) -> Vec<&str> {
    a.query.outputs.iter().map(|r| r.text.as_str()).collect()
}

#[test]
fn a_jq_run_lists_its_outputs_and_a_click_on_one_selects_its_node() {
    let f = fixture(
        "jqrun.json",
        r#"[{"status":"error","id":1},{"status":"ok","id":2},{"status":"ok","id":3}]"#,
    );
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    jq_run(&mut h, r#".[] | select(.status == "ok") | .id"#);
    assert!(
        matches!(
            h.state().query.outcome,
            Some(jv_core::jq::client::Outcome::Done { .. })
        ),
        "{:?}\n{}",
        h.state().query.outcome,
        dump(&h)
    );
    assert_eq!(jq_outputs(h.state()), ["2", "3"]);
    assert_eq!(h.state().query.total, 2);
    assert!(shows(&h, "    2  3"), "the second output row\n{}", dump(&h));

    h.get_by_label("    1  2").click();
    h.run_steps(3);
    assert_eq!(h.state().query.selected, Some(0));
    assert!(
        h.state().doc.as_ref().unwrap().view.selected.is_some(),
        "the output's node is selected"
    );

    // Ctrl+Enter runs again, with the new filter.
    h.state_mut().query.text = "length".into();
    h.state_mut().query.focus = true;
    h.run_steps(2);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Enter);
    h.run_steps(2);
    settle(&mut h, "the second run ends", |a| {
        a.query.outcome.is_some() && jq_outputs(a) == ["3"]
    });
}

#[test]
fn jq_compile_and_runtime_errors_are_shown_and_earlier_outputs_kept() {
    use jv_core::jq::client::Outcome;
    let f = fixture("jqerr.json", r#"[1, 2, "three", 4]"#);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);

    jq_run(&mut h, ".[");
    assert!(
        matches!(h.state().query.outcome, Some(Outcome::CompileError(_))),
        "{:?}",
        h.state().query.outcome
    );
    assert!(jq_outputs(h.state()).is_empty());

    // The string fails `+ 1`: the two outputs before it stay, the error is shown.
    jq_run(&mut h, ".[] | . + 1");
    let Some(Outcome::Error(e)) = &h.state().query.outcome else {
        panic!("{:?}\n{}", h.state().query.outcome, dump(&h));
    };
    assert!(e.contains("three"), "{e}");
    assert_eq!(jq_outputs(h.state()), ["2", "3"]);
    assert!(shows(&h, "three"), "the error in the panel\n{}", dump(&h));
}

#[test]
fn a_long_jq_run_is_cancelled_with_its_button() {
    let f = fixture("jqcancel.json", r#"{"n": 1}"#);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    h.key_press_modifiers(Modifiers::COMMAND, Key::J);
    h.run_steps(3);
    h.get_by_label("jq filter").type_text("last(range(1e15))");
    h.run_steps(2);
    h.query_all_by(|n| n.label().is_some_and(|l| l == "Run"))
        .last()
        .unwrap()
        .click();
    h.run_steps(2);
    settle(&mut h, "the run is going", |a| a.query.running());
    h.get_by_label("Cancel").click();
    h.run_steps(2);
    settle(&mut h, "the run ends", |a| a.query.outcome.is_some());
    assert!(
        matches!(
            h.state().query.outcome,
            Some(jv_core::jq::client::Outcome::Cancelled)
        ),
        "{:?}",
        h.state().query.outcome
    );
    assert!(!h.state().query.running());
}

/// Settings storage in memory (what eframe keeps in `app.ron`).
#[derive(Default)]
struct MemStorage(std::collections::HashMap<String, String>);

impl eframe::Storage for MemStorage {
    fn get_string(&self, key: &str) -> Option<String> {
        self.0.get(key).cloned()
    }
    fn set_string(&mut self, key: &str, value: String) {
        self.0.insert(key.to_owned(), value);
    }
    fn remove_string(&mut self, key: &str) {
        self.0.remove(key);
    }
    fn flush(&mut self) {}
}

#[test]
fn hiding_the_minimap_is_remembered_for_every_document() {
    use eframe::App as _;
    let f = fixture("mm.json", r#"{"a": [1, 2, 3], "b": {"c": true}}"#);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    assert!(h.state().text_view);
    assert!(!h.state().minimap_off, "shown by default");

    h.get_by_label("Text view").click_secondary();
    h.run_steps(3);
    h.get_by_label("Hide minimap").click();
    h.run_steps(3);
    assert!(h.state().minimap_off, "{}", dump(&h));
    let mut mem = MemStorage::default();
    h.state_mut().save(&mut mem);
    assert_eq!(eframe::get_value::<bool>(&mem, "minimap_off"), Some(true));

    // The app's setting is what every text view follows (a document opened later too).
    h.state_mut().minimap_off = false;
    h.run_steps(3);
    assert!(!h.state().doc.as_ref().unwrap().text.minimap.off);
    h.state_mut().save(&mut mem);
    assert_eq!(eframe::get_value::<bool>(&mem, "minimap_off"), Some(false));
}

#[test]
fn the_breadcrumb_is_a_navigation_landmark_of_links() {
    use egui::accesskit::{AriaCurrent, Role};
    let f = fixture("crumbs.json", r#"{"a": {"b": [1, 2], "c": 3}}"#);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    // Line 3 is `"b": [1, 2],` inside `a`.
    h.key_press_modifiers(Modifiers::COMMAND, Key::G);
    h.run_steps(3);
    h.get_by_role(Role::TextInput).type_text("3");
    h.run_steps(2);
    h.key_press(Key::Enter);
    h.run_steps(4);

    let nav =
        h.get_by(|n| n.role() == Role::Navigation && n.label().as_deref() == Some("Breadcrumb"));
    let links: Vec<(String, Option<AriaCurrent>)> = nav
        .query_all_by(|n| n.role() == Role::Link)
        .map(|n| {
            let ak = n.accesskit_node();
            (ak.label().unwrap_or_default(), ak.data().aria_current())
        })
        .collect();
    let names: Vec<&str> = links.iter().map(|l| l.0.as_str()).collect();
    assert!(
        names.ends_with(&["crumbs.json", "a", "b"]),
        "{names:?}\n{}",
        dump(&h)
    );
    assert!(
        names
            .iter()
            .take(names.len() - 3)
            .all(|n| n.starts_with("Folder ")),
        "{names:?}"
    );
    let current: Vec<&str> = links
        .iter()
        .filter(|l| l.1 == Some(AriaCurrent::Location))
        .map(|l| l.0.as_str())
        .collect();
    assert_eq!(
        current,
        ["b"],
        "only the cursor's node is the current location"
    );

    // A link works from the accessibility tree too: `a` moves the cursor to its line.
    h.get_by(|n| n.role() == Role::Link && n.label().as_deref() == Some("a"))
        .click_accesskit();
    h.run_steps(4);
    assert_eq!(
        h.state().doc.as_ref().unwrap().text.cursor.line,
        1,
        "{}",
        dump(&h)
    );
}

#[test]
fn search_hits_get_their_lines_on_the_scrollbar() {
    let f = fixture(
        "ticks.json",
        r#"[{"k": "x"}, {"k": "y"}, {"k": "x"}, {"k": "y"}, {"k": "x"}]"#,
    );
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    h.key_press_modifiers(Modifiers::COMMAND, Key::F);
    h.run_steps(3);
    h.get_by_role(egui::accesskit::Role::TextInput)
        .type_text("x");
    h.run_steps(2);
    h.key_press(Key::Enter);
    settle(&mut h, "search finished", |a| {
        a.search.query.is_some() && a.search.done
    });
    assert_eq!(h.state().search.total, 3);
    settle(&mut h, "the hits' lines", |a| {
        a.doc
            .as_ref()
            .is_some_and(|d| d.text.hit_marks.lines().iter().flatten().count() == 3)
    });
    // One element per line (`[` is line 0).
    let lines = h
        .state()
        .doc
        .as_ref()
        .unwrap()
        .text
        .hit_marks
        .lines()
        .to_vec();
    assert_eq!(lines, [Some(1), Some(3), Some(5)]);

    // A new search replaces them; closing the search keeps the last hits, as the bar does.
    h.state_mut().search.text.clear();
    h.get_by_role(egui::accesskit::Role::TextInput)
        .type_text("y");
    h.run_steps(2);
    h.key_press(Key::Enter);
    settle(&mut h, "second search", |a| {
        a.search.done
            && a.search.total == 2
            && a.doc
                .as_ref()
                .is_some_and(|d| d.text.hit_marks.lines() == [Some(2), Some(4)])
    });
}

/// The breadcrumb's segments that do not fit (deep nesting, narrow window) are still links in
/// the accessibility tree, the cursor's node included.
#[test]
fn breadcrumb_segments_that_do_not_fit_are_still_links() {
    use egui::accesskit::{AriaCurrent, Role};
    let key = "a_rather_long_key_name_for_the_breadcrumb";
    let mut body = String::from("1");
    for _ in 0..12 {
        body = format!(r#"{{"{key}": {body}}}"#);
    }
    let f = fixture("deepcrumbs.json", &body);
    let mut h = harness(Some(f));
    h.set_size(egui::vec2(600.0, 500.0));
    settle(&mut h, "index finished", indexed);
    // Line 13: `"…": 1`, the innermost member, inside ten containers below the root.
    h.key_press_modifiers(Modifiers::COMMAND, Key::G);
    h.run_steps(3);
    h.get_by_role(Role::TextInput).type_text("13");
    h.run_steps(2);
    h.key_press(Key::Enter);
    h.run_steps(4);
    let nav = h.get_by(|n| n.role() == Role::Navigation);
    let links: Vec<_> = nav
        .query_all_by(|n| n.role() == Role::Link)
        .map(|n| {
            let ak = n.accesskit_node();
            (ak.label().unwrap_or_default(), ak.data().aria_current())
        })
        .collect();
    let nodes = links.iter().filter(|l| l.0 == key).count();
    // Ten containers around the cursor: far wider than 600 px.
    assert_eq!(nodes, 10, "{links:?}");
    assert_eq!(
        links.last().map(|l| l.1),
        Some(Some(AriaCurrent::Location)),
        "{links:?}"
    );
    assert!(
        links.iter().any(|l| l.0.starts_with("Folder ")),
        "{links:?}"
    );
}

/// Closing the search bar hides the scrollbar ticks; reopening shows them at once.
#[test]
fn closing_the_search_hides_its_ticks() {
    let f = fixture("tickclose.json", r#"[{"k": "x"}, {"k": "y"}, {"k": "x"}]"#);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    h.key_press_modifiers(Modifiers::COMMAND, Key::F);
    h.run_steps(3);
    h.get_by_role(egui::accesskit::Role::TextInput)
        .type_text("x");
    h.run_steps(2);
    h.key_press(Key::Enter);
    let ticks = |a: &App| {
        a.doc
            .as_ref()
            .map_or(0, |d| d.text.hit_marks.lines().iter().flatten().count())
    };
    settle(&mut h, "ticks", |a| a.search.done && ticks(a) == 2);
    h.get_by_label("Close").click();
    h.run_steps(3);
    assert!(!h.state().search.open);
    assert_eq!(h.state().search.hits.len(), 2, "the hits stay");
    // The found lines are kept: reopening shows every tick in its first frame, no lookups.
    assert_eq!(ticks(h.state()), 2);
    h.key_press_modifiers(Modifiers::COMMAND, Key::F);
    h.step();
    assert!(h.state().search.open);
    assert_eq!(ticks(h.state()), 2);
}

/// A search whose file changed (reload) runs again by itself, without moving the cursor, and
/// the "content changed" notice goes away.
#[test]
fn a_stale_search_runs_again_after_a_reload() {
    let f = fixture("rerun.json", r#"[{"k": "x"}, {"k": "y"}]"#);
    let mut h = harness_with(Some(f.clone()), true);
    settle(&mut h, "index finished", indexed);
    h.key_press_modifiers(Modifiers::COMMAND, Key::F);
    h.run_steps(3);
    h.get_by_role(egui::accesskit::Role::TextInput)
        .type_text("x");
    h.run_steps(2);
    h.key_press(Key::Enter);
    settle(&mut h, "first search", |a| {
        a.search.done && a.search.total == 1
    });

    std::fs::write(&f, r#"[{"k": "x"}, {"k": "x"}, {"k": "x"}]"#).unwrap();
    h.get_by_label("Reload").click();
    h.run_steps(2);
    settle(&mut h, "the search reruns", |a| {
        indexed(a) && !a.search.stale && a.search.done && a.search.total == 3
    });
    assert!(
        h.state().search.current.is_none(),
        "the rerun does not jump"
    );
    assert!(!shows(&h, "previous hits are stale"), "{}", dump(&h));
}
