//! Headless tests of the raw text view inside the whole app (`egui_kittest`): clicks, typing,
//! deletes, undo, selection and copy, on real files.

use crate::app::{App, Args};
use eframe::egui::{self, Event, Key, Modifiers, PointerButton, Pos2};
use egui_kittest::Harness;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn fixture(name: &str, body: &[u8]) -> PathBuf {
    let dir = jv_core::scratch::root().join(format!("jv-raw-tests-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    std::fs::write(&p, body).unwrap();
    // A process id can come back: an earlier run's sidecar would be restored.
    let _ = std::fs::remove_file(jv_core::edit::sidecar::beside(&p));
    p
}

fn harness(file: PathBuf) -> Harness<'static, App> {
    let args = Args {
        file: Some(file),
        measure_out: None,
        measure_search: None,
        measure_mutate: None,
        screenshot: None,
        no_mmap: false,
        mmap: false,
        export: None,
    };
    let mut h = Harness::builder()
        .with_size([1100.0, 760.0])
        .allow_missing_glyphs()
        .build_eframe(move |cc| App::new(cc, args, Instant::now()));
    let t = Instant::now();
    while h.state().doc.as_ref().is_none_or(|d| d.indexing()) {
        assert!(t.elapsed() < Duration::from_secs(20), "indexing timed out");
        h.step();
        std::thread::sleep(Duration::from_millis(2));
    }
    h.state_mut().text_view = true;
    h.state_mut().formatted = Some(false);
    h.run_steps(3);
    h
}

fn bytes(h: &Harness<'_, App>) -> Vec<u8> {
    let d = h.state().doc.as_ref().unwrap();
    d.src.read_range(0, d.src.len()).into_owned()
}

fn caret(h: &Harness<'_, App>) -> u64 {
    h.state().doc.as_ref().unwrap().raw.caret
}

/// Click at (line, column) of the text (0-based; columns are monospace cells).
fn click(h: &mut Harness<'_, App>, line: usize, col: usize) {
    let r = h.state().doc.as_ref().unwrap().raw.text_rect.unwrap();
    let cw = h
        .ctx
        .fonts_mut(|f| f.glyph_width(&egui::FontId::monospace(13.0), 'x'));
    let pos = Pos2::new(
        r.left() + col as f32 * cw + 1.0,
        r.top() + line as f32 * 18.0 + 9.0,
    );
    h.event(Event::PointerMoved(pos));
    h.step();
    for pressed in [true, false] {
        h.event(Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        });
        h.step();
    }
    h.run_steps(2);
}

fn typed(h: &mut Harness<'_, App>, s: &str) {
    for c in s.chars() {
        h.event(Event::Text(c.to_string()));
        h.step();
    }
    h.run_steps(2);
}

#[test]
fn typing_at_a_click_edits_the_bytes_and_one_undo_takes_the_word_back() {
    let f = fixture("type.json", b"{\"a\": 1,\n \"b\": 2}\n");
    let mut h = harness(f.clone());
    click(&mut h, 1, 6); // after `"b": `
    assert_eq!(caret(&h), 15);
    typed(&mut h, "34");
    assert_eq!(bytes(&h), b"{\"a\": 1,\n \"b\": 342}\n");
    assert_eq!(caret(&h), 17);
    let d = h.state().doc.as_ref().unwrap();
    assert!(d.src.map.is_dirty());
    assert_eq!(
        d.src.map.applied().len(),
        1,
        "a typing run is one undo step"
    );
    // Nothing is written to the file before a save.
    assert_eq!(std::fs::read(&f).unwrap(), b"{\"a\": 1,\n \"b\": 2}\n");
    h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    h.run_steps(3);
    assert_eq!(bytes(&h), b"{\"a\": 1,\n \"b\": 2}\n");
    assert_eq!(caret(&h), 15, "the caret goes back to where the text was");
    assert!(!h.state().doc.as_ref().unwrap().src.map.is_dirty());
}

#[test]
fn backspace_delete_and_enter_keep_crlf_and_utf8_whole() {
    let f = fixture("crlf.json", "[\"é\",\r\n 1,\r\n 2]".as_bytes());
    let mut h = harness(f);
    click(&mut h, 0, 3); // after `["é`
    assert_eq!(caret(&h), 4);
    h.key_press(Key::Backspace);
    h.run_steps(2);
    assert_eq!(bytes(&h), b"[\"\",\r\n 1,\r\n 2]");
    h.key_press(Key::End);
    h.key_press(Key::Delete); // the line break as one character
    h.run_steps(2);
    assert_eq!(bytes(&h), b"[\"\", 1,\r\n 2]");
    h.key_press(Key::Enter);
    h.run_steps(2);
    assert_eq!(
        bytes(&h),
        b"[\"\",\r\n 1,\r\n 2]",
        "Enter inserts the file's CRLF"
    );
    assert_eq!(caret(&h), 6);
}

#[test]
fn shift_arrows_select_and_typing_replaces_the_selection() {
    let f = fixture("sel.json", b"{\"key\": true}");
    let mut h = harness(f);
    click(&mut h, 0, 8); // before `true`
    for _ in 0..4 {
        h.key_press_modifiers(Modifiers::SHIFT, Key::ArrowRight);
    }
    h.run_steps(2);
    let d = h.state().doc.as_ref().unwrap();
    assert_eq!(d.raw.selection(), Some((8, 12)));
    assert_eq!(d.raw_selection_text(), Some(Ok("true".to_owned())));
    typed(&mut h, "null");
    assert_eq!(bytes(&h), b"{\"key\": null}");
    assert_eq!(h.state().doc.as_ref().unwrap().src.map.applied().len(), 1);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    h.run_steps(3);
    assert_eq!(bytes(&h), b"{\"key\": true}");
    // Undo selects the restored text.
    assert_eq!(
        h.state().doc.as_ref().unwrap().raw.selection(),
        Some((8, 12))
    );
}

#[test]
fn a_long_line_wraps_and_the_end_of_the_file_is_editable() {
    let mut body = b"[".to_vec();
    while body.len() < 70 * 1024 {
        body.extend_from_slice(b"123456789,");
    }
    body.extend_from_slice(b"0]\n");
    let f = fixture("long.json", &body);
    let mut h = harness(f);
    {
        let d = h.state().doc.as_ref().unwrap();
        assert_eq!(d.skel.long_lines.len(), 1);
    }
    click(&mut h, 0, 0);
    h.key_press_modifiers(Modifiers::COMMAND, Key::End);
    h.run_steps(2);
    assert_eq!(caret(&h), body.len() as u64);
    h.key_press(Key::ArrowLeft); // past the LF
    h.key_press(Key::ArrowLeft); // past `]`
    h.run_steps(2);
    typed(&mut h, ",1");
    let mut want = body.clone();
    let at = want.len() - 2;
    want.splice(at..at, *b",1");
    assert_eq!(bytes(&h), want);
    // The view went to the caret: the wrapped line's last rows are on screen.
    let d = h.state().doc.as_ref().unwrap();
    assert!(d.raw.top > 10, "top row {}", d.raw.top);
    assert!(
        d.raw
            .status
            .as_deref()
            .is_some_and(|s| s.starts_with("Ln 1,"))
    );
}

/// Puts the caret at `caret`, selecting from `anchor` when given.
fn select(h: &mut Harness<'_, App>, anchor: Option<u64>, caret: u64) {
    let d = h.state_mut().doc.as_mut().unwrap();
    d.raw.caret = caret;
    d.raw.anchor = anchor;
}

fn steps(h: &Harness<'_, App>) -> usize {
    h.state().doc.as_ref().unwrap().src.map.applied().len()
}

fn sel(h: &Harness<'_, App>) -> Option<(u64, u64)> {
    h.state().doc.as_ref().unwrap().raw.selection()
}

#[test]
fn ctrl_arrows_move_and_ctrl_backspace_deletes_by_word() {
    let f = fixture("words.json", b"{\"user_name\": \"Big Bob\",\n  \"n\": 12}");
    let mut h = harness(f);
    select(&mut h, None, 0);
    let mut stops = Vec::new();
    for _ in 0..9 {
        h.key_press_modifiers(Modifiers::COMMAND, Key::ArrowRight);
        h.run_steps(1);
        stops.push(caret(&h));
    }
    // `{"` | user_name | `":` | ` "` | Big | Bob | `",` | line break | `  "`
    assert_eq!(stops, [2, 11, 13, 15, 18, 22, 24, 25, 28]);
    let mut back = Vec::new();
    for _ in 0..4 {
        h.key_press_modifiers(Modifiers::COMMAND, Key::ArrowLeft);
        h.run_steps(1);
        back.push(caret(&h));
    }
    assert_eq!(
        back,
        [27, 25, 24, 22],
        "back over `\"`, the indentation, the line break"
    );
    h.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::ArrowLeft);
    h.run_steps(1);
    assert_eq!(sel(&h), Some((19, 22)), "Ctrl+Shift selects the word");
    select(&mut h, None, 22);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Backspace);
    h.run_steps(2);
    assert_eq!(bytes(&h), b"{\"user_name\": \"Big \",\n  \"n\": 12}");
    h.key_press_modifiers(Modifiers::COMMAND, Key::Delete);
    h.run_steps(2);
    assert_eq!(bytes(&h), b"{\"user_name\": \"Big \n  \"n\": 12}");
}

#[test]
fn tab_indents_and_shift_tab_outdents() {
    let f = fixture("tab.json", b"{\n  \"a\": 1,\n  \"b\": [\n  2\n  ]\n}");
    let mut h = harness(f);
    // No selection: spaces to the next stop of the file's 2-space indentation.
    select(&mut h, None, 5); // `  "|a"`
    h.key_press(Key::Tab);
    h.run_steps(2);
    // Column 3 to the stop at 4: one space.
    assert_eq!(bytes(&h), b"{\n  \" a\": 1,\n  \"b\": [\n  2\n  ]\n}");
    assert_eq!(caret(&h), 6, "Tab stays in the text view");
    h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    h.run_steps(3);
    // Lines 2-4 selected: each gets one step, one undo.
    select(&mut h, Some(14), 23); // from line 2 to inside line 3
    let before = steps(&h);
    h.key_press(Key::Tab);
    h.run_steps(2);
    assert_eq!(bytes(&h), b"{\n  \"a\": 1,\n    \"b\": [\n    2\n  ]\n}");
    assert_eq!(steps(&h), before + 1);
    assert_eq!(sel(&h), Some((16, 27)), "the selection follows the text");
    h.key_press_modifiers(Modifiers::SHIFT, Key::Tab);
    h.key_press_modifiers(Modifiers::SHIFT, Key::Tab);
    h.run_steps(2);
    assert_eq!(bytes(&h), b"{\n  \"a\": 1,\n\"b\": [\n2\n  ]\n}");
}

#[test]
fn a_quote_or_bracket_wraps_the_selection() {
    let f = fixture("wrap.json", b"{\"a\": x}");
    let mut h = harness(f);
    select(&mut h, Some(6), 7);
    typed(&mut h, "\"");
    assert_eq!(bytes(&h), b"{\"a\": \"x\"}");
    assert_eq!(sel(&h), Some((7, 8)), "the wrapped text stays selected");
    typed(&mut h, "[");
    assert_eq!(bytes(&h), b"{\"a\": \"[x]\"}");
    assert_eq!(steps(&h), 2);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    h.run_steps(3);
    assert_eq!(bytes(&h), b"{\"a\": \"x\"}");
    // Without a selection a quote is just a character.
    select(&mut h, None, 6);
    typed(&mut h, "\"");
    assert_eq!(bytes(&h), b"{\"a\": \"\"x\"}");
}

#[test]
fn alt_arrows_move_and_shift_alt_arrows_copy_lines() {
    let f = fixture("lines.json", b"[\n  1,\n  2,\n  3\n]");
    let mut h = harness(f);
    select(&mut h, None, 5); // on `  1,`
    h.key_press_modifiers(Modifiers::SHIFT | Modifiers::ALT, Key::ArrowDown);
    h.run_steps(2);
    assert_eq!(bytes(&h), b"[\n  1,\n  1,\n  2,\n  3\n]");
    assert_eq!(caret(&h), 10, "the caret goes with the copy");
    h.key_press_modifiers(Modifiers::SHIFT | Modifiers::ALT, Key::ArrowUp);
    h.run_steps(2);
    assert_eq!(bytes(&h), b"[\n  1,\n  1,\n  1,\n  2,\n  3\n]");
    assert_eq!(caret(&h), 10, "copied up: the caret stays");
    for _ in 0..3 {
        h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
        h.run_steps(2);
    }
    assert_eq!(bytes(&h), b"[\n  1,\n  2,\n  3\n]");

    select(&mut h, None, 5);
    h.key_press_modifiers(Modifiers::ALT, Key::ArrowDown);
    h.run_steps(2);
    assert_eq!(bytes(&h), b"[\n  2,\n  1,\n  3\n]");
    assert_eq!(caret(&h), 10);
    h.key_press_modifiers(Modifiers::ALT, Key::ArrowDown);
    h.key_press_modifiers(Modifiers::ALT, Key::ArrowDown);
    h.run_steps(2);
    // The last line has no line break: the moved one gives its own away.
    assert_eq!(bytes(&h), b"[\n  2,\n  3\n]\n  1,");
    h.key_press_modifiers(Modifiers::ALT, Key::ArrowDown);
    h.run_steps(2);
    assert_eq!(
        bytes(&h),
        b"[\n  2,\n  3\n]\n  1,",
        "nothing below the last line"
    );
    h.key_press_modifiers(Modifiers::ALT, Key::ArrowUp);
    h.run_steps(2);
    assert_eq!(bytes(&h), b"[\n  2,\n  3\n  1,\n]");
}

#[test]
fn line_commands_keep_crlf() {
    let f = fixture("lines-crlf.json", b"[\r\n  1,\r\n  2\r\n]");
    let mut h = harness(f);
    select(&mut h, None, 12); // on `  2`
    h.key_press_modifiers(Modifiers::ALT, Key::ArrowUp);
    h.run_steps(2);
    assert_eq!(bytes(&h), b"[\r\n  2\r\n  1,\r\n]");
    h.key_press_modifiers(Modifiers::SHIFT | Modifiers::ALT, Key::ArrowDown);
    h.run_steps(2);
    assert_eq!(bytes(&h), b"[\r\n  2\r\n  2\r\n  1,\r\n]");
}

#[test]
fn up_and_down_leave_a_selection_from_its_start_and_its_end() {
    let f = fixture("updown.json", b"[\n  1,\n  2,\n  3\n]");
    let mut h = harness(f);
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    h.run_steps(1);
    h.key_press(Key::ArrowUp);
    h.run_steps(1);
    assert_eq!(
        (caret(&h), sel(&h)),
        (0, None),
        "Ctrl+A then Up: the top, as in VS Code"
    );
    select(&mut h, Some(4), 9); // from `1` to after `2`
    h.key_press(Key::ArrowDown);
    h.run_steps(1);
    assert_eq!(
        (caret(&h), sel(&h)),
        (14, None),
        "down from the end: line 4, same column"
    );
    select(&mut h, Some(9), 4);
    h.key_press(Key::ArrowUp);
    h.run_steps(1);
    assert_eq!(
        caret(&h),
        1,
        "up from the start: line 1 (only `[`), its end"
    );
}

fn dirty(h: &Harness<'_, App>) -> bool {
    crate::editing::is_dirty(h.state().doc.as_ref().unwrap())
}

/// Edited back to the file's bytes by hand (no undo): unchanged again, like an editor that
/// compares content; leaving the document drops its sidecar.
#[test]
fn text_edited_back_by_hand_is_unchanged() {
    let f = fixture("back.json", b"{\"a\": 1}");
    let mut h = harness(f.clone());
    select(&mut h, None, 7);
    typed(&mut h, "x");
    assert!(dirty(&h));
    assert!(h.state().title_text().starts_with('●'));
    h.key_press(Key::Backspace);
    h.run_steps(2);
    assert_eq!(bytes(&h), b"{\"a\": 1}");
    assert!(!dirty(&h), "typed and erased");
    assert!(!h.state().title_text().starts_with('●'));

    // Replaced with the same text: a different piece, the same bytes.
    select(&mut h, Some(6), 7);
    typed(&mut h, "2");
    assert!(dirty(&h));
    select(&mut h, Some(6), 7);
    typed(&mut h, "1");
    assert!(!dirty(&h), "written back by hand");
    assert!(steps(&h) > 0, "the history stays");

    let side = {
        let mut s = f.clone().into_os_string();
        s.push(".jvedit");
        PathBuf::from(s)
    };
    assert!(side.exists(), "the edits were journaled");
    h.state_mut().doc.as_mut().unwrap().drop_clean_session();
    assert!(!side.exists(), "nothing to restore: the sidecar goes");
}

// Retest of the selection sync: hits from another view, undo, typing, NDJSON, view toggles.
mod qa_sync {
    use super::*;
    use egui_kittest::kittest::Queryable;

    fn settle(h: &mut Harness<'_, App>, what: &str, done: impl Fn(&App) -> bool) {
        let t = Instant::now();
        while !done(h.state()) {
            assert!(t.elapsed() < Duration::from_secs(20), "timed out: {what}");
            h.step();
            std::thread::sleep(Duration::from_millis(2));
        }
        h.run_steps(3);
    }

    fn body() -> String {
        "{@  \"a\": 1,@  \"b\": {@    \"c\": \"needle\"@  },@  \"d\": [true, false]@}@"
            .replace('@', "\n")
    }

    fn search(h: &mut Harness<'_, App>, q: &str) {
        h.key_press_modifiers(Modifiers::COMMAND, Key::F);
        h.run_steps(3);
        h.get_by_role(egui::accesskit::Role::TextInput).type_text(q);
        h.run_steps(2);
        h.key_press(Key::Enter);
        settle(h, "hit", |a| a.search.current.is_some());
        h.key_press(Key::Escape);
        h.run_steps(2);
    }

    /// A search made in the formatted view leaves `raw.hit` pending; moving on in the
    /// formatted view, then opening the editable view, should put the caret on the selected node.
    #[test]
    fn qa_stale_hit_from_formatted_view_overrides_later_selection() {
        let b = body();
        let f = fixture("qa_stale1.json", b.as_bytes());
        let mut h = harness(f);
        h.state_mut().formatted = Some(true);
        h.run_steps(3);
        search(&mut h, "needle");
        // The user moves on in the formatted view to "d".
        h.state_mut().doc.as_mut().unwrap().view.selected = Some(vec![0, 2]);
        h.run_steps(3);
        h.state_mut().formatted = Some(false);
        h.run_steps(3);
        let d = h.state().doc.as_ref().unwrap();
        assert_eq!(
            d.raw.caret,
            b.find("\"d\"").unwrap() as u64,
            "caret on the selected node"
        );
    }

    /// Same, with real Down presses in the formatted view.
    #[test]
    fn qa_stale_hit_from_formatted_view_keys() {
        let b = body();
        let f = fixture("qa_stale2.json", b.as_bytes());
        let mut h = harness(f);
        h.state_mut().formatted = Some(true);
        h.run_steps(3);
        search(&mut h, "needle");
        for _ in 0..3 {
            h.key_press(Key::ArrowDown);
            h.run_steps(2);
        }
        let sel = h.state().doc.as_ref().unwrap().view.selected.clone();
        h.state_mut().formatted = Some(false);
        h.run_steps(3);
        let d = h.state().doc.as_ref().unwrap();
        let start = sel
            .as_ref()
            .and_then(|p| d.doc().resolve(p))
            .and_then(|v| v.last().map(|c| c.start));
        assert_eq!(
            Some(d.raw.caret),
            start,
            "caret on the formatted view's node"
        );
        assert_eq!(d.raw.anchor, None);
    }

    /// A pending hit survives an undo made in the formatted view: its offsets are stale.
    #[test]
    fn qa_pending_hit_stale_after_undo() {
        let b = body();
        let f = fixture("qa_stale3.json", b.as_bytes());
        let mut h = harness(f);
        select(&mut h, None, 0);
        h.run_steps(2);
        typed(&mut h, " ");
        typed(&mut h, "    ");
        let ins = bytes(&h).len() - b.len();
        assert!(ins > 0);
        h.state_mut().formatted = Some(true);
        h.run_steps(3);
        search(&mut h, "needle");
        h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
        h.run_steps(3);
        assert_eq!(bytes(&h), b.as_bytes(), "undone");
        h.state_mut().formatted = Some(false);
        h.run_steps(3);
        let d = h.state().doc.as_ref().unwrap();
        let s = d.raw.selection();
        let text = s.map(|(a, z)| String::from_utf8_lossy(&d.src.read_range(a, z)).into_owned());
        assert!(
            text.is_none() || text.as_deref() == Some("needle"),
            "selected bytes: {text:?}"
        );
    }

    /// Undo in the editable view selects what came back; the sync must not undo that.
    #[test]
    fn qa_undo_reselects_replaced_text() {
        let b = body();
        let f = fixture("qa_undo.json", b.as_bytes());
        let mut h = harness(f);
        let a = b.find("needle").unwrap() as u64;
        select(&mut h, Some(a), a + 6);
        h.run_steps(2);
        typed(&mut h, "x");
        h.key_press_modifiers(Modifiers::COMMAND, Key::Z);
        h.run_steps(3);
        assert_eq!(bytes(&h), b.as_bytes());
        assert_eq!(sel(&h), Some((a, a + 6)));
        h.key_press_modifiers(Modifiers::COMMAND, Key::Y);
        h.run_steps(3);
        assert_eq!(caret(&h), a + 1);
    }

    /// Typing that breaks the structure: the caret never jumps.
    #[test]
    fn qa_typing_structure_breaking_text_keeps_the_caret() {
        let b = body();
        let f = fixture("qa_type.json", b.as_bytes());
        let mut h = harness(f);
        let mut at = b.find("needle").unwrap() as u64 + 3;
        select(&mut h, None, at);
        h.run_steps(2);
        for c in ["\"", "{", ",", " ", "]", "[", "}", "\"", ":", "x"] {
            h.event(Event::Text(c.to_string()));
            h.step();
            at += 1;
            assert_eq!(caret(&h), at, "after {c:?}");
            h.run_steps(2);
            assert_eq!(caret(&h), at, "a frame later, after {c:?}");
        }
        // Delete them back with Backspace.
        for _ in 0..10 {
            h.key_press(Key::Backspace);
            h.run_steps(2);
            at -= 1;
            assert_eq!(caret(&h), at);
        }
        assert_eq!(bytes(&h), b.as_bytes());
    }

    /// Shift+arrows: the anchor stays while the caret's node changes.
    #[test]
    fn qa_shift_select_across_nodes() {
        let b = body();
        let f = fixture("qa_shift.json", b.as_bytes());
        let mut h = harness(f);
        let a = b.find("\"a\"").unwrap() as u64;
        select(&mut h, None, a);
        h.run_steps(2);
        for _ in 0..4 {
            h.key_press_modifiers(Modifiers::SHIFT, Key::ArrowDown);
            h.run_steps(2);
        }
        let d = h.state().doc.as_ref().unwrap();
        assert_eq!(d.raw.anchor, Some(a));
    }

    /// NDJSON: the root documents' ordinals.
    #[test]
    fn qa_ndjson_paths() {
        let b = "{\"x\":1}\n{\"x\":2,\"y\":[1,2]}\n{\"x\":3}\n";
        let f = fixture("qa_nd.jsonl", b.as_bytes());
        let mut h = harness(f);
        let y = b.find("\"y\"").unwrap() as u64 + 1;
        select(&mut h, None, y);
        h.run_steps(2);
        assert_eq!(
            h.state().doc.as_ref().unwrap().view.selected,
            Some(vec![1, 1])
        );
        h.state_mut().doc.as_mut().unwrap().view.selected = Some(vec![2, 0]);
        h.run_steps(2);
        assert_eq!(caret(&h), b.rfind("\"x\"").unwrap() as u64);
        // Caret at the very end (after the last newline).
        select(&mut h, None, b.len() as u64);
        h.run_steps(2);
        // Caret on the newline between docs.
        select(&mut h, None, b.find('\n').unwrap() as u64);
        h.run_steps(2);
    }

    /// Clicking in the tree on the same node as the caret's after a raw edit moved it.
    #[test]
    fn qa_same_path_reselected_after_edit_does_not_move() {
        let b = body();
        let f = fixture("qa_same.json", b.as_bytes());
        let mut h = harness(f);
        let d0 = b.find("\"d\"").unwrap() as u64;
        // Caret in "d"'s array.
        select(&mut h, None, d0 + 8);
        h.run_steps(2);
        assert_eq!(
            h.state()
                .doc
                .as_ref()
                .unwrap()
                .view
                .selected
                .as_deref()
                .map(|p| p[..2].to_vec()),
            Some(vec![0, 2])
        );
        // To the tree, select "a", then "d" again, back.
        h.state_mut().text_view = false;
        h.run_steps(2);
        h.state_mut().doc.as_mut().unwrap().view.selected = Some(vec![0, 0]);
        h.run_steps(2);
        h.state_mut().doc.as_mut().unwrap().view.selected = Some(vec![0, 2]);
        h.run_steps(2);
        h.state_mut().text_view = true;
        h.run_steps(3);
    }
}

mod qa_toggle {
    use super::*;

    /// Raw -> formatted -> raw without touching anything: the caret should stay put.
    fn toggle(inline: bool, needle: &str, plus: u64) {
        let b =
            "{\n  \"a\": 1,\n  \"b\": {\n    \"c\": \"needle\"\n  },\n  \"d\": [true, false]\n}\n";
        let f = fixture(
            &format!("qa_toggle_{inline}_{plus}_{}.json", needle.len()),
            b.as_bytes(),
        );
        let mut h = harness(f);
        h.state_mut().inline = inline;
        let at = b.find(needle).unwrap() as u64 + plus;
        select(&mut h, None, at);
        h.run_steps(2);
        h.state_mut().formatted = Some(true);
        h.run_steps(3);
        h.state_mut().formatted = Some(false);
        h.run_steps(3);
        assert_eq!(caret(&h), at, "inline={inline} {needle}+{plus}");
    }

    #[test]
    fn qa_toggle_inline_array_member() {
        toggle(true, "false", 2);
    }
    #[test]
    fn qa_toggle_block_array_member() {
        toggle(false, "false", 2);
    }
    #[test]
    fn qa_toggle_inside_string() {
        toggle(false, "needle", 3);
    }
    #[test]
    fn qa_toggle_closing_brace() {
        toggle(false, "  },", 2);
    }
}

mod qa_hits_after_edit {
    use super::*;
    use egui_kittest::kittest::Queryable;

    #[test]
    fn qa_hits_after_raw_typing() {
        let b = "{\n  \"a\": \"needle\",\n  \"b\": \"needle\"\n}\n";
        let f = fixture("qa_hits_edit.json", b.as_bytes());
        let mut h = harness(f);
        h.key_press_modifiers(Modifiers::COMMAND, Key::F);
        h.run_steps(3);
        h.get_by_role(egui::accesskit::Role::TextInput)
            .type_text("needle");
        h.run_steps(2);
        h.key_press(Key::Enter);
        let t = Instant::now();
        while h.state().search.hits.len() < 2 && t.elapsed() < Duration::from_secs(10) {
            h.step();
        }
        h.run_steps(3);
        // Type at the start while the bar is open? Focus is in the field; close it first.
        h.key_press(Key::Escape);
        h.run_steps(2);
        select(&mut h, None, 0);
        h.run_steps(2);
        typed(&mut h, "  ");
        h.key_press_modifiers(Modifiers::COMMAND, Key::F);
        h.run_steps(3);
        assert!(
            h.state().search.stale || h.state().search.hits != [10, 27],
            "typing made the old hits stale"
        );
        // The search runs again by itself (the bar is open): the hits move with the text.
        let t = Instant::now();
        while !(h.state().search.done && h.state().search.hits.len() == 2)
            && t.elapsed() < Duration::from_secs(10)
        {
            h.step();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(h.state().search.hits, [12, 29]);
        h.state_mut().goto_hit(1);
        h.step();
        h.run_steps(4);
        let d = h.state().doc.as_ref().unwrap();
        let s = d.raw.selection();
        let text = s.map(|(a, z)| String::from_utf8_lossy(&d.src.read_range(a, z)).into_owned());
        assert_eq!(
            text.as_deref(),
            Some("needle"),
            "the hit's bytes selected (caret {})",
            d.raw.caret
        );
    }
}
