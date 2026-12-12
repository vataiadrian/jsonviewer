use super::*;
use crate::error::ErrorKind;
use crate::scan::reference::tokenize_reference;
use proptest::prelude::*;
use serde_json::Value;

pub(crate) fn small_cfg(format: Format, chunk: usize) -> IndexConfig {
    IndexConfig {
        format,
        chunk_size: chunk,
        first_chunk_size: (chunk / 2).max(1),
        big_threshold: 48,
        checkpoint_gap: 16,
        line_stride: 32,
        max_errors: 100,
        delta_bytes: 64,
        in_flight: 3,
    }
}

pub(crate) fn json_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(Value::from),
        (-1e6f64..1e6).prop_map(Value::from),
        "[a-zé\"\\\\\n🦀 ]{0,12}".prop_map(Value::String),
    ];
    leaf.prop_recursive(5, 80, 8, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..8).prop_map(Value::Array),
            prop::collection::btree_map("[a-z\"\\\\]{0,6}", inner, 0..8)
                .prop_map(|m| Value::Object(m.into_iter().collect())),
        ]
    })
}

/// Independent reference: (start, end) of every container, from the reference tokens.
fn container_spans(bytes: &[u8]) -> Vec<(u64, u64)> {
    let toks = tokenize_reference(bytes, crate::scan::ScanState::default(), false);
    let mut stack = Vec::new();
    let mut out = Vec::new();
    for &p in &toks.positions {
        match bytes[p as usize] {
            b'{' | b'[' => stack.push(p),
            b'}' | b']' => {
                if let Some(s) = stack.pop() {
                    out.push((s, p + 1));
                }
            }
            _ => {}
        }
    }
    out.sort_unstable();
    out
}

fn check_invariants(bytes: &[u8], skel: &Skeleton, cfg: &IndexConfig) {
    assert!(skel.complete);
    assert_eq!(skel.containers[0].kind, ContainerKind::Root);
    for w in skel.containers.windows(2) {
        assert!(
            w[0].start < w[1].start || w[0].kind == ContainerKind::Root,
            "pre-order ordering"
        );
    }
    for c in &skel.containers {
        if let Some(first) = c.checkpoints.first() {
            assert_eq!(first.ordinal, 0);
        }
        for w in c.checkpoints.windows(2) {
            assert!(w[0].ordinal < w[1].ordinal);
            assert!(w[1].offset - w[0].offset >= cfg.checkpoint_gap);
        }
        if c.kind != ContainerKind::Root && !c.truncated {
            assert!(c.end - c.start >= cfg.big_threshold);
            let v: Value =
                serde_json::from_slice(&bytes[c.start as usize..c.end as usize]).unwrap();
            let n = match v {
                Value::Array(a) => a.len(),
                Value::Object(o) => o.len(),
                _ => panic!("not a container"),
            };
            assert_eq!(c.child_count, n as u64, "child count at offset {}", c.start);
        }
    }
    // Every container with span >= T is in the skeleton.
    let expected: Vec<u64> = container_spans(bytes)
        .into_iter()
        .filter(|(s, e)| e - s >= cfg.big_threshold)
        .map(|(s, _)| s)
        .collect();
    let got: Vec<u64> = skel.containers.iter().skip(1).map(|c| c.start).collect();
    assert_eq!(got, expected);
    // Line table.
    let mut prefix = vec![0u64; bytes.len() + 1];
    for (i, &b) in bytes.iter().enumerate() {
        prefix[i + 1] = prefix[i] + u64::from(b == b'\n');
    }
    assert_eq!(
        skel.line_table.len() as u64,
        bytes.len() as u64 / cfg.line_stride + 1
    );
    for (i, m) in skel.line_table.iter().enumerate() {
        assert_eq!(m.offset, i as u64 * cfg.line_stride);
        let to = m.offset.min(bytes.len() as u64) as usize;
        assert_eq!(m.newlines_before, prefix[to]);
    }
}

fn stream(bytes: &[u8], cfg: &IndexConfig) -> (Skeleton, Skeleton) {
    let cancel = AtomicBool::new(false);
    let mut applied = Skeleton::empty(cfg.format, bytes.len() as u64, cfg.line_stride);
    let skel = index_stream(
        std::io::Cursor::new(bytes.to_vec()),
        bytes.len() as u64,
        cfg,
        &cancel,
        |d| {
            applied.apply(d);
        },
    )
    .unwrap();
    (skel, applied)
}

#[test]
fn simple_document() {
    let doc = br#"{"users":[{"name":"Anna","tags":["a","b"]},{"name":"B\"ob","tags":[]}],"n":2}"#;
    let cfg = small_cfg(Format::Json, 7);
    let skel = index_slice(doc, &cfg).unwrap();
    assert_eq!(skel, index_reference(doc, &cfg));
    assert_eq!(skel.error_count, 0);
    assert_eq!(skel.containers[0].child_count, 1);
    check_invariants(doc, &skel, &cfg);
}

#[test]
fn truncated_file_reports_eof_and_keeps_tree() {
    let doc = br#"{"a":[1,2,3],"b":{"c":"long string here......................."#;
    let cfg = small_cfg(Format::Json, 5);
    let skel = index_slice(doc, &cfg).unwrap();
    assert!(
        skel.errors
            .iter()
            .any(|e| e.kind == ErrorKind::UnterminatedString)
    );
    assert!(
        skel.errors
            .iter()
            .any(|e| e.kind == ErrorKind::UnexpectedEof)
    );
    let top = &skel.containers[1];
    assert!(top.truncated);
    assert_eq!(top.child_count, 2);
}

#[test]
fn grammar_errors_are_recovered() {
    let cases: [(&[u8], ErrorKind); 6] = [
        (b"[1 2]", ErrorKind::MissingComma),
        (b"[1,]", ErrorKind::TrailingComma),
        (b"{\"a\" 1}", ErrorKind::MissingColon),
        (b"[1}", ErrorKind::UnexpectedClose),
        (b"{\"a\":[1}", ErrorKind::MismatchedClose),
        (b"{1:2}", ErrorKind::ExpectedKey),
    ];
    for (doc, kind) in cases {
        let skel = index_slice(doc, &small_cfg(Format::Json, 3)).unwrap();
        assert!(
            skel.errors.iter().any(|e| e.kind == kind),
            "{:?}: {:?}",
            String::from_utf8_lossy(doc),
            skel.errors
        );
        assert_eq!(skel, index_reference(doc, &small_cfg(Format::Json, 3)));
    }
}

#[test]
fn deep_nesting_is_iterative() {
    let depth = 100_000;
    let mut doc = vec![b'['; depth];
    doc.extend(std::iter::repeat_n(b']', depth));
    let mut cfg = IndexConfig::new(Format::Json);
    cfg.big_threshold = 1024;
    cfg.checkpoint_gap = 512;
    let skel = index_slice(&doc, &cfg).unwrap();
    assert_eq!(skel.error_count, 0);
    // span >= 1024 ↔ the outer (depth - 511) levels.
    assert_eq!(skel.containers.len() - 1, depth - 511);
    assert_eq!(skel.containers.last().unwrap().depth as usize, depth - 511);
}

#[test]
fn ndjson_lines_and_broken_line_recovery() {
    let doc = b"{\"a\":1}\n\n[1,2,3]\n{\"broken\":[1,2\n\"str\"\n{\"open\":\"x\n42\n";
    let cfg = small_cfg(Format::Ndjson, 6);
    let skel = index_slice(doc, &cfg).unwrap();
    assert_eq!(skel, index_reference(doc, &cfg));
    // Root children: {a}, [1,2,3], {broken…}, "str", {open…}, 42 → 6 row values.
    assert_eq!(skel.containers[0].child_count, 6);
    let kinds: Vec<ErrorKind> = skel.errors.iter().map(|e| e.kind).collect();
    assert!(kinds.contains(&ErrorKind::UnterminatedLine));
    assert!(kinds.contains(&ErrorKind::UnterminatedString));
}

#[test]
fn parallel_stream_equals_sequential_on_large_input() {
    let mut doc = String::from("[");
    for i in 0..20_000 {
        if i > 0 {
            doc.push(',');
        }
        doc.push_str(&format!(
            r#"{{"id":{i},"s":"x\"\\y{i}","arr":[{i},{{"k":null}}]}}"#
        ));
    }
    doc.push(']');
    let bytes = doc.as_bytes();
    for chunk in [97, 4096, 65_536] {
        let mut cfg = small_cfg(Format::Json, chunk);
        cfg.big_threshold = 4096;
        cfg.checkpoint_gap = 1024;
        cfg.line_stride = 1024;
        let seq = index_slice(bytes, &cfg).unwrap();
        let (par, applied) = stream(bytes, &cfg);
        assert_eq!(par, seq, "chunk={chunk}");
        assert_eq!(applied, seq, "delta application, chunk={chunk}");
    }
    let cfg = small_cfg(Format::Json, 4096);
    let seq = index_slice(bytes, &cfg).unwrap();
    assert_eq!(seq.containers[0].child_count, 1);
    assert_eq!(seq.containers[1].child_count, 20_000);
    check_invariants(bytes, &seq, &cfg);
}

#[test]
fn big_at_never_returns_virtual_root() {
    // The top-level object starts at byte 0, just like the virtual root.
    let mut doc = String::from("{\"a\":[");
    for i in 0..100 {
        if i > 0 {
            doc.push(',');
        }
        doc.push_str(&i.to_string());
    }
    doc.push_str("]}");
    let cfg = small_cfg(Format::Json, 64);
    let skel = index_slice(doc.as_bytes(), &cfg).unwrap();
    assert_eq!(skel.containers[1].start, 0);
    assert_eq!(skel.big_at(0), Some(1));
    // Small top-level value at 0: no real big container there.
    let small = index_slice(b"{\"x\":1}", &cfg).unwrap();
    assert_eq!(small.big_at(0), None);
}

#[test]
fn cancel_stops_indexing() {
    let doc = vec![b' '; 1 << 20];
    let cfg = small_cfg(Format::Json, 1024);
    let cancel = AtomicBool::new(true);
    let r = index_stream(std::io::Cursor::new(doc), 1 << 20, &cfg, &cancel, |_| {});
    assert!(matches!(r, Err(CoreError::Cancelled)));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(200))]

    #[test]
    fn chunked_and_parallel_equal_reference(v in json_value(), pretty in any::<bool>(), chunk in 1usize..200) {
        let bytes = if pretty { serde_json::to_vec_pretty(&v).unwrap() } else { serde_json::to_vec(&v).unwrap() };
        let cfg = small_cfg(Format::Json, chunk);
        let reference = index_reference(&bytes, &cfg);
        let seq = index_slice(&bytes, &cfg).unwrap();
        prop_assert_eq!(&seq, &reference);
        prop_assert_eq!(seq.error_count, 0);
        check_invariants(&bytes, &seq, &cfg);
        let (par, applied) = stream(&bytes, &cfg);
        prop_assert_eq!(&par, &reference);
        prop_assert_eq!(&applied, &reference);
    }

    #[test]
    fn ndjson_parallel_equals_reference(vs in prop::collection::vec(json_value(), 0..12), chunk in 1usize..120) {
        let mut bytes = Vec::new();
        for v in &vs {
            bytes.extend(serde_json::to_vec(v).unwrap());
            bytes.push(b'\n');
        }
        let cfg = small_cfg(Format::Ndjson, chunk);
        let reference = index_reference(&bytes, &cfg);
        prop_assert_eq!(reference.containers[0].child_count, vs.len() as u64);
        prop_assert_eq!(reference.error_count, 0);
        let (par, _) = stream(&bytes, &cfg);
        prop_assert_eq!(&par, &reference);
    }

    #[test]
    fn garbage_never_panics(bytes in prop::collection::vec(prop::sample::select(b"{}[],:\"\\ \nab1".to_vec()), 0..300), chunk in 1usize..64, nd in any::<bool>()) {
        let cfg = small_cfg(if nd { Format::Ndjson } else { Format::Json }, chunk);
        let reference = index_reference(&bytes, &cfg);
        let (par, _) = stream(&bytes, &cfg);
        prop_assert_eq!(par, reference);
    }
}

// ---------------------------------------------------------------------------------------------
// Phase 4: parallel Stage 2 — skeleton bit-identical to the sequential reference.
// ---------------------------------------------------------------------------------------------

fn assert_stage2_equal(bytes: &[u8], cfg: &IndexConfig) {
    let reference = index_reference(bytes, cfg);
    let staged = index_slice_staged(bytes, cfg).unwrap();
    assert_eq!(
        staged, reference,
        "index_slice_staged differs (chunk={})",
        cfg.chunk_size
    );
    let (par, applied) = stream(bytes, cfg);
    assert_eq!(
        par, reference,
        "index_stream differs (chunk={})",
        cfg.chunk_size
    );
    assert_eq!(
        applied, reference,
        "deltas differ (chunk={})",
        cfg.chunk_size
    );
}

fn chunk_size_strategy() -> impl Strategy<Value = usize> {
    prop_oneof![1usize..64, 64usize..4096, 4096usize..=65_536]
}

#[test]
fn stage2_mismatched_close_across_chunks_falls_back_exactly() {
    // The `]` finds no local partner (the opening `[` is in a previous chunk) → raw replay.
    let docs: [&[u8]; 5] = [
        b"[{\"a\":[1,{\"b\":2]}],{\"c\":3}]",
        b"[[[{\"x\":1]]]}",
        b"{\"a\":[{\"b\":[1,2}]},\"z\":0}",
        b"[1,2]]]}}{\"a\":1}",
        b"{\"k\":{\"k\":{\"k\":[}}}]",
    ];
    for doc in docs {
        for chunk in 1..doc.len() + 2 {
            assert_stage2_equal(doc, &small_cfg(Format::Json, chunk));
        }
    }
}

#[test]
fn stage2_ndjson_unterminated_lines_across_chunks() {
    let doc = b"{\"a\":[1,2\n{\"b\":{\"c\":\"open\n[1,[2,[3]]]\n{\"d\":1}}\n\"s\"\n{\"e\":[{}]}\n";
    for chunk in 1..doc.len() + 2 {
        let mut cfg = small_cfg(Format::Ndjson, chunk);
        cfg.max_errors = 2;
        assert_stage2_equal(doc, &cfg);
    }
}

#[test]
fn stage2_deep_nesting_tiny_chunks() {
    let depth = 3000;
    let mut doc = String::new();
    for i in 0..depth {
        doc.push_str(if i % 2 == 0 { "[" } else { "{\"k\":" });
    }
    doc.push('1');
    for i in (0..depth).rev() {
        doc.push(if i % 2 == 0 { ']' } else { '}' });
    }
    for chunk in [1, 2, 3, 7, 64, 1000, 65_536] {
        let mut cfg = small_cfg(Format::Json, chunk);
        cfg.big_threshold = 512;
        cfg.checkpoint_gap = 128;
        assert_stage2_equal(doc.as_bytes(), &cfg);
    }
    // truncated deep file
    let cut = &doc.as_bytes()[..doc.len() - depth / 2];
    assert_stage2_equal(cut, &small_cfg(Format::Json, 5));
}

#[test]
fn stage2_default_thresholds_on_multi_megabyte_doc() {
    // Default T = 256 KiB, C = 64 KiB; with nested containers above 256 KiB and long strings
    // in between, so T boundaries span chunks.
    let mut s = String::from("{\"meta\":{\"v\":1},\"users\":[");
    for i in 0..12_000 {
        if i > 0 {
            s.push(',');
        }
        if i % 3000 == 1500 {
            // ~300 KiB nested array
            s.push_str("{\"big\":[");
            for j in 0..30_000 {
                if j > 0 {
                    s.push(',');
                }
                s.push_str(&format!("{{\"j\":{j}}}"));
            }
            s.push_str("]}");
            continue;
        }
        s.push_str(&format!(
            "{{\"id\":{i},\"name\":\"Név \\\"{i}\\\"\",\"tags\":[\"a\",\"b\"],\"bio\":\"{}\"}}",
            "x".repeat(i % 400)
        ));
    }
    s.push_str("]}");
    let bytes = s.as_bytes();
    for chunk in [4093, 65_536, 1 << 20] {
        let mut cfg = IndexConfig::new(Format::Json);
        cfg.chunk_size = chunk;
        cfg.first_chunk_size = chunk / 2 + 1;
        cfg.delta_bytes = 256 * 1024;
        let reference = index_reference(bytes, &cfg);
        assert!(
            reference.containers.len() >= 6,
            "{} large containers",
            reference.containers.len()
        );
        assert_stage2_equal(bytes, &cfg);
    }
}

#[test]
fn stage2_replays_only_a_small_fraction_on_valid_records() {
    let mut s = String::from("[");
    for i in 0..5000 {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!(
            "{{\"id\":{i},\"a\":{{\"b\":[1,2,3]}},\"s\":\"v{i}\"}}"
        ));
    }
    s.push(']');
    let bytes = s.as_bytes();
    let cfg = small_cfg(Format::Json, 64 * 1024);
    let mut toks = crate::scan::ChunkTokens::default();
    crate::scan::tokenize(bytes, crate::scan::ScanState::default(), false, &mut toks);
    let st = local_stage2(bytes, 0, &toks, &cfg);
    let replayed = st.replayed_tokens(toks.positions.len());
    // 1 comma per element + the closing `]` out of ~17 tokens
    assert!(
        replayed * 10 < toks.positions.len(),
        "{replayed} / {}",
        toks.positions.len()
    );
}

/// 160 cases by default; for deeper checking: `PROPTEST_CASES=5000 cargo test --release stage2`.
fn stage2_cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(160)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(stage2_cases()))]

    #[test]
    fn stage2_equals_reference_random_chunks(vs in prop::collection::vec(json_value(), 1..60),
                                            pretty in any::<bool>(), chunk in chunk_size_strategy()) {
        let v = serde_json::Value::Array(vs);
        let bytes = if pretty { serde_json::to_vec_pretty(&v).unwrap() } else { serde_json::to_vec(&v).unwrap() };
        assert_stage2_equal(&bytes, &small_cfg(Format::Json, chunk));
    }

    #[test]
    fn stage2_ndjson_equals_reference(vs in prop::collection::vec(json_value(), 0..40), chunk in chunk_size_strategy()) {
        let mut bytes = Vec::new();
        for v in &vs {
            bytes.extend(serde_json::to_vec(v).unwrap());
            bytes.push(b'\n');
        }
        assert_stage2_equal(&bytes, &small_cfg(Format::Ndjson, chunk));
    }

    #[test]
    fn stage2_garbage_and_error_cap(bytes in prop::collection::vec(prop::sample::select(b"{}[],:\"\\ \nab1".to_vec()), 0..400),
                                    chunk in 1usize..64, nd in any::<bool>(), max_errors in 0usize..6) {
        let mut cfg = small_cfg(if nd { Format::Ndjson } else { Format::Json }, chunk);
        cfg.max_errors = max_errors;
        assert_stage2_equal(&bytes, &cfg);
    }

    #[test]
    fn stage2_corrupted_valid_json(v in json_value(), cut in any::<prop::sample::Index>(),
                                   flip in any::<prop::sample::Index>(), chunk in 1usize..48) {
        // Valid JSON corrupted in one place + truncated: malformed but "realistic" input.
        let mut bytes = serde_json::to_vec(&v).unwrap();
        if !bytes.is_empty() {
            let i = flip.index(bytes.len());
            bytes[i] = b"{}[],:\""[i % 7];
            let c = cut.index(bytes.len() + 1);
            bytes.truncate(c);
        }
        assert_stage2_equal(&bytes, &small_cfg(Format::Json, chunk));
    }
}

/// Lines longer than `LONG_LINE`, by a direct scan.
fn naive_long_lines(bytes: &[u8]) -> Vec<LongLine> {
    let mut out = Vec::new();
    let (mut start, mut line) = (0usize, 0u64);
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            if (i - start) as u64 > LONG_LINE {
                out.push(LongLine {
                    start: start as u64,
                    len: (i - start) as u64,
                    line,
                });
            }
            start = i + 1;
            line += 1;
        }
    }
    if (bytes.len() - start) as u64 > LONG_LINE {
        out.push(LongLine {
            start: start as u64,
            len: (bytes.len() - start) as u64,
            line,
        });
    }
    out
}

#[test]
fn long_lines_are_listed_whatever_the_chunking() {
    let long = |n: usize| {
        let mut s = String::from("[");
        while s.len() < n {
            s.push_str("1234567,");
        }
        s.push_str("0]");
        s
    };
    let l = LONG_LINE as usize;
    // At the start, in the middle (between short lines), exactly at the limit, at the end.
    let cases = [
        format!("{}\n[1]\n", long(l + 10)),
        format!("[1]\n{}\n{}\n[2]", long(3 * l), long(l + 1)),
        format!("[{}]\n", "1,".repeat(l / 2 - 1)),
        format!("[1]\n[2]\n{}", long(2 * l + 5)),
        long(l + 1),
    ];
    for (i, doc) in cases.iter().enumerate() {
        let bytes = doc.as_bytes();
        let want = naive_long_lines(bytes);
        for chunk in [4096, 65_536, 1 << 20] {
            let mut cfg = small_cfg(Format::Ndjson, chunk);
            cfg.first_chunk_size = chunk;
            cfg.line_stride = 1024;
            cfg.big_threshold = 1 << 20;
            cfg.checkpoint_gap = 1 << 16;
            let seq = index_slice(bytes, &cfg).unwrap();
            assert_eq!(seq.long_lines, want, "case {i}, chunk={chunk}");
            let (par, applied) = stream(bytes, &cfg);
            assert_eq!(par.long_lines, want, "case {i}, chunk={chunk}");
            assert_eq!(applied.long_lines, want, "case {i}, chunk={chunk} (deltas)");
        }
        let cfg = small_cfg(Format::Ndjson, 4096);
        assert_eq!(
            index_reference(bytes, &cfg).long_lines,
            want,
            "case {i}, reference"
        );
    }
}
