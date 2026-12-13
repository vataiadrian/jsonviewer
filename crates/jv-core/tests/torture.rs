//! Torture tests: structure- and content-based edge cases.
//!
//! All cases pass (none is `#[ignore]`d); see ARCHITECTURE.md §14.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

mod common;

use common::torture::{self, Case};
use jv_core::index::{Skeleton, index_reference, index_slice_staged, index_stream};
use jv_core::nav::{ChildInfo, Doc, NodeRef};
use jv_core::search::{SearchEvent, SearchQuery, search_reader_with};
use jv_core::source::detect_format;
use jv_core::text::{decode_string, key_segment};
use jv_core::window::Kind;
use jv_core::{Format, IndexConfig};
use std::sync::atomic::AtomicBool;

fn cfg_for(c: &Case) -> IndexConfig {
    let ext = Some(c.ext);
    IndexConfig::new(detect_format(&c.bytes[..c.bytes.len().min(1 << 20)], ext))
}

fn index(bytes: &[u8], cfg: &IndexConfig) -> Skeleton {
    index_slice_staged(bytes, cfg).unwrap()
}

fn search(bytes: &[u8], needle: &str) -> Vec<u64> {
    let q = SearchQuery {
        text: needle.into(),
        case_insensitive: false,
        ..Default::default()
    };
    let mut hits = Vec::new();
    search_reader_with(
        bytes,
        &q,
        100,
        1 << 20,
        64 << 10,
        &AtomicBool::new(false),
        |e| {
            if let SearchEvent::Hits(h) = e {
                hits.extend(h);
            }
        },
    )
    .unwrap();
    hits
}

fn case(name: &str) -> Case {
    torture::cases(false)
        .into_iter()
        .find(|c| c.name == name)
        .unwrap()
}

/// Children of the top-level value (the single value under the JSON root).
fn top_children<S: jv_core::bytes::ByteSource + ?Sized>(
    doc: &Doc<'_, S>,
) -> (NodeRef, u64, Vec<ChildInfo>) {
    let top = doc
        .child(doc.root(), 0)
        .and_then(|c| c.node_ref())
        .expect("top-level container");
    let n = doc.child_count(top);
    (top, n, doc.children(top, 0, n as usize))
}

// ------------------------------------------------------------------ what already works

#[test]
fn every_case_indexes_identically_and_never_panics() {
    let mut cases = torture::cases(false);
    cases.push(Case {
        name: "app_like",
        ext: "bin",
        bytes: torture::random_bytes(300_000, 99),
        needle: None,
        about: "",
    });
    for c in cases {
        let cfg = cfg_for(&c);
        let reference = index_reference(&c.bytes, &cfg);
        assert_eq!(
            index(&c.bytes, &cfg),
            reference,
            "{}: staged ≠ reference",
            c.name
        );
        let par = index_stream(
            std::io::Cursor::new(c.bytes.clone()),
            c.bytes.len() as u64,
            &cfg,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        assert_eq!(par, reference, "{}: parallel ≠ reference", c.name);
        // Navigation and locate must not panic, on any input.
        let doc = Doc::new(&c.bytes, &reference, &cfg);
        let n = doc.child_count(doc.root());
        let _ = doc.children(doc.root(), 0, n.min(10_000) as usize);
        for off in [
            0,
            c.bytes.len() as u64 / 2,
            c.bytes.len().saturating_sub(1) as u64,
        ] {
            let _ = doc.json_path(&doc.locate(off));
        }
        if let Some(needle) = &c.needle {
            for h in search(&c.bytes, needle) {
                let path = doc.locate(h);
                if let Some(last) = path.last() {
                    assert!(
                        last.start <= h,
                        "{}: locate returned the wrong node",
                        c.name
                    );
                }
            }
        }
    }
}

#[test]
fn deep_500_locate_and_path() {
    let c = case("deep500");
    let cfg = cfg_for(&c);
    let skel = index(&c.bytes, &cfg);
    assert_eq!(skel.error_count, 0);
    let doc = Doc::new(&c.bytes, &skel, &cfg);
    let hit = search(&c.bytes, "MELY_CEL_LEGALUL")[0];
    let path = doc.locate(hit);
    assert_eq!(path.len(), 501);
    let jp = doc.json_path(&path);
    assert!(
        jp.starts_with("$[1].k1[1].k3") && jp.ends_with(".k499"),
        "{jp}"
    );
}

#[test]
fn special_keys_decode_and_search_escaped_e() {
    let c = case("special_keys");
    let cfg = cfg_for(&c);
    let skel = index(&c.bytes, &cfg);
    let doc = Doc::new(&c.bytes, &skel, &cfg);
    // Searching for `é` finds text stored in the file as the `\u00e9` escape.
    let hits = search(&c.bytes, "élément");
    assert_eq!(hits.len(), 1);
    assert_eq!(doc.json_path(&doc.locate(hits[0])), "$['café']");
    let (_, _, kids) = top_children(&doc);
    let keys: Vec<String> = kids
        .iter()
        .map(|k| decode_string(&c.bytes, k.key.unwrap(), 4096).0)
        .collect();
    assert_eq!(keys[0], "a\"b\nc[0]");
    assert!(keys.contains(&"עברית".to_owned()));
    assert!(
        keys.contains(&"🦀".to_owned()),
        "decoding a surrogate-pair key"
    );
    assert!(
        keys.iter().any(|k| k == "magányos \u{FFFD}"),
        "lone surrogate → U+FFFD"
    );
}

#[test]
fn truncated_file_reports_and_keeps_items() {
    let c = case("truncated");
    let cfg = cfg_for(&c);
    let skel = index(&c.bytes, &cfg);
    let kinds: Vec<_> = skel.errors.iter().map(|e| e.kind).collect();
    assert!(kinds.contains(&jv_core::ErrorKind::UnterminatedString));
    assert!(kinds.contains(&jv_core::ErrorKind::UnexpectedEof));
    let doc = Doc::new(&c.bytes, &skel, &cfg);
    let (items_ref, n, _) = {
        let (top, _, kids) = top_children(&doc);
        let _ = top;
        let items = kids[0].node_ref().unwrap();
        (items, doc.child_count(items), ())
    };
    assert_eq!(n, 20_000);
    assert_eq!(doc.children(items_ref, 19_990, 5).len(), 5);
}

#[test]
fn ndjson_blank_lines_between_records() {
    let c = case("ws_lines");
    let cfg = cfg_for(&c);
    assert_eq!(cfg.format, Format::Ndjson);
    let skel = index(&c.bytes, &cfg);
    let doc = Doc::new(&c.bytes, &skel, &cfg);
    assert_eq!(doc.child_count(doc.root()), 2);
    assert_eq!(doc.children(doc.root(), 0, 2).len(), 2);
    let hit = search(&c.bytes, "NDJSON_WS_CEL")[0];
    assert_eq!(doc.json_path(&doc.locate(hit)), "$[1].cel");
}

// ---------------------------------------------------------------- known bugs (expected behaviour)

#[test]
fn utf8_bom_is_ignored() {
    let c = case("utf8bom");
    let cfg = cfg_for(&c);
    let skel = index(&c.bytes, &cfg);
    let doc = Doc::new(&c.bytes, &skel, &cfg);
    assert_eq!(doc.child_count(doc.root()), 1);
    let hit = search(&c.bytes, "érték")[0];
    assert_eq!(doc.json_path(&doc.locate(hit)), "$['név']");
}

#[test]
fn invalid_scalar_does_not_hide_siblings() {
    let bytes = br#"{"a":[1, 01, tru, 4, {"b": 2}], "c": 3}"#;
    let cfg = IndexConfig::new(Format::Json);
    let skel = index(bytes, &cfg);
    let doc = Doc::new(bytes, &skel, &cfg);
    let (_, n, kids) = top_children(&doc);
    assert_eq!((n, kids.len()), (2, 2));
    let arr = kids[0].node_ref().unwrap();
    let elems = doc.children(arr, 0, 10);
    assert_eq!(elems.len(), 5);
    assert_eq!(elems[1].kind, Kind::Invalid);
}

#[test]
fn control_char_in_string_does_not_hide_siblings() {
    let bytes = b"{\"a\tb\": 1, \"c\": \"x\ty\", \"d\": 4}";
    let cfg = IndexConfig::new(Format::Json);
    let skel = index(bytes, &cfg);
    let doc = Doc::new(bytes, &skel, &cfg);
    let (_, n, kids) = top_children(&doc);
    assert_eq!((n, kids.len()), (3, 3));
}

#[test]
fn values_beyond_window_are_complete() {
    for name in ["ws_1_5mib", "longkey_1mib", "longkey_bigstr"] {
        let c = case(name);
        let cfg = cfg_for(&c);
        let skel = index(&c.bytes, &cfg);
        let doc = Doc::new(&c.bytes, &skel, &cfg);
        let (_, n, kids) = top_children(&doc);
        assert_eq!(
            kids.len() as u64,
            n,
            "{name}: not every member is traversable"
        );
        let partial: Vec<_> = kids
            .iter()
            .filter(|k| k.partial && k.kind != Kind::String)
            .collect();
        assert!(partial.is_empty(), "{name}: valid value marked as invalid");
    }
}

#[test]
fn json_path_escapes_control_chars() {
    assert_eq!(key_segment("a\"b\nc[0]"), "['a\"b\\nc[0]']");
    assert_eq!(key_segment("x\u{0}y"), "['x\\u0000y']");
    assert_eq!(key_segment("$"), "['$']");
}

#[test]
fn utf8_bom_equivalence_with_tiny_chunks() {
    let mut bytes = torture::utf8_bom();
    bytes.extend_from_slice(b"\n");
    for chunk in 1..12 {
        let mut cfg = IndexConfig::new(Format::Json);
        cfg.chunk_size = chunk;
        cfg.first_chunk_size = (chunk / 2).max(1);
        let reference = index_reference(&bytes, &cfg);
        assert_eq!(index(&bytes, &cfg), reference, "staged, chunk={chunk}");
        let par = index_stream(
            std::io::Cursor::new(bytes.clone()),
            bytes.len() as u64,
            &cfg,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        assert_eq!(par, reference, "stream, chunk={chunk}");
        assert_eq!(reference.containers[0].child_count, 1);
    }
}

#[test]
fn every_case_navigates_identically_on_pread() {
    use jv_core::source::{Mode, Source};
    let dir = jv_core::scratch::root().join(format!("jv-torture-pread-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for c in torture::cases(false) {
        let path = dir.join(format!("{}.{}", c.name, c.ext));
        std::fs::write(&path, &c.bytes).unwrap();
        let cfg = cfg_for(&c);
        let skel = index(&c.bytes, &cfg);
        let mm = Source::open(&path, Mode::Mmap).unwrap();
        let pr = Source::open(&path, Mode::Pread).unwrap();
        let (dm, dp) = (Doc::new(&mm, &skel, &cfg), Doc::new(&pr, &skel, &cfg));
        let n = dm.child_count(dm.root()).min(200) as usize;
        let (km, kp) = (dm.children(dm.root(), 0, n), dp.children(dp.root(), 0, n));
        // The 16 MiB string limit in pread mode follows the window: a long string is
        // "partial" there.
        let strip = |v: Vec<ChildInfo>| {
            v.into_iter()
                .map(|k| (k.ordinal, k.start, k.kind))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            strip(km.clone()),
            strip(kp.clone()),
            "{}: root children",
            c.name
        );
        if let Some(top) = km.first().and_then(|k| k.node_ref()) {
            let m = dm.children(top, 0, 50);
            let p = dp.children(top, 0, 50);
            assert_eq!(strip(m), strip(p), "{}: top-level members", c.name);
        }
        if let Some(needle) = &c.needle {
            for h in search(&c.bytes, needle).into_iter().take(3) {
                assert_eq!(
                    dm.json_path(&dm.locate(h)),
                    dp.json_path(&dp.locate(h)),
                    "{}: locate({h})",
                    c.name
                );
            }
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
