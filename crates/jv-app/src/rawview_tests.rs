//! Headless tests of the raw text view inside the whole app (`egui_kittest`): clicks, typing,
//! deletes, undo, selection and copy, on real files.

use crate::app::{App, Args};
use eframe::egui::{self, Event, Key, Modifiers, PointerButton, Pos2};
use egui_kittest::Harness;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn fixture(name: &str, body: &[u8]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("jv-raw-tests-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    std::fs::write(&p, body).unwrap();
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
    h.state_mut().raw_view = true;
    // Undo goes through the app's editor mode until Ctrl+E goes away.
    h.state_mut().editing = true;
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
