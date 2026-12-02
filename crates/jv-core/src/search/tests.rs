use super::*;
use proptest::prelude::*;

fn query(text: &str, ci: bool, scope: Scope) -> SearchQuery {
    SearchQuery {
        text: text.into(),
        case_insensitive: ci,
        scope,
    }
}

fn pair(value: &str) -> Scope {
    Scope::Pair {
        value: value.into(),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_q(
    data: &[u8],
    q: &SearchQuery,
    block: usize,
    sub: usize,
    history: usize,
    max_hits: usize,
) -> (Vec<u64>, u64) {
    let mut hits = Vec::new();
    let mut done_total = None;
    let total = search_impl(
        data,
        q,
        max_hits,
        block,
        sub,
        history,
        &AtomicBool::new(false),
        |e| match e {
            SearchEvent::Hits(h) => hits.extend(h),
            SearchEvent::Done { total, .. } => done_total = Some(total),
            _ => {}
        },
    )
    .unwrap();
    assert_eq!(done_total, Some(total));
    assert!(hits.windows(2).all(|w| w[0] < w[1]), "hits ascending");
    (hits, total)
}

fn run(
    data: &[u8],
    text: &str,
    ci: bool,
    block: usize,
    sub: usize,
    max_hits: usize,
) -> (Vec<u64>, u64) {
    run_q(
        data,
        &query(text, ci, Scope::All),
        block,
        sub,
        HISTORY,
        max_hits,
    )
}

/// Hits with the production block geometry.
fn find(data: &str, text: &str, scope: Scope) -> Vec<u64> {
    run_q(
        data.as_bytes(),
        &query(text, false, scope),
        BLOCK,
        SUB,
        HISTORY,
        usize::MAX,
    )
    .0
}

fn naive(data: &[u8], pats: &[Vec<u8>]) -> Vec<u64> {
    let ac = AhoCorasick::builder().build(pats).unwrap();
    let mut v: Vec<u64> = ac
        .find_overlapping_iter(data)
        .map(|m| m.start() as u64)
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

fn at(data: &str, needle: &str, nth: usize) -> u64 {
    data.match_indices(needle).nth(nth).unwrap().0 as u64
}

#[test]
fn finds_across_block_and_sub_boundaries() {
    let data = b"xxxxneedlexxneedleneedlexxxxxxxxxxneedle".to_vec();
    for block in 1..20 {
        for sub in 1..8 {
            let (hits, total) = run(&data, "needle", false, block, sub, 100);
            assert_eq!(hits, vec![4, 12, 18, 34], "block={block} sub={sub}");
            assert_eq!(total, 4);
        }
    }
}

#[test]
fn escaped_variants_and_case() {
    let data = "{\"név\":\"Árvíz \\\"q\\\" \\u00e1rv\\u00edz\"}".as_bytes();
    // raw UTF-8 key
    assert_eq!(run(data, "név", false, 7, 3, 10).0.len(), 1);
    // the needle contains a quote → it appears as \" in the file
    assert_eq!(run(data, "\"q\"", false, 7, 3, 10).0.len(), 1);
    // accented needle → also found in á form
    assert_eq!(run(data, "árvíz", false, 7, 3, 10).0.len(), 1);
    // ASCII case-insensitive
    assert_eq!(run(b"Email EMAIL email", "email", true, 4, 2, 10).1, 3);
}

#[test]
fn max_hits_caps_stored_but_counts_all() {
    let data = "ab".repeat(1000);
    let (hits, total) = run(data.as_bytes(), "ab", false, 64, 16, 10);
    assert_eq!(hits.len(), 10);
    assert_eq!(total, 1000);
}

#[test]
fn cancel_is_honoured() {
    let q = query("x", false, Scope::All);
    let r = search_reader_with(&b"xxxx"[..], &q, 10, 2, 1, &AtomicBool::new(true), |_| {});
    assert!(matches!(r, Err(CoreError::Cancelled)));
}

#[test]
fn key_and_value_of_the_same_word() {
    let d = r#"{"email": "email@test.hu", "note": "email", "n": 5}"#;
    let key = at(d, "email", 0);
    let v1 = at(d, "email", 1);
    let v2 = at(d, "email", 2);
    assert_eq!(find(d, "email", Scope::All), vec![key, v1, v2]);
    assert_eq!(find(d, "email", Scope::Keys), vec![key]);
    assert_eq!(find(d, "email", Scope::Values), vec![v1, v2]);
    // Structure never matches a scoped search.
    assert_eq!(find(d, "\"email\":", Scope::Keys), Vec::<u64>::new());
    assert_eq!(find(d, "\"email\":", Scope::All), vec![key - 1]);
    // Numbers and literals are values.
    assert_eq!(find(d, "5", Scope::Values), vec![at(d, "5", 0)]);
    assert_eq!(
        find(d, "n", Scope::Keys),
        vec![at(d, "note", 0), at(d, "\"n\"", 0) + 1]
    );
}

#[test]
fn value_after_more_key_hits_than_the_cap() {
    let mut d = String::from("{\"items\": [");
    for _ in 0..15_000 {
        d.push_str("{\"id\": 1}, ");
    }
    d.push_str("{\"note\": \"id\"}]}");
    let target = d.rfind("\"id\"").unwrap() as u64 + 1;
    for (block, sub) in [(BLOCK, SUB), (4096, 512), (1000, 77)] {
        let (hits, total) = run_q(
            d.as_bytes(),
            &query("id", false, Scope::Values),
            block,
            sub,
            HISTORY,
            10_000,
        );
        assert_eq!((hits, total), (vec![target], 1), "block {block}");
        let (hits, total) = run_q(
            d.as_bytes(),
            &query("id", false, Scope::Keys),
            block,
            sub,
            300,
            10_000,
        );
        assert_eq!((hits.len(), total), (10_000, 15_000), "block {block}");
    }
}

#[test]
fn strings_longer_than_a_block() {
    let long = "ab".repeat(5_000);
    let d = format!("{{\"{long}\": \"x{long}\", \"k\": [\"{long}\"]}}");
    let keys = run_q(
        d.as_bytes(),
        &query("ab", false, Scope::Keys),
        700,
        64,
        100,
        usize::MAX,
    );
    let values = run_q(
        d.as_bytes(),
        &query("ab", false, Scope::Values),
        700,
        64,
        100,
        usize::MAX,
    );
    assert_eq!(keys.1, 5_000);
    assert_eq!(values.1, 10_000);
    let key_end = d.find("\":").unwrap() as u64;
    assert!(keys.0.iter().all(|&h| h < key_end));
    assert!(values.0.iter().all(|&h| h > key_end));
    // Pair: an array is not a scalar member value.
    let p = run_q(
        d.as_bytes(),
        &query("k", false, pair("ba")),
        700,
        64,
        100,
        usize::MAX,
    );
    assert_eq!(p, (vec![], 0));
    let d2 = format!("{{\"k\": \"x{long}\", \"k\": \"{long}\"}}");
    let p = run_q(
        d2.as_bytes(),
        &query("k", false, pair("ab")),
        700,
        64,
        100,
        usize::MAX,
    );
    // The values cross many blocks; one hit per member, at its first occurrence.
    let second = d2.rfind(": \"").unwrap() as u64 + 3;
    assert_eq!(p, (vec![8, second], 2));
}

#[test]
fn pair_in_nested_objects_arrays_and_ndjson() {
    let d = r#"{"a": {"status": "error", "x": {"status": "ok"}}, "list": [{"status": "fatal error"}, {"state": "error"}], "status": ["error"]}"#;
    let q = |v: &str| find(d, "status", pair(v));
    assert_eq!(
        q("error"),
        vec![at(d, "error", 0), at(d, "error", 1)],
        "nested object + object in an array; not the array value"
    );
    assert_eq!(q("ok"), vec![at(d, "ok", 0)]);
    // Empty value: every member with exactly this key (the hit is the key).
    assert_eq!(
        q(""),
        vec![
            at(d, "status", 0),
            at(d, "status", 1),
            at(d, "status", 2),
            at(d, "status", 3)
        ]
    );
    assert_eq!(find(d, "stat", pair("")), Vec::<u64>::new());
    // Case-insensitive on both halves.
    let ci = run_q(
        d.as_bytes(),
        &query("STATUS", true, pair("ERROR")),
        BLOCK,
        SUB,
        HISTORY,
        100,
    );
    assert_eq!(ci.1, 2);

    let nd = "{\"level\": \"error\", \"msg\": \"disk error\"}\n{\"level\": \"info\", \"msg\": \"error count 0\"}\n{\"level\": 3}\n";
    assert_eq!(find(nd, "level", pair("error")), vec![at(nd, "error", 0)]);
    assert_eq!(
        find(nd, "msg", pair("error")),
        vec![at(nd, "error", 1), at(nd, "error", 2)]
    );
    assert_eq!(find(nd, "level", pair("3")), vec![at(nd, "3", 0)]);
}

#[test]
fn pair_with_escapes() {
    let u = |hex: &str| format!("{}u{hex}", '\\');
    let d = &format!(
        r#"{{"q\"k": "say \"hi\"", "név": "{}rt{}k", "x": "név"}}"#,
        u("00e9"),
        u("00e9")
    );
    assert_eq!(find(d, "q\"k", pair("\"hi\"")), vec![at(d, "\\\"hi", 0)]);
    assert_eq!(find(d, "név", pair("érték")), vec![at(d, &u("00e9rt"), 0)]);
    // Values scope finds the accented word in its escaped form, keys scope does not.
    assert_eq!(find(d, "név", Scope::Values), vec![at(d, "név", 1)]);
    assert_eq!(find(d, "név", Scope::Keys), vec![at(d, "név", 0)]);
    // An escaped quote inside a value does not close the string.
    assert_eq!(
        find(d, "hi", Scope::Values),
        vec![at(d, "hi", 0)],
        "the hit is inside the value string"
    );
}

// ---- Oracle: a straightforward recursive JSON tokenizer -------------------------------------

#[derive(Debug)]
enum Tok {
    Str {
        open: usize,
        close: usize,
        key: bool,
        member: Option<Vec<u8>>,
    },
    Scalar {
        start: usize,
        end: usize,
        member: Option<Vec<u8>>,
    },
}

fn skip_ws(b: &[u8], i: &mut usize) {
    while *i < b.len() && is_ws(b[*i]) {
        *i += 1;
    }
}

fn string(b: &[u8], i: &mut usize) -> (usize, usize) {
    let open = *i;
    *i += 1;
    loop {
        match b[*i] {
            b'\\' => *i += 2,
            b'"' => {
                *i += 1;
                return (open, *i - 1);
            }
            _ => *i += 1,
        }
    }
}

fn value(b: &[u8], i: &mut usize, member: Option<Vec<u8>>, out: &mut Vec<Tok>) {
    skip_ws(b, i);
    match b[*i] {
        b'{' => {
            *i += 1;
            loop {
                skip_ws(b, i);
                if b[*i] == b'}' {
                    *i += 1;
                    return;
                }
                if b[*i] == b',' {
                    *i += 1;
                    skip_ws(b, i);
                }
                let (open, close) = string(b, i);
                out.push(Tok::Str {
                    open,
                    close,
                    key: true,
                    member: None,
                });
                skip_ws(b, i);
                assert_eq!(b[*i], b':');
                *i += 1;
                value(b, i, Some(b[open + 1..close].to_vec()), out);
            }
        }
        b'[' => {
            *i += 1;
            loop {
                skip_ws(b, i);
                if b[*i] == b']' {
                    *i += 1;
                    return;
                }
                if b[*i] == b',' {
                    *i += 1;
                }
                value(b, i, None, out);
            }
        }
        b'"' => {
            let (open, close) = string(b, i);
            out.push(Tok::Str {
                open,
                close,
                key: false,
                member,
            });
        }
        _ => {
            let start = *i;
            while *i < b.len() && is_scalar(b[*i]) {
                *i += 1;
            }
            assert!(*i > start, "unexpected byte at {start}");
            out.push(Tok::Scalar {
                start,
                end: *i,
                member,
            });
        }
    }
}

fn tokens(b: &[u8]) -> Vec<Tok> {
    let mut out = Vec::new();
    let mut i = 0;
    loop {
        skip_ws(b, &mut i);
        if i >= b.len() {
            return out;
        }
        value(b, &mut i, None, &mut out);
    }
}

fn eq(ci: bool, a: &[u8], b: &[u8]) -> bool {
    if ci {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// The expected hits of a scoped query, from the tokenizer.
pub(crate) fn expected(data: &[u8], q: &SearchQuery) -> Vec<u64> {
    let pats = patterns_for(q.hit_text());
    if pats.is_empty() {
        return Vec::new();
    }
    let ac = AhoCorasick::builder()
        .ascii_case_insensitive(q.case_insensitive)
        .build(&pats)
        .unwrap();
    let occ: Vec<(usize, usize)> = ac
        .find_overlapping_iter(data)
        .map(|m| (m.start(), m.end()))
        .collect();
    let toks = tokens(data);
    let within = |s: usize, e: usize, t: &Tok| match t {
        Tok::Str { open, close, .. } => *open < s && e <= *close,
        Tok::Scalar { start, end, .. } => *start <= s && e <= *end,
    };
    let is_value = |t: &Tok| !matches!(t, Tok::Str { key: true, .. });
    let mut out: Vec<u64> = match &q.scope {
        Scope::All => occ.iter().map(|o| o.0 as u64).collect(),
        Scope::Keys => occ
            .iter()
            .filter(|&&(s, e)| {
                toks.iter()
                    .any(|t| matches!(t, Tok::Str { key: true, .. }) && within(s, e, t))
            })
            .map(|o| o.0 as u64)
            .collect(),
        Scope::Pair { value } if !value.is_empty() && !q.text.is_empty() => {
            let forms = patterns_for(&q.text);
            toks.iter()
                .filter(|t| {
                    let m = match t {
                        Tok::Str {
                            member, key: false, ..
                        }
                        | Tok::Scalar { member, .. } => member,
                        Tok::Str { .. } => &None,
                    };
                    m.as_ref()
                        .is_some_and(|k| forms.iter().any(|f| eq(q.case_insensitive, f, k)))
                })
                .filter_map(|t| {
                    occ.iter()
                        .filter(|&&(s, e)| within(s, e, t))
                        .map(|o| o.0 as u64)
                        .min()
                })
                .collect()
        }
        Scope::Pair { value } if value.is_empty() => {
            let forms = patterns_for(&q.text);
            toks.iter()
                .filter_map(|t| match t {
                    Tok::Str {
                        open,
                        close,
                        key: true,
                        ..
                    } if forms
                        .iter()
                        .any(|f| eq(q.case_insensitive, f, &data[open + 1..*close])) =>
                    {
                        Some(*open as u64 + 1)
                    }
                    _ => None,
                })
                .collect()
        }
        // Values, and a pair without a key.
        _ => occ
            .iter()
            .filter(|&&(s, e)| toks.iter().any(|t| is_value(t) && within(s, e, t)))
            .map(|o| o.0 as u64)
            .collect(),
    };
    out.sort_unstable();
    out.dedup();
    out
}

#[test]
fn oracle_self_check() {
    let d = r#"{"email": "email@test.hu", "note": "email"}"#;
    for scope in [Scope::All, Scope::Keys, Scope::Values, pair("mail")] {
        let q = query(
            if matches!(scope, Scope::Pair { .. }) {
                "note"
            } else {
                "email"
            },
            false,
            scope,
        );
        assert_eq!(
            expected(d.as_bytes(), &q),
            find(d, &q.text, q.scope.clone())
        );
    }
}

fn small_value() -> impl Strategy<Value = serde_json::Value> {
    use serde_json::Value;
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        (-30i64..300).prop_map(Value::from),
        "[ab\"\\\\é \n]{0,5}".prop_map(Value::String),
    ];
    leaf.prop_recursive(4, 40, 5, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..5).prop_map(Value::Array),
            prop::collection::btree_map("[ab\"é]{0,3}", inner, 0..5)
                .prop_map(|m| Value::Object(m.into_iter().collect())),
        ]
    })
}

/// `\uXXXX` for every non-ASCII character (they only occur inside strings).
fn ascii_escape(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            let mut buf = [0u16; 2];
            for u in c.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{u:04x}"));
            }
        }
    }
    out
}

fn scope_strategy() -> impl Strategy<Value = Scope> {
    prop_oneof![
        Just(Scope::All),
        Just(Scope::Keys),
        Just(Scope::Values),
        "[ab\"é1]{0,3}".prop_map(|value| Scope::Pair { value }),
    ]
}

const BACKSLASH: u8 = 0x5c;
const NEWLINE: u8 = 0x0a;

/// Byte-by-byte reference of [`Strings`]: the in-string state before each byte (and at the end),
/// and the delimiters.
fn strings_reference(data: &[u8], inside0: bool, escaped0: bool) -> (Vec<bool>, Vec<bool>) {
    let (mut inside, mut esc) = (inside0, escaped0);
    let (mut before, mut delim) = (Vec::new(), Vec::new());
    for &b in data {
        before.push(inside);
        let is_escaped = std::mem::take(&mut esc);
        esc = b == BACKSLASH && !is_escaped;
        let d = b == b'"' && !is_escaped;
        delim.push(d);
        inside ^= d;
        if b == NEWLINE {
            inside = false;
        }
    }
    before.push(inside);
    (before, delim)
}

#[test]
fn a_broken_ndjson_line_does_not_invert_the_rest() {
    let d = &["{\"a\": \"cut off", "{\"note\": \"x\"}", ""].join("\n");
    assert_eq!(find(d, "note", Scope::Keys), vec![at(d, "note", 0)]);
    assert_eq!(find(d, "x", Scope::Values), vec![at(d, "\"x", 0) + 1]);
    assert_eq!(find(d, "cut", Scope::Values), vec![at(d, "cut", 0)]);
}

proptest! {
    #[test]
    fn equals_naive(data in prop::collection::vec(prop::sample::select(b"ab\"\\c".to_vec()), 0..300),
                    needle in "[ab\"]{1,4}", block in 1usize..64, sub in 1usize..16) {
        let (hits, total) = run(&data, &needle, false, block, sub, usize::MAX);
        let expected = naive(&data, &patterns_for(&needle));
        prop_assert_eq!(total, expected.len() as u64);
        prop_assert_eq!(hits, expected);
    }

    #[test]
    fn strings_equal_reference(
        data in prop::collection::vec(prop::sample::select(vec![b'"', BACKSLASH, NEWLINE, b'a', b' ']), 0..600),
        inside0 in any::<bool>(),
        escaped0 in any::<bool>(),
        chunk_words in 1usize..4,
    ) {
        let s = Strings::build_with(&data, inside0, escaped0, chunk_words);
        let (before, delim) = strings_reference(&data, inside0, escaped0);
        for (p, &inside) in before.iter().enumerate() {
            prop_assert_eq!(s.inside_at(p), inside, "inside at {}", p);
            let next = (p..data.len()).find(|&i| delim[i] || data[i] == NEWLINE).map(|i| (i, delim[i]));
            prop_assert_eq!(s.next_end(p), next, "next end from {}", p);
            prop_assert_eq!(s.prev_delim(p), (0..p).rev().find(|&i| delim[i]), "prev delim of {}", p);
        }
    }

    #[test]
    fn scoped_equals_oracle(
        docs in prop::collection::vec(small_value(), 1..4),
        pretty in any::<bool>(),
        ascii in any::<bool>(),
        text in "[ab\"é1]{0,3}",
        ci in any::<bool>(),
        scope in scope_strategy(),
        block in 1usize..96,
        sub in 1usize..24,
        history in 32usize..80,
    ) {
        let mut s = String::new();
        for v in &docs {
            let one = if pretty { serde_json::to_string_pretty(v) } else { serde_json::to_string(v) };
            s.push_str(&one.unwrap());
            s.push('\n');
        }
        if ascii {
            s = ascii_escape(&s);
        }
        let q = query(&text, ci, scope);
        let want = expected(s.as_bytes(), &q);
        let (hits, total) = run_q(s.as_bytes(), &q, block, sub, history, usize::MAX);
        prop_assert_eq!(total, want.len() as u64, "document: {}", s);
        prop_assert_eq!(hits, want, "document: {}", s);
    }
}
