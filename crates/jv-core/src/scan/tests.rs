use super::reference::tokenize_reference;
use super::*;
use proptest::prelude::*;

/// Block tokenization with arbitrary chunk boundaries; Pass A chains the entry state.
fn tokenize_chunked(input: &[u8], cuts: &[usize], ndjson: bool) -> (Vec<u64>, Vec<u64>, ScanState) {
    let mut bounds: Vec<usize> = cuts.iter().map(|&c| c.min(input.len())).collect();
    bounds.push(0);
    bounds.push(input.len());
    bounds.sort_unstable();
    bounds.dedup();
    let mut positions = Vec::new();
    let mut resets = Vec::new();
    let mut state = ScanState::default();
    let mut out = ChunkTokens::default();
    for w in bounds.windows(2) {
        let (a, b) = (w[0], w[1]);
        let chunk = &input[a..b];
        let parity = pass_a(chunk, ndjson);
        out.clear();
        let exit = tokenize(chunk, state, ndjson, &mut out);
        // Pass A transition (computed without the entry state) == Pass B's actual exit.
        assert_eq!(
            parity.apply(state),
            exit,
            "pass_a mismatch on chunk {a}..{b}"
        );
        positions.extend(out.positions.iter().map(|&p| a as u64 + u64::from(p)));
        resets.extend(out.string_resets.iter().map(|&p| a as u64 + u64::from(p)));
        state = exit;
    }
    (positions, resets, state)
}

fn check_all_splits(input: &[u8], ndjson: bool) {
    let expected = tokenize_reference(input, ScanState::default(), ndjson);
    for cut in 0..=input.len() {
        let (p, r, s) = tokenize_chunked(input, &[cut], ndjson);
        assert_eq!(
            p,
            expected.positions,
            "cut: {cut}, input: {:?}",
            String::from_utf8_lossy(input)
        );
        assert_eq!(r, expected.string_resets);
        assert_eq!(s, expected.exit);
    }
}

#[test]
fn escaped_quotes_every_split() {
    check_all_splits(br#"{"a\"b":"c\\","d\\\"e":[1,2]}"#, false);
    check_all_splits(br#"["\\\\\"",  "x\\"  ,"\"\"\""]"#, false);
}

#[test]
fn odd_backslash_run_cut_at_chunk_boundary() {
    // The chunk boundary falls exactly in the middle of an odd backslash run (clarification 1).
    let s = br#"{"k":"aaa\\\"bbb","z":true}"#;
    check_all_splits(s, false);
    // All-backslash chunk: the exit escape state flips.
    let mut long = b"[\"".to_vec();
    long.extend(std::iter::repeat_n(b'\\', 131));
    long.extend(b"\"x\"]");
    check_all_splits(&long, false);
}

#[test]
fn all_four_entry_states_match_reference() {
    let inputs: [&[u8]; 6] = [
        br#"\"abc"#,
        br#"\\"abc"#,
        br#"\\\"x"y"#,
        br#"\\\\"#,
        br#""a\"#,
        br#"x"#,
    ];
    for input in inputs {
        for in_string in [false, true] {
            for escaped in [false, true] {
                let entry = ScanState {
                    in_string,
                    escaped,
                    prev_scalar: false,
                };
                let reference = tokenize_reference(input, entry, false);
                let mut out = ChunkTokens::default();
                let exit = tokenize(input, entry, false, &mut out);
                assert_eq!(exit, reference.exit, "{input:?} {entry:?}");
                assert_eq!(
                    pass_a(input, false).apply(entry),
                    reference.exit,
                    "{input:?} {entry:?}"
                );
                let pos: Vec<u64> = out.positions.iter().map(|&p| u64::from(p)).collect();
                assert_eq!(pos, reference.positions);
            }
        }
    }
}

#[test]
fn utf8_multibyte_split() {
    let s = "{\"név\":\"árvíztűrő tükörfúrógép 🦀\",\"ключ\":[\"日本語\"]}".as_bytes();
    check_all_splits(s, false);
}

#[test]
fn ndjson_newline_resets_unclosed_string() {
    let s = b"{\"a\":\"open\n{\"b\":1}\n\"x\\\n2\n";
    check_all_splits(s, true);
    let r = tokenize_reference(s, ScanState::default(), true);
    assert_eq!(r.string_resets, vec![10, 22]);
}

#[test]
fn scalar_runs_across_blocks() {
    let mut s = b"[".to_vec();
    s.extend(std::iter::repeat_n(b'7', 200));
    s.extend(b",true,null,-1.5e+3]");
    check_all_splits(&s, false);
}

fn json_ish() -> impl Strategy<Value = Vec<u8>> {
    let alphabet: Vec<u8> = b"\"\\{}[],: \n\tab1-e".to_vec();
    prop::collection::vec(prop::sample::select(alphabet), 0..400)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    #[test]
    fn classify_simd_equals_portable(bytes in prop::collection::vec(any::<u8>(), 64)) {
        let block: [u8; 64] = bytes.try_into().unwrap();
        prop_assert_eq!(classify(&block), classify_portable(&block));
        prop_assert_eq!(classify_strings(&block), classify_strings_portable(&block));
    }

    #[test]
    fn chunked_equals_reference(input in json_ish(), cuts in prop::collection::vec(0usize..400, 0..6), ndjson in any::<bool>()) {
        let expected = tokenize_reference(&input, ScanState::default(), ndjson);
        let (p, r, s) = tokenize_chunked(&input, &cuts, ndjson);
        prop_assert_eq!(p, expected.positions);
        prop_assert_eq!(r, expected.string_resets);
        prop_assert_eq!(s, expected.exit);
    }

    #[test]
    fn pass_a_four_states(input in json_ish(), in_string in any::<bool>(), escaped in any::<bool>(), ndjson in any::<bool>()) {
        let entry = ScanState { in_string, escaped, prev_scalar: false };
        let reference = tokenize_reference(&input, entry, ndjson);
        let mut out = ChunkTokens::default();
        let exit = tokenize(&input, entry, ndjson, &mut out);
        prop_assert_eq!(exit, reference.exit);
        let applied = pass_a(&input, ndjson).apply(entry);
        // prev_scalar inherits the entry state for an empty chunk; otherwise an exact match.
        prop_assert_eq!(applied, reference.exit);
    }
}
