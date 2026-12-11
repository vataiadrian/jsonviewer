//! Headless GUI tests: the whole `App` runs in an `egui_kittest` harness (no window, no GPU),
//! widgets are found by their AccessKit label and clicked / typed into like a user would.
//! Background work (indexing, search) runs on real threads, so `settle` steps frames until
//! the app reaches the state under test.
//!
//! When a query fails, `dump` prints the AccessKit tree: every widget with its role, label
//! and rect, so a failure is readable without a screenshot.

use super::*;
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

/// Retest "edit + commit": tree, editor mode, F2 on a value, new value, save to the sidecar,
/// Commit to .json; the file on disk has the new value and the sidecar is gone.
#[test]
fn editing_a_value_and_committing_writes_the_file() {
    let f = fixture("edit.json", r#"{"version": 41, "name": "x"}"#);
    let mut h = harness(Some(f.clone()));
    settle(&mut h, "index finished", indexed);

    h.key_press_modifiers(Modifiers::COMMAND, Key::Num1);
    h.key_press_modifiers(Modifiers::COMMAND, Key::E);
    h.run_steps(3);
    assert!(h.state().editing, "Ctrl+E: editor mode\n{}", dump(&h));
    h.key_press(Key::ArrowDown);
    h.run_steps(2);
    h.key_press(Key::ArrowDown);
    h.run_steps(2);
    h.key_press(Key::F2);
    h.run_steps(3);
    assert!(
        h.state().dialog.is_some(),
        "F2 opens the edit dialog\n{}",
        dump(&h)
    );
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    h.run_steps(1);
    h.get_by(|n| n.role() == egui::accesskit::Role::MultilineTextInput || n.is_focused())
        .type_text("42");
    h.run_steps(2);
    h.get_by_label("Save to sidecar").click();
    h.run_steps(3);
    assert!(h.state().dialog.is_none(), "{}", dump(&h));

    h.get_by_label("Commit to .json").click();
    settle(&mut h, "commit finished", |a| {
        a.doc.as_ref().is_some_and(|d| d.src.map.pending() == 0)
    });
    let on_disk = std::fs::read_to_string(&f).unwrap();
    let v: serde_json::Value = serde_json::from_str(&on_disk).unwrap();
    assert_eq!(v["version"], 42, "{on_disk}");
    assert_eq!(v["name"], "x");
    let mut sidecar = f.into_os_string();
    sidecar.push(".jvedit");
    assert!(
        !PathBuf::from(sidecar).exists(),
        "the sidecar is removed after the commit"
    );
}
