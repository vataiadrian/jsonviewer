use super::*;
use crate::config::Format;
use crate::index::index_slice;
use crate::index::tests::{json_value, small_cfg};
use proptest::prelude::*;
use serde_json::Value;

fn all_lines(doc: &Doc<'_>, l: Layout) -> Vec<Line> {
    doc.text_lines(0, l).collect()
}

fn text(doc: &Doc<'_>, lines: &[Line]) -> String {
    lines
        .iter()
        .map(|x| doc.render_line(x, TOKEN_CAP).text())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The JSON text without whitespace outside strings.
fn squeeze(s: &str) -> String {
    let (mut out, mut in_str, mut esc) = (String::new(), false, false);
    for c in s.chars() {
        if in_str {
            out.push(c);
            match (esc, c) {
                (true, _) => esc = false,
                (false, '\\') => esc = true,
                (false, '"') => in_str = false,
                _ => {}
            }
        } else if !c.is_whitespace() {
            in_str = c == '"';
            out.push(c);
        }
    }
    out
}

/// Seeking to every line gives the same line as the full walk, and every line's path maps
/// back to the line.
fn check_seek(doc: &Doc<'_>, lines: &[Line], l: Layout) {
    assert_eq!(doc.text_line_count(l), Some(lines.len() as u64));
    for (i, line) in lines.iter().enumerate() {
        let got = doc.text_lines(i as u64, l).next();
        assert_eq!(got.as_ref(), Some(line), "seek to line {i}");
        let back = doc.text_line_of(&line.path, line.part == Part::Close, l);
        assert_eq!(
            back,
            Some(i as u64),
            "line of {:?} {:?}",
            line.path,
            line.part
        );
    }
    assert_eq!(doc.text_lines(lines.len() as u64, l).next(), None);
}

fn check_doc(bytes: &[u8], format: Format, chunk: usize, want_pretty: &str, want_compact: &str) {
    let cfg = small_cfg(format, chunk);
    let skel = index_slice(bytes, &cfg).unwrap();
    let doc = Doc::new(bytes, &skel, &cfg);
    let full = Layout { inline: false };
    let lines = all_lines(&doc, full);
    assert_eq!(text(&doc, &lines), want_pretty);
    check_seek(&doc, &lines, full);
    let short = Layout { inline: true };
    let lines = all_lines(&doc, short);
    assert_eq!(squeeze(&text(&doc, &lines)), want_compact);
    check_seek(&doc, &lines, short);
}

#[test]
fn simple_document() {
    let doc = br#"{"a": [1, 2, 3], "b": {"c": [], "d": [{"e": "x"}]}, "f": {}}"#;
    let v: Value = serde_json::from_slice(doc).unwrap();
    check_doc(
        doc,
        Format::Json,
        16,
        &serde_json::to_string_pretty(&v).unwrap(),
        &serde_json::to_string(&v).unwrap(),
    );
    let cfg = small_cfg(Format::Json, 16);
    let skel = index_slice(doc, &cfg).unwrap();
    let d = Doc::new(&doc[..], &skel, &cfg);
    let got: Vec<String> = d
        .text_lines(0, Layout { inline: true })
        .map(|x| d.render_line(&x, TOKEN_CAP).text())
        .collect();
    assert_eq!(
        got,
        [
            "{",
            "  \"a\": [1, 2, 3],",
            "  \"b\": {",
            "    \"c\": [],",
            "    \"d\": [",
            "      {\"e\": \"x\"}",
            "    ]",
            "  },",
            "  \"f\": {}",
            "}",
        ]
    );
}

/// A node inside a one-line container (`{"e": "x"}`, `[1, 2, 3]`) is on the container's line,
/// not on the lines after it.
#[test]
fn members_of_one_line_containers() {
    let doc = br#"{"a": [1, 2, 3], "d": [{"e": "x"}, {"e": "y"}], "z": 0}"#;
    let cfg = small_cfg(Format::Json, 16);
    let skel = index_slice(doc, &cfg).unwrap();
    let d = Doc::new(&doc[..], &skel, &cfg);
    let short = Layout { inline: true };
    // {, "a": [1, 2, 3], "d": [, {"e": "x"}, {"e": "y"}, ], "z": 0, }
    assert_eq!(d.text_line_of(&[0, 0, 2], false, short), Some(1));
    assert_eq!(d.text_line_of(&[0, 1, 0, 0], false, short), Some(3));
    assert_eq!(d.text_line_of(&[0, 1, 1, 0], true, short), Some(4));
    assert_eq!(d.text_line_of(&[0, 2], false, short), Some(6));
    let full = Layout { inline: false };
    assert_eq!(d.text_line_of(&[0, 0, 2], false, full), Some(4));
    assert_eq!(d.text_line_of(&[0, 1, 1, 0], false, full), Some(11));
}

#[test]
fn long_tokens_are_cut() {
    let s = "x".repeat(100);
    let doc = format!(r#"{{"{s}": "{s}", "n": {}}}"#, "1".repeat(50));
    let cfg = small_cfg(Format::Json, 64);
    let skel = index_slice(doc.as_bytes(), &cfg).unwrap();
    let d = Doc::new(doc.as_bytes(), &skel, &cfg);
    let lines: Vec<Line> = d.text_lines(0, Layout::default()).collect();
    let r = d.render_line(&lines[1], 10);
    assert_eq!(r.spans[0], (Tok::Key, format!("\"{}", "x".repeat(10))));
    assert_eq!(r.spans[1].0, Tok::More);
    let r = d.render_line(&lines[2], 10);
    assert!(r.spans.iter().any(|s| s.0 == Tok::More));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(150))]

    #[test]
    fn json_matches_serde_pretty(v in json_value(), pretty in any::<bool>(), chunk in 1usize..200) {
        let bytes = if pretty { serde_json::to_vec_pretty(&v).unwrap() } else { serde_json::to_vec(&v).unwrap() };
        check_doc(&bytes, Format::Json, chunk,
            &serde_json::to_string_pretty(&v).unwrap(), &serde_json::to_string(&v).unwrap());
    }

    #[test]
    fn ndjson_matches_serde_pretty(vs in prop::collection::vec(json_value(), 1..12), chunk in 1usize..120) {
        let mut bytes = Vec::new();
        let (mut pretty, mut compact) = (Vec::new(), String::new());
        for v in &vs {
            bytes.extend(serde_json::to_vec(v).unwrap());
            bytes.push(b'\n');
            pretty.push(serde_json::to_string_pretty(v).unwrap());
            compact.push_str(&serde_json::to_string(v).unwrap());
        }
        // NDJSON records have no commas between them.
        check_doc(&bytes, Format::Ndjson, chunk, &pretty.join("\n"), &compact);
    }
}
