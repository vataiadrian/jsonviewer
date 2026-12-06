use super::*;
use crate::config::Format;
use crate::index::index_slice;
use crate::index::tests::{json_value, small_cfg};
use crate::text::{decode_string, raw_slice, value_after_key};
use proptest::prelude::*;
use serde_json::Value;

/// Tape subtree → serde Value (test oracle for the window parser).
pub(crate) fn to_value(src: &[u8], tape: &Tape, i: usize) -> Value {
    let node = tape.nodes[i];
    let start = tape.start(i).unwrap();
    let v = if node.has_key() {
        value_after_key(src, start).unwrap()
    } else {
        start
    };
    match node.kind() {
        Kind::Object => Value::Object(
            tape.children(i)
                .map(|c| {
                    (
                        decode_string(src, tape.start(c).unwrap(), usize::MAX).0,
                        to_value(src, tape, c),
                    )
                })
                .collect(),
        ),
        Kind::Array => Value::Array(tape.children(i).map(|c| to_value(src, tape, c)).collect()),
        Kind::String => Value::String(decode_string(src, v, usize::MAX).0),
        Kind::Number => {
            serde_json::from_str(&raw_slice(src, v, u64::from(node.n()), 1 << 20)).unwrap()
        }
        Kind::True => Value::Bool(true),
        Kind::False => Value::Bool(false),
        Kind::Null => Value::Null,
        Kind::Invalid => panic!("Invalid node in valid input"),
    }
}

fn count_values(v: &Value) -> usize {
    1 + match v {
        Value::Array(a) => a.iter().map(count_values).sum(),
        Value::Object(o) => o.values().map(count_values).sum(),
        _ => 0,
    }
}

const BIG_BUDGET: u32 = 1 << 30;

#[test]
fn node_is_12_bytes_and_flags_roundtrip() {
    let mut n = Node::new(7, Kind::Object, true);
    n.set_n(u64::MAX);
    n.set_flag(PARTIAL_BIT);
    assert_eq!(std::mem::size_of::<Node>(), 12);
    assert_eq!(
        (n.kind(), n.has_key(), n.partial(), n.big(), n.n()),
        (Kind::Object, true, true, false, N_MAX)
    );
}

#[test]
fn huge_scalar_does_not_overflow_window() {
    // A string longer than STRING_SCAN_CAP (16 MiB) with a 1 MB budget: partial; parsing stops
    // at the limit measured from the string's own start, node offset stays within the budget.
    let mut doc = b"[\"".to_vec();
    doc.extend(std::iter::repeat_n(b'x', STRING_SCAN_CAP + (1 << 20)));
    doc.extend(b"\",1,2]");
    let budget = 1u32 << 20;
    let tape = parse_siblings(&doc, 1, Context::Array, 10, budget, &NoBig);
    assert_eq!(tape.stop, Stop::Budget);
    assert_eq!(tape.nodes.len(), 1);
    assert!(tape.nodes[0].partial());
    assert!(tape.end <= tape.base + 1 + STRING_SCAN_CAP as u64);
    assert!(tape.nodes.iter().all(|n| n.off <= budget));
    // A 5 MB string, however, is complete, and parsing continues with the siblings.
    let mut doc5 = b"[\"".to_vec();
    doc5.extend(std::iter::repeat_n(b'x', 5 << 20));
    doc5.extend(b"\",1,2]");
    let t5 = parse_siblings(&doc5, 1, Context::Array, 10, budget, &NoBig);
    assert!(!t5.nodes[0].partial());
    assert_eq!(t5.nodes[0].n() as usize, (5 << 20) + 2);
    // Parsing never reads past the budget: the caller reaches the 2nd element from a checkpoint.
    let after = doc.len() as u64 - 4;
    let tape2 = parse_siblings(&doc, after, Context::Array, 10, budget, &NoBig);
    assert_eq!(tape2.top_level().count(), 2);
}

#[test]
fn siblings_resume_exactly() {
    let doc = br#"[10, "a\"b", {"k":[1,2]}, null, [true,false]]"#;
    let tape = parse_siblings(doc, 1, Context::Array, 3, BIG_BUDGET, &NoBig);
    assert_eq!(tape.stop, Stop::Count);
    assert_eq!(tape.top_level().count(), 3);
    let resume = tape.resume.unwrap();
    assert_eq!(&doc[resume as usize..resume as usize + 4], b"null");
    let rest = parse_siblings(doc, resume, Context::Array, 10, BIG_BUDGET, &NoBig);
    assert_eq!(rest.stop, Stop::Complete);
    assert_eq!(rest.top_level().count(), 2);
}

#[test]
fn object_members_keep_key_offsets() {
    let doc = br#"{"a" : 1, "b\"c":{"d":[]}}"#;
    let tape = parse_value(doc, 0, BIG_BUDGET, &NoBig);
    let kids: Vec<usize> = tape.children(0).collect();
    assert_eq!(kids.len(), 2);
    assert_eq!(tape.start(kids[1]), Some(10));
    assert!(tape.nodes[kids[1]].has_key());
    assert_eq!(tape.nodes[kids[1]].n(), 1);
}

#[test]
fn big_children_become_stubs() {
    let mut doc = String::from("[");
    for i in 0..50 {
        if i > 0 {
            doc.push(',');
        }
        doc.push_str(&format!(
            r#"{{"id":{i},"pad":"{}"}}"#,
            "p".repeat(if i % 7 == 0 { 80 } else { 5 })
        ));
    }
    doc.push(']');
    let cfg = small_cfg(Format::Json, 64);
    let skel = index_slice(doc.as_bytes(), &cfg).unwrap();
    let tape = parse_siblings(doc.as_bytes(), 1, Context::Array, 100, BIG_BUDGET, &skel);
    let stubs: Vec<usize> = tape.top_level().filter(|&i| tape.nodes[i].big()).collect();
    assert_eq!(stubs.len(), 8); // i % 7 == 0 → 0,7,…,49
    assert!(
        stubs
            .iter()
            .all(|&i| tape.nodes[i].skip == 1 && tape.nodes[i].n() == 2)
    );
    assert_eq!(tape.top_level().count(), 50);
}

#[test]
fn errors_have_offsets() {
    // Tolerant parser: the error is recorded, but parsing continues (only EOF is fatal).
    let cases: [(&[u8], ErrorKind, u64, Stop, usize); 6] = [
        (b"[1,]", ErrorKind::TrailingComma, 3, Stop::Complete, 2),
        (b"[01]", ErrorKind::InvalidNumber, 1, Stop::Complete, 2),
        (b"[tru]", ErrorKind::InvalidLiteral, 1, Stop::Complete, 2),
        (b"{\"a\" 1}", ErrorKind::MissingColon, 5, Stop::Complete, 2),
        (b"[1 2]", ErrorKind::MissingComma, 3, Stop::Complete, 3),
        (b"{\"a\":[1,2", ErrorKind::UnexpectedEof, 9, Stop::Error, 4),
    ];
    for (doc, kind, at, stop, nodes) in cases {
        let tape = parse_value(doc, 0, BIG_BUDGET, &NoBig);
        assert_eq!(tape.stop, stop, "{}", String::from_utf8_lossy(doc));
        assert_eq!(tape.nodes.len(), nodes, "{}", String::from_utf8_lossy(doc));
        assert_eq!(
            tape.error,
            Some(ParseError { offset: at, kind }),
            "{}",
            String::from_utf8_lossy(doc)
        );
        assert!(tape.nodes.iter().all(|n| n.skip >= 1));
    }
    // Control character and unknown escape in a string: accepted, no error.
    for doc in [&b"[\"a\\x\"]"[..], &b"[\"a\x01\"]"[..]] {
        let tape = parse_value(doc, 0, BIG_BUDGET, &NoBig);
        assert_eq!(
            (tape.stop, tape.error, tape.nodes.len()),
            (Stop::Complete, None, 2)
        );
    }
}

#[test]
fn ndjson_root_recovers_per_line() {
    let doc = b"1\n{\"bad\":\n[2]\n}\n\"ok\"\n";
    let tape = parse_siblings(
        doc,
        0,
        Context::Root { ndjson: true },
        100,
        BIG_BUDGET,
        &NoBig,
    );
    let kinds: Vec<Kind> = tape.top_level().map(|i| tape.nodes[i].kind()).collect();
    assert_eq!(
        kinds,
        vec![Kind::Number, Kind::Object, Kind::Array, Kind::String]
    );
    assert!(tape.nodes[1].partial());
    assert_eq!(
        tape.error.map(|e| e.kind),
        Some(ErrorKind::UnterminatedLine)
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(300))]

    #[test]
    fn tape_roundtrips_through_serde(v in json_value(), pretty in any::<bool>()) {
        let bytes = if pretty { serde_json::to_vec_pretty(&v).unwrap() } else { serde_json::to_vec(&v).unwrap() };
        let tape = parse_value(&bytes, 0, BIG_BUDGET, &NoBig);
        prop_assert_eq!(tape.stop, Stop::Complete);
        prop_assert_eq!(tape.error, None);
        prop_assert_eq!(tape.nodes.len(), count_values(&v));
        // The expected value is parsed by serde too, so float rounding is identical on both sides.
        let expected: Value = serde_json::from_slice(&bytes).unwrap();
        prop_assert_eq!(to_value(&bytes, &tape, 0), expected);
    }

    #[test]
    fn garbage_never_panics(bytes in prop::collection::vec(prop::sample::select(b"{}[],:\"\\ \nab1-.etrufnl".to_vec()), 0..200),
                            budget in 1u32..64, nd in any::<bool>()) {
        let t = parse_value(&bytes, 0, budget, &NoBig);
        // pre-order: node starts never decrease and stay within the source
        prop_assert!(t.nodes.windows(2).all(|w| w[0].off <= w[1].off) && t.nodes.iter().all(|n| n.skip >= 1 && (n.off as usize) <= bytes.len()));
        let t = parse_siblings(&bytes, 0, Context::Root { ndjson: nd }, 50, budget, &NoBig);
        prop_assert!(t.nodes.iter().all(|n| n.skip >= 1));
    }
}

/// Design check: can a sibling parse start right after the opening bracket (instead of at
/// the deleted 0th child's checkpoint), and after elements / NDJSON lines "deleted" in place by
/// overwriting with spaces?
#[test]
fn siblings_can_start_right_after_open_bracket_and_over_blanked_members() {
    let cases: &[(&[u8], Context, usize)] = &[
        (b"{   \"b\":1, \"c\":2}", Context::Object, 2),
        (b"{      \"b\":2}", Context::Object, 1), // `"a":1,` overwritten with spaces
        (b"[    ]", Context::Array, 0),
        (b"[\n    \n  2, 3\n]", Context::Array, 2),
        (
            b"{\"a\":1}\n        {\"c\":3}\n",
            Context::Root { ndjson: true },
            2,
        ), // deleted line + LF
    ];
    for &(src, ctx, n) in cases {
        let start = u64::from(!matches!(ctx, Context::Root { .. }));
        let t = parse_siblings(src, start, ctx, u64::MAX, BIG_BUDGET, &NoBig);
        assert_eq!(t.top_level().count(), n, "{}", String::from_utf8_lossy(src));
        assert_eq!(t.stop, Stop::Complete);
        assert_eq!(t.error, None, "{}", String::from_utf8_lossy(src));
    }
    // Starting from a comma, however, reports an error: the translation layer never starts at a
    // separator.
    let t = parse_siblings(
        &b"[1 , 2]"[..],
        3,
        Context::Array,
        u64::MAX,
        BIG_BUDGET,
        &NoBig,
    );
    assert!(t.error.is_some());
}

/// Child starts of a whole container's siblings (the reference for the skipper).
fn sibling_starts(src: &[u8], start: u64, ctx: Context) -> (Vec<u64>, Tape) {
    let t = parse_siblings(src, start, ctx, u64::MAX, BIG_BUDGET, &NoBig);
    let starts = t.top_level().map(|i| t.start(i).unwrap()).collect();
    (starts, t)
}

fn container_bytes(items: &[Value], obj: bool, pretty: bool) -> Vec<u8> {
    let v = if obj {
        Value::Object(
            items
                .iter()
                .enumerate()
                .map(|(i, v)| (format!("k{i}"), v.clone()))
                .collect(),
        )
    } else {
        Value::Array(items.to_vec())
    };
    if pretty {
        serde_json::to_vec_pretty(&v).unwrap()
    } else {
        serde_json::to_vec(&v).unwrap()
    }
}

#[test]
fn skip_siblings_basic_and_refusals() {
    let src = b"[1, {\"a\": [2, \"x\\\"]\"]}, \"s\", true, null, -0.5e+3, []]";
    let (starts, _) = sibling_starts(src, 1, Context::Array);
    assert_eq!(starts.len(), 7);
    for i in 0..7 {
        for n in 1..7 - i {
            let got = skip_siblings(Bytes::whole(src), starts[i], Context::Array, n as u64);
            assert_eq!(got, Some(starts[i + n]), "i={i} n={n}");
        }
        // Into the closing bracket: refused.
        assert_eq!(
            skip_siblings(Bytes::whole(src), starts[i], Context::Array, (7 - i) as u64),
            None
        );
    }
    // Recovery territory is refused: missing comma, extra comma, bad literal / number / escape,
    // mismatched bracket, raw line end in a string, member without a key.
    for (bad, ctx) in [
        (&b"[1 2, 3]"[..], Context::Array),
        (b"[1,, 2, 3]", Context::Array),
        (b"[tru, 2, 3]", Context::Array),
        (b"[01, 2, 3]", Context::Array),
        (b"[\"\\q\", 2, 3]", Context::Array),
        (b"[[1}, 2, 3]", Context::Array),
        (b"[\"a\nb\", 2, 3]", Context::Array),
        (b"[{\"a\" 1}, 2, 3]", Context::Array),
        (b"{1: 2, \"b\": 3, \"c\": 4}", Context::Object),
        (b"{\"a\" 2, \"b\": 3, \"c\": 4}", Context::Object),
    ] {
        assert_eq!(
            skip_siblings(Bytes::whole(bad), 1, ctx, 2),
            None,
            "{}",
            String::from_utf8_lossy(bad)
        );
    }
    // Only array and object runs.
    assert_eq!(
        skip_siblings(
            Bytes::whole(b"1 2 3"),
            0,
            Context::Root { ndjson: false },
            1
        ),
        None
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(300))]

    /// On well-formed input the skipper lands exactly where the parser starts the child `n`
    /// places later, from every child and in every window that holds the stretch; a cut window
    /// gives the same answer or `None`, never another position.
    #[test]
    fn skip_siblings_matches_parser(items in prop::collection::vec(json_value(), 1..12),
                                    obj in any::<bool>(), pretty in any::<bool>(),
                                    cut in 0usize..400) {
        let src = container_bytes(&items, obj, pretty);
        let ctx = if obj { Context::Object } else { Context::Array };
        let (starts, t) = sibling_starts(&src, 1, ctx);
        prop_assert_eq!(t.error, None);
        prop_assert_eq!(starts.len(), items.len());
        for i in 0..starts.len() {
            for n in 1..=starts.len() - i {
                let got = skip_siblings(Bytes::whole(&src), starts[i], ctx, n as u64);
                prop_assert_eq!(got, starts.get(i + n).copied(), "i={} n={}", i, n);
                let base = starts[i] as usize;
                let end = (base + cut).min(src.len());
                let w = Bytes::window(&src[base..end], base as u64, src.len() as u64);
                let got = skip_siblings(w, starts[i], ctx, n as u64);
                prop_assert!(got.is_none() || got == starts.get(i + n).copied());
            }
        }
    }

    /// On any byte soup, a position the skipper returns is the parser's child `n` places later.
    #[test]
    fn skip_siblings_never_disagrees_on_garbage(
        body in prop::collection::vec(prop::sample::select(b"{}[],:\"\\ \nab1-.etrufnl0".to_vec()), 0..120),
        obj in any::<bool>(), n in 1u64..6) {
        let mut src = vec![if obj { b'{' } else { b'[' }];
        src.extend(&body);
        src.push(if obj { b'}' } else { b']' });
        let ctx = if obj { Context::Object } else { Context::Array };
        let (starts, _) = sibling_starts(&src, 1, ctx);
        for (i, &s) in starts.iter().enumerate() {
            if let Some(p) = skip_siblings(Bytes::whole(&src), s, ctx, n) {
                prop_assert_eq!(Some(p), starts.get(i + n as usize).copied(),
                    "{} from {} n={}", String::from_utf8_lossy(&src), s, n);
            }
        }
    }
}
