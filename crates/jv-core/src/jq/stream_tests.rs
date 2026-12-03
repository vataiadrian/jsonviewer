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
        prop_assert_eq!(n, 1, "the filter matches {}", record);
        let pf = Prefilter::new(lit.as_bytes()).unwrap();
        prop_assert!(pf.may_match(record.as_bytes(), &mut Vec::new()), "{} on {}", filter, record);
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
