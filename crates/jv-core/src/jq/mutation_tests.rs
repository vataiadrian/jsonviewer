//! Element-wise mutation ≡ jaq on the whole document (ARCHITECTURE.md §16.7): the filter run
//! per record, its edits applied as one batch, must give what jaq gives for the whole
//! document (jq equality: numbers by value, key order ignored) — including 0 and 2+ outputs of
//! `|=`, `del`, `map` — or fail where jaq fails.

use super::edits::{self, RecordEdits};
use super::elementwise::{self, Shape};
use super::engine::{Program, RunEnd};
use super::mutation;
use super::split::{Kind as SplitKind, Sink, Splitter};
use super::val;
use crate::config::{Format, IndexConfig};
use crate::edit::EditedSource;
use crate::index::index_slice;
use crate::source::{Mode, Source};
use jaq_json::Val;
use proptest::prelude::*;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

fn tmp(bytes: &[u8]) -> std::path::PathBuf {
    let p = crate::scratch::root().join(format!(
        "jv-mut-{}-{}.json",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&p, bytes).unwrap();
    p
}

#[derive(Default)]
struct Records(Vec<(u64, Vec<u8>)>);

impl Sink for Records {
    fn start(&mut self, offset: u64) {
        self.0.push((offset, Vec::new()));
    }
    fn bytes(&mut self, b: &[u8]) {
        if let Some(r) = self.0.last_mut() {
            r.1.extend_from_slice(b);
        }
    }
    fn end(&mut self) {}
}

/// The indentation of the line `offset` is on.
fn indent_at(doc: &[u8], offset: usize) -> Vec<u8> {
    let before = &doc[..offset];
    let line = match before.iter().rposition(|&c| c == b'\n') {
        Some(i) => &before[i + 1..],
        None => before,
    };
    line.iter()
        .take_while(|&&c| c == b' ' || c == b'\t')
        .copied()
        .collect()
}

/// What the parent and the worker do, in process: the mutated document, or the error.
pub(super) fn ours(
    doc: &[u8],
    format: Format,
    filter: &str,
    small: bool,
) -> Result<Vec<u8>, String> {
    let mut cfg = IndexConfig::new(format);
    if small {
        cfg.big_threshold = 64;
        cfg.checkpoint_gap = 16;
    }
    let path = tmp(doc);
    let skel = index_slice(doc, &cfg).unwrap();
    let mut src = EditedSource::new(Source::open(&path, Mode::Mmap).unwrap());
    let program = Program::compile(filter)?;
    let keys = match format {
        Format::Json => Some(mutation::recognize(filter)?.keys),
        Format::Ndjson => None,
    };
    let target = edits::target(&src, &skel, &cfg, keys.as_deref().unwrap_or(&[]))?;
    let range = src.read_range(target.start, target.end).into_owned();
    let mut recs = Records::default();
    let mut sp = Splitter::new(match format {
        Format::Json => SplitKind::Elements,
        Format::Ndjson => SplitKind::Lines,
    });
    sp.feed(&range, target.start, &mut recs).unwrap();
    sp.finish(&mut recs).unwrap();
    let prefix = recs
        .0
        .first()
        .map(|(o, _)| indent_at(doc, *o as usize))
        .unwrap_or_default();
    let shape = Shape {
        keys: keys.as_deref(),
        prefix: &prefix,
        doc_head: doc,
        depth: 1024,
    };
    let mut file = Vec::new();
    edits::write_header(&mut file).unwrap();
    for (i, (offset, bytes)) in recs.0.iter().enumerate() {
        let e = elementwise::mutate(&program, bytes, &shape)
            .map_err(|e| format!("element {i}: {e}"))?;
        if !e.is_empty() {
            file.extend(edits::encode(&RecordEdits {
                ordinal: i as u64,
                offset: *offset,
                edits: e,
            }));
        }
    }
    let records = edits::decode(&file[..])?;
    edits::verify(&src, &skel, &cfg, &target, &records)?;
    let ops = edits::to_ops(&target, &records);
    if !ops.is_empty() {
        src.edit_many(&skel, &cfg, &ops, "jq").unwrap_or_else(|e| {
            panic!(
                "batch refused: {e}\nfilter: {filter}\nops: {ops:?}\ndocument: {}",
                String::from_utf8_lossy(doc)
            )
        });
    }
    let out = src.read_range(0, src.len()).into_owned();
    drop(src);
    let _ = std::fs::remove_file(&path);
    Ok(out)
}

/// jaq on the whole document: `Some(values)` (one per output; NDJSON: every line's outputs) or
/// `None` where a mutation must fail (an error; for a JSON document not exactly one output).
pub(super) fn jaq(doc: &[u8], format: Format, filter: &str) -> Option<Vec<Val>> {
    let p = Program::compile(filter).unwrap();
    let inputs: Vec<&[u8]> = match format {
        Format::Json => vec![doc],
        Format::Ndjson => doc
            .split(|&c| c == b'\n')
            .filter(|l| l.iter().any(|c| !c.is_ascii_whitespace()))
            .collect(),
    };
    let mut all = Vec::new();
    for input in inputs {
        let v = val::parse(input, 1024).unwrap();
        let mut outs = Vec::new();
        if p.run(v, |o| {
            outs.push(o);
            true
        }) != RunEnd::Finished
        {
            return None;
        }
        if format == Format::Json && outs.len() != 1 {
            return None;
        }
        all.extend(outs);
    }
    Some(all)
}

fn parse_all(doc: &[u8], format: Format) -> Vec<Val> {
    match format {
        Format::Json => vec![val::parse(doc, 1024).unwrap()],
        Format::Ndjson => doc
            .split(|&c| c == b'\n')
            .filter(|l| l.iter().any(|c| !c.is_ascii_whitespace()))
            .map(|l| val::parse(l, 1024).unwrap())
            .collect(),
    }
}

fn check(doc: &[u8], format: Format, filter: &str, small: bool) {
    let want = jaq(doc, format, filter);
    let got = ours(doc, format, filter, small);
    match (want, got) {
        (Some(w), Ok(bytes)) => {
            let g = parse_all(&bytes, format);
            assert!(
                g == w,
                "filter {filter}\ndocument: {}\nours: {}",
                String::from_utf8_lossy(doc),
                String::from_utf8_lossy(&bytes)
            );
        }
        (None, Err(_)) => {}
        (w, g) => panic!(
            "filter {filter}: jaq {w:?}, ours {g:?}\ndocument: {}",
            String::from_utf8_lossy(doc)
        ),
    }
}

/// Element-wise filters (all recognized), with 0, 1 and 2+ outputs per element.
pub(super) const FILTERS: &[&str] = &[
    ".users[] |= empty",
    ".users[] |= (., .)",
    ".users[] |= (if type == \"object\" then (.a, .b) else empty end)",
    "(.users[] | select(type == \"object\" and .id % 3 == 0)) |= empty",
    "(.users[] | select(type == \"object\" and .id == 2)).score |= 999",
    "(.users[] | select(type == \"object\" and .id == 4)).score = \"x\"",
    ".users[] |= if type == \"object\" then .x = 1 else . end",
    ".users[] |= if type == \"object\" then del(.a) else . end",
    ".users[] |= if type == \"object\" then del(.a, .b, .tags) else . end",
    ".users[] |= if type == \"object\" then . + {\"n1\": 1, \"n2\": [2, {\"z\": 3}]} else . end",
    ".users[] |= if type == \"object\" then {id} + {\"only\": true} else . end",
    ".users[] |= if type == \"array\" and length > 0 then .[0] = 5 else . end",
    ".users[] |= if type == \"array\" then . + [7] else . end",
    ".users[] |= if type == \"number\" then . + 1 else . end",
    ".users[] |= if type == \"object\" then with_entries(.value |= tostring) else . end",
    ".users[] |= tojson",
    "del(.users[] | select(type == \"string\"))",
    "del(.users[] | select(type == \"object\") | .tags)",
    ".users |= map(select(type != \"null\"))",
    ".users |= map(., 1)",
    "(.users[] | select(type == \"object\") | .tags[]?) |= ascii_upcase",
    "(.users[] | select(type == \"object\")).tags |= (if type == \"array\" then map(. + \"!\") else . end)",
    ".users[] += 0",
    ".users[] |= error(\"boom\")",
    ".users[] |= (if type == \"number\" then error(\"num\") else . end)",
    ".users[] |= if type == \"object\" then .id |= (., 0) else . end",
];

pub(super) fn element() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        (-50i64..50).prop_map(|n| json!(n)),
        Just(json!(1.10)),
        "[a-c]{0,3}".prop_map(Value::String),
    ];
    prop_oneof![
        3 => (
            0i64..8,
            prop::option::of(leaf.clone()),
            prop::option::of(leaf.clone()),
            prop::option::of(prop::collection::vec("[a-c]{0,2}", 0..4)),
        )
            .prop_map(|(id, a, b, tags)| {
                let mut m = serde_json::Map::new();
                m.insert("id".into(), json!(id));
                if let Some(a) = a {
                    m.insert("a".into(), a);
                }
                if let Some(b) = b {
                    m.insert("b".into(), b);
                }
                if let Some(t) = tags {
                    m.insert("tags".into(), json!(t));
                }
                m.insert("score".into(), json!(id * 10));
                Value::Object(m)
            }),
        1 => leaf.clone(),
        1 => prop::collection::vec(leaf, 0..3).prop_map(Value::Array),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn json_mutation_matches_jaq(
        users in prop::collection::vec(element(), 0..12),
        f in 0usize..FILTERS.len(),
        pretty in any::<bool>(),
        small in any::<bool>(),
        root_array in any::<bool>(),
    ) {
        let filter = FILTERS[f];
        let (doc, filter) = if root_array {
            (Value::Array(users), filter.replace(".users[]", ".[]").replace(".users |=", ". |="))
        } else {
            (json!({"meta": {"v": 1}, "users": users, "tail": [1, 2]}), filter.to_owned())
        };
        let bytes = if pretty { serde_json::to_vec_pretty(&doc) } else { serde_json::to_vec(&doc) }.unwrap();
        check(&bytes, Format::Json, &filter, small);
    }

    #[test]
    fn ndjson_mutation_matches_jaq(
        lines in prop::collection::vec(element(), 1..10),
        f in 0usize..FILTERS.len(),
        small in any::<bool>(),
    ) {
        // A line is the input: `.users[] |= f` becomes `f` on the line.
        let filter = FILTERS[f]
            .replace("(.users[] | ", "(. | ")
            .replace(".users[] ", ". ")
            .replace(".users |= map(", "(")
            .replace("del(.users[] | ", "del(. | ");
        let mut bytes = Vec::new();
        for l in &lines {
            bytes.extend(serde_json::to_vec(l).unwrap());
            bytes.push(b'\n');
        }
        check(&bytes, Format::Ndjson, &filter, small);
    }
}

/// The cases the plan names: the literal stays as written where nothing changed; jaq's
/// 0 / 2+ outputs; `del` of adjacent elements; a filter that changes something outside.
#[test]
fn mutation_examples() {
    let doc = br#"{"meta": {"v": 1}, "users": [
  {"id": 1, "score": 1.10, "big": 12345678901234567890},
  {"id": 2530000, "score": 87},
  {"id": 3, "score": 2}
]}"#;
    let out = ours(
        doc,
        Format::Json,
        "(.users[] | select(.id == 2530000)).score |= 999",
        false,
    )
    .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(doc).replace("\"score\": 87", "\"score\": 999")
    );
    for f in [
        ".users[] |= empty",
        ".users[] |= (., {\"copy\": .id})",
        "del(.users[] | select(.id != 3))",
        "(.users[] | select(.id == 3)) |= (., .)",
    ] {
        check(doc, Format::Json, f, false);
        check(doc, Format::Json, f, true);
    }
    assert!(
        ours(doc, Format::Json, ".users[] |= 1 | .meta = 2", false)
            .unwrap_err()
            .contains("not an element-wise")
    );
    // `=` with two outputs: jaq gives two documents, a mutation needs one.
    let e = ours(doc, Format::Json, ".users[].score = (1, 2)", false).unwrap_err();
    assert!(e.contains("2 results"), "{e}");
}
