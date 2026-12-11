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

/// A JSON file of its own for one test (tests run in parallel).
fn fixture(name: &str, body: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("jv-gui-tests-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    std::fs::write(&p, body).unwrap();
    p
}

fn harness(file: Option<PathBuf>) -> Harness<'static, App> {
    let args = Args {
        file,
        measure_out: None,
        measure_search: None,
        measure_mutate: None,
        screenshot: None,
        no_mmap: false,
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
