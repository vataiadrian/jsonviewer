//! The lazy engine ≡ jaq on the whole document (ARCHITECTURE.md §16.8, `jq-04-f4-plan.md`
//! §4.5): the edits, applied as one batch, give jaq's value (jq equality) or fail where jaq
//! fails; the file's key order is kept; a no-op leaves the bytes alone, a single-path update
//! touches only the bytes of that value. Tiny T / C make nearly every container lazy.

use super::snapshot;
use super::{Document, LazyProgram, mutate};
use crate::config::{Format, IndexConfig};
use crate::edit::EditedSource;
use crate::edit::ops::{MAX_BATCH, Op};
use crate::index::index_slice;
use crate::jq::edits::{self, RecordEdits};
use crate::jq::engine::{Program, RunEnd};
use crate::jq::mutation_tests;
use crate::jq::{NODE_LIMIT, val, write};
use crate::nav::Doc;
use crate::source::{Mode, Source};
use jaq_json::Val;
use proptest::prelude::*;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

fn tmp(bytes: &[u8]) -> std::path::PathBuf {
    let p = crate::scratch::root().join(format!(
        "jv-lazy-{}-{}.json",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&p, bytes).unwrap();
    p
}

/// T / C of a run: `None` → the defaults (nothing lazy in a small document).
#[derive(Clone, Copy, Debug)]
struct Small(Option<(u64, u64)>);

fn cfg_of(small: Small) -> IndexConfig {
    let mut cfg = IndexConfig::new(Format::Json);
    if let Some((t, c)) = small.0 {
        cfg.big_threshold = t;
        cfg.checkpoint_gap = c;
    }
    cfg
}

/// The parent's edits before the mutation (an edited document is the worker's input).
type Pre = Vec<Op>;

/// What the parent and the worker do, in process: the mutated document, or the error.
fn lazy_with(
    doc: &[u8],
    filter: &str,
    small: Small,
    pre: &Pre,
    limit: u64,
) -> Result<Vec<u8>, String> {
    let cfg = cfg_of(small);
    let path = tmp(doc);
    let skel = index_slice(doc, &cfg).unwrap();
    let mut src = EditedSource::new(Source::open(&path, Mode::Mmap).unwrap());
    if !pre.is_empty() {
        src.edit_many(&skel, &cfg, pre, "pre").unwrap();
    }
    // The snapshot as the worker gets it.
    let mut snap = Vec::new();
    snapshot::encode(&mut snap, &src.index(&skel).flatten(src.len()), &cfg).unwrap();
    let snap = snapshot::decode(&snap[..], src.len()).unwrap();
    let mut wsrc = EditedSource::new(Source::open(&path, Mode::Mmap).unwrap());
    wsrc.map.pieces = src.map.pieces.clone();
    wsrc.map.add = src.map.add.clone();
    let res = (|| {
        let program = LazyProgram::compile(filter)?;
        let rec = mutate(
            &program,
            Document {
                src: wsrc,
                skel: snap.skel,
                cfg: snap.cfg,
                depth: 1024,
                limit,
            },
        )?;
        if let Some(r) = rec {
            let file = edits::encode(&r);
            let mut bytes = edits::MAGIC.to_vec();
            bytes.extend(file);
            let records = edits::decode(&bytes[..])?;
            let target = edits::document_target(&src);
            edits::verify(&src, &skel, &cfg, &target, &records)?;
            let ops = edits::to_ops(&target, &records);
            src.edit_many(&skel, &cfg, &ops, "jq").unwrap_or_else(|e| {
                panic!(
                    "batch refused: {e}\nfilter: {filter}\nops: {ops:?}\ndocument: {}",
                    String::from_utf8_lossy(&src.read_range(0, src.len()))
                )
            });
        }
        Ok(src.read_range(0, src.len()).into_owned())
    })();
    drop(src);
    let _ = std::fs::remove_file(&path);
    res
}

fn lazy(doc: &[u8], filter: &str, small: Small) -> Result<Vec<u8>, String> {
    lazy_with(doc, filter, small, &Vec::new(), NODE_LIMIT)
}

/// jaq on the whole document: its one output, or `None` (an error, or not one output).
fn reference(doc: &[u8], filter: &str) -> Option<Val> {
    let p = Program::compile(filter).unwrap();
    let mut outs = Vec::new();
    let end = p.run(val::parse(doc, 1024).unwrap(), |o| {
        outs.push(o);
        outs.len() < 2
    });
    let v = (end == RunEnd::Finished && outs.len() == 1)
        .then(|| outs.pop())
        .flatten()?;
    // As written into a document: jaq's non-string keys become strings.
    let mut text = Vec::new();
    assert!(write::write(
        &v,
        write::Style::COMPACT,
        usize::MAX,
        &mut text
    ));
    Some(val::parse(&text, 1024).unwrap())
}

/// Keys present in both keep the original's relative order, recursively.
fn order_kept(orig: &Val, ours: &Val) -> Result<(), String> {
    match (orig, ours) {
        (Val::Obj(o), Val::Obj(n)) => {
            let common: Vec<&Val> = n.keys().filter(|k| o.contains_key(*k)).collect();
            let pos: Vec<usize> = common.iter().filter_map(|k| o.get_index_of(*k)).collect();
            if pos.windows(2).any(|w| w[0] > w[1]) {
                return Err(format!("key order changed: {orig} → {ours}"));
            }
            for k in common {
                if let (Some(a), Some(b)) = (o.get(k), n.get(k)) {
                    order_kept(a, b)?;
                }
            }
            Ok(())
        }
        (Val::Arr(a), Val::Arr(b)) if a.len() == b.len() => a
            .iter()
            .zip(b.iter())
            .try_for_each(|(x, y)| order_kept(x, y)),
        _ => Ok(()),
    }
}

/// The original span of the value at the key / index path `keys`, if it exists.
fn span_of(doc: &[u8], small: Small, keys: &[Val]) -> Option<(usize, usize)> {
    let cfg = cfg_of(small);
    let skel = index_slice(doc, &cfg).unwrap();
    let d = Doc::new(doc, &skel, &cfg);
    let mut v = val::parse(doc, 1024).unwrap();
    let mut ords = vec![0u64];
    for k in keys {
        let (ord, next) = match (&v, k) {
            (Val::Obj(o), k) => {
                let i = o.get_index_of(k)?;
                (i, o.get_index(i)?.1.clone())
            }
            (Val::Arr(a), Val::Num(_)) => {
                let i: usize = k.to_string().parse().ok()?;
                (i, a.get(i)?.clone())
            }
            _ => return None,
        };
        ords.push(ord as u64);
        v = next;
    }
    let info = *d.resolve(&ords)?.last()?;
    Some((info.value as usize, d.value_end(&info) as usize))
}

fn check_with(doc: &[u8], filter: &str, small: Small, pre: &Pre) {
    // The reference runs on the document as the worker sees it (after `pre`).
    let input = if pre.is_empty() {
        doc.to_vec()
    } else {
        lazy_with(doc, ".", small, pre, NODE_LIMIT).unwrap()
    };
    let want = reference(&input, filter);
    let got = lazy_with(doc, filter, small, pre, NODE_LIMIT);
    let show = || String::from_utf8_lossy(&input).into_owned();
    match (want, got) {
        (Some(w), Ok(bytes)) => {
            let g = val::parse(&bytes, 1024).unwrap_or_else(|e| {
                panic!(
                    "{filter}: invalid result ({}): {}\ndocument: {}",
                    e.msg,
                    String::from_utf8_lossy(&bytes),
                    show()
                )
            });
            assert!(
                g == w,
                "filter {filter} ({small:?})\ndocument: {}\nours: {}\njaq:  {w}",
                show(),
                String::from_utf8_lossy(&bytes)
            );
            let orig = val::parse(&input, 1024).unwrap();
            if let Err(e) = order_kept(&orig, &g) {
                panic!("filter {filter}: {e}\ndocument: {}", show());
            }
            if g == orig {
                assert_eq!(
                    String::from_utf8_lossy(&bytes),
                    show(),
                    "{filter}: nothing changed, the bytes must stay"
                );
            }
        }
        (None, Err(_)) => {}
        (w, g) => panic!(
            "filter {filter} ({small:?}): jaq {w:?}, ours {:?}\ndocument: {}",
            g.map(|b| String::from_utf8_lossy(&b).into_owned()),
            show()
        ),
    }
}

fn check(doc: &[u8], filter: &str, small: Small) {
    check_with(doc, filter, small, &Vec::new());
}

/// Whole-document filters: updates, deletes, `setpath` / `delpaths`, conditionals, the lazy
/// natives, and forms that build new containers (fine within the limit).
const FILTERS: &[&str] = &[
    ".",
    "if false then 1 else . end",
    ".a |= .",
    ".[]? |= .",
    ".a = 1",
    ".a |= (. , 2)",
    ".a += 1",
    ".a.x = {\"n\": [1, 2]}",
    ".e.f.g = true",
    "del(.a)",
    "del(.a, .c)",
    "del(.[]?)",
    "del(.a[0], .a[2])",
    "del(.b[1:3])",
    ".b[1:3] |= [9, 8, 7]",
    ".b[1:] = []",
    ".[0] |= empty",
    ".[-1] = 0",
    ".a[5] = 1",
    ".[]? |= empty",
    ".[]? |= (., .)",
    ".[]? |= (if type == \"number\" then . + 1 else . end)",
    ".a[]? |= (., 0)",
    ".a[]? += 1",
    "map_values(empty)",
    "map_values(if type == \"array\" then length else . end)",
    "setpath([\"a\", \"b\"]; 5)",
    "setpath([\"b\", 0]; null)",
    "delpaths([[\"a\"], [\"b\", 0]])",
    "delpaths([paths(type == \"number\")])",
    "walk(if type == \"number\" then . + 1 else . end)",
    "walk(if type == \"array\" then .[1:] else . end)",
    "if .a then .b = 1 else . end",
    "if length > 2 then del(.c) else . end",
    "if has(\"a\") then .n = (.a | type) else . end",
    "if has(0) then .[0] = \"x\" else . end",
    "if (.b | type) == \"array\" and (.b | has(1)) then .z = (.b | length) else . end",
    "if contains({\"a\": 1}) then .m = true else . end",
    "if .a == .b then .eq = 1 else . end",
    "if .a < .b then .lt = 1 else . end",
    ". + {\"n\": 1, \"a\": 2}",
    ".b += [1, {\"q\": 2}]",
    ".a as $x | .c = $x",
    ".c = .b",
    "reduce (\"a\", \"b\") as $k (.; .[$k] |= [.])",
    ".[]? |= tojson",
    ".n = (tojson | length)",
    ".a |= (tostring | length)",
    "with_entries(.value |= type)",
    ".s = ([.[]?] | length)",
    ".s = (keys | length)",
    ".b |= sort?",
    ".b |= (indices(1) // [])?",
    ".x = (.b | bsearch(1)?)",
    ".a |= (tobytes? | length)",
    ".j = (\"[1,2]\" | fromjson)",
    ".a |= error(\"boom\")",
    ".a = (1, 2)",
    "empty",
    ".[]? |= (if type == \"object\" then .k = 1 else . end)",
    "(.. | numbers) |= . * 2",
    "(.. | select(type == \"string\")) |= ascii_upcase",
];

fn leaf() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        (-5i64..5).prop_map(|n| json!(n)),
        Just(json!(1.10)),
        "[a-c]{0,3}".prop_map(Value::String),
    ]
}

fn value() -> impl Strategy<Value = Value> {
    leaf().prop_recursive(3, 40, 6, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..7).prop_map(Value::Array),
            prop::collection::vec(("[a-e]", inner), 0..6)
                .prop_map(|kv| { Value::Object(kv.into_iter().collect()) }),
        ]
    })
}

fn root() -> impl Strategy<Value = Value> {
    prop_oneof![
        3 => prop::collection::vec(("[a-e]", value()), 0..6)
            .prop_map(|kv| Value::Object(kv.into_iter().collect())),
        1 => prop::collection::vec(value(), 0..8).prop_map(Value::Array),
    ]
}

fn small_of(i: u8) -> Small {
    match i % 3 {
        0 => Small(Some((64, 16))),
        1 => Small(Some((32, 8))),
        _ => Small(None),
    }
}

fn render(doc: &Value, pretty: bool) -> Vec<u8> {
    if pretty {
        serde_json::to_vec_pretty(doc)
    } else {
        serde_json::to_vec(doc)
    }
    .unwrap()
}

/// Cases per property: `JV_LAZY_CASES` (default 512).
fn cases() -> u32 {
    std::env::var("JV_LAZY_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(512)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(cases()))]

    #[test]
    fn lazy_mutation_matches_jaq(
        doc in root(),
        f in 0usize..FILTERS.len(),
        pretty in any::<bool>(),
        small in 0u8..3,
    ) {
        check(&render(&doc, pretty), FILTERS[f], small_of(small));
    }

    /// The worker's document is the edited one: pieces + add buffer + the flattened index.
    #[test]
    fn lazy_mutation_of_an_edited_document_matches_jaq(
        doc in root(),
        f in 0usize..FILTERS.len(),
        pretty in any::<bool>(),
        small in 0u8..2,
        pick in 0usize..8,
    ) {
        let bytes = render(&doc, pretty);
        let n = match &doc {
            Value::Object(o) => o.len(),
            Value::Array(a) => a.len(),
            _ => 0,
        };
        let pre = match pick % 3 {
            _ if n == 0 => Vec::new(),
            0 => vec![Op::Replace { path: vec![0, (pick % n) as u64], value: "[1, {\"d\": 2}, 3]".into() }],
            1 => vec![Op::Delete { path: vec![0, (pick % n) as u64] }],
            _ => vec![Op::Insert {
                parent: vec![0],
                at: (pick % (n + 1)) as u64,
                key: doc.is_object().then(|| "zz".to_owned()),
                value: "{\"y\": [true]}".into(),
            }],
        };
        check_with(&bytes, FILTERS[f], small_of(small), &pre);
    }

    /// A single-path update leaves every byte outside that value as it was.
    #[test]
    fn a_path_update_touches_only_its_value(
        doc in root(),
        key in "[a-e]",
        g in 0usize..4,
        pretty in any::<bool>(),
        small in 0u8..3,
    ) {
        let bytes = render(&doc, pretty);
        let small = small_of(small);
        let k = Val::utf8_str(key.clone().into_bytes());
        let Some((s, e)) = span_of(&bytes, small, &[k]) else { return Ok(()) };
        let f = [
            format!(".{key} |= [., 1]"),
            format!(".{key} = {{\"new\": 1}}"),
            format!(".{key} |= (if type == \"array\" then .[1:] else 0 end)"),
            format!(".{key} |= (if type == \"object\" then .q = 1 else . end)"),
        ][g].clone();
        let Ok(out) = lazy(&bytes, &f, small) else { return Ok(()) };
        prop_assert!(out.len() >= s + (bytes.len() - e));
        prop_assert_eq!(&out[..s], &bytes[..s]);
        prop_assert_eq!(&out[out.len() - (bytes.len() - e)..], &bytes[e..]);
    }

    /// Element engine == lazy engine == jaq on the element-wise filters.
    #[test]
    fn element_engine_equals_lazy_engine(
        users in prop::collection::vec(mutation_tests::element(), 0..12),
        f in 0usize..mutation_tests::FILTERS.len(),
        pretty in any::<bool>(),
        small in any::<bool>(),
    ) {
        let doc = json!({"meta": {"v": 1}, "users": users, "tail": [1, 2]});
        let bytes = render(&doc, pretty);
        let filter = mutation_tests::FILTERS[f];
        let want = mutation_tests::jaq(&bytes, Format::Json, filter).map(|mut v| v.remove(0));
        let elem = mutation_tests::ours(&bytes, Format::Json, filter, small);
        let lz = lazy(&bytes, filter, if small { Small(Some((64, 16))) } else { Small(None) });
        let parse = |r: &Result<Vec<u8>, String>| r.as_ref().ok().map(|b| val::parse(b, 1024).unwrap());
        prop_assert_eq!(parse(&elem), want.clone(), "element engine, {}", filter);
        prop_assert_eq!(parse(&lz), want, "lazy engine, {}", filter);
    }
}

/// A big array (`n` numbers) under `"big"`, pretty, beside small members.
fn big_doc(n: usize) -> Vec<u8> {
    let mut s = String::from("{\n  \"meta\": {\"v\": 1},\n  \"big\": [\n");
    for i in 0..n {
        s.push_str(&format!("    {i}{}\n", if i + 1 < n { "," } else { "" }));
    }
    s.push_str("  ],\n  \"tail\": \"end\"\n}\n");
    s.into_bytes()
}

const T64: Small = Small(Some((64, 16)));

#[test]
fn materializing_a_big_container_is_refused_cleanly() {
    let doc = big_doc(2000);
    for f in [
        ".big |= map(. + 1)",
        ".big |= sort",
        ".n = (.big | tojson)",
        ".big = [.big[]]",
        "to_entries | from_entries",
        ".n = (.big | tostring)",
        "if . == (.tail = 2) then . else .x = 1 end",
        ".big |= reverse",
        ".n = (.big | contains([5]))",
    ] {
        let Err(e) = lazy_with(&doc, f, T64, &Vec::new(), 4096) else {
            panic!("{f}: not refused");
        };
        assert!(e.contains("materialize more than 4 KiB of"), "{f}: {e}");
        assert!(e.contains("Transformed export"), "{f}: {e}");
    }
    // Updates in place and the lazy natives need nothing materialized.
    for f in [
        ".meta.v = 2",
        ".big[] |= . + 1",
        ".big[10] = \"x\"",
        "del(.big[0, 5])",
        ".big += [1, 2]",
        ".n = (.big | length)",
        "if .big | has(1999) then .ok = true else . end",
        "if has(\"big\") then .tail = 1 else . end",
        ".big[1500:1502] |= [0]",
        "if .big == (.big | .[0] = 5) then .x = 1 else . end",
        "if .big < (.big | .[1999] = 1e9) then .lt = true else . end",
        "walk(if type == \"number\" and . > 1990 then 0 else . end)",
    ] {
        let got = lazy_with(&doc, f, T64, &Vec::new(), 4096).unwrap_or_else(|e| panic!("{f}: {e}"));
        let want = reference(&doc, f).unwrap();
        assert!(val::parse(&got, 1024).unwrap() == want, "{f}");
    }
}

#[test]
fn walk_stops_at_the_edit_limit() {
    let doc = big_doc(MAX_BATCH + 1);
    let f = ".big |= walk(if type == \"number\" then . + 1 else . end)";
    let e = lazy(&doc, f, T64).unwrap_err();
    assert!(e.contains("10000 edits"), "{e}");
    let doc = big_doc(MAX_BATCH);
    let out = lazy(&doc, f, T64).unwrap();
    assert!(val::parse(&out, 1024).unwrap() == reference(&doc, f).unwrap());
}

#[test]
fn the_result_must_be_the_document() {
    let doc = big_doc(100);
    let e = lazy(&doc, ".big", T64).unwrap_err();
    assert!(e.contains("not the document with changes"), "{e}");
    let e = lazy(&doc, "., .", T64).unwrap_err();
    assert!(e.contains("more than one result"), "{e}");
    let e = lazy(&doc, "empty", T64).unwrap_err();
    assert!(e.contains("0 results"), "{e}");
    // A small document: the result replaces it (like a node replacement).
    let out = lazy(b"{\"a\": 1}", ".a", Small(None)).unwrap();
    assert_eq!(out, b"1");
}

/// The edits are minimal: the untouched elements keep their bytes, the patched array gets
/// insertions / deletions / one-op replacements, not a rewrite.
#[test]
fn edits_of_a_big_array() {
    let doc = big_doc(50);
    let text = |f: &str| String::from_utf8(lazy(&doc, f, T64).unwrap()).unwrap();
    let base = String::from_utf8(doc.clone()).unwrap();
    assert_eq!(text(".big[3] = 30"), base.replace("    3,\n", "    30,\n"));
    assert_eq!(text("del(.big[3])"), base.replace("    3,\n", ""));
    assert_eq!(
        text(".big[] |= (if . == 3 then (., 33) else . end)"),
        base.replace("    3,\n", "    3,\n    33,\n")
    );
    assert_eq!(
        text(".big += [50, 51]"),
        base.replace("    49\n", "    49,\n    50,\n    51\n")
    );
    assert_eq!(
        text(".big[] |= (if . == 7 then (70, 71) else . end)"),
        base.replace("    7,\n", "    70,\n    71,\n")
    );
    assert_eq!(
        text(". + {\"n\": 1}"),
        base.replace("\"end\"\n}", "\"end\",\n  \"n\": 1\n}")
    );
}

#[test]
fn snapshot_round_trip_and_damage() {
    let doc = big_doc(300);
    let cfg = cfg_of(T64);
    let skel = index_slice(&doc, &cfg).unwrap();
    let mut b = Vec::new();
    snapshot::encode(&mut b, &skel, &cfg).unwrap();
    let s = snapshot::decode(&b[..], doc.len() as u64).unwrap();
    let mut want = skel.clone();
    want.line_table.clear();
    want.errors.clear();
    want.error_count = 0;
    // Pretty line counts are for the text view; the jq worker does not get them.
    for c in &mut want.containers {
        c.pretty = crate::index::PrettyLines::default();
    }
    assert_eq!(s.skel.containers, want.containers);
    assert_eq!(s.cfg.big_threshold, 64);
    assert!(
        snapshot::decode(&b[..], doc.len() as u64 + 1).is_err(),
        "another document"
    );
    for cut in [4, 20, b.len() - 1] {
        assert!(
            snapshot::decode(&b[..cut], doc.len() as u64).is_err(),
            "cut at {cut}"
        );
    }
    let mut extra = b.clone();
    extra.push(0);
    assert!(snapshot::decode(&extra[..], doc.len() as u64).is_err());
    let mut wrong = b.clone();
    wrong[8] = 9;
    assert!(snapshot::decode(&wrong[..], doc.len() as u64).is_err());
}

/// A record file written by the lazy engine decodes to the same record.
#[test]
fn lazy_edits_round_trip_through_the_file() {
    let doc = big_doc(40);
    let cfg = cfg_of(T64);
    let path = tmp(&doc);
    let skel = index_slice(&doc, &cfg).unwrap();
    let src = EditedSource::new(Source::open(&path, Mode::Mmap).unwrap());
    let program = LazyProgram::compile(
        ".big[1:3] |= [7, 8, 9] | .big[] |= (if . == 30 then (., .) else . end) | .x = 1",
    )
    .unwrap();
    let rec: RecordEdits = mutate(
        &program,
        Document {
            src,
            skel: skel.clone(),
            cfg: cfg.clone(),
            depth: 1024,
            limit: NODE_LIMIT,
        },
    )
    .unwrap()
    .unwrap();
    let mut file = edits::MAGIC.to_vec();
    file.extend(edits::encode(&rec));
    assert_eq!(edits::decode(&file[..]).unwrap(), vec![rec]);
    let _ = std::fs::remove_file(&path);
}

/// QA 5: records moved by the general engine carry their own lone surrogates and negative zeros
/// (jq equality calls `"\ud800"` / `"\udfff"` and `-0` / `-0.0` equal, so the old diff left the
/// first record's text in place).
#[test]
fn moved_records_keep_their_own_lossy_looking_values() {
    let doc = br#"[{"id":1,"lone":"\ud800","neg":-0.0},{"id":2,"lone":"\udfff","neg":-0}]"#;
    for small in [Small(None), Small(Some((1, 1)))] {
        let got = lazy(doc, "sort_by(.id) | reverse", small).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&got),
            r#"[{"id":2,"lone":"\udfff","neg":-0},{"id":1,"lone":"\ud800","neg":-0.0}]"#,
            "{small:?}"
        );
        // A no-op keeps the bytes; a change elsewhere leaves them alone.
        assert_eq!(lazy(doc, ".", small).unwrap(), doc);
        let got = lazy(doc, ".[0].id = 5", small).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&got),
            r#"[{"id":5,"lone":"\ud800","neg":-0.0},{"id":2,"lone":"\udfff","neg":-0}]"#,
            "{small:?}"
        );
    }
}
