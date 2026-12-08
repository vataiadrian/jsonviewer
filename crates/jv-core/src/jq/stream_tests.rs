//! Prefilter and splitter of the stream modes.

use super::engine::Program;
use super::prefilter::{self, Prefilter};
use super::split::{Kind, Sink, Splitter};
use super::val;
use proptest::prelude::*;

/// Text with `~` standing for a backslash (keeps escapes readable and intact in source).
fn bs(s: &str) -> String {
    s.replace('~', "\\")
}

// ---------------- prefilter: derive ----------------

#[test]
fn the_literal_is_derived_only_from_select_equals() {
    let yes: &[(&str, &str)] = &[
        (r#"select(.level == "error")"#, "error"),
        (" select( .a.b == \"x y\" ) | .msg", "x y"),
        (r#"select("v" == .k)"#, "v"),
        (r#"select(.["a b"] == "x")"#, "x"),
        (r#"select(."a" == "x")|{a}"#, "x"),
        (r#"select(.tags[0] == "api")"#, "api"),
        (r#"select(.a == "x" and .b == "longer")"#, "longer"),
        (
            "select(.k == \"a~\"b~u00e9~ud83d~ude00~/~t\")",
            "a\"b\u{e9}\u{1F600}/\t",
        ),
        ("select(.k==\"x\")\n| .a", "x"),
    ];
    for (f, want) in yes {
        let f = bs(f);
        assert_eq!(prefilter::derive(&f), Some(want.as_bytes().to_vec()), "{f}");
    }
    let no = [
        r#"select(.k == "x" or .b == "y")"#,
        r#"select(.k != "x")"#,
        r#"select(.k == "x"), .a"#,
        r#"select(.k == "x") // 1"#,
        r#"select(.k == "x") |= 1"#,
        r#"select(.k == "x") as $r | $r"#,
        r#"select(.k == "x")?"#,
        r#".[] | select(.k == "x")"#,
        r#"select(.k == 1)"#,
        "select(.k == \"x~(.y)\")",
        r#"select(.k == "")"#,
        r#"select(.k | test("x"))"#,
        r#"select((.a + .b) == "xy")"#,
        r#"select(.k | ascii_downcase == "x")"#,
        r#"def f: 1; select(.k == "x")"#,
        r#"selectx(.k == "x")"#,
        r#"select(.k == "x" and .b)"#,
        "select(.k == \"~ud800\")",
        r#"select(.k == "x") # comment"#,
    ];
    for f in no {
        let f = bs(f);
        assert_eq!(prefilter::derive(&f), None, "{f}");
    }
}

// ---------------- prefilter: matching ----------------

fn may(pattern: &str, record: &str) -> bool {
    let pf = Prefilter::new(pattern.as_bytes()).unwrap();
    pf.may_match(bs(record).as_bytes(), &mut Vec::new())
}

#[test]
fn escaped_keys_and_values_pass_the_prefilter() {
    // Escaped value, escaped key, both; surrogate pair; uppercase hex; `\/`; `\"`.
    assert!(may("val", r#"{"k":"~u0076~u0061l"}"#));
    assert!(may("val", r#"{"~u006b":"val"}"#));
    assert!(may("vAl", r#"{"~u006B":"v~u0041l"}"#));
    assert!(may("\u{1F600}!", r#"{"k":"~ud83d~ude00!"}"#));
    assert!(may("a/b", r#"{"k":"a~/b"}"#));
    assert!(may("say \"hi\"", r#"{"k":"say ~"hi~""}"#));
    assert!(may("tab\there", r#"{"k":"tab~there"}"#));
    // Lone surrogates decode to U+FFFD, as in the parser.
    assert!(may("\u{FFFD}x", r#"{"k":"~ud800x"}"#));
    assert!(!may("\u{FFFD}\u{FFFD}", r#"{"k":"~ud800~u0041"}"#));
    assert!(may("\u{FFFD}A", r#"{"k":"~ud800~u0041"}"#));
    // An escape the decoder does not know: the record runs (the parser reports it).
    assert!(may("zzz", r#"{"k":"~x"}"#));
    // Records that cannot match are skipped, with or without escapes.
    assert!(!may("zzz", r#"{"k":"abc"}"#));
    assert!(!may("zzz", r#"{"k":"a~nb~u00e9"}"#));
    assert!(!may("a\"b", r#"{"k":"a~~"}"#));
}

fn may_num(n: i64, record: &str) -> bool {
    Prefilter::number(n).may_match(record.as_bytes(), &mut Vec::new())
}

#[test]
fn number_prefilter_lets_every_spelling_through() {
    for r in [
        r#"{"id":2530000}"#,
        r#"{"id":2.53e6}"#,
        r#"{"id":253E+4}"#,
        r#"{"id":2530000.0}"#,
        r#"{"id":25300000e-1}"#,
        r#"{"x":"a","id":2530000,"y":1}"#,
    ] {
        assert!(may_num(2_530_000, r), "{r}");
    }
    assert!(may_num(-5, r#"{"id":-5}"#));
    assert!(may_num(-5, r#"{"id":-5.0}"#));
    assert!(may_num(0, r#"{"id":-0}"#));
    assert!(may_num(0, r#"{"id":0E0}"#));
    assert!(may_num(2_530_000, r#"{"id":0.253E+7}"#));
    assert!(may_num(2_530_000, r#"{"id":2530000.00000000000000001}"#));
    assert!(may_num(0, r#"{"id":253e-400}"#));
    // Digits inside a longer number are not the integer.
    assert!(!may_num(7, r#"{"id":17,"n":[70,-7,7000]}"#));
    assert!(may_num(7, r#"{"id":[1,7]}"#));
    assert!(may_num(-7, r#"{"id":-7}"#));
    // Small numbers: only a token equal to 7 as an `f64` lets the record through.
    for r in [
        r#"{"id":7}"#,
        r#"{"id":7.0}"#,
        r#"{"id":0.7e1}"#,
        r#"{"id":7e0}"#,
        r#"{"id":70E-1}"#,
    ] {
        assert!(may_num(7, r), "{r}");
    }
    for r in [
        r#"{"id":1,"v":47.0007}"#,
        r#"{"id":1,"v":7.7}"#,
        r#"{"id":1,"v":0.7}"#,
        r#"{"id":1,"v":70.0}"#,
        r#"{"id":1,"v":-7.0}"#,
    ] {
        assert!(!may_num(7, r), "{r}");
    }
    // Non-integer tokens with other digits or the other sign: skipped.
    assert!(!may_num(
        2_530_000,
        r#"{"id":1,"score":893.17,"geo":[46.0000,17.25]}"#
    ));
    assert!(!may_num(2_530_000, r#"{"id":-2.53e6}"#));
    assert!(!may_num(-5, r#"{"id":5.0}"#));
    assert!(!may_num(25_300, r#"{"id":1,"score":12650.0}"#));
    // Only integer tokens without the digits: skipped.
    assert!(!may_num(2_530_000, r#"{"id":2530001,"n":[1,2,-3]}"#));
    assert!(!may_num(7, r#"{"id":12,"s":"e5 . x"}"#));
    // A string that looks like an exponent with the digits only costs a parse.
    assert!(may_num(100_000, r#"{"id":12,"s":"1e5"}"#));
    assert!(!may_num(7, r#"{"id":12,"s":"1e5"}"#));
    // The literal of a stream query: numbers as well as strings, the string first.
    use super::mutation::{Literal, stream_literal};
    assert_eq!(
        stream_literal("select(.id == 2.53e6) | .name"),
        Some(Literal::Int(2_530_000))
    );
    assert_eq!(
        stream_literal(r#"select(.id == 5 and .k == "x")"#),
        Some(Literal::Str(b"x".to_vec()))
    );
    assert_eq!(stream_literal("select(.id == 2.5)"), None);
    assert_eq!(stream_literal(".a | select(.id == 5)"), None);
}

#[test]
fn the_gate_switches_off_a_prefilter_that_lets_most_through() {
    use super::stream::Gate;
    use std::sync::atomic::{AtomicBool, Ordering};
    // Half pass: stays on (more than half is needed).
    let (g, off) = (Gate::new(1000), AtomicBool::new(false));
    for i in 0..200 {
        g.note(10, i % 2 == 0, &off);
    }
    assert!(!off.load(Ordering::Relaxed));
    // 3 of 4 pass: off once the probe is full, not before.
    let (g, off) = (Gate::new(1000), AtomicBool::new(false));
    for i in 0..99 {
        g.note(10, i % 4 != 0, &off);
    }
    assert!(!off.load(Ordering::Relaxed));
    g.note(10, true, &off);
    assert!(off.load(Ordering::Relaxed));
    // Rare matches: never off, also past the probe.
    let (g, off) = (Gate::new(1000), AtomicBool::new(false));
    for i in 0..500 {
        g.note(10, i % 50 == 0, &off);
    }
    assert!(!off.load(Ordering::Relaxed));
}

/// `n` written as JSON number text in one of several equal spellings.
fn spell(n: i64, how: u8) -> String {
    let (sign, digits) = if n < 0 {
        ("-", (-n).to_string())
    } else {
        ("", n.to_string())
    };
    let (head, tail) = digits.split_at(1);
    let exp = tail.len();
    let mantissa = if tail.is_empty() {
        head.to_owned()
    } else {
        format!("{head}.{tail}")
    };
    match how % 7 {
        0 => n.to_string(),
        1 => format!("{n}.0"),
        2 => format!("{sign}{mantissa}e{exp}"),
        3 => format!("{sign}{mantissa}E+{exp}"),
        4 => format!("{}e-1", n * 10),
        5 if n == 0 => "-0".into(),
        5 => format!("{n}.000"),
        _ => format!("{sign}{digits}e0"),
    }
}

/// JSON string text for `s`, every character written raw or escaped as `how` says.
fn encode(s: &str, how: &[u8]) -> String {
    let mut out = String::from("\"");
    for (i, c) in s.chars().enumerate() {
        let mode = how.get(i % how.len().max(1)).copied().unwrap_or(0) % 3;
        let must = c == '"' || c == '\\' || (c as u32) < 0x20;
        match (mode, must) {
            (0, false) => out.push(c),
            (1, _) if matches!(c, '"' | '\\' | '/' | '\n' | '\t') => {
                out.push('\\');
                out.push(match c {
                    '\n' => 'n',
                    '\t' => 't',
                    c => c,
                });
            }
            _ => {
                let mut b = [0u16; 2];
                for u in c.encode_utf16(&mut b) {
                    if mode == 2 {
                        out.push_str(&format!("\\u{u:04X}"));
                    } else {
                        out.push_str(&format!("\\u{u:04x}"));
                    }
                }
            }
        }
    }
    out.push('"');
    out
}

fn chars() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop_oneof![
            Just('"'),
            Just('\\'),
            Just('/'),
            Just('\n'),
            Just('\t'),
            Just('a'),
            Just('k'),
            Just('\u{e9}'),
            Just('\u{1F600}'),
            Just('\u{1}'),
            any::<char>(),
        ],
        1..12,
    )
    .prop_map(|v| v.into_iter().collect())
}

/// Duplicate keys: jq keeps the last one, the prefilter scans every value. A literal that
/// only an earlier duplicate holds gives no match (nothing to drop); one that the last
/// duplicate holds, escaped or not, passes the prefilter.
#[test]
fn duplicate_keys_follow_jq_and_never_lose_a_match() {
    let hits = |filter: &str, record: &[u8]| {
        let p = Program::compile(filter).unwrap();
        let mut n = 0;
        p.run(val::parse(record, 64).unwrap(), |_| {
            n += 1;
            true
        });
        n
    };
    let quote = Prefilter::new(b"\"").unwrap();
    // The shrunk proptest case: `.z` is the array, jq outputs nothing.
    let shadowed = bs(r#"{"n":"~"","z":"~"","z":[1,"~""]}"#);
    assert_eq!(
        hits(&bs(r#"select(.["z"] == "~"")"#), shadowed.as_bytes()),
        0
    );
    assert!(quote.may_match(shadowed.as_bytes(), &mut Vec::new()));
    // The last duplicate holds the literal, as a short or a `u` escape: both match.
    for last in [r#""~"""#, r#""~u0022""#] {
        let record = bs(&format!(r#"{{"z":[1],"z":{last}}}"#));
        assert_eq!(
            hits(&bs(r#"select(.z == "~"")"#), record.as_bytes()),
            1,
            "{record}"
        );
        assert!(
            quote.may_match(record.as_bytes(), &mut Vec::new()),
            "{record}"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    /// The prefilter is a necessary condition: whenever `select(.KEY == "LIT")` outputs the
    /// record — however its key and value are escaped — the derived prefilter lets it through.
    #[test]
    fn the_prefilter_never_drops_a_match(
        lit in chars(),
        key in chars(),
        how_v in prop::collection::vec(any::<u8>(), 1..8),
        how_k in prop::collection::vec(any::<u8>(), 1..8),
        noise in chars(),
    ) {
        let record = format!(
            "{{\"n\":{},{}:{},\"z\":[1,{}]}}",
            encode(&noise, &[0]),
            encode(&key, &how_k),
            encode(&lit, &how_v),
            encode(&noise, &how_v)
        );
        // The filter's literals in jq syntax (a JSON string is a jq string literal).
        let filter = format!(
            "select(.[{}] == {})",
            serde_json::to_string(&key).unwrap(),
            serde_json::to_string(&lit).unwrap()
        );
        let derived = prefilter::derive(&filter);
        prop_assert_eq!(derived.as_deref(), Some(lit.as_bytes()), "derive {}", filter);
        let p = Program::compile(&filter).unwrap();
        let mut n = 0;
        p.run(val::parse(record.as_bytes(), 64).unwrap(), |_| { n += 1; true });
        // A key of "z" is overridden by the trailing `"z":[1,…]`: jq keeps the last duplicate,
        // so the record does not match and there is nothing the prefilter could drop.
        prop_assert_eq!(n, usize::from(key != "z"), "the filter on {}", record);
        let pf = Prefilter::new(lit.as_bytes()).unwrap();
        if n > 0 {
            prop_assert!(pf.may_match(record.as_bytes(), &mut Vec::new()), "{} on {}", filter, record);
        }
    }

    /// The number prefilter is a necessary condition: whenever jaq's `select(.id == N)` keeps a
    /// record — `id` spelled as an integer, a fraction or an exponent — it lets it through.
    #[test]
    fn the_number_prefilter_never_drops_a_match(
        n in prop_oneof![
            -3i64..30,
            -(1i64 << 53) + 1..(1i64 << 53),
            Just(2_530_000i64),
            Just((1i64 << 53) - 1),
        ],
        how in any::<u8>(),
        lit_how in any::<u8>(),
        other in any::<i32>(),
        noise in prop::sample::select(vec![
            "1", "-2", "0", "17", "\"e\"", "[3,4]", "893.17", "-0.5e3", "4.6E1", "47.0007", "7.7",
            "0.7", "70.0", "\"v1.2.3\"",
        ]),
    ) {
        let id = if other % 3 == 0 { other.to_string() } else { spell(n, how) };
        let record = format!("{{\"a\":{noise},\"id\":{id},\"b\":[{noise}]}}");
        let filter = format!("select(.id == {})", spell(n, lit_how));
        let lit = super::mutation::stream_literal(&filter);
        prop_assert_eq!(&lit, &Some(super::mutation::Literal::Int(n)), "{}", filter);
        let p = Program::compile(&filter).unwrap();
        let mut hits = 0;
        p.run(val::parse(record.as_bytes(), 64).unwrap(), |_| { hits += 1; true });
        if hits > 0 {
            prop_assert!(Prefilter::number(n).may_match(record.as_bytes(), &mut Vec::new()),
                "{} on {}", filter, record);
        }
        if other % 3 != 0 {
            prop_assert_eq!(hits, 1, "jaq keeps {} for {}", record, filter);
        }
    }

    /// On a record with one number token (up to 15 significant digits), the number prefilter
    /// is exact: it lets the record through when, and only when, jaq's `select(.v == N)` keeps
    /// it — `7`, `7.0`, `0.7e1` pass for 7; `47.0007`, `7.7`, `0.7`, `17` do not.
    #[test]
    fn the_number_prefilter_is_exact_on_one_token(
        n in prop_oneof![-20i64..20, Just(7i64), Just(2_530_000i64)],
        how in any::<u8>(),
        kind in 0u8..3,
        neg in any::<bool>(),
        int in prop_oneof![0u32..30, 0u32..3_000_000],
        frac in "[0-9]{1,4}",
        exp in -3i32..4,
    ) {
        let sign = if neg { "-" } else { "" };
        let token = match kind {
            0 => spell(n, how),
            1 => format!("{sign}{int}.{frac}"),
            _ => format!("{sign}{int}.{frac}e{exp}"),
        };
        let record = format!("{{\"v\":{token}}}");
        let p = Program::compile(&format!("select(.v == {n})")).unwrap();
        let mut hits = 0;
        p.run(val::parse(record.as_bytes(), 64).unwrap(), |_| { hits += 1; true });
        prop_assert_eq!(
            Prefilter::number(n).may_match(record.as_bytes(), &mut Vec::new()),
            hits > 0,
            "{} for {}", record, n
        );
    }

    /// Escape decoding equals the parser's on any encoding of a string.
    #[test]
    fn unescaping_matches_the_parser(s in chars(), how in prop::collection::vec(any::<u8>(), 1..8)) {
        let text = encode(&s, &how);
        let mut out = Vec::new();
        prop_assert!(prefilter::unescape_into(text.as_bytes(), &mut out));
        let want = format!("\"{s}\"");
        prop_assert_eq!(out, want.as_bytes());
        prop_assert!(val::parse(text.as_bytes(), 4).is_ok());
    }
}

// ---------------- split ----------------

#[derive(Default)]
struct Collect {
    recs: Vec<(u64, Vec<u8>)>,
    open: bool,
}

impl Sink for Collect {
    fn start(&mut self, offset: u64) {
        assert!(!self.open);
        self.open = true;
        self.recs.push((offset, Vec::new()));
    }
    fn bytes(&mut self, b: &[u8]) {
        assert!(self.open);
        if let Some(r) = self.recs.last_mut() {
            r.1.extend_from_slice(b);
        }
    }
    fn end(&mut self) {
        assert!(self.open);
        self.open = false;
    }
}

/// Splits `text` (at logical offset 100) fed in chunks of `chunk` bytes.
fn split(kind: Kind, text: &[u8], chunk: usize) -> Result<Vec<(u64, String)>, String> {
    let mut sp = Splitter::new(kind);
    let mut c = Collect::default();
    let mut pos = 100u64;
    for part in text.chunks(chunk.max(1)) {
        sp.feed(part, pos, &mut c)?;
        pos += part.len() as u64;
    }
    sp.finish(&mut c)?;
    assert!(!c.open);
    Ok(c.recs
        .into_iter()
        .map(|(o, b)| (o, String::from_utf8(b).unwrap()))
        .collect())
}

fn every_chunking(kind: Kind, text: &str) -> Result<Vec<(u64, String)>, String> {
    let whole = split(kind, text.as_bytes(), text.len());
    for chunk in 1..text.len() {
        assert_eq!(split(kind, text.as_bytes(), chunk), whole, "chunk {chunk}");
    }
    whole
}

#[test]
fn lines_split_on_newlines_and_skip_blank_ones() {
    let text = "{\"a\":1}\r\n\n  {\"a\":2}\n\t\n{\"a\":3}";
    let r = every_chunking(Kind::Lines, text).unwrap();
    let at = |s: &str| 100 + text.find(s).unwrap() as u64;
    assert_eq!(
        r,
        [
            (100, "{\"a\":1}\r".to_owned()),
            (at("{\"a\":2}"), "{\"a\":2}".to_owned()),
            (at("{\"a\":3}"), "{\"a\":3}".to_owned()),
        ]
    );
    assert_eq!(
        every_chunking(Kind::Lines, "\n \n").unwrap(),
        Vec::<(u64, String)>::new()
    );
}

#[test]
fn array_elements_split_at_their_own_level() {
    let text = bs(r#" [ {"a":"x,]}~"y~~","b":[1,{"c":[]}]}, [1,[2]] ,"s~"]," , 3 ,{} ,"" ] "#);
    let r = every_chunking(Kind::Elements, &text).unwrap();
    let texts: Vec<&str> = r.iter().map(|(_, s)| s.trim_end()).collect();
    let want = [
        bs(r#"{"a":"x,]}~"y~~","b":[1,{"c":[]}]}"#),
        "[1,[2]]".to_owned(),
        bs(r#""s~"],""#),
        "3".to_owned(),
        "{}".to_owned(),
        r#""""#.to_owned(),
    ];
    assert_eq!(texts, want);
    for ((off, s), w) in r.iter().zip(&want) {
        assert_eq!(&text[(off - 100) as usize..][..w.len()], w.as_str());
        assert!(val::parse(s.as_bytes(), 64).is_ok(), "{s}");
    }
    assert_eq!(
        every_chunking(Kind::Elements, " [ ] ").unwrap(),
        Vec::<(u64, String)>::new()
    );
    assert_eq!(
        every_chunking(Kind::Elements, "[[]]").unwrap(),
        [(101, "[]".to_owned())]
    );
}

#[test]
fn a_range_that_is_not_a_closed_array_is_an_error() {
    assert!(split(Kind::Elements, b"{\"a\":1}", 3).is_err());
    assert!(split(Kind::Elements, b"[1,2", 3).is_err());
    assert!(split(Kind::Elements, b"[\"]\"", 2).is_err());
    assert!(split(Kind::Elements, b"  ", 1).is_err());
}
