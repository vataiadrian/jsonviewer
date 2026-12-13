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
        let dir = jv_core::scratch::root().join(format!("jv-gui-tests-{}", std::process::id()));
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
    let f = jv_core::scratch::root().join("jv-gui-tests-does-not-exist.json");
    let mut h = harness(Some(f));
    h.run_steps(5);
    assert!(h.state().doc.is_none());
    let e = h.state().error.clone().unwrap_or_default();
    assert!(e.starts_with("Could not open"), "{e}");
}

/// Tree view, select the `row`-th row (1 = first child of the root) and edit its value to
/// `value` through F2 and the dialog's "Apply", as a user would (no mode to switch on).
#[track_caller]
fn edit_value(h: &mut Harness<'_, App>, row: usize, value: &str) {
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num1);
    h.run_steps(2);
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
    h.get_by_label("Apply").click();
    h.run_steps(3);
    assert!(h.state().dialog.is_none(), "{}", dump(h));
}

fn pending(a: &App) -> usize {
    a.doc.as_ref().map_or(0, |d| d.src.map.pending())
}

fn sidecar_of(f: &std::path::Path) -> PathBuf {
    jv_core::edit::sidecar::beside(f)
}

/// A save has finished and the file is open again.
fn saved(a: &App) -> bool {
    a.save.is_none() && a.doc.as_ref().is_some_and(|d| !d.src.map.is_dirty())
}

/// Retest "edit + save": tree, F2 on a value, new value, Apply, Ctrl+S; the file on disk has
/// exactly the new bytes and the crash-recovery sidecar is gone.
#[test]
fn editing_a_value_and_saving_writes_the_file() {
    let f = fixture("edit.json", r#"{"version": 41, "name": "x"}"#);
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);
    edit_value(&mut h, 1, "42");
    assert_eq!(pending(h.state()), 1);
    assert!(
        sidecar_of(&f).exists(),
        "the edit is journalled for crash recovery"
    );

    h.key_press_modifiers(Modifiers::COMMAND, Key::S);
    settle(&mut h, "save finished", saved);
    let on_disk = std::fs::read_to_string(&f).unwrap();
    assert_eq!(on_disk, r#"{"version": 42, "name": "x"}"#, "byte-exact");
    assert!(
        !sidecar_of(&f).exists(),
        "the sidecar is removed after the save"
    );
    assert_eq!(h.state().title_text(), "edit.json — jsonviewer");

    // The undo history survives the save: Ctrl+Z goes back to 41, saving again writes it.
    settle(&mut h, "reindexed", indexed);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    settle(&mut h, "undone past the save", |a| {
        a.doc.as_ref().is_some_and(|d| d.src.map.is_dirty())
    });
    assert_eq!(h.state().title_text(), "● edit.json — jsonviewer");
    h.key_press_modifiers(Modifiers::COMMAND, Key::S);
    settle(&mut h, "saved again", saved);
    assert_eq!(
        std::fs::read_to_string(&f).unwrap(),
        r#"{"version": 41, "name": "x"}"#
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
/// stick out of the window, in either view, formatted or not.
#[test]
fn toolbar_buttons_never_overlap_in_a_narrow_window() {
    let f = fixture("narrow.json", r#"{"a":[1,2,3],"b":{"c":"d"}}"#);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    h.key_press_modifiers(Modifiers::COMMAND, Key::F);
    h.run_steps(3);
    for width in [1100.0, 840.0] {
        h.set_size(egui::vec2(width, 760.0));
        for (view, formatted) in [
            (Key::Num1, false),
            (Key::Num2, false),
            (Key::Num1, true),
            (Key::Num2, true),
        ] {
            h.key_press_modifiers(Modifiers::COMMAND, view);
            h.run_steps(2);
            h.state_mut().formatted = Some(formatted);
            h.run_steps(4);
            let bars: Vec<(String, Rect)> = clickables(&h)
                .into_iter()
                .filter(|(_, r)| r.center().y < 90.0 && r.is_positive())
                .collect();
            assert!(bars.len() >= 5, "{width}: toolbar not found\n{}", dump(&h));
            for (i, (an, a)) in bars.iter().enumerate() {
                assert!(
                    a.right() <= width + 0.5,
                    "{width} px, {view:?}, formatted {formatted}: {an:?} sticks out ({a:?})\n{}",
                    dump(&h)
                );
                for (bn, b) in &bars[i + 1..] {
                    let o = a.intersect(*b);
                    assert!(
                        !(o.width() > 1.0 && o.height() > 1.0),
                        "{width} px, {view:?}, formatted {formatted}: {an:?} {a:?} overlaps {bn:?} {b:?}"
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
    // F2 in B: refused, with the reason.
    b.key_press_modifiers(Modifiers::COMMAND, Key::Num1);
    b.run_steps(2);
    b.key_press(Key::ArrowDown);
    b.key_press(Key::ArrowDown);
    b.run_steps(2);
    b.key_press(Key::F2);
    b.run_steps(3);
    assert!(b.state().dialog.is_none(), "{:?}", b.state().status);
    assert_eq!(pending(b.state()), 0);
    drop(b);

    a.key_press_modifiers(Modifiers::COMMAND, Key::S);
    settle(&mut a, "A saved", saved);
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
    assert_eq!(v["v"], 11);
    assert_eq!(v["w"], 2);
}

/// New-user test: a read-only file refuses editing up front, with the reason on screen.
#[test]
fn a_read_only_file_refuses_editing_with_the_reason() {
    let f = fixture("ro.json", r#"{"a": 1}"#);
    let mut perm = std::fs::metadata(&f).unwrap().permissions();
    perm.set_readonly(true);
    std::fs::set_permissions(&f, perm.clone()).unwrap();
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Num1);
    h.run_steps(2);
    h.key_press(Key::ArrowDown);
    h.key_press(Key::ArrowDown);
    h.run_steps(2);
    h.key_press(Key::F2);
    h.run_steps(3);
    let editing = h.state().dialog.is_some();
    let on_screen = shows(&h, "read-only");
    let tree = dump(&h);
    #[allow(clippy::permissions_set_readonly_false)]
    perm.set_readonly(false);
    std::fs::set_permissions(&f, perm).unwrap();
    // As root (some Linux containers) the file stays writable: nothing to refuse then.
    if editing && std::fs::OpenOptions::new().write(true).open(&f).is_ok() && cfg!(unix) {
        return;
    }
    assert!(!editing, "editing refused");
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
    assert!(shows(&h, "Unsaved changes"), "{}", dump(&h));
    h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    settle(&mut h, "undone", |a| pending(a) == 0);
    assert!(!sidecar_of(&f).exists());
    assert!(!shows(&h, "Unsaved changes"), "{}", dump(&h));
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
    // The pretty-printed layout (a multi-line file opens with its real bytes).
    h.state_mut().formatted = Some(true);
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
    assert_eq!(status.as_deref(), Some("Open a file first"));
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
    // Node deletion from the text view (the formatted layout).
    h.state_mut().formatted = Some(true);
    h.run_steps(2);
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
    for (view, formatted) in [(Key::Num2, true), (Key::Num1, true), (Key::Num2, false)] {
        h.key_press_modifiers(Modifiers::COMMAND, view);
        h.run_steps(2);
        h.state_mut().formatted = Some(formatted);
        h.run_steps(4);
        let what = format!("{view:?}, formatted {formatted}");
        // Every toolbar button there and inside the window (on a second row if need be).
        let bar: Vec<_> = clickables(&h)
            .into_iter()
            .filter(|(_, r)| r.center().y < 110.0 && r.is_positive())
            .collect();
        for name in [
            "Open…",
            "Search",
            "Query (jq)",
            "Undo",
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
    // A message in the status bar, then the jq panel and its help box. (The formatted view
    // copies the node at the caret; the raw view copies only a selection.)
    h.state_mut().formatted = Some(true);
    h.run_steps(2);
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
    // The pretty-printed layout (a multi-line file opens with its real bytes).
    h.state_mut().formatted = Some(true);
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

// ---------------- v0.5: unsaved changes, save, restore, formatted view ----------------

/// The window's close button, as the platform reports it (one frame).
fn request_close(h: &mut Harness<'_, App>) {
    h.input_mut()
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .events
        .push(egui::ViewportEvent::Close);
    h.run_steps(3);
}

/// A file with one unsaved edit (`"a": 1` → `"a": 5`), open in a harness.
fn dirty(name: &str) -> (Harness<'static, App>, PathBuf, &'static str) {
    let body = r#"{"a": 1, "b": 2}"#;
    let f = fixture(name, body);
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);
    edit_value(&mut h, 1, "5");
    assert_eq!(pending(h.state()), 1, "{}", dump(&h));
    (h, f, body)
}

#[test]
fn the_title_dot_shows_unsaved_changes_and_goes_with_them() {
    let f = fixture("dot.json", r#"{"a": 1, "b": 2}"#);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    assert_eq!(h.state().title_text(), "dot.json — jsonviewer");
    edit_value(&mut h, 1, "5");
    assert_eq!(h.state().title_text(), "● dot.json — jsonviewer");
    assert!(shows(&h, "Unsaved changes"), "{}", dump(&h));
    h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    settle(&mut h, "undone", |a| pending(a) == 0);
    assert_eq!(h.state().title_text(), "dot.json — jsonviewer");
}

#[test]
fn closing_with_unsaved_changes_and_cancel_keeps_everything() {
    let (mut h, f, body) = dirty("close-cancel.json");
    request_close(&mut h);
    assert_eq!(h.state().unsaved_prompt, Some(After::Close));
    assert!(
        shows(&h, "Save changes to close-cancel.json?"),
        "{}",
        dump(&h)
    );
    h.get_by_label("Cancel").click();
    h.run_steps(3);
    assert!(h.state().unsaved_prompt.is_none());
    assert!(!h.state().closing);
    assert_eq!(pending(h.state()), 1);
    assert_eq!(std::fs::read_to_string(&f).unwrap(), body);
}

#[test]
fn closing_with_unsaved_changes_and_dont_save_drops_them() {
    let (mut h, f, body) = dirty("close-drop.json");
    request_close(&mut h);
    h.get_by_label("Don't save").click();
    h.run_steps(3);
    assert!(h.state().closing, "the window closes");
    assert_eq!(pending(h.state()), 0);
    assert!(!sidecar_of(&f).exists(), "no crash-recovery journal left");
    assert_eq!(std::fs::read_to_string(&f).unwrap(), body);
}

#[test]
fn closing_with_unsaved_changes_and_save_writes_then_closes() {
    let (mut h, f, _) = dirty("close-save.json");
    request_close(&mut h);
    // The prompt's button, not the one on the unsaved-changes bar at the top.
    h.query_all_by_label("Save")
        .max_by(|a, b| {
            let y = |n: &egui_kittest::Node<'_>| {
                n.accesskit_node().bounding_box().map_or(0.0, |r| r.y0)
            };
            y(a).total_cmp(&y(b))
        })
        .unwrap()
        .click();
    settle(&mut h, "saved and closing", |a| a.closing);
    assert_eq!(std::fs::read_to_string(&f).unwrap(), r#"{"a": 5, "b": 2}"#);
    assert!(!sidecar_of(&f).exists());
}

/// A file dropped on the window.
#[derive(Debug)]
struct Dropped(PathBuf);

impl egui::DroppedFile for Dropped {
    fn path(&self) -> &std::path::Path {
        &self.0
    }
    fn bytes(&self) -> Result<Vec<u8>, String> {
        std::fs::read(&self.0).map_err(|e| e.to_string())
    }
}

/// Drag and drop and F5 ask too: Cancel stays, "Don't save" goes on with the new file.
#[test]
fn dropping_another_file_or_reloading_asks_first() {
    let (mut h, f, body) = dirty("drop-a.json");
    let other = fixture("drop-b.json", "[1, 2]");
    h.key_press(Key::F5);
    h.run_steps(3);
    assert_eq!(h.state().unsaved_prompt, Some(After::Reload));
    h.key_press(Key::Escape);
    h.run_steps(3);
    assert!(h.state().unsaved_prompt.is_none());
    assert_eq!(pending(h.state()), 1, "Esc cancels");

    h.input_mut()
        .dropped_files
        .push(Arc::new(Dropped(other.clone())));
    h.run_steps(3);
    assert_eq!(h.state().unsaved_prompt, Some(After::Open(other.clone())));
    h.get_by_label("Don't save").click();
    settle(&mut h, "the other file is open", |a| {
        a.doc.as_ref().is_some_and(|d| d.path == other)
    });
    assert_eq!(std::fs::read_to_string(&f).unwrap(), body);
    assert!(!sidecar_of(&f).exists());
}

/// A crash leaves the sidecar behind: reopening restores the changes and asks.
fn crashed(name: &str) -> (Harness<'static, App>, PathBuf, &'static str) {
    let (h, f, body) = dirty(name);
    // Dropping the app without the close prompt is what a crash leaves behind.
    drop(h);
    assert!(sidecar_of(&f).exists());
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "reopened", indexed);
    assert!(h.state().restored.is_some(), "restore bar\n{}", dump(&h));
    assert!(shows(&h, "Unsaved changes restored"), "{}", dump(&h));
    assert_eq!(pending(h.state()), 1);
    (h, f, body)
}

#[test]
fn restored_changes_can_be_kept() {
    let (mut h, f, body) = crashed("restore-keep.json");
    h.get_by_label("Keep").click();
    h.run_steps(3);
    assert!(h.state().restored.is_none());
    assert_eq!(pending(h.state()), 1, "still unsaved");
    assert_eq!(h.state().title_text(), "● restore-keep.json — jsonviewer");
    assert_eq!(
        std::fs::read_to_string(&f).unwrap(),
        body,
        ".json untouched"
    );
}

#[test]
fn restored_changes_can_be_discarded() {
    let (mut h, f, body) = crashed("restore-drop.json");
    h.get_by_label("Discard").click();
    settle(&mut h, "reloaded clean", |a| {
        a.restored.is_none() && pending(a) == 0 && indexed(a)
    });
    assert!(!sidecar_of(&f).exists());
    assert_eq!(std::fs::read_to_string(&f).unwrap(), body);
    assert_eq!(h.state().title_text(), "restore-drop.json — jsonviewer");
}

#[test]
fn a_one_line_file_opens_formatted_and_typing_there_offers_the_real_bytes() {
    let f = fixture("minified.json", r#"{"a":[1,2,3],"b":{"c":"d"}}"#);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    assert!(h.state().text_view);
    assert!(h.state().formatted.is_none(), "automatic");
    assert!(h.state().formatted_on(), "one line: formatted");
    h.get_by_label("Formatted");

    h.event(egui::Event::Text("x".into()));
    h.run_steps(3);
    assert!(h.state().formatted_hint, "{}", dump(&h));
    assert!(shows(&h, "The formatted view is read-only"), "{}", dump(&h));
    h.get_by_label("Show real bytes").click();
    h.run_steps(3);
    assert_eq!(h.state().formatted, Some(false));
    assert!(!h.state().formatted_hint);

    let g = fixture("pretty.json", "{\n  \"a\": 1\n}\n");
    let mut h = harness(Some(g));
    settle(&mut h, "index finished", indexed);
    assert!(!h.state().formatted_on(), "several lines: the real bytes");
}

/// No action is bound to Ctrl+E any more.
fn ctrl_e_is_unbound() -> bool {
    crate::actions::ACTIONS
        .iter()
        .flat_map(|a| a.keys.iter())
        .all(|k| !(k.logical_key == Key::E && k.modifiers.command))
}

/// The editor-mode switch is gone: Ctrl+E does nothing, and F2 edits right away.
#[test]
fn ctrl_e_no_longer_toggles_anything() {
    assert!(ctrl_e_is_unbound());
    let f = fixture("ctrl-e.json", "{\n  \"a\": 1\n}\n");
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    let (view, formatted) = (h.state().text_view, h.state().formatted);
    h.key_press_modifiers(Modifiers::COMMAND, Key::E);
    h.run_steps(3);
    assert!(h.state().status.is_none(), "{}", status(h.state()));
    assert_eq!(h.state().text_view, view);
    assert_eq!(h.state().formatted, formatted);
    assert!(h.state().dialog.is_none());
    assert!(h.state().edit_refusal().is_none(), "editing needs no mode");
    edit_value(&mut h, 1, "2");
    assert_eq!(pending(h.state()), 1);
}

/// The status bar's Cancel button.
fn cancel_button<'a>(h: &'a Harness<'_, App>) -> egui_kittest::Node<'a> {
    h.get_by(|n| {
        n.label().as_deref() == Some("Cancel") && n.role() == egui::accesskit::Role::Button
    })
}

/// A save driven by hand: Cancel is enabled only while the engine says so, editing is off
/// meanwhile, and a cancel reopens the file unchanged.
#[test]
fn the_save_progress_offers_cancel_only_while_the_engine_allows_it() {
    use crate::save_ui::engine::{Progress, SaveError, SaveOutcome};
    let f = fixture("progress.json", r#"{"a": 1}"#);
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);
    let (tx, rx) = std::sync::mpsc::channel::<Progress>();
    let ctx = h.ctx.clone();
    let job = SaveJob::spawn_with(
        f.clone(),
        1000,
        After::Nothing,
        None,
        None,
        ctx,
        move |progress, cancel, _release| {
            for p in rx {
                progress(p);
            }
            if cancel.load(Ordering::Relaxed) {
                Err(SaveError::Cancelled)
            } else {
                Ok(SaveOutcome {
                    new_len: 8,
                    route: jv_core::edit::save::SaveRoute::FullCopy,
                    undo_stash: None,
                    undo_error: None,
                })
            }
        },
    )
    .unwrap();
    // As `run_save` leaves it: the document open and read-only (this test engine never asks
    // for the file).
    if let Some(d) = h.state_mut().doc.as_mut() {
        d.edit.saving = true;
    }
    h.state_mut().save = Some(job);
    let at = |a: &App, n: u64| {
        a.save
            .as_ref()
            .is_some_and(|j| j.done.load(Ordering::Relaxed) == n)
    };
    tx.send(Progress {
        done: 100,
        total: 1000,
        cancellable: true,
    })
    .unwrap();
    settle(&mut h, "10%", |a| at(a, 100));
    assert!(shows(&h, "Saving 10%"), "{}", dump(&h));
    assert!(
        !cancel_button(&h).accesskit_node().is_disabled(),
        "{}",
        dump(&h)
    );
    assert_eq!(h.state().title_text(), "● progress.json — jsonviewer");
    assert!(
        h.state().edit_refusal().is_some(),
        "no editing while saving"
    );

    tx.send(Progress {
        done: 500,
        total: 1000,
        cancellable: false,
    })
    .unwrap();
    settle(&mut h, "50%", |a| {
        at(a, 500)
            && a.save
                .as_ref()
                .is_some_and(|j| !j.cancellable.load(Ordering::Relaxed))
    });
    assert!(
        cancel_button(&h).accesskit_node().is_disabled(),
        "past the point of no return\n{}",
        dump(&h)
    );

    // Cancellable again (only a test engine does that), and the user cancels.
    tx.send(Progress {
        done: 600,
        total: 1000,
        cancellable: true,
    })
    .unwrap();
    settle(&mut h, "60%", |a| at(a, 600));
    cancel_button(&h).click();
    h.run_steps(2);
    assert!(
        h.state()
            .save
            .as_ref()
            .is_some_and(|j| j.cancel.load(Ordering::Relaxed))
    );
    drop(tx);
    settle(&mut h, "reopened after the cancel", |a| {
        a.save.is_none() && a.doc.is_some()
    });
    assert!(
        status(h.state()).starts_with("Save cancelled"),
        "{}",
        status(h.state())
    );
    assert_eq!(std::fs::read_to_string(&f).unwrap(), r#"{"a": 1}"#);
}

/// A save that would drop the undo history asks first; "Save anyway" saves.
#[test]
fn a_save_that_drops_the_undo_history_asks_first() {
    let (mut h, f, body) = dirty("undo-drop.json");
    let input = crate::editing::save_input(h.state().doc.as_ref().unwrap());
    let mut plan = crate::save_ui::engine::plan(&input, false).unwrap();
    plan.undo_dropped = true;
    h.state_mut().undo_warning = Some((input, plan, After::Nothing));
    h.run_steps(3);
    assert!(shows(&h, "Save and drop the undo history?"), "{}", dump(&h));
    assert_eq!(std::fs::read_to_string(&f).unwrap(), body, "nothing yet");
    h.get_by_label("Save anyway").click();
    settle(&mut h, "saved", saved);
    assert_eq!(std::fs::read_to_string(&f).unwrap(), r#"{"a": 5, "b": 2}"#);
}

/// While a save prepares, the document stays on screen (read-only); it closes only when the
/// engine asks for the file, and opens again afterwards.
#[test]
fn the_document_stays_visible_until_the_save_needs_the_file() {
    use crate::save_ui::engine::{SaveOutcome, SaveRoute};
    let f = fixture("visible.json", r#"{"a": 1}"#);
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let ctx = h.ctx.clone();
    let job = SaveJob::spawn_with(
        f.clone(),
        8,
        After::Nothing,
        None,
        None,
        ctx,
        move |_progress, _cancel, release| {
            let _ = go_rx.recv();
            release();
            Ok(SaveOutcome {
                new_len: 8,
                route: SaveRoute::InPlace,
                undo_stash: None,
                undo_error: None,
            })
        },
    )
    .unwrap();
    if let Some(d) = h.state_mut().doc.as_mut() {
        d.edit.saving = true;
    }
    h.state_mut().save = Some(job);
    h.run_steps(3);
    assert!(
        h.state().doc.is_some(),
        "still visible while the save prepares"
    );
    assert!(h.state().edit_refusal().is_some(), "read-only meanwhile");
    go_tx.send(()).unwrap();
    settle(&mut h, "reopened after the save", |a| {
        a.save.is_none() && a.doc.as_ref().is_some_and(|d| !d.edit.saving)
    });
    assert!(
        status(h.state()).starts_with("Saved"),
        "{}",
        status(h.state())
    );
}

fn format_done(a: &App) -> bool {
    a.format_job.is_none() && a.doc.as_ref().is_some_and(|d| !d.edit.formatting)
}

fn press_format(h: &mut Harness<'_, App>) {
    h.state_mut().status = None;
    h.key_press_modifiers(Modifiers::SHIFT | Modifiers::ALT, Key::F);
    settle(h, "Format Document finished", |a| {
        format_done(a) && a.status.is_some()
    });
}

/// Shift+Alt+F pretty-prints a minified file as one edit: the file stays as it was until
/// Ctrl+S, Ctrl+Z restores the original text, and saving writes the formatted bytes.
#[test]
fn format_document_is_one_edit_saved_by_ctrl_s() {
    let original = r#"{"a":[1,2,{}],"b":{"c":"x y"}}"#;
    let f = fixture("format.json", original);
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);

    press_format(&mut h);
    assert!(
        status(h.state()).starts_with("Formatted"),
        "{}",
        status(h.state())
    );
    let pretty =
        "{NL  \"a\": [NL    1,NL    2,NL    {}NL  ],NL  \"b\": {NL    \"c\": \"x y\"NL  }NL}"
            .replace("NL", "\n");
    let d = h.state().doc.as_ref().unwrap();
    assert_eq!(d.src.read_range(0, d.src.len()), pretty.as_bytes());
    assert_eq!(
        h.state().formatted,
        Some(false),
        "the real bytes are shown, editable"
    );
    assert_eq!(
        std::fs::read_to_string(&f).unwrap(),
        original,
        "not written before Ctrl+S"
    );
    assert_eq!(h.state().title_text(), "● format.json — jsonviewer");

    // Formatting again changes nothing.
    press_format(&mut h);
    assert!(
        status(h.state()).starts_with("Already formatted"),
        "{}",
        status(h.state())
    );

    h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    settle(&mut h, "undone", |a| {
        a.doc.as_ref().is_some_and(|d| !d.src.map.is_dirty())
    });
    let d = h.state().doc.as_ref().unwrap();
    assert_eq!(
        d.src.read_range(0, d.src.len()),
        original.as_bytes(),
        "one Ctrl+Z"
    );

    h.key_press_modifiers(Modifiers::COMMAND, Key::Y);
    settle(&mut h, "redone", |a| {
        a.doc.as_ref().is_some_and(|d| d.src.map.is_dirty())
    });
    h.key_press_modifiers(Modifiers::COMMAND, Key::S);
    settle(&mut h, "save finished", saved);
    assert_eq!(std::fs::read_to_string(&f).unwrap(), pretty, "byte-exact");
}

/// A CRLF file keeps its line ends; an invalid document is refused and left alone.
#[test]
fn format_document_keeps_crlf_and_refuses_invalid_json() {
    let f = fixture("format-crlf.json", "{\r\n\"a\":1,\"b\":[]}\r\n");
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);
    press_format(&mut h);
    let d = h.state().doc.as_ref().unwrap();
    assert_eq!(
        &*d.src.read_range(0, d.src.len()),
        &b"{\r\n  \"a\": 1,\r\n  \"b\": []\r\n}\r\n"[..]
    );

    let bad = r#"{"a": [1, 2}"#;
    let g = fixture("format-bad.json", bad);
    let mut h = harness(Some(g.clone()));
    settle(&mut h, "index finished", indexed);
    press_format(&mut h);
    assert!(
        status(h.state()).starts_with("Not formatted"),
        "{}",
        status(h.state())
    );
    let d = h.state().doc.as_ref().unwrap();
    assert!(!d.src.map.is_dirty());
}

/// Minified JSON of about `bytes` bytes: an array of small objects.
fn minified(bytes: u64, out: &mut impl std::io::Write) {
    out.write_all(b"[").unwrap();
    let mut n = 1u64;
    let mut i = 0u64;
    while n < bytes {
        let item = format!(
            r#"{}{{"id":{i},"name":"user {i}","tags":["a","b"],"v":{}}}"#,
            if i > 0 { "," } else { "" },
            i * 7
        );
        out.write_all(item.as_bytes()).unwrap();
        n += item.len() as u64;
        i += 1;
    }
    out.write_all(b"]").unwrap();
}

fn spill_of(p: &std::path::Path) -> PathBuf {
    PathBuf::from(format!("{}.jvspill", p.display()))
}

/// A document over the in-memory limit is formatted into the spill file beside it: one undo
/// step, saved byte-exact by Ctrl+S, and the spill file goes away when the document closes.
#[test]
fn format_document_of_a_big_file_goes_through_the_spill() {
    let mut body = Vec::new();
    minified(FORMAT_IN_MEMORY + (1 << 20), &mut body);
    let pretty = jv_core::edit::format::format_bytes(&body, FormatOptions::default()).unwrap();
    let f = fixture("format-big.json", std::str::from_utf8(&body).unwrap());
    let spill = spill_of(&f);
    let _ = std::fs::remove_file(&spill);
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);

    press_format(&mut h);
    assert!(
        status(h.state()).starts_with("Formatted"),
        "{}",
        status(h.state())
    );
    assert!(spill.exists(), "the result is in the spill file");
    let d = h.state().doc.as_ref().unwrap();
    assert!(d.src.read_range(0, d.src.len()) == pretty.as_slice());
    assert_eq!(
        std::fs::read(&f).unwrap(),
        body,
        "not written before Ctrl+S"
    );

    h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    settle(&mut h, "undone", |a| {
        a.doc.as_ref().is_some_and(|d| !d.src.map.is_dirty())
    });
    let d = h.state().doc.as_ref().unwrap();
    assert!(
        d.src.read_range(0, d.src.len()) == body.as_slice(),
        "one Ctrl+Z"
    );
    h.key_press_modifiers(Modifiers::COMMAND, Key::Y);
    settle(&mut h, "redone", |a| {
        a.doc.as_ref().is_some_and(|d| d.src.map.is_dirty())
    });

    h.key_press_modifiers(Modifiers::COMMAND, Key::S);
    settle(&mut h, "save finished", saved);
    assert!(std::fs::read(&f).unwrap() == pretty, "byte-exact");
    // Undo across the save still reaches the spilled bytes' original.
    settle(&mut h, "reindexed", indexed);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    settle(&mut h, "undone past the save", |a| {
        a.doc.as_ref().is_some_and(|d| d.src.map.is_dirty())
    });
    h.key_press_modifiers(Modifiers::COMMAND, Key::Y);
    settle(&mut h, "redone after the save", |a| {
        a.doc.as_ref().is_some_and(|d| !d.src.map.is_dirty())
    });
    let d = h.state().doc.as_ref().unwrap();
    assert!(d.src.read_range(0, d.src.len()) == pretty.as_slice());
    // Undo past the save and redo again opened a sidecar (it may refer to the spill file): the
    // spill file stays exactly as long as a sidecar is there.
    drop(h);
    let sidecar = PathBuf::from(format!("{}.jvedit", f.display()));
    assert_eq!(spill.exists(), sidecar.exists());
    let _ = std::fs::remove_file(&sidecar);
    let _ = std::fs::remove_file(&spill);
    let _ = std::fs::remove_file(&f);
}

/// A crash during Format Document leaves bytes in the spill file that no edit refers to; the
/// next run formats after them. An aborted run cuts its own bytes off again and changes
/// nothing.
#[test]
fn format_document_after_a_crash_and_after_an_abort() {
    let mut body = Vec::new();
    minified(FORMAT_IN_MEMORY + (2 << 20), &mut body);
    let pretty = jv_core::edit::format::format_bytes(&body, FormatOptions::default()).unwrap();
    let f = fixture("format-crash.json", std::str::from_utf8(&body).unwrap());
    let spill = spill_of(&f);
    // What a killed format run leaves behind: half a result, nothing refers to it.
    std::fs::write(&spill, &pretty[..100_000]).unwrap();
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);
    assert!(!h.state().doc.as_ref().unwrap().src.map.is_dirty());

    // Abort right away: the thread sees the flag before its first read.
    h.state_mut().start_format();
    h.state()
        .format_job
        .as_ref()
        .unwrap()
        .cancel
        .store(true, Ordering::Relaxed);
    settle(&mut h, "aborted", |a| format_done(a) && a.status.is_some());
    assert!(
        status(h.state()).contains("aborted"),
        "{}",
        status(h.state())
    );
    assert!(!h.state().doc.as_ref().unwrap().src.map.is_dirty());
    let block = jv_core::edit::map::SPILL_BLOCK;
    assert!(
        std::fs::metadata(&spill).unwrap().len() <= 100_000u64.next_multiple_of(block),
        "the aborted run's bytes were cut off"
    );

    press_format(&mut h);
    assert!(
        status(h.state()).starts_with("Formatted"),
        "{}",
        status(h.state())
    );
    let d = h.state().doc.as_ref().unwrap();
    assert!(d.src.read_range(0, d.src.len()) == pretty.as_slice());
    h.key_press_modifiers(Modifiers::COMMAND, Key::S);
    settle(&mut h, "save finished", saved);
    assert!(std::fs::read(&f).unwrap() == pretty, "byte-exact");
    drop(h);
    assert!(
        !spill.exists(),
        "saved and closed: nothing refers to the spill file"
    );
    let _ = std::fs::remove_file(&f);
}

/// `JV_BIG_GB=3 JV_SAVE_TEST_DIR=<dir> cargo test --release -- --ignored big_format`: formats a
/// multi-GB minified file through the spill, saves it, and checks the file against a second,
/// independent formatting of the same input (by hash).
#[test]
#[ignore = "multi-GB; set JV_BIG_GB and JV_SAVE_TEST_DIR"]
fn big_format_document_and_save() {
    use std::io::Write;
    let gb: f64 = std::env::var("JV_BIG_GB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1.0);
    let dir = PathBuf::from(
        std::env::var("JV_SAVE_TEST_DIR")
            .unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().into_owned()),
    );
    let f = dir.join("jv-big-format.json");
    let bytes = (gb * (1u64 << 30) as f64) as u64;
    let t = Instant::now();
    {
        let mut w = std::io::BufWriter::with_capacity(8 << 20, std::fs::File::create(&f).unwrap());
        minified(bytes, &mut w);
        w.flush().unwrap();
    }
    let len = std::fs::metadata(&f).unwrap().len();
    eprintln!(
        "generated {} in {:.1} s",
        human_bytes(len),
        t.elapsed().as_secs_f64()
    );
    // The expected result: formatted once more, independently, into a hash.
    struct Crc(std::hash::DefaultHasher, u64);
    impl Write for Crc {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            std::hash::Hasher::write(&mut self.0, b);
            self.1 += b.len() as u64;
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut want = Crc(std::hash::DefaultHasher::new(), 0);
    let t = Instant::now();
    jv_core::edit::format::format(
        std::io::BufReader::with_capacity(8 << 20, std::fs::File::open(&f).unwrap()),
        &mut want,
        FormatOptions::default(),
        u64::MAX,
        &AtomicBool::new(false),
        |_| {},
    )
    .unwrap();
    eprintln!("reference format: {:.1} s", t.elapsed().as_secs_f64());

    let wait = |h: &mut Harness<'_, App>, what: &str, done: &dyn Fn(&App) -> bool| {
        let t = Instant::now();
        while !done(h.state()) {
            assert!(t.elapsed() < Duration::from_secs(3600), "timed out: {what}");
            h.step();
            std::thread::sleep(Duration::from_millis(20));
        }
        eprintln!("{what}: {:.1} s", t.elapsed().as_secs_f64());
    };
    let mut h = harness(Some(f.clone()));
    wait(&mut h, "opened and indexed", &indexed);
    h.state_mut().status = None;
    h.key_press_modifiers(Modifiers::SHIFT | Modifiers::ALT, Key::F);
    wait(&mut h, "Format Document", &|a| {
        format_done(a) && a.status.is_some()
    });
    assert!(
        status(h.state()).starts_with("Formatted"),
        "{}",
        status(h.state())
    );
    h.key_press_modifiers(Modifiers::COMMAND, Key::S);
    wait(&mut h, "save", &saved);
    eprintln!("{}", status(h.state()));
    drop(h);

    let mut got = Crc(std::hash::DefaultHasher::new(), 0);
    std::io::copy(
        &mut std::io::BufReader::with_capacity(8 << 20, std::fs::File::open(&f).unwrap()),
        &mut got,
    )
    .unwrap();
    assert_eq!(got.1, want.1, "length");
    assert_eq!(
        std::hash::Hasher::finish(&got.0),
        std::hash::Hasher::finish(&want.0),
        "content"
    );
    assert!(
        !spill_of(&f).exists(),
        "the spill file went with the document"
    );
    let _ = std::fs::remove_file(&f);
}

/// Typing into the search field of the editable text view (and its Enter) goes into the field
/// only.
#[test]
fn typing_in_the_search_field_does_not_edit_the_text_view() {
    let f = fixture("search-raw.json", "{\n  \"status\": \"ok\"\n}\n");
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    h.state_mut().text_view = true;
    h.state_mut().formatted = Some(false);
    h.run_steps(3);
    h.key_press_modifiers(Modifiers::COMMAND, Key::F);
    h.run_steps(3);
    // As a window delivers them: the key, then its text, then the release.
    for (c, k) in "error"
        .chars()
        .zip([Key::E, Key::R, Key::R, Key::O, Key::R])
    {
        let key = |pressed| egui::Event::Key {
            key: k,
            physical_key: Some(k),
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        h.event(key(true));
        h.event(egui::Event::Text(c.to_string()));
        h.step();
        h.event(key(false));
        h.step();
    }
    h.run_steps(3);
    // Enter runs the search; the field lets go of the focus on that frame, the key is still its.
    h.key_press(Key::Enter);
    settle(&mut h, "search finished", |a| {
        a.search.query.is_some() && a.search.done
    });
    let d = h.state().doc.as_ref().unwrap();
    assert!(!d.src.map.is_dirty(), "the keys went into the document");
    assert_eq!(h.state().search.text, "error");
    // Preview 2: Esc closed the bar but its field kept "the focus", so the text view took no
    // more keys.
    h.key_press_modifiers(egui::Modifiers::COMMAND, Key::F);
    h.run_steps(3);
    assert!(h.state().search.has_focus);
    h.key_press(Key::Escape);
    h.run_steps(3);
    assert!(!h.state().search.open);
    assert!(!h.state().search.has_focus);
    h.event(egui::Event::Text("x".into()));
    h.run_steps(3);
    let d = h.state().doc.as_ref().unwrap();
    assert!(
        d.src.map.is_dirty(),
        "typing after Esc edits the text again"
    );
}

/// The formatted view keeps its caret (clicks, arrows, selection); the status bar's
/// "Read-only" switches to the editable bytes.
#[test]
fn the_read_only_button_switches_to_the_editable_text() {
    let f = fixture("click-formatted.json", r#"{"a":[1,2,3],"b":{"c":"d"}}"#);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    assert!(h.state().formatted_on());
    h.key_press(Key::ArrowDown);
    h.run_steps(3);
    assert!(!h.state().formatted_hint, "moving the caret is no typing");
    h.get_by_label("Read-only").click();
    h.run_steps(3);
    assert_eq!(h.state().formatted, Some(false));
    assert!(
        !shows(&h, "Read-only"),
        "the editable view is not read-only"
    );
}

/// The editable (raw) view shows the search hits on its scrollbar too, at their rows.
#[test]
fn search_ticks_in_the_editable_view() {
    let f = fixture(
        "rawticks.json",
        "[\n  {\"k\": \"x\"},\n  {\"k\": \"y\"},\n  {\"k\": \"x\"}\n]\n",
    );
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    h.state_mut().text_view = true;
    h.state_mut().formatted = Some(false);
    h.run_steps(3);
    h.key_press_modifiers(Modifiers::COMMAND, Key::F);
    h.run_steps(3);
    h.get_by_role(egui::accesskit::Role::TextInput)
        .type_text("x");
    h.run_steps(2);
    h.key_press(Key::Enter);
    let rows = |a: &App| {
        a.doc
            .as_ref()
            .map(|d| d.raw.hit_marks.lines())
            .unwrap_or_default()
    };
    settle(&mut h, "raw ticks", |a| {
        a.search.done && rows(a) == [Some(1), Some(3)]
    });
    assert!(
        !h.state().doc.as_ref().unwrap().src.map.is_dirty(),
        "searching did not edit"
    );
}

/// Preview 4: after Ctrl+A, Up went to the bottom. As in VS Code it leaves a selection from its
/// start (and Down from its end).
#[test]
fn ctrl_a_then_up_goes_to_the_top_in_the_formatted_view() {
    let f = fixture("ctrl-a-up.json", r#"{"a":[1,2,3],"b":{"c":"d"}}"#);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    assert!(h.state().formatted_on());
    h.key_press_modifiers(egui::Modifiers::COMMAND, Key::A);
    h.run_steps(2);
    assert!(h.state().doc.as_ref().unwrap().text.cursor.line > 0);
    h.key_press(Key::ArrowUp);
    h.run_steps(2);
    assert_eq!(h.state().doc.as_ref().unwrap().text.cursor.line, 0);
}

// Independent retest of the save (same-length external change, typing during the undo
// warning).

/// Another program replaces the file (same length, temp + rename) while it has an unsaved edit;
/// Ctrl+S must not write a mix of both versions silently.
#[test]
fn save_refuses_a_same_length_external_replacement() {
    let body = r#"{"a": 1, "b": 2}"#;
    let f = fixture("qa_ext.json", body);
    let mut h = harness_with(Some(f.clone()), true);
    settle(&mut h, "index finished", indexed);
    edit_value(&mut h, 1, "5");
    settle(&mut h, "the edit is applied", |a| {
        a.doc.as_ref().is_some_and(crate::editing::is_dirty)
    });
    let tmp = f.with_extension("tmp");
    std::fs::write(&tmp, r#"{"a": 1, "b": 9}"#).unwrap();
    let renamed = std::fs::rename(&tmp, &f);
    eprintln!("QA rename over the open file: {renamed:?}");
    h.run_steps(5);
    h.key_press_modifiers(Modifiers::COMMAND, Key::S);
    settle(&mut h, "save ends", |a| {
        a.save_error.is_some()
            || (a.save.is_none() && a.doc.as_ref().is_some_and(|d| !crate::editing::is_dirty(d)))
    });
    let disk = std::fs::read_to_string(&f).unwrap();
    eprintln!(
        "QA disk after save: {disk} | save_error: {:?}",
        h.state().save_error
    );
    assert!(
        disk == r#"{"a": 5, "b": 2}"# || h.state().save_error.is_some(),
        "silent mix of the user's document and the external version: {disk}"
    );
}

#[test]
fn save_refuses_a_same_length_external_replacement_mmap() {
    let body = r#"{"a": 1, "b": 2}"#;
    let f = fixture("qa_ext_mm.json", body);
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);
    edit_value(&mut h, 1, "5");
    settle(&mut h, "the edit is applied", |a| {
        a.doc.as_ref().is_some_and(crate::editing::is_dirty)
    });
    let tmp = f.with_extension("tmp");
    std::fs::write(&tmp, r#"{"a": 1, "b": 9}"#).unwrap();
    let renamed = std::fs::rename(&tmp, &f);
    eprintln!("QA mmap rename over the open file: {renamed:?}");
    h.run_steps(5);
    h.key_press_modifiers(Modifiers::COMMAND, Key::S);
    settle(&mut h, "save ends", |a| {
        a.save_error.is_some()
            || (a.save.is_none() && a.doc.as_ref().is_some_and(|d| !crate::editing::is_dirty(d)))
    });
    let disk = std::fs::read_to_string(&f).unwrap();
    eprintln!(
        "QA mmap disk after save: {disk} | save_error: {:?}",
        h.state().save_error
    );
    assert!(
        disk == r#"{"a": 5, "b": 2}"# || h.state().save_error.is_some(),
        "silent mix (mmap): {disk}"
    );
}

/// Typing while the "Save and drop the undo history?" window is up, then "Save anyway".
#[test]
fn typing_during_the_undo_warning_then_save_anyway() {
    let f = fixture("qa-undo-warn.json", "{\n  \"a\": 1\n}\n");
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);
    h.state_mut().text_view = true;
    h.state_mut().formatted = Some(false);
    h.run_steps(3);
    h.event(egui::Event::Text("x".into()));
    h.run_steps(3);
    assert!(h.state().doc.as_ref().unwrap().src.map.is_dirty());
    let input = crate::editing::save_input(h.state().doc.as_ref().unwrap());
    let mut plan = crate::save_ui::engine::plan(&input, false).unwrap();
    plan.undo_dropped = true;
    h.state_mut().undo_warning = Some((input, plan, After::Nothing));
    h.run_steps(3);
    assert!(shows(&h, "Save and drop the undo history?"));
    h.event(egui::Event::Text("y".into()));
    h.run_steps(3);
    let d = h.state().doc.as_ref().unwrap();
    let shown = String::from_utf8_lossy(&d.src.read_range(0, d.src.len())).into_owned();
    eprintln!("QA doc while the warning is up: {shown:?}");
    let before = std::fs::read_to_string(&f).unwrap();
    h.get_by_label("Save anyway").click();
    // The click is handled on the next frame: "no save running" holds before it too, so wait
    // for the save to start (or to have written the file) first, then for the file to reopen.
    settle(&mut h, "save started", |a| {
        a.save.is_some() || std::fs::read_to_string(&f).is_ok_and(|s| s != before)
    });
    settle(&mut h, "saved", |a| {
        a.save.is_none() && a.doc.as_ref().is_some_and(|d| !d.indexing())
    });
    let disk = std::fs::read_to_string(&f).unwrap();
    let d = h.state().doc.as_ref().unwrap();
    let after = String::from_utf8_lossy(&d.src.read_range(0, d.src.len())).into_owned();
    eprintln!(
        "QA disk {disk:?} | doc after save {after:?} | dirty {}",
        d.src.map.is_dirty()
    );
    assert!(
        disk == shown || d.src.map.is_dirty(),
        "the edit typed during the warning is lost silently: disk {disk:?}, typed {shown:?}"
    );
}

/// A save of `f` (its bytes + `tail`) that dies right after its point of no return: the journal
/// is durable, the file not yet written.
fn crash_a_save(f: &std::path::Path, tail: &[u8]) {
    use crate::save_ui::engine;
    use jv_core::edit::pieces::{Buf, Piece};
    let len = std::fs::metadata(f).unwrap().len();
    let input = engine::SaveInput {
        path: f.to_path_buf(),
        base_len: len,
        pieces: vec![
            Piece {
                buf: Buf::Orig,
                start: 0,
                len,
            },
            Piece {
                buf: Buf::Add,
                start: 0,
                len: tail.len() as u64,
            },
        ],
        add: tail.into(),
        preserve: Vec::new(),
        spill: None,
        base_id: None,
    };
    let plan = engine::plan(&input, false).unwrap();
    let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = engine::execute(
            &input,
            &plan,
            &|p| assert!(p.cancellable, "power loss"),
            &std::sync::atomic::AtomicBool::new(false),
        );
    }));
    assert!(died.is_err(), "the save got past its commit point");
    assert!(engine::journal_path(f).exists());
}

/// Independent retest: after an interrupted save is rolled forward, the session's sidecar and
/// spill describe edits the file already holds; they go (no false "file changed", no double
/// replay).
#[test]
fn a_rolled_forward_save_drops_the_sidecar_and_the_spill() {
    let f = fixture("rolled.json", "[1, 2, 3]");
    crash_a_save(&f, b" ");
    std::fs::write(sidecar_of(&f), b"stale session").unwrap();
    let spill = crate::save_ui::engine::spill_path(&f);
    std::fs::write(&spill, b"stale spill").unwrap();
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);
    assert_eq!(std::fs::read(&f).unwrap(), b"[1, 2, 3] ");
    assert!(!sidecar_of(&f).exists());
    assert!(!spill.exists());
    assert!(h.state().error.is_none(), "{:?}", h.state().error);
    assert!(h.state().doc.as_ref().unwrap().edit.conflict.is_none());
}

/// Independent retest: an interrupted save that cannot be finished leaves the file closed (it
/// may be half rewritten) and its journal in place.
#[test]
fn an_unfinished_save_does_not_open_the_file() {
    let f = fixture("unfinished.json", "[1, 2, 3]");
    crash_a_save(&f, b" ");
    // The part the journal relies on changed: it cannot finish the save.
    std::fs::write(&f, b"[9, 2, 3]").unwrap();
    let mut h = harness(Some(f.clone()));
    h.run_steps(5);
    assert!(h.state().doc.is_none(), "the file must not open");
    let e = h.state().error.clone().unwrap_or_default();
    assert!(e.contains("could not be finished"), "{e}");
    assert!(
        crate::save_ui::engine::journal_path(&f).exists(),
        "the journal is kept"
    );
}

/// The editable (raw) view has the minimap too: its rows, colored like the text; typing updates
/// it in place; a click on it scrolls; its context menu hides it for both views.
#[test]
fn the_editable_view_has_a_minimap() {
    use jv_core::nav::lines::Tok;
    let body: String = std::iter::once("[\n".to_string())
        .chain((0..400).map(|i| format!("  {{\"k\": {i}}},\n")))
        .chain(std::iter::once("  0\n]\n".to_string()))
        .collect();
    let f = fixture("rawmm.json", &body);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    h.state_mut().text_view = true;
    h.state_mut().formatted = Some(false);
    fn raw_mm(a: &App) -> &crate::minimap::Minimap {
        &a.doc.as_ref().unwrap().raw.minimap
    }
    settle(&mut h, "raw minimap", |a| {
        raw_mm(a).rect.is_some() && raw_mm(a).window_done()
    });
    let (first, lines) = raw_mm(h.state()).cached();
    assert_eq!(first, 0);
    assert!(lines.len() > 300, "{} lines", lines.len());
    assert_eq!(lines[0], Some((Tok::Punct, 0, 1)), "the [ line");
    assert_eq!(lines[1].map(|r| r.1), Some(2), "indented two columns");

    // Typing at the start: the minimap keeps its lines while the edited ones are redone.
    let r = h.state().doc.as_ref().unwrap().raw.text_rect.unwrap();
    let at = egui::Pos2::new(r.left() + 1.0, r.top() + 9.0);
    h.event(egui::Event::PointerMoved(at));
    h.step();
    for pressed in [true, false] {
        h.event(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        });
        h.step();
    }
    h.event(egui::Event::Text("7".into()));
    h.step();
    assert!(h.state().doc.as_ref().unwrap().src.map.is_dirty());
    assert!(
        raw_mm(h.state()).cached().1.len() > 300,
        "not cleared by the edit"
    );
    settle(&mut h, "minimap after the edit", |a| {
        raw_mm(a).window_done() && raw_mm(a).cached().1.first() == Some(&Some((Tok::Num, 0, 1)))
    });

    // A click near the minimap's bottom scrolls down.
    let mr = raw_mm(h.state()).rect.unwrap();
    let at = egui::Pos2::new(mr.center().x, mr.bottom() - 4.0);
    h.event(egui::Event::PointerMoved(at));
    h.step();
    for pressed in [true, false] {
        h.event(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        });
        h.step();
    }
    h.run_steps(2);
    assert!(
        h.state().doc.as_ref().unwrap().raw.top > 100,
        "{}",
        h.state().doc.as_ref().unwrap().raw.top
    );

    // Its context menu hides it, for the formatted view too.
    let at = r.center();
    h.event(egui::Event::PointerMoved(at));
    h.step();
    for pressed in [true, false] {
        h.event(egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: Modifiers::NONE,
        });
        h.step();
    }
    h.run_steps(3);
    h.get_by_label("Hide minimap").click();
    h.run_steps(3);
    assert!(h.state().minimap_off, "{}", dump(&h));
    let r2 = h.state().doc.as_ref().unwrap().raw.text_rect.unwrap();
    assert!(r2.right() > r.right(), "the text took the minimap's place");
    h.state_mut().formatted = Some(true);
    h.run_steps(3);
    assert!(h.state().doc.as_ref().unwrap().text.minimap.off);
}

/// The editable view follows the selection like the formatted view: the tree's selected node
/// puts the caret on it, a search hit selects its bytes, and the caret's node is what the tree
/// opens at when switching back.
#[test]
fn the_editable_view_follows_the_selection() {
    let body = "{@  \"a\": 1,@  \"b\": {@    \"c\": \"needle\"@  },@  \"d\": [true, false]@}@"
        .replace('@', "\n");
    let f = fixture("rawsync.json", &body);
    let mut h = harness(Some(f));
    settle(&mut h, "index finished", indexed);
    let start_of = |needle: &str| body.find(needle).unwrap() as u64;
    // Tree: select "d", switch to the editable view.
    h.state_mut().text_view = false;
    h.run_steps(2);
    h.state_mut().doc.as_mut().unwrap().view.selected = Some(vec![0, 2]);
    h.run_steps(2);
    h.state_mut().text_view = true;
    h.state_mut().formatted = Some(false);
    h.run_steps(3);
    let raw = |a: &App| {
        (
            a.doc.as_ref().unwrap().raw.caret,
            a.doc.as_ref().unwrap().raw.anchor,
        )
    };
    assert_eq!(
        raw(h.state()),
        (start_of("\"d\""), None),
        "caret on the tree's node"
    );

    // Search: the hit's bytes are selected.
    h.key_press_modifiers(Modifiers::COMMAND, Key::F);
    h.run_steps(3);
    h.get_by_role(egui::accesskit::Role::TextInput)
        .type_text("needle");
    h.run_steps(2);
    h.key_press(Key::Enter);
    let hit = start_of("needle");
    settle(&mut h, "hit selected", |a| raw(a) == (hit + 6, Some(hit)));
    assert_eq!(
        h.state().doc.as_ref().unwrap().view.selected,
        Some(vec![0, 1, 0])
    );
    h.key_press(Key::Escape);
    h.run_steps(2);

    // The caret moves to "a" (as a click or the keys would): the tree opens there.
    h.state_mut().doc.as_mut().unwrap().raw.caret = start_of("\"a\"") + 2;
    h.state_mut().doc.as_mut().unwrap().raw.anchor = None;
    h.run_steps(2);
    assert_eq!(
        h.state().doc.as_ref().unwrap().view.selected,
        Some(vec![0, 0])
    );
    h.state_mut().formatted = Some(true);
    h.run_steps(3);
    assert_eq!(
        h.state().doc.as_ref().unwrap().text.cursor.line,
        1,
        "formatted view on \"a\""
    );
    assert!(!h.state().doc.as_ref().unwrap().src.map.is_dirty());
}

/// QA: a pure insertion from before a save, undone past the save and redone, is journaled as a
/// transaction against the SAVED file (which already holds it); a further edit makes the
/// document dirty, a crash keeps the sidecar, and the reopen replays the insertion twice.
#[test]
fn qa_redo_past_a_save_then_crash_restores_the_document() {
    let f = fixture("qa-redo-past-save.json", "[1]\n");
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);
    h.state_mut().text_view = true;
    h.state_mut().formatted = Some(false);
    h.run_steps(3);
    h.event(egui::Event::Text("x".into()));
    h.run_steps(3);
    assert!(h.state().doc.as_ref().unwrap().src.map.is_dirty());
    h.key_press_modifiers(Modifiers::COMMAND, Key::S);
    settle(&mut h, "save started", |a| {
        a.save.is_some() || std::fs::read_to_string(&f).is_ok_and(|s| s != "[1]\n")
    });
    settle(&mut h, "saved", |a| saved(a) && indexed(a));
    let disk = std::fs::read(&f).unwrap();
    eprintln!("QA disk after save {:?}", String::from_utf8_lossy(&disk));
    h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    settle(&mut h, "undone past the save", |a| {
        a.doc.as_ref().is_some_and(|d| d.src.map.is_dirty())
    });
    h.key_press_modifiers(Modifiers::COMMAND, Key::Y);
    settle(&mut h, "redone", |a| {
        a.doc.as_ref().is_some_and(|d| !d.src.map.is_dirty())
    });
    h.state_mut().text_view = true;
    h.state_mut().formatted = Some(false);
    h.run_steps(3);
    h.event(egui::Event::Text("z".into()));
    h.run_steps(3);
    let d = h.state().doc.as_ref().unwrap();
    let want = d.src.read_range(0, d.src.len()).into_owned();
    eprintln!(
        "QA doc before the crash {:?}",
        String::from_utf8_lossy(&want)
    );
    assert!(d.src.map.is_dirty());
    drop(h);
    assert!(sidecar_of(&f).exists());
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "reopened", indexed);
    let got = match h.state().doc.as_ref() {
        Some(d) => d.src.read_range(0, d.src.len()).into_owned(),
        None => Vec::new(),
    };
    eprintln!(
        "QA restored {:?} restored-bar {} error {:?}",
        String::from_utf8_lossy(&got),
        h.state().restored.is_some(),
        h.state().error
    );
    assert_eq!(
        String::from_utf8_lossy(&got),
        String::from_utf8_lossy(&want),
        "the crash recovery restores the document as it was"
    );
}

/// QA: the same with a step after the save that removes the pre-save step's bytes (the redo
/// this branch fixed): Txn(A) replays twice and the Redo(B) record no longer fits.
#[test]
fn qa_redo_two_steps_past_a_save_then_crash() {
    let f = fixture("qa-redo-past-save-2.json", "[1]\n");
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);
    h.state_mut().text_view = true;
    h.state_mut().formatted = Some(false);
    h.run_steps(3);
    h.event(egui::Event::Text("x".into()));
    h.run_steps(3);
    h.key_press_modifiers(Modifiers::COMMAND, Key::S);
    settle(&mut h, "save started", |a| {
        a.save.is_some() || std::fs::read_to_string(&f).is_ok_and(|s| s != "[1]\n")
    });
    settle(&mut h, "saved", |a| saved(a) && indexed(a));
    h.state_mut().text_view = true;
    h.state_mut().formatted = Some(false);
    h.run_steps(3);
    let d = h.state_mut().doc.as_mut().unwrap();
    d.commit_text(0, 1, b"", jv_core::edit::map::Group::New)
        .unwrap();
    h.run_steps(3);
    for k in [Key::Z, Key::Z, Key::Y, Key::Y] {
        h.key_press_modifiers(Modifiers::COMMAND, k);
        h.run_steps(4);
        let d = h.state().doc.as_ref().unwrap();
        eprintln!(
            "QA after {k:?}: {:?} ({})",
            String::from_utf8_lossy(&d.src.read_range(0, d.src.len())),
            status(h.state())
        );
    }
    let d = h.state().doc.as_ref().unwrap();
    let want = d.src.read_range(0, d.src.len()).into_owned();
    assert!(d.src.map.is_dirty());
    drop(h);
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "reopened", indexed);
    let got = match h.state().doc.as_ref() {
        Some(d) => d.src.read_range(0, d.src.len()).into_owned(),
        None => Vec::new(),
    };
    eprintln!(
        "QA restored {:?} want {:?} status {:?}",
        String::from_utf8_lossy(&got),
        String::from_utf8_lossy(&want),
        status(h.state())
    );
    assert_eq!(
        String::from_utf8_lossy(&got),
        String::from_utf8_lossy(&want)
    );
}

/// Steps in the editable view (`^S` save, `^Z` undo, `^Y` redo, `<` backspace, anything else
/// typed), then a crash: reopening restores exactly the document as it was (or the file, when
/// nothing was unsaved).
fn crash_after(name: &str, steps: &[&str]) {
    let f = fixture(name, "[1]\n");
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);
    h.state_mut().text_view = true;
    h.state_mut().formatted = Some(false);
    h.run_steps(3);
    for &s in steps {
        match s {
            "^S" => {
                let before = std::fs::read(&f).unwrap();
                h.key_press_modifiers(Modifiers::COMMAND, Key::S);
                settle(&mut h, "save started", |a| {
                    a.save.is_some() || std::fs::read(&f).is_ok_and(|b| b != before)
                });
                settle(&mut h, "saved", |a| saved(a) && indexed(a));
                h.state_mut().text_view = true;
                h.state_mut().formatted = Some(false);
                h.run_steps(3);
            }
            "^Z" => h.key_press_modifiers(Modifiers::COMMAND, Key::Z),
            "^Y" => h.key_press_modifiers(Modifiers::COMMAND, Key::Y),
            "<" => h.key_press(Key::Backspace),
            "Home" => h.key_press(Key::Home),
            t => h.event(egui::Event::Text(t.into())),
        }
        h.run_steps(3);
    }
    let d = h.state().doc.as_ref().unwrap();
    let want = String::from_utf8_lossy(&d.src.read_range(0, d.src.len())).into_owned();
    drop(h);
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "reopened", indexed);
    let d = h.state().doc.as_ref().unwrap();
    let got = String::from_utf8_lossy(&d.src.read_range(0, d.src.len())).into_owned();
    assert_eq!(got, want, "{steps:?}: restored {:?}", h.state().error);
}

/// Undo and redo past a save, in every order, then a crash.
#[test]
fn crash_recovery_after_undo_and_redo_past_a_save() {
    for (i, steps) in [
        &["x", "^S", "^Z"][..],
        &["x", "^S", "^Z", "z"],
        &["x", "^S", "^Z", "^Y", "z"],
        &["x", "^S", "<", "^Z", "^Z", "^Y"],
        &["x", "^S", "<", "^Z", "^Z", "^Y", "^Y"],
        &["x", "^S", "^Z", "z", "^Z"],
        &["x", "^S", "^Z", "z", "^Z", "^Y"],
        &["x", "^S", "y", "^S", "^Z", "^Z", "q"],
        &["x", "^S", "y", "^Z", "^Z", "^Y"],
        // No save: everything undone (the sidecar goes), then redone step by step.
        &["x", "Home", "y", "^Z", "^Z", "^Y", "^Y"],
        &["x", "Home", "y", "^Z", "^Z", "^Y", "^Y", "^Z"],
        &["x", "Home", "y", "^Z", "^Z", "^Y", "q"],
        &["x", "^S", "^Z", "^Y", "Home", "q", "^Z", "^Z", "^Y", "^Y"],
    ]
    .into_iter()
    .enumerate()
    {
        crash_after(&format!("crash-past-save-{i}.json"), steps);
    }
}

// ---- QA (crash-restart) ----

fn qa_doc_text(a: &App) -> String {
    let d = a.doc.as_ref().unwrap();
    String::from_utf8_lossy(&d.src.read_range(0, d.src.len())).into_owned()
}

/// Like `crash_after`, plus invariants: before the crash a sidecar exists iff the document
/// differs from the file; after the reopen the document is restored, undoing everything gives
/// the file and redoing everything gives the restored document again.
fn qa_crash_after(name: &str, steps: &[&str]) -> Result<(), String> {
    let body = std::env::var("QA_BODY").unwrap_or_else(|_| "[1]\n".into());
    let f = fixture(name, &body);
    let _ = std::fs::remove_file(sidecar_of(&f));
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);
    h.state_mut().text_view = true;
    h.state_mut().formatted = Some(false);
    h.run_steps(3);
    for &s in steps {
        match s {
            "^S" => {
                if !crate::editing::is_dirty(h.state().doc.as_ref().unwrap()) {
                    continue;
                }
                let before = std::fs::read(&f).unwrap();
                h.key_press_modifiers(Modifiers::COMMAND, Key::S);
                settle(&mut h, "save started", |a| {
                    a.save.is_some() || std::fs::read(&f).is_ok_and(|b| b != before)
                });
                settle(&mut h, "saved", |a| saved(a) && indexed(a));
                h.state_mut().text_view = true;
                h.state_mut().formatted = Some(false);
                h.run_steps(3);
            }
            "^Z" => h.key_press_modifiers(Modifiers::COMMAND, Key::Z),
            "^Y" => h.key_press_modifiers(Modifiers::COMMAND, Key::Y),
            "<" => h.key_press(Key::Backspace),
            "Home" => h.key_press(Key::Home),
            "End" => h.key_press(Key::End),
            "Left" => h.key_press(Key::ArrowLeft),
            t => h.event(egui::Event::Text(t.into())),
        }
        h.run_steps(3);
    }
    let want = qa_doc_text(h.state());
    let file = String::from_utf8_lossy(&std::fs::read(&f).unwrap()).into_owned();
    let dirty = crate::editing::is_dirty(h.state().doc.as_ref().unwrap());
    let side = sidecar_of(&f).exists();
    if dirty != (want != file) {
        return Err(format!(
            "{steps:?}: is_dirty {dirty} but doc {want:?} file {file:?}"
        ));
    }
    if dirty && !side {
        return Err(format!(
            "{steps:?}: dirty ({want:?} vs file {file:?}) but no sidecar"
        ));
    }
    if !dirty && side {
        eprintln!("QA NOTE {steps:?}: clean but a sidecar is left");
    }
    drop(h);
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "reopened", indexed);
    let got = qa_doc_text(h.state());
    if got != want {
        return Err(format!(
            "{steps:?}: restored {got:?} want {want:?} (file {file:?}) error {:?} conflict {:?}",
            h.state().error,
            h.state()
                .doc
                .as_ref()
                .unwrap()
                .edit
                .conflict
                .as_ref()
                .map(|c| c.reason.clone())
        ));
    }
    let rd = crate::editing::is_dirty(h.state().doc.as_ref().unwrap());
    if rd != (got != file) {
        return Err(format!(
            "{steps:?}: after reopen is_dirty {rd}, doc {got:?} file {file:?}"
        ));
    }
    // Undo everything: back to the file, no sidecar.
    let mut k = 0;
    while k < 100 && h.state_mut().doc.as_mut().unwrap().undo_edit().is_some() {
        k += 1;
    }
    h.run_steps(3);
    let u = qa_doc_text(h.state());
    if u != file {
        return Err(format!(
            "{steps:?}: after reopen, undo all ({k}) gives {u:?}, file {file:?}"
        ));
    }
    if sidecar_of(&f).exists() {
        return Err(format!(
            "{steps:?}: after reopen + undo all, the sidecar is left"
        ));
    }
    for _ in 0..k {
        h.state_mut().doc.as_mut().unwrap().redo_edit();
    }
    h.run_steps(3);
    let r = qa_doc_text(h.state());
    if r != want {
        return Err(format!(
            "{steps:?}: after reopen, undo all + redo {k} gives {r:?}, want {want:?}"
        ));
    }
    Ok(())
}

#[test]
fn qa_crash_restart_random_sequences() {
    let n: u64 = std::env::var("QA_N")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(40);
    let seed0: u64 = std::env::var("QA_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let alphabet = [
        "x", "y", "<", "Home", "End", "Left", "^Z", "^Z", "^Y", "^Y", "^S", " ",
    ];
    let mut fails = Vec::new();
    for case in 0..n {
        let mut s = (seed0 + case)
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let mut next = || {
            s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (s >> 33) as usize
        };
        let len = 4 + next() % 14;
        let steps: Vec<&str> = (0..len)
            .map(|_| alphabet[next() % alphabet.len()])
            .collect();
        if let Err(e) = qa_crash_after(&format!("qa-fuzz-{seed0}-{case}.json"), &steps) {
            eprintln!("QA FAIL case {case}: {e}");
            fails.push(e);
        }
    }
    assert!(
        fails.is_empty(),
        "{} of {n} failed:\n{}",
        fails.len(),
        fails.join("\n")
    );
}

#[test]
fn qa_crash_restart_specific() {
    let cases: &[&[&str]] = &[
        &["x", "^S", "^Z", "a", "<"],
        &["x", "^S", "<", "^Z", "^Z", "a", "<"],
        &["x", "^S", "y", "^Z"],
        &["y", "^Z", "a", "Home", "b", "^Z"],
        &["x", "^S", "y", "Left", "z", "^Z"],
        &[
            "^S", "y", "^Z", " ", " ", "y", "<", "x", "Home", "^Z", "x", " ", "^Y", "Left", "^Y",
        ],
        &[
            "x", "^Y", "^S", "End", "^Z", "^S", " ", "x", "End", "y", "<", "<", "y", "^Z",
        ],
    ];
    let mut fails = Vec::new();
    for (i, c) in cases.iter().enumerate() {
        if let Err(e) = qa_crash_after(&format!("qa-spec-{i}.json"), c) {
            eprintln!("QA FAIL {i}: {e}");
            fails.push(e);
        }
    }
    assert!(fails.is_empty(), "{}", fails.join("\n"));
}

/// Cost: a 4 MB file replaced by "[]", saved, then Ctrl+Z / Ctrl+Y past the save: every undo
/// reloads the stash into the add buffer (it grows) and the restart rewrites ALL of it.
#[test]
fn qa_restart_cost_past_a_save() {
    let mut body = String::from("[");
    while body.len() < 4 << 20 {
        body.push_str("1234567,");
    }
    body.push_str("0]");
    let f = fixture("qa-cost-save.json", &body);
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);
    h.state_mut().text_view = true;
    h.state_mut().formatted = Some(false);
    h.run_steps(3);
    let n = h.state().doc.as_ref().unwrap().src.len();
    h.state_mut()
        .doc
        .as_mut()
        .unwrap()
        .commit_text(0, n, b"[]", jv_core::edit::map::Group::New)
        .unwrap();
    h.run_steps(3);
    h.key_press_modifiers(Modifiers::COMMAND, Key::S);
    settle(&mut h, "save started", |a| {
        a.save.is_some() || std::fs::read(&f).is_ok_and(|b| b.len() < 10)
    });
    settle(&mut h, "saved", |a| saved(a) && indexed(a));
    let side = sidecar_of(&f);
    let mut total = 0u64;
    let t = Instant::now();
    for i in 0..12 {
        let t1 = Instant::now();
        {
            let d = h.state_mut().doc.as_mut().unwrap();
            if i % 2 == 0 {
                d.undo_edit().unwrap();
            } else {
                d.redo_edit().unwrap();
            }
        }
        let dt = t1.elapsed();
        h.run_steps(2);
        let len = std::fs::metadata(&side).map(|m| m.len()).unwrap_or(0);
        total += len;
        let d = h.state().doc.as_ref().unwrap();
        eprintln!(
            "QA {} {i}: {dt:?} sidecar {len} add {}",
            if i % 2 == 0 { "undo" } else { "redo" },
            d.src.map.add.len()
        );
    }
    eprintln!(
        "QA total {:?}, ~{} MB of sidecar written",
        t.elapsed(),
        total >> 20
    );
    // And the last state (undone past the save) recovers after a crash.
    h.state_mut().doc.as_mut().unwrap().undo_edit().unwrap();
    let want = qa_doc_text(h.state());
    drop(h);
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "reopened", indexed);
    assert!(
        qa_doc_text(h.state()) == want,
        "big undo past a save not restored"
    );
}

// ---- QA3 (crash, reopen, continue) ----

/// Steps as in `qa_crash_after`, plus "!" = crash and reopen in the middle (the restored
/// document must equal the one before; the work continues on it). A final crash at the end.
fn qa3_multi_crash(name: &str, steps: &[&str]) -> Result<(), String> {
    let body = std::env::var("QA_BODY").unwrap_or_else(|_| "[1]\n".into());
    let f = fixture(name, &body);
    let _ = std::fs::remove_file(sidecar_of(&f));
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);
    h.state_mut().text_view = true;
    h.state_mut().formatted = Some(false);
    h.run_steps(3);
    let mut all: Vec<&str> = steps.to_vec();
    all.push("!");
    for (i, &s) in all.iter().enumerate() {
        match s {
            "!" => {
                let want = qa_doc_text(h.state());
                let file = String::from_utf8_lossy(&std::fs::read(&f).unwrap()).into_owned();
                let dirty = crate::editing::is_dirty(h.state().doc.as_ref().unwrap());
                let side = sidecar_of(&f).exists();
                if dirty && !side {
                    return Err(format!(
                        "{steps:?} @{i}: dirty, no sidecar ({want:?} vs {file:?})"
                    ));
                }
                drop(h);
                h = harness(Some(f.clone()));
                settle(&mut h, "reopened", indexed);
                let got = qa_doc_text(h.state());
                let d = h.state().doc.as_ref().unwrap();
                let c = d.edit.conflict.as_ref().map(|c| c.reason.clone());
                if got != want || c.is_some() {
                    return Err(format!(
                        "{steps:?} @{i}: restored {got:?} want {want:?} file {file:?} conflict {c:?} error {:?}",
                        h.state().error
                    ));
                }
                h.state_mut().text_view = true;
                h.state_mut().formatted = Some(false);
                h.run_steps(3);
                continue;
            }
            "^S" => {
                if !crate::editing::is_dirty(h.state().doc.as_ref().unwrap()) {
                    continue;
                }
                let before = std::fs::read(&f).unwrap();
                h.key_press_modifiers(Modifiers::COMMAND, Key::S);
                settle(&mut h, "save started", |a| {
                    a.save.is_some() || std::fs::read(&f).is_ok_and(|b| b != before)
                });
                settle(&mut h, "saved", |a| saved(a) && indexed(a));
                h.state_mut().text_view = true;
                h.state_mut().formatted = Some(false);
                h.run_steps(3);
            }
            "^Z" => h.key_press_modifiers(Modifiers::COMMAND, Key::Z),
            "^Y" => h.key_press_modifiers(Modifiers::COMMAND, Key::Y),
            "<" => h.key_press(Key::Backspace),
            "Home" => h.key_press(Key::Home),
            "End" => h.key_press(Key::End),
            "Left" => h.key_press(Key::ArrowLeft),
            t => h.event(egui::Event::Text(t.into())),
        }
        h.run_steps(3);
    }
    // After the final reopen: undo all gives the file, redo all the document.
    let want = qa_doc_text(h.state());
    let file = String::from_utf8_lossy(&std::fs::read(&f).unwrap()).into_owned();
    let mut k = 0;
    while k < 100 && h.state_mut().doc.as_mut().unwrap().undo_edit().is_some() {
        k += 1;
    }
    let u = qa_doc_text(h.state());
    if u != file {
        return Err(format!(
            "{steps:?}: final undo all ({k}) gives {u:?}, file {file:?}"
        ));
    }
    for _ in 0..k {
        h.state_mut().doc.as_mut().unwrap().redo_edit();
    }
    if qa_doc_text(h.state()) != want {
        return Err(format!(
            "{steps:?}: final redo all gives {:?} want {want:?}",
            qa_doc_text(h.state())
        ));
    }
    Ok(())
}

#[test]
fn qa3_recovered_base_step_then_save_and_undo_past_it() {
    let cases: &[&[&str]] = &[
        &["x", "Home", "y", "^Z", "^Z", "^Y", "!", "^S", "^Z"],
        &["x", "Home", "y", "^Z", "^Z", "^Y", "!", "^S", "^Z", "^Y"],
        &[
            "x", "Home", "y", "^Z", "^Z", "^Y", "!", "q", "^S", "^Z", "^Z",
        ],
        &[
            "x", "Home", "y", "^Z", "^Z", "^Y", "!", "q", "^S", "^Z", "^Z", "^Y",
        ],
        &[
            "x", "Home", "y", "^Z", "^Z", "^Y", "!", "^Z", "^Y", "!", "^Z",
        ],
        &["x", "^S", "^Z", "!", "^Y", "!", "^Z"],
        &["x", "^S", "^Z", "!", "q", "!", "^Z", "^Z", "!"],
        &["x", "^S", "^Z", "!", "^S", "^Z", "!", "^Y"],
    ];
    let mut fails = Vec::new();
    for (i, c) in cases.iter().enumerate() {
        if let Err(e) = qa3_multi_crash(&format!("qa3-multi-{i}.json"), c) {
            eprintln!("QA3 FAIL {i}: {e}");
            fails.push(e);
        }
    }
    assert!(fails.is_empty(), "{}", fails.join("\n"));
}

#[test]
fn qa3_multi_crash_random() {
    let n: u64 = std::env::var("QA_N")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(30);
    let seed0: u64 = std::env::var("QA_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let alphabet = [
        "x", "y", "<", "Home", "End", "^Z", "^Z", "^Y", "^Y", "^S", "!",
    ];
    let mut fails = Vec::new();
    for case in 0..n {
        let mut s = (seed0 + case)
            .wrapping_mul(0x9E3779B97F4A7C15)
            .wrapping_add(7);
        let mut next = || {
            s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (s >> 33) as usize
        };
        let len = 4 + next() % 16;
        let steps: Vec<&str> = (0..len)
            .map(|_| alphabet[next() % alphabet.len()])
            .collect();
        if let Err(e) = qa3_multi_crash(&format!("qa3-mr-{seed0}-{case}.json"), &steps) {
            eprintln!("QA3 FAIL case {case}: {e}");
            fails.push(e);
        }
    }
    assert!(
        fails.is_empty(),
        "{} of {n} failed:\n{}",
        fails.len(),
        fails.join("\n")
    );
}

/// QA probe: Format Document through the spill, value edits, save, undo past the save, crash.
fn qasp_run(name: &str, steps: &[&str]) -> Result<(), String> {
    let mut body = Vec::new();
    minified(FORMAT_IN_MEMORY + (1 << 20), &mut body);
    let f = fixture(name, std::str::from_utf8(&body).unwrap());
    let spill = spill_of(&f);
    let side = sidecar_of(&f);
    let _ = std::fs::remove_file(&spill);
    let _ = std::fs::remove_file(&side);
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);
    fn text(a: &App) -> Vec<u8> {
        let d = a.doc.as_ref().unwrap();
        d.src.read_range(0, d.src.len()).to_vec()
    }
    let mut v = 100;
    for (i, &s) in steps.iter().enumerate() {
        match s {
            "F" => press_format(&mut h),
            "S" => {
                if !crate::editing::is_dirty(h.state().doc.as_ref().unwrap()) {
                    continue;
                }
                h.key_press_modifiers(Modifiers::COMMAND, Key::S);
                settle(&mut h, "saved", |a| saved(a) && indexed(a));
            }
            "Z" => {
                h.state_mut().doc.as_mut().unwrap().undo_edit();
            }
            "Y" => {
                h.state_mut().doc.as_mut().unwrap().redo_edit();
            }
            "!" => {
                let want = text(h.state());
                let d = h.state().doc.as_ref().unwrap();
                let dirty = crate::editing::is_dirty(d);
                let unj = false;
                let _ = d.flush_sidecar();
                drop(h);
                let (sd, sp) = (side.exists(), spill.exists());
                h = harness(Some(f.clone()));
                settle(&mut h, "reopened", indexed);
                let got = text(h.state());
                let c = h
                    .state()
                    .doc
                    .as_ref()
                    .unwrap()
                    .edit
                    .conflict
                    .as_ref()
                    .map(|c| c.reason.clone());
                if got != want || c.is_some() {
                    return Err(format!(
                        "{steps:?} @{i}: restored {} bytes want {} (dirty {dirty} unj {unj} sidecar {sd} spill {sp}) conflict {c:?}",
                        got.len(),
                        want.len()
                    ));
                }
            }
            k => {
                let idx: u64 = k[1..].parse().unwrap();
                v += 1;
                let r =
                    h.state_mut()
                        .doc
                        .as_mut()
                        .unwrap()
                        .commit(&jv_core::edit::ops::Op::Replace {
                            path: vec![0, idx, 0],
                            value: v.to_string(),
                        });
                if let Err(e) = r {
                    return Err(format!("{steps:?} @{i}: value edit refused: {e}"));
                }
            }
        }
        h.run_steps(2);
    }
    drop(h);
    let (sd, sp) = (side.exists(), spill.exists());
    let _ = std::fs::remove_file(&side);
    let _ = std::fs::remove_file(&spill);
    if sd && !sp {
        return Err(format!("{steps:?}: sidecar left without its spill file"));
    }
    Ok(())
}

#[test]
fn qasp_save_paths() {
    let cases: &[&[&str]] = &[
        &["F", "V0", "S", "Z", "V1", "!"],
        &["F", "V0", "S", "Z", "Z", "Y", "V1", "!"],
        &["F", "S", "Z", "Y", "V1", "!", "V2", "!"],
        &["F", "V0", "S", "Z", "Z", "!", "Y", "Y", "!"],
        &[
            "F", "V0", "S", "F", "V3", "Z", "Z", "Z", "V2", "!", "Z", "!",
        ],
        &["F", "S", "F", "S", "Z", "Z", "V1", "!"],
        &["F", "V0", "!", "S", "Z", "V5", "!"],
        &["F", "V0", "S", "Z", "Y", "!"],
    ];
    let mut fails = Vec::new();
    for (i, c) in cases.iter().enumerate() {
        if let Err(e) = qasp_run(&format!("qasp-{i}.json"), c) {
            eprintln!("QASP FAIL {i}: {e}");
            fails.push(e);
        }
    }
    assert!(fails.is_empty(), "{}", fails.join("\n"));
}

/// QA round 2: the 8.3 short name of `p` (None where the volume has none).
#[cfg(windows)]
fn qa2_short_name(p: &std::path::Path) -> Option<PathBuf> {
    use std::os::windows::process::CommandExt;
    let o = std::process::Command::new("cmd")
        .raw_arg(format!("/c for %I in (\"{}\") do @echo %~sI", p.display()))
        .output()
        .ok()?;
    let s = PathBuf::from(String::from_utf8_lossy(&o.stdout).trim());
    (s.file_name() != p.file_name()).then_some(s)
}

/// QA round 2: a document opened by its short name saves under its long name (`d.path`); a
/// save interrupted there must be finished when the file is opened by its short name again.
#[cfg(windows)]
#[test]
fn qa2_short_name_interrupted_save_is_finished() {
    let f = fixture("qa2-a-rather-long-file-name.json", "[1, 2, 3]");
    let Some(short) = qa2_short_name(&f) else {
        eprintln!("no 8.3 names: skipped");
        return;
    };
    let mut h = harness(Some(short.clone()));
    settle(&mut h, "index finished", indexed);
    let saves_to = crate::editing::save_input(h.state().doc.as_ref().unwrap()).path;
    eprintln!(
        "opened {} , saves to {}",
        short.display(),
        saves_to.display()
    );
    drop(h);
    crash_a_save(&saves_to, b" ");
    let mut h = harness(Some(short));
    h.run_steps(5);
    settle(&mut h, "index finished", |a| a.doc.is_none() || indexed(a));
    eprintln!("error {:?}", h.state().error);
    assert!(
        !crate::save_ui::engine::journal_path(&f).exists(),
        "the interrupted save's journal was not seen; the file opened as {:?}",
        String::from_utf8_lossy(&std::fs::read(&f).unwrap())
    );
}
