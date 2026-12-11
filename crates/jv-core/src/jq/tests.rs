use super::engine::{Program, RunEnd};
use super::layout::Layout;
use super::proto::{self, Job, Limits, Mode, Msg, Output, Progress};
use super::write::Style;
use super::{val, write};
use crate::edit::{Buf, Piece};
use jaq_json::Val;
use proptest::prelude::*;

/// JSON text with `~` standing for a backslash (keeps escapes readable and intact in source).
fn bs(s: &str) -> String {
    s.replace('~', "\\")
}

fn compact(v: &Val) -> String {
    let mut o = Vec::new();
    assert!(write::write(v, Style::COMPACT, usize::MAX, &mut o));
    String::from_utf8(o).unwrap()
}

fn roundtrip(json: &str) -> String {
    compact(&val::parse(json.as_bytes(), 64).unwrap())
}

fn run(code: &str, input: &str) -> (Vec<String>, RunEnd) {
    let p = Program::compile(code).unwrap_or_else(|e| panic!("compile `{code}`: {e}"));
    let mut outs = Vec::new();
    let end = p.run(val::parse(input.as_bytes(), 64).unwrap(), |v| {
        outs.push(compact(&v));
        true
    });
    (outs, end)
}

// ---------------- val ----------------

#[test]
fn numbers_keep_their_literal() {
    assert_eq!(
        roundtrip(r#"{"n": 1.10, "big": 123456789012345678901234567890, "e": 1e3, "neg": -7}"#),
        r#"{"n":1.10,"big":123456789012345678901234567890,"e":1e3,"neg":-7}"#
    );
}

#[test]
fn strings_and_escapes() {
    assert_eq!(
        roundtrip(&bs(r#""~u00e9~u0041~/~n~t~"~~""#)),
        bs(r#""éA/~n~t~"~~""#)
    );
    assert_eq!(roundtrip(&bs(r#""~ud83d~ude00""#)), "\"\u{1F600}\"");
    // Lone surrogates survive (WTF-8 inside, escaped on the way out).
    assert_eq!(roundtrip(&bs(r#""~ud800x""#)), bs(r#""~ud800x""#));
    assert_eq!(roundtrip(&bs(r#""~udc00""#)), bs(r#""~udc00""#));
    assert_eq!(
        roundtrip(&bs(r#""~ud800~u0041""#)),
        bs(r#""~ud800A""#),
        "a high surrogate followed by a non-surrogate escape"
    );
    assert_eq!(roundtrip(&bs(r#""~udbff~ud800""#)), bs(r#""~udbff~ud800""#));
    assert_eq!(roundtrip("[-0, -0.0, 0]"), "[-0,-0.0,0]");
    assert_eq!(roundtrip("\"a\u{7f}b\""), bs(r#""a~u007fb""#));
    assert_eq!(roundtrip(&bs(r#""~u0001""#)), bs(r#""~u0001""#));
}

#[test]
fn objects_keep_order_and_the_last_duplicate_wins() {
    assert_eq!(roundtrip(r#"{"b":1,"a":2,"b":3}"#), r#"{"b":3,"a":2}"#);
    assert_eq!(roundtrip(" [ ] "), "[]");
    assert_eq!(roundtrip("\u{feff}{}"), "{}");
}

#[test]
fn invalid_input_is_an_error_with_an_offset() {
    for (bad, at) in [
        ("[1,]", 3),
        (r#"{"a" 1}"#, 5),
        ("[1] 2", 4),
        ("", 0),
        ("tru", 0),
        ("01", 1),
        ("1.", 2),
        ("-", 1),
        ("\"abc", 4),
        ("[", 1),
        ("{\"a\":1,}", 7),
        ("\"a\tb\"", 2),
        ("nul", 0),
        ("[1 2]", 3),
    ] {
        let e = val::parse(bad.as_bytes(), 64).unwrap_err();
        assert_eq!(e.offset, at, "{bad:?}: {e}");
    }
    let e = val::parse(bs(r#""~x""#).as_bytes(), 64).unwrap_err();
    assert_eq!(e.msg, "invalid escape");
}

#[test]
fn deep_input_is_an_error_not_a_crash() {
    let deep = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
    let e = val::parse(deep(100_000).as_bytes(), 1024).unwrap_err();
    assert!(e.msg.contains("deeper than 1024"), "{e}");
    assert_eq!(e.offset, 1024);
    let v = val::parse(deep(1024).as_bytes(), 1024).unwrap();
    assert_eq!(compact(&v).len(), 2048, "the writer is iterative");
    drop(v);
    assert!(val::parse(deep(1025).as_bytes(), 1024).is_err());
    let obj = format!("{}1{}", r#"{"a":"#.repeat(1024), "}".repeat(1024));
    assert!(val::parse(obj.as_bytes(), 1024).is_ok());
    let obj = format!("{}1{}", r#"{"a":"#.repeat(1025), "}".repeat(1025));
    assert!(val::parse(obj.as_bytes(), 1024).is_err());
}

fn json_value() -> impl Strategy<Value = serde_json::Value> {
    use serde_json::Value;
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(Value::from),
        any::<f64>()
            .prop_filter("finite", |f| f.is_finite())
            .prop_map(Value::from),
        ".{0,12}".prop_map(Value::String),
    ];
    leaf.prop_recursive(5, 64, 6, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..6).prop_map(Value::Array),
            prop::collection::vec((".{0,6}", inner), 0..6)
                .prop_map(|kv| Value::Object(kv.into_iter().collect())),
        ]
    })
}

proptest! {
    /// Our parser + writer ≡ serde_json, compact and pretty input. The reference is serde's own
    /// parse of the text (its float parsing does not round-trip its own output exactly; ours keeps
    /// the literal, so both sides go through the same parser).
    #[test]
    fn parse_and_write_equal_serde(v in json_value()) {
        for text in [serde_json::to_string(&v).unwrap(), serde_json::to_string_pretty(&v).unwrap()] {
            let want: serde_json::Value = serde_json::from_str(&text).unwrap();
            let ours = val::parse(text.as_bytes(), 64).unwrap();
            let back: serde_json::Value = serde_json::from_str(&compact(&ours)).unwrap();
            prop_assert_eq!(&back, &want);
            let mut pretty = Vec::new();
            prop_assert!(write::write(&ours, Style::PRETTY, usize::MAX, &mut pretty));
            let back: serde_json::Value = serde_json::from_slice(&pretty).unwrap();
            prop_assert_eq!(&back, &want);
        }
    }
}

// ---------------- write ----------------

#[test]
fn pretty_layout() {
    let v = val::parse(br#"{"a":[1,{"b":null}],"c":{},"d":[]}"#, 64).unwrap();
    let mut o = Vec::new();
    assert!(write::write(&v, Style::PRETTY, usize::MAX, &mut o));
    assert_eq!(
        String::from_utf8(o).unwrap(),
        "{\n  \"a\": [\n    1,\n    {\n      \"b\": null\n    }\n  ],\n  \"c\": {},\n  \"d\": []\n}"
    );
}

fn laid_out(json: &str, layout: &Layout) -> String {
    let v = val::parse(json.as_bytes(), 64).unwrap();
    let mut o = Vec::new();
    assert!(write::write_layout(&v, layout, usize::MAX, &mut o));
    String::from_utf8(o).unwrap()
}

/// A replacement keeps the document's unit (spaces or tabs), the indentation of its line and
/// its line breaks; numbers keep their literal.
#[test]
fn layout_writes_unit_base_and_line_breaks() {
    let json = r#"{"a":[1.10,{}],"b":"x"}"#;
    assert_eq!(laid_out(json, &Layout::compact()), json);
    assert_eq!(
        laid_out(json, &Layout::pretty(b"\t", b"\t", false)),
        "{\n\t\t\"a\": [\n\t\t\t1.10,\n\t\t\t{}\n\t\t],\n\t\t\"b\": \"x\"\n\t}"
    );
    assert_eq!(
        laid_out("[1,[2]]", &Layout::pretty(b"    ", b"  ", true)),
        "[\r\n      1,\r\n      [\r\n          2\r\n      ]\r\n  ]"
    );
    assert_eq!(laid_out("7", &Layout::pretty(b"  ", b"    ", false)), "7");
    assert_eq!(
        Layout::pretty(b"  ", b"", false).element(),
        Layout::pretty(b"  ", b"  ", false)
    );
    assert_eq!(Layout::compact().element(), Layout::compact());
}

#[test]
fn layout_is_detected_from_the_surrounding_bytes() {
    let pretty = |u: &[u8], b: &[u8], crlf| Layout::pretty(u, b, crlf);
    let doc2 = b"{\n  \"a\": 1\n}";
    let doc_tab = b"[\r\n\t{\"x\": 1}\r\n]";
    let ndjson = b"{\"a\":1}\n{\"a\":2}\n";
    // A value over several lines: its own unit beyond the base, its own line breaks.
    assert_eq!(
        Layout::detect(
            b"{\n      \"b\": 1\n    }",
            b"{\n  \"x\": {\n    \"a\": ",
            doc2
        ),
        pretty(b"  ", b"    ", false)
    );
    assert_eq!(
        Layout::detect(b"[\r\n\t\t1\r\n\t]", b"[\r\n\t", doc_tab),
        pretty(b"\t", b"\t", true)
    );
    assert_eq!(
        Layout::detect(b"[\n    1\n]", b"", b"[\n    1\n]"),
        pretty(b"    ", b"", false),
        "the root"
    );
    // A non-empty container on one line stays compact, even in a pretty document.
    assert_eq!(
        Layout::detect(br#"{"b": 1}"#, b"{\n  \"a\": ", doc2),
        Layout::compact()
    );
    // A scalar or an empty container follows the document.
    assert_eq!(
        Layout::detect(b"1", b"{\n  \"a\": ", doc2),
        pretty(b"  ", b"  ", false)
    );
    assert_eq!(
        Layout::detect(b"[ ]", b"[\r\n\t", doc_tab),
        pretty(b"\t", b"\t", true)
    );
    assert_eq!(
        Layout::detect(b"1", b"{\"a\":", ndjson),
        Layout::compact(),
        "NDJSON"
    );
    assert_eq!(
        Layout::detect(b"\"x\"", b"", b"\xEF\xBB\xBF[\n   \"x\"\n]"),
        pretty(b"   ", b"", false),
        "BOM"
    );
    // A second line indented no deeper than the base: the document's unit, else 2 spaces.
    assert_eq!(
        Layout::detect(b"[\n1\n]", b"  \"k\": ", doc_tab),
        pretty(b"\t", b"  ", false)
    );
    assert_eq!(
        Layout::detect(b"[\n1\n]", b"", b"[1]"),
        pretty(b"  ", b"", false)
    );
    assert_eq!(Layout::compact().describe(), "compact");
    assert_eq!(pretty(b"\t", b"", true).describe(), "pretty, tab, CRLF");
    assert_eq!(pretty(b"    ", b"", false).describe(), "pretty, 4 spaces");
}

#[test]
fn truncation_stops_on_a_character_boundary() {
    let v = val::parse(format!("\"{}\"", "é".repeat(100)).as_bytes(), 64).unwrap();
    for limit in [0, 1, 2, 50, 51, 52, 200, 202] {
        let mut o = Vec::new();
        let complete = write::write(&v, Style::COMPACT, limit, &mut o);
        assert!(o.len() <= limit, "{limit}");
        assert!(std::str::from_utf8(&o).is_ok(), "{limit}");
        assert_eq!(complete, limit >= 202, "{limit}");
    }
}

#[test]
fn nan_and_infinity_are_valid_json() {
    let (outs, end) = run("nan, infinite, -infinite, [nan]", "null");
    assert_eq!(end, RunEnd::Finished);
    assert_eq!(
        outs,
        [
            "null",
            "1.7976931348623157e+308",
            "-1.7976931348623157e+308",
            "[null]"
        ]
    );
}

// ---------------- engine ----------------

#[test]
fn environment_and_files_are_out_of_reach() {
    let err = |code: &str| Program::compile(code).err().unwrap_or_default();
    assert!(
        err("env").contains("undefined filter `env/0`"),
        "{}",
        err("env")
    );
    assert!(
        err("$ENV").contains("undefined variable `$ENV`"),
        "{}",
        err("$ENV")
    );
    assert!(err("$ENV.PATH").contains("$ENV"));
    assert!(err("input").contains("`input/0`"));
    assert!(err("inputs").contains("`inputs/0`"));
    assert!(err(r#"import "x" as y; ."#).contains("cannot load module `x`"));
    assert!(err(r#"include "x"; ."#).contains("cannot load module `x`"));
    let e = err(r#"import "x" as $y; ."#);
    assert!(e.contains("cannot load module"), "{e}");
}

#[test]
fn syntax_errors_point_at_the_problem() {
    let e = Program::compile(".a | ]").err().unwrap();
    assert!(e.contains("byte 5"), "{e}");
    let e = Program::compile(".[").err().unwrap();
    assert!(e.starts_with("expected"), "{e}");
    let e = Program::compile("foo(1)").err().unwrap();
    assert!(e.contains("undefined filter `foo/1` at byte 0"), "{e}");
    // QA: a name used three times was reported three times.
    let e = Program::compile("foo | foo | foo | bar").err().unwrap();
    assert_eq!(e.lines().count(), 2, "{e}");
    assert!(
        e.contains("`foo/0` at byte 0, near `foo` (and 2 more uses)"),
        "{e}"
    );
    assert!(e.contains("`bar/0` at byte 18"), "{e}");
}

#[test]
fn halt_and_errors_end_the_run_without_exiting() {
    assert_eq!(
        run("1, halt, 2", "null"),
        (vec!["1".into()], RunEnd::Halted(0))
    );
    assert_eq!(run(r#""bye" | halt_error(3)"#, "null").1, RunEnd::Halted(3));
    let (outs, end) = run(r#"1, error("boom"), 2"#, "null");
    assert_eq!(outs, ["1"]);
    assert!(
        matches!(&end, RunEnd::Error(e) if e.contains("boom")),
        "{end:?}"
    );
    assert_eq!(
        run(r#"try error("x") catch ., 2"#, "null"),
        (vec![r#""x""#.into(), "2".into()], RunEnd::Finished)
    );
}

#[test]
fn full_standard_library() {
    let input = r#"{"s":"hello world","n":1.10,"b":123456789012345678901234567890,"a":[3,1,2]}"#;
    let (outs, end) = run(
        r#"(.s | test("w.r")), (.a | sort), (.a | add), (0 | todate), ("hi" | @base64),
           (.n, .b), (.s | sub("o"; "0")), (4 | sqrt), ([.a[] | select(. > 1)] | length),
           (reduce .a[] as $x (0; . + $x)), (.a | group_by(. % 2) | length)"#,
        input,
    );
    assert_eq!(end, RunEnd::Finished);
    assert_eq!(
        outs,
        [
            "true",
            "[1,2,3]",
            "6",
            r#""1970-01-01T00:00:00Z""#,
            r#""aGk=""#,
            "1.10",
            "123456789012345678901234567890",
            r#""hell0 world""#,
            "2.0",
            "2",
            "6",
            "2"
        ]
    );
}

#[test]
fn the_callback_can_stop_a_run() {
    let p = Program::compile("range(10)").unwrap();
    let mut n = 0;
    assert_eq!(
        p.run(Val::Null, |_| {
            n += 1;
            n < 3
        }),
        RunEnd::Stopped
    );
    assert_eq!(n, 3);
}

/// `unwrap_valr` calls `process::exit` on `halt`: it must not appear in the jq code.
#[test]
fn unwrap_valr_is_never_called() {
    for (name, src) in [
        ("engine.rs", include_str!("engine.rs")),
        ("worker.rs", include_str!("worker.rs")),
        ("client.rs", include_str!("client.rs")),
    ] {
        for bad in [
            "unwrap_valr(",
            "unwrap_valr)",
            "unwrap_valr,",
            "use jaq_core::unwrap_valr",
        ] {
            assert!(!src.contains(bad), "{name} uses {bad}");
        }
    }
}

// ---------------- proto ----------------

fn limits() -> Limits {
    Limits {
        memory: super::MEMORY_LIMIT,
        input: super::NODE_LIMIT,
        max_outputs: 10_000,
        preview: 64 << 10,
        depth: 1024,
        threads: 3,
    }
}

fn frames(buf: &[u8]) -> Vec<(u8, usize)> {
    let mut r = buf;
    let mut out = Vec::new();
    while let Some((k, p)) = proto::read_frame(&mut r).unwrap() {
        out.push((k, p.len()));
    }
    out
}

#[test]
fn a_job_with_a_large_snapshot_travels_in_chunks() {
    let add: Vec<u8> = (0..1_300_000u32).map(|i| (i % 251) as u8).collect();
    let mut pieces = Vec::new();
    for i in 0..100_000u64 {
        pieces.push(Piece {
            buf: if i % 2 == 0 { Buf::Orig } else { Buf::Add },
            start: i * 3,
            len: 3,
        });
    }
    let job = Job {
        base: std::path::PathBuf::from("C:/some dir/ü ö.json"),
        offset: 12345,
        mode: Mode::Lines,
        filter: ".a | select(.b == \"é\")".into(),
        pretty: true,
        limits: limits(),
        prefilter: Some(super::mutation::Literal::Str("é".as_bytes().to_vec())),
        sink: Some(proto::Sink {
            path: std::path::PathBuf::from("D:/out/ő.json.tmp"),
            format: proto::SinkFormat::Array(Layout::pretty(b"\t", b"  ", true)),
        }),
        index: None,
        spill: None,
        pieces,
        add,
    };
    for format in [
        proto::SinkFormat::Lines,
        proto::SinkFormat::Array(Layout::compact()),
        proto::SinkFormat::Value(Layout::pretty(b"    ", b"\t\t", false)),
        proto::SinkFormat::Edits(proto::EditsSpec {
            keys: vec!["a".into(), "ő b".into()],
            prefix: b"    ".to_vec(),
            doc_head: b"{\r\n  \"a\"".to_vec(),
        }),
        // Head and tail beyond a frame travel in chunks of their own.
        proto::SinkFormat::Transformed(Box::new(proto::TransformSpec {
            edits: proto::EditsSpec {
                keys: vec!["items".into()],
                prefix: b"  ".to_vec(),
                doc_head: b"{".to_vec(),
            },
            head: vec![b'h'; 1_200_000],
            lead: b"\n  ".to_vec(),
            sep: b",".to_vec(),
            term: Vec::new(),
            close: b"\n".to_vec(),
            tail: vec![b't'; 700_000],
        })),
    ] {
        let mut other = job.clone();
        other.sink = Some(proto::Sink {
            path: "x.tmp".into(),
            format,
        });
        let mut buf = Vec::new();
        proto::write_job(&mut buf, &other).unwrap();
        assert_eq!(proto::read_job(&mut &buf[..]).unwrap(), other);
    }
    let mut number = job.clone();
    number.prefilter = Some(super::mutation::Literal::Int(-2_530_000));
    let mut buf = Vec::new();
    proto::write_job(&mut buf, &number).unwrap();
    assert_eq!(proto::read_job(&mut &buf[..]).unwrap(), number);
    let mut buf = Vec::new();
    proto::write_job(&mut buf, &job).unwrap();
    let f = frames(&buf);
    assert!(
        f.iter().all(|&(_, n)| n < proto::MAX_FRAME),
        "every frame fits"
    );
    assert!(
        f.iter().filter(|&&(k, _)| k == 2).count() >= 4,
        "pieces in several chunks"
    );
    assert!(
        f.iter().filter(|&&(k, _)| k == 3).count() >= 3,
        "add buffer in several chunks"
    );
    assert_eq!(proto::read_job(&mut &buf[..]).unwrap(), job);

    // Cut anywhere: an error, never a partial job.
    for cut in [0, 10, buf.len() / 2, buf.len() - 1] {
        assert!(proto::read_job(&mut &buf[..cut]).is_err(), "cut at {cut}");
    }
}

#[test]
fn a_bad_snapshot_is_rejected() {
    let job = |pieces: Vec<Piece>, add: Vec<u8>| Job {
        base: "x.json".into(),
        offset: 0,
        mode: Mode::Single,
        filter: ".".into(),
        pretty: false,
        limits: limits(),
        prefilter: None,
        sink: None,
        index: None,
        spill: None,
        pieces,
        add,
    };
    let mut buf = Vec::new();
    proto::write_job(
        &mut buf,
        &job(
            vec![Piece {
                buf: Buf::Add,
                start: 5,
                len: 10,
            }],
            vec![0; 12],
        ),
    )
    .unwrap();
    assert!(
        proto::read_job(&mut &buf[..]).is_err(),
        "add piece out of range"
    );
    // A frame longer than the maximum.
    let mut big = ((proto::MAX_FRAME + 1) as u32).to_le_bytes().to_vec();
    big.push(1);
    assert!(proto::read_frame(&mut &big[..]).is_err());
}

#[test]
fn messages_round_trip() {
    let msgs = [
        Msg::Compiled { micros: 1234 },
        Msg::CompileError("undefined filter `env/0`".into()),
        Msg::Progress(Progress {
            bytes: 1,
            records: 2,
            outputs: 3,
            errors: 4,
            skipped: 6,
            rss: 5,
            prefilter_off: true,
        }),
        Msg::Output(Output {
            offset: 99,
            ordinal: 7,
            truncated: true,
            text: "{\"á\":1}".into(),
        }),
        Msg::RecordError {
            offset: 3,
            msg: "bad".into(),
        },
        Msg::Done {
            halt: Some(-1),
            error: None,
        },
        Msg::Done {
            halt: None,
            error: Some("x".into()),
        },
    ];
    let mut buf = Vec::new();
    for m in &msgs {
        proto::write_msg(&mut buf, m).unwrap();
    }
    let mut r = &buf[..];
    for m in &msgs {
        let (k, p) = proto::read_frame(&mut r).unwrap().unwrap();
        assert_eq!(&proto::decode_msg(k, &p).unwrap(), m);
    }
    assert!(proto::read_frame(&mut r).unwrap().is_none());
}
