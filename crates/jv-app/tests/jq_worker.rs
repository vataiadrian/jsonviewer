//! The `--jq-worker` process with the real binary: results, Cancel, contained crashes (stack
//! overflow, memory limit), deep input, output caps, the logical (edited) view, stream mode,
//! exports and node replacement.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use jv_core::edit::ops::{Op, check_draft};
use jv_core::edit::{Buf, EditedSource, Piece};
use jv_core::jq::client::{self, Caps, Outcome, QueryEvent};
use jv_core::jq::edits;
use jv_core::jq::layout::Layout;
use jv_core::jq::mutation::{self, Literal};
use jv_core::jq::proto::{Job, Limits, MAX_FRAME, Mode, Progress, Sink, SinkFormat};
use jv_core::jq::{DEPTH_LIMIT, MEMORY_LIMIT, NODE_LIMIT};
use jv_core::source::{Mode as SrcMode, Source};
use jv_core::{Format, IndexConfig};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const CAPS: Caps = Caps {
    outputs: 10_000,
    text_bytes: 16 << 20,
};

fn exe() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_jsonviewer"))
}

fn tmp(name: &str, bytes: &[u8]) -> PathBuf {
    let dir = jv_core::scratch::root().join(format!("jv-jq-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    std::fs::write(&p, bytes).unwrap();
    p
}

fn limits() -> Limits {
    Limits {
        memory: MEMORY_LIMIT,
        input: NODE_LIMIT,
        max_outputs: 10_000,
        preview: 64 << 10,
        depth: DEPTH_LIMIT,
        threads: 1,
    }
}

/// A job over the bytes `[a, b)` of an unedited file.
fn job(path: &Path, a: u64, b: u64, filter: &str) -> Job {
    Job {
        base: path.to_owned(),
        offset: a,
        mode: Mode::Single,
        filter: filter.into(),
        pretty: false,
        limits: limits(),
        prefilter: None,
        sink: None,
        index: None,
        spill: None,
        pieces: vec![Piece {
            buf: Buf::Orig,
            start: a,
            len: b - a,
        }],
        add: Vec::new(),
    }
}

fn whole(name: &str, json: &str, filter: &str) -> Job {
    let p = tmp(name, json.as_bytes());
    job(&p, 0, json.len() as u64, filter)
}

#[derive(Debug, Default)]
struct Run {
    outputs: Vec<String>,
    offsets: Vec<u64>,
    dropped: u64,
    outcome: Option<Outcome>,
    max_rss: u64,
    elapsed: Duration,
    errors: Vec<(u64, String)>,
    progress: Progress,
}

/// Runs a job to its end; `act` sees every event and the handle (for Cancel).
fn run_with(job: Job, caps: Caps, act: impl FnMut(&QueryEvent, &client::QueryHandle)) -> Run {
    run_full(job, caps, None, act)
}

fn run_full(
    job: Job,
    caps: Caps,
    export: Option<PathBuf>,
    mut act: impl FnMut(&QueryEvent, &client::QueryHandle),
) -> Run {
    let t = Instant::now();
    let h = client::spawn(exe(), job, caps, export, || {}).unwrap();
    let mut r = Run::default();
    loop {
        let ev = h
            .events
            .recv_timeout(Duration::from_secs(60))
            .expect("the query did not finish within 60 s");
        act(&ev, &h);
        match ev {
            QueryEvent::Output(o) => {
                r.outputs.push(o.text);
                r.offsets.push(o.offset);
            }
            QueryEvent::Dropped(n) => r.dropped += n,
            QueryEvent::Progress(p) => {
                r.max_rss = r.max_rss.max(p.rss);
                r.progress = p;
            }
            QueryEvent::RecordError { offset, msg } => r.errors.push((offset, msg)),
            QueryEvent::Finished(o) => {
                r.outcome = Some(o);
                r.elapsed = t.elapsed();
                return r;
            }
            QueryEvent::Compiled { .. } => {}
        }
    }
}

fn run(job: Job) -> Run {
    run_with(job, CAPS, |_, _| {})
}

#[test]
fn a_query_on_a_range_of_the_file() {
    let json = r#"{"a":[1,2,3],"b":{"c":"x","d":1.10}}"#;
    let p = tmp("range.json", json.as_bytes());
    let a = json.find(r#"{"c""#).unwrap() as u64;
    let r = run(job(&p, a, json.len() as u64 - 1, ".c, keys, .d"));
    assert_eq!(r.outcome, Some(Outcome::Done { halt: None }));
    assert_eq!(r.outputs, [r#""x""#, r#"["c","d"]"#, "1.10"]);
    assert!(
        r.offsets.iter().all(|&o| o == a),
        "outputs carry the node offset"
    );
}

#[test]
fn compile_errors_are_reported_and_env_is_absent() {
    for (filter, want) in [
        ("env", "`env/0`"),
        ("$ENV", "`$ENV`"),
        (r#"import "x" as $y; $y"#, "cannot load module"),
        (".a |", "expected"),
    ] {
        let r = run(whole("ce.json", "{}", filter));
        match r.outcome {
            Some(Outcome::CompileError(e)) => assert!(e.contains(want), "{filter}: {e}"),
            other => panic!("{filter}: {other:?}"),
        }
    }
}

#[test]
fn cancel_kills_an_endless_loop() {
    let mut cancelled_at = None;
    let mut since_compile = None;
    let r = run_with(
        whole("loop.json", "null", "def f: f; f"),
        CAPS,
        |ev, h| match ev {
            QueryEvent::Compiled { .. } => since_compile = Some(Instant::now()),
            QueryEvent::Progress(_)
                if cancelled_at.is_none()
                    && since_compile.is_some_and(|t| t.elapsed() > Duration::from_millis(300)) =>
            {
                cancelled_at = Some(Instant::now());
                h.cancel();
            }
            _ => {}
        },
    );
    let took = cancelled_at.unwrap().elapsed();
    assert_eq!(r.outcome, Some(Outcome::Cancelled));
    println!("cancel → finished: {} ms", took.as_millis());
    assert!(took < Duration::from_secs(2), "{took:?}");
}

#[test]
fn recursion_that_overflows_the_stack_is_contained() {
    for filter in ["def f: [f]; f", "def f: 1 + f; f"] {
        let r = run(whole("rec.json", "null", filter));
        assert_eq!(r.outcome, Some(Outcome::StackOverflow), "{filter}");
        println!("{filter}: {} ms", r.elapsed.as_millis());
    }
}

#[test]
fn deep_input_is_a_clean_error() {
    let n = 100_000;
    let json = format!("{}{}", "[".repeat(n), "]".repeat(n));
    let r = run(whole("deep.json", &json, "length"));
    match r.outcome {
        Some(Outcome::Error(e)) => assert!(e.contains("deeper than 1024"), "{e}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn runaway_memory_hits_the_limit() {
    let r = run(whole("mem.json", "null", "[range(1e9)] | length"));
    assert_eq!(r.outcome, Some(Outcome::MemoryLimit(MEMORY_LIMIT)));
    println!(
        "memory limit after {} ms, last reported RSS {} MiB",
        r.elapsed.as_millis(),
        r.max_rss >> 20
    );
}

#[test]
fn halt_keeps_the_outputs_before_it() {
    let r = run(whole("halt.json", "null", "1, halt, 2"));
    assert_eq!(r.outputs, ["1"]);
    assert_eq!(r.outcome, Some(Outcome::Done { halt: Some(0) }));
    let r = run(whole("halt.json", "null", r#""x" | halt_error(4)"#));
    assert_eq!(r.outcome, Some(Outcome::Done { halt: Some(4) }));
    let r = run(whole("err.json", "null", r#"1, error("boom")"#));
    assert_eq!(r.outputs, ["1"]);
    assert!(matches!(r.outcome, Some(Outcome::Error(ref e)) if e.contains("boom")));
}

#[test]
fn outputs_beyond_the_caps_are_only_counted() {
    let caps = Caps {
        outputs: 10,
        text_bytes: 1 << 20,
    };
    let r = run_with(whole("caps.json", "null", "range(100)"), caps, |_, _| {});
    assert_eq!(r.outputs.len(), 10);
    assert_eq!(r.dropped, 90);
    // Per-output preview: a long string is cut, the output is still counted.
    let mut j = whole("prev.json", "null", r#"[range(100000)] | tostring"#);
    j.limits.preview = 1000;
    let r = run(j);
    assert_eq!(r.outputs.len(), 1);
    assert!(r.outputs[0].len() <= 1000);
    // Text cap across outputs.
    let caps = Caps {
        outputs: 1000,
        text_bytes: 50,
    };
    let r = run_with(
        whole("tcap.json", "null", r#"range(30) | "abcdefghij""#),
        caps,
        |_, _| {},
    );
    assert_eq!(r.outputs.len(), 4, "4 × 12 bytes fit in 50");
    assert_eq!(r.dropped, 26);
}

#[test]
fn input_over_the_limit_is_refused() {
    let mut j = whole(
        "big.json",
        &format!("[{}]", "1,".repeat(100) + "1"),
        "length",
    );
    j.limits.input = 100;
    match run(j).outcome {
        Some(Outcome::Error(e)) => assert!(e.contains("more than the 100 byte limit"), "{e}"),
        other => panic!("{other:?}"),
    }
}

/// The worker sees the logical view: pending edits, including an add buffer larger than a
/// protocol frame, travel in the snapshot.
#[test]
fn queries_see_the_edited_view() {
    let mut json = String::from("{\"items\": [\n");
    for i in 0..50 {
        json.push_str(&format!("  {{\"id\": {i}, \"tag\": \"t{i}\"}},\n"));
    }
    json.push_str("  {\"id\": 50, \"tag\": \"t50\"}\n], \"big\": \"small\"}\n");
    let path = tmp("edited.json", json.as_bytes());
    let cfg = IndexConfig::new(Format::Json);
    let skel = jv_core::index::index_slice(json.as_bytes(), &cfg).unwrap();
    let mut src = EditedSource::new(Source::open(&path, SrcMode::Pread).unwrap());
    let big = "é".repeat(700_000); // 1.4 MB
    src.edit(
        &skel,
        &cfg,
        &Op::Replace {
            path: vec![0, 1],
            value: format!("\"{big}\""),
        },
    )
    .unwrap();
    src.edit(
        &skel,
        &cfg,
        &Op::Replace {
            path: vec![0, 0, 7, 1],
            value: "\"edited\"".into(),
        },
    )
    .unwrap();
    src.edit(
        &skel,
        &cfg,
        &Op::Delete {
            path: vec![0, 0, 3],
        },
    )
    .unwrap();
    let len = src.len();
    let (pieces, add) = src.snapshot(0, len);
    assert!(add.len() > MAX_FRAME, "the add buffer needs several frames");
    let j = Job {
        index: None,
        spill: None,
        pieces,
        add,
        ..job(&path, 0, len, "")
    };
    let r = run(Job {
        filter: r#"(.big | length), (.items | length), (.items[] | select(.tag == "edited") | .id), (.items[3].id)"#.into(),
        ..j
    });
    assert_eq!(r.outcome, Some(Outcome::Done { halt: None }));
    assert_eq!(r.outputs, ["700000", "50", "7", "4"]);
}

/// Stack need per nesting level, for `worker::STACK` (run with `--ignored --nocapture`):
/// for each filter, the smallest `JV_JQ_STACK` that handles a `DEPTH_LIMIT`-deep input.
#[test]
#[ignore]
fn measure_stack_per_level() {
    let d = DEPTH_LIMIT as usize;
    let json = format!("{}1{}", r#"{"a":["#.repeat(d / 2), "]}".repeat(d / 2));
    for filter in [
        ".",
        "tojson | length",
        "[..] | length",
        "[paths] | length",
        "walk(.)",
        ". == .",
        "[.] | sort | length",
        "def f: if . == 0 then 0 else (. - 1 | f) + 1 end; 1024 | f",
    ] {
        let (mut lo, mut hi) = (16usize << 10, 256usize << 20);
        while hi - lo > (16 << 10) {
            let mid = (lo + hi) / 2;
            // SAFETY of the measurement: only the worker reads the variable.
            unsafe { std::env::set_var("JV_JQ_STACK", mid.to_string()) };
            let ok = matches!(
                run(whole("stack.json", &json, filter)).outcome,
                Some(Outcome::Done { .. })
            );
            if ok { hi = mid } else { lo = mid }
        }
        println!("{filter:<70} {:>8} KiB  {:>6} B/level", hi >> 10, hi / d);
    }
    unsafe { std::env::remove_var("JV_JQ_STACK") };
}

// ---------------- stream modes (F2) ----------------

fn stream_job(path: &Path, len: u64, mode: Mode, filter: &str, threads: u32) -> Job {
    let mut j = job(path, 0, len, filter);
    j.mode = mode;
    j.limits.input = jv_core::jq::RECORD_LIMIT;
    j.limits.preview = jv_core::jq::STREAM_PREVIEW;
    j.limits.threads = threads;
    j
}

/// NDJSON of `n` records `{"i":…,"level":…,"msg":…}`, ~110 bytes each; returns the text and
/// the offset of every line.
fn ndjson(n: usize) -> (String, Vec<u64>) {
    let mut s = String::new();
    let mut offs = Vec::new();
    for i in 0..n {
        offs.push(s.len() as u64);
        let level = ["info", "warn", "error", "debug"][i % 4];
        s.push_str(&format!(
            "{{\"i\":{i},\"level\":\"{level}\",\"msg\":\"request /api/items/{i} done\",\"pad\":\"{}\"}}\n",
            "x".repeat(i % 40)
        ));
    }
    (s, offs)
}

/// Lines in file order, whatever the thread count; outputs carry their record's offset.
#[test]
fn stream_lines_in_file_order_with_any_thread_count() {
    let (text, offs) = ndjson(60_000); // ~6.5 MiB: several batches
    let p = tmp("lines.jsonl", text.as_bytes());
    let len = text.len() as u64;
    let mut first: Option<Run> = None;
    for threads in [1, 4, 15] {
        let r = run(stream_job(
            &p,
            len,
            Mode::Lines,
            "select(.i % 7 == 0) | .i",
            threads,
        ));
        assert_eq!(r.outcome, Some(Outcome::Done { halt: None }), "{threads}");
        assert_eq!(r.progress.records, 60_000);
        let want: Vec<String> = (0..60_000)
            .step_by(7)
            .take(10_000)
            .map(|i| i.to_string())
            .collect();
        assert_eq!(r.outputs, want, "threads {threads}");
        let want_offs: Vec<u64> = (0..60_000)
            .step_by(7)
            .take(10_000)
            .map(|i| offs[i])
            .collect();
        assert_eq!(r.offsets, want_offs);
        assert_eq!(r.outputs.len() as u64 + r.dropped, 60_000_u64.div_ceil(7));
        if let Some(f) = &first {
            assert_eq!(f.outputs, r.outputs);
        }
        first = Some(r);
    }
}

#[test]
fn stream_array_elements() {
    let json = r#"{"a": [ {"id":1,"s":"x,]}\"y"}, [2,[3]] , "four", 5 ,{} ], "b": 0}"#;
    let p = tmp("elems.json", json.as_bytes());
    let a = json.find('[').unwrap() as u64;
    let b = json.find("], \"b\"").unwrap() as u64 + 1;
    let mut j = stream_job(&p, 0, Mode::Elements, "[type, (.id? // .)] | tostring", 3);
    j.offset = a;
    j.pieces = vec![Piece {
        buf: Buf::Orig,
        start: a,
        len: b - a,
    }];
    let r = run(j);
    assert_eq!(r.outcome, Some(Outcome::Done { halt: None }));
    assert_eq!(
        r.outputs,
        [
            r#""[\"object\",1]""#,
            r#""[\"array\",[2,[3]]]""#,
            r#""[\"string\",\"four\"]""#,
            r#""[\"number\",5]""#,
            r#""[\"object\",{}]""#,
        ]
    );
    assert_eq!(
        r.offsets[1],
        a + json[a as usize..].find("[2").unwrap() as u64
    );
    // Not an array: an error after nothing ran.
    let mut j = stream_job(&p, 0, Mode::Elements, ".", 2);
    j.pieces = vec![Piece {
        buf: Buf::Orig,
        start: 0,
        len: json.len() as u64,
    }];
    assert!(matches!(run(j).outcome, Some(Outcome::Error(ref e)) if e.contains("not an array")));
}

/// The automatic prefilter skips records but never a match — escaped values included.
#[test]
fn the_prefilter_skips_records_but_no_match() {
    let (mut text, _) = ndjson(20_000);
    // Matches the prefilter can only find after decoding escapes.
    text.push_str("{\"i\":-1,\"level\":\"\\u0065rror\",\"msg\":\"escaped value\"}\n");
    text.push_str("{\"i\":-2,\"\\u006cevel\":\"err\\u006Fr\",\"msg\":\"escaped key\"}\n");
    text.push_str("{\"i\":-3,\"level\":\"err\\/or\",\"msg\":\"no match\"}\n");
    let p = tmp("pf.jsonl", text.as_bytes());
    let len = text.len() as u64;
    let filter = r#"select(.level == "error") | .i"#;
    let mut with = stream_job(&p, len, Mode::Lines, filter, 4);
    with.prefilter = jv_core::jq::mutation::stream_literal(filter);
    assert_eq!(
        with.prefilter,
        Some(jv_core::jq::mutation::Literal::Str(b"error".to_vec()))
    );
    let without = stream_job(&p, len, Mode::Lines, filter, 4);
    let (a, b) = (run(with), run(without));
    assert_eq!(a.outputs, b.outputs);
    assert_eq!(a.outputs.len(), 5000 + 2);
    assert_eq!(&a.outputs[5000..], ["-1", "-2"]);
    assert_eq!(b.progress.skipped, 0);
    assert_eq!(
        a.progress.skipped,
        15_000 + 1,
        "the three other levels and err/or"
    );
    assert_eq!(a.progress.records, 20_003);
}

/// Bad records, jq errors and oversized records are record errors; the run goes on.
#[test]
fn record_errors_do_not_stop_a_stream() {
    let text = "{\"a\":1}\n{\"a\":\n{\"a\":\"s\"}\n{\"a\":2,\"big\":\"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\"}\n{\"a\":3}\n";
    let p = tmp("errs.jsonl", text.as_bytes());
    let mut j = stream_job(&p, text.len() as u64, Mode::Lines, ".a + 1", 2);
    j.limits.input = 40;
    let r = run(j);
    assert_eq!(r.outcome, Some(Outcome::Done { halt: None }));
    assert_eq!(r.outputs, ["2", "4"]);
    let at = |s: &str| text.find(s).unwrap() as u64;
    let errs: Vec<u64> = r.errors.iter().map(|e| e.0).collect();
    assert_eq!(errs, [at("{\"a\":\n"), at("{\"a\":\"s\""), at("{\"a\":2")]);
    assert!(r.errors[0].1.contains("not valid JSON"), "{:?}", r.errors);
    assert!(r.errors[1].1.contains("cannot"), "{:?}", r.errors);
    assert!(
        r.errors[2].1.contains("more than the 40 byte limit"),
        "{:?}",
        r.errors
    );
    assert_eq!(r.progress.errors, 3);
}

/// `halt` stops the stream at that record, deterministically, with several threads.
#[test]
fn halt_in_a_stream_stops_at_its_record() {
    let (text, _) = ndjson(50_000);
    let p = tmp("halt.jsonl", text.as_bytes());
    let r = run(stream_job(
        &p,
        text.len() as u64,
        Mode::Lines,
        "if .i == 30000 then halt else empty end, (select(.i % 5000 == 0) | .i)",
        8,
    ));
    assert_eq!(r.outcome, Some(Outcome::Done { halt: Some(0) }));
    assert_eq!(r.outputs, ["0", "5000", "10000", "15000", "20000", "25000"]);
}

/// Export: every output goes to the file (beyond the 10,000 kept for the list); Cancel leaves
/// no file behind.
#[test]
fn export_writes_every_output() {
    let (text, _) = ndjson(30_000);
    let p = tmp("exp.jsonl", text.as_bytes());
    let out = p.with_file_name("exp.out.jsonl");
    let _ = std::fs::remove_file(&out);
    let r = run_full(
        stream_job(&p, text.len() as u64, Mode::Lines, "{i}", 6),
        CAPS,
        Some(out.clone()),
        |_, _| {},
    );
    assert_eq!(r.outcome, Some(Outcome::Done { halt: None }));
    assert_eq!(r.outputs.len(), 10_000);
    let written = std::fs::read_to_string(&out).unwrap();
    let want: String = (0..30_000).map(|i| format!("{{\"i\":{i}}}\n")).collect();
    assert_eq!(written, want);
    assert!(!client::export_tmp(&out).exists());

    // A node query exports too (64 KiB previews do not cut the file).
    let out2 = p.with_file_name("exp2.out.jsonl");
    let r = run_full(
        whole("expn.json", "null", "range(3) | tostring * 30000"),
        CAPS,
        Some(out2.clone()),
        |_, _| {},
    );
    assert_eq!(r.outcome, Some(Outcome::Done { halt: None }));
    let lines: Vec<String> = std::fs::read_to_string(&out2)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[2].len(), 30_000 + 2);

    // Cancelled: neither the file nor its temporary remains.
    let out3 = p.with_file_name("exp3.out.jsonl");
    let _ = std::fs::remove_file(&out3);
    let mut cancelled = false;
    let r = run_full(
        stream_job(&p, text.len() as u64, Mode::Lines, "def f: f; f", 2),
        CAPS,
        Some(out3.clone()),
        |ev, h| {
            if matches!(ev, QueryEvent::Progress(_)) && !cancelled {
                cancelled = true;
                h.cancel();
            }
        },
    );
    assert_eq!(r.outcome, Some(Outcome::Cancelled));
    assert!(!out3.exists() && !client::export_tmp(&out3).exists());
}

/// A stream over an edited NDJSON sees replaced and deleted records.
#[test]
fn a_stream_sees_the_edited_view() {
    let (text, _) = ndjson(2_000);
    let path = tmp("edited.jsonl", text.as_bytes());
    let cfg = IndexConfig::new(Format::Ndjson);
    let skel = jv_core::index::index_slice(text.as_bytes(), &cfg).unwrap();
    let mut src = EditedSource::new(Source::open(&path, SrcMode::Pread).unwrap());
    src.edit(
        &skel,
        &cfg,
        &Op::Replace {
            path: vec![5, 1],
            value: "\"edited\"".into(),
        },
    )
    .unwrap();
    src.edit(&skel, &cfg, &Op::Delete { path: vec![9] })
        .unwrap();
    let len = src.len();
    let (pieces, add) = src.snapshot(0, len);
    let j = Job {
        index: None,
        spill: None,
        pieces,
        add,
        ..stream_job(
            &path,
            len,
            Mode::Lines,
            r#"select(.level == "edited" or .i == 9 or .i == 10) | .i"#,
            3,
        )
    };
    let r = run(j);
    assert_eq!(r.outcome, Some(Outcome::Done { halt: None }));
    assert_eq!(r.outputs, ["5", "10"]);
    assert_eq!(r.progress.records, 1_999);
}

// ---------------- replacing a node, transformed export ----------------

/// A path in the test directory with nothing at it.
fn fresh(name: &str) -> PathBuf {
    let p = tmp(name, b"");
    std::fs::remove_file(&p).unwrap();
    p
}

fn open_edited(
    path: &Path,
    text: &str,
    format: Format,
) -> (EditedSource, jv_core::index::Skeleton, IndexConfig) {
    let cfg = IndexConfig::new(format);
    let skel = jv_core::index::index_slice(text.as_bytes(), &cfg).unwrap();
    let src = EditedSource::new(Source::open(path, SrcMode::Pread).unwrap());
    (src, skel, cfg)
}

fn all(src: &EditedSource) -> Vec<u8> {
    src.read_range(0, src.len()).into_owned()
}

/// A replacement run over `[a, b)` of the edited view: the single output goes into `file`.
fn replace_job(
    path: &Path,
    src: &EditedSource,
    (a, b): (u64, u64),
    filter: &str,
    file: &Path,
    layout: Layout,
) -> Job {
    let (pieces, add) = src.snapshot(a, b);
    Job {
        index: None,
        spill: None,
        pieces,
        add,
        sink: Some(Sink {
            path: file.to_owned(),
            format: SinkFormat::Value(layout),
        }),
        ..job(path, a, b, filter)
    }
}

/// Runs a replacement and returns its text (the file is the caller's after `Done`).
fn replacement(job: Job) -> String {
    let file = job.sink.as_ref().unwrap().path.clone();
    let r = run(job);
    assert_eq!(r.outcome, Some(Outcome::Done { halt: None }));
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::remove_file(&file).unwrap();
    text
}

/// (file name, text, start of the value, its end, format, path, filter, layout, result)
type ReplaceCase = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    Format,
    Vec<u64>,
    &'static str,
    Layout,
    &'static str,
);

/// The replacement keeps the document's layout (unit, base indentation, line breaks) and the
/// number literals; it is one edit, and undo restores every byte (redo and undo again too).
#[test]
fn a_replacement_keeps_the_layout_and_undo_restores_every_byte() {
    let cases: [ReplaceCase; 3] = [
        (
            "repl-pretty.json",
            "{\n  \"a\": {\n    \"n\": 1.10,\n    \"list\": [1, 2, 3]\n  },\n  \"b\": \"x\"\n}\n",
            "{\n    \"n\"",
            "\n  }",
            Format::Json,
            vec![0, 0],
            ".list |= map(. * 10) | .extra = {k: [true]}",
            Layout::pretty(b"  ", b"  ", false),
            "{\n    \"n\": 1.10,\n    \"list\": [\n      10,\n      20,\n      30\n    ],\n    \"extra\": {\n      \"k\": [\n        true\n      ]\n    }\n  }",
        ),
        (
            "repl-tabs.json",
            "[\r\n\t{\r\n\t\t\"x\": 1\r\n\t},\r\n\t2\r\n]",
            "{\r\n\t\t",
            "\r\n\t}",
            Format::Json,
            vec![0, 0],
            ".y = [2.50]",
            Layout::pretty(b"\t", b"\t", true),
            "{\r\n\t\t\"x\": 1,\r\n\t\t\"y\": [\r\n\t\t\t2.50\r\n\t\t]\r\n\t}",
        ),
        (
            "repl-lines.jsonl",
            "{\"a\":1}\n{\"a\":2,\"n\":100000000000000000001}\n{\"a\":3}\n",
            "{\"a\":2",
            "01}",
            Format::Ndjson,
            vec![1],
            ".b = {c: [1]}",
            Layout::compact(),
            "{\"a\":2,\"n\":100000000000000000001,\"b\":{\"c\":[1]}}",
        ),
    ];
    for (name, text, start, end, format, node, filter, layout, want) in cases {
        let path = tmp(name, text.as_bytes());
        let (mut src, skel, cfg) = open_edited(&path, text, format);
        let a = text.find(start).unwrap() as u64;
        let b = a + (text[a as usize..].find(end).unwrap() + end.len()) as u64;
        let detected = Layout::of_range(&src, a, b);
        assert_eq!(detected, layout, "{name}");
        let file = fresh(&format!("{name}.out"));
        let got = replacement(replace_job(&path, &src, (a, b), filter, &file, layout));
        assert_eq!(got, want, "{name}");
        let ndjson_line = format == Format::Ndjson && node.len() == 1;
        let (checked, _) = check_draft(&got, ndjson_line).unwrap();
        assert_eq!(checked, got, "{name}: validated as is");

        let before = all(&src);
        assert_eq!(before, text.as_bytes());
        src.edit(
            &skel,
            &cfg,
            &Op::Replace {
                path: node,
                value: checked,
            },
        )
        .unwrap();
        assert_eq!(src.map.applied().len(), 1, "{name}: one transaction");
        let after = all(&src);
        let expected = format!("{}{want}{}", &text[..a as usize], &text[b as usize..]);
        assert_eq!(
            String::from_utf8(after.clone()).unwrap(),
            expected,
            "{name}"
        );
        for line in expected.split('\n').filter(|_| format == Format::Ndjson) {
            if !line.is_empty() {
                serde_json::from_str::<serde_json::Value>(line).unwrap();
            }
        }
        if format == Format::Json {
            serde_json::from_slice::<serde_json::Value>(&after).unwrap();
        }
        assert!(src.undo().is_some());
        assert_eq!(all(&src), before, "{name}: undo restores every byte");
        assert!(src.redo().is_some());
        assert_eq!(all(&src), after, "{name}: redo");
        assert!(src.undo().is_some());
        assert_eq!(all(&src), before, "{name}: undo again");
    }
}

/// 0 or 2+ outputs, or a result over 16 MiB, fail the run with a clear message, and the
/// output file is gone.
#[test]
fn a_replacement_needs_exactly_one_output() {
    let json = r#"{"a":[1,2,3]}"#;
    let path = tmp("one.json", json.as_bytes());
    let (src, _, _) = open_edited(&path, json, Format::Json);
    for (filter, want) in [
        ("empty", "no output"),
        (".a[] | select(. > 5)", "no output"),
        (".a[]", "more than one output"),
        (". , .", "more than one output"),
        (
            r#"reduce range(25) as $i ("x"; . + .)"#,
            "larger than 16 MiB",
        ),
        ("error(\"boom\")", "boom"),
    ] {
        let file = fresh("one.out");
        let r = run(replace_job(
            &path,
            &src,
            (0, json.len() as u64),
            filter,
            &file,
            Layout::compact(),
        ));
        match &r.outcome {
            Some(Outcome::Error(e)) => assert!(e.contains(want), "{filter}: {e}"),
            o => panic!("{filter}: {o:?}"),
        }
        assert!(!file.exists(), "{filter}: the output file is removed");
    }
    // Cancelled: the output file is gone too.
    let file = fresh("one.out");
    let mut cancelled = false;
    let r = run_with(
        replace_job(
            &path,
            &src,
            (0, json.len() as u64),
            "def f: f; f",
            &file,
            Layout::compact(),
        ),
        CAPS,
        |ev, h| {
            if matches!(ev, QueryEvent::Progress(_)) && !cancelled {
                cancelled = true;
                h.cancel();
            }
        },
    );
    assert_eq!(r.outcome, Some(Outcome::Cancelled));
    assert!(!file.exists());

    let file = fresh("one.out");
    assert_eq!(
        replacement(replace_job(
            &path,
            &src,
            (0, json.len() as u64),
            "first(.a[])",
            &file,
            Layout::compact()
        )),
        "1"
    );
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap()
}

/// A stream over an array exports one array: in order, 0 or N outputs per element, in the
/// array's layout, the same on 1 and 15 threads; a compact array gives a compact file; no
/// outputs give `[]`; Cancel leaves neither the file nor its temporary.
#[test]
fn transformed_export_of_an_array_is_one_valid_array() {
    let n = 3_000;
    let mut json = String::from("{\n  \"items\": [\n");
    for i in 0..n {
        let sep = if i + 1 < n { "," } else { "" };
        json.push_str(&format!("    {{\"id\": {i}, \"v\": 1.50}}{sep}\n"));
    }
    json.push_str("  ]\n}\n");
    let path = tmp("arr.json", json.as_bytes());
    let (src, _, _) = open_edited(&path, &json, Format::Json);
    let a = json.find('[').unwrap() as u64;
    let b = json.rfind(']').unwrap() as u64 + 1;
    let layout = Layout::of_range(&src, a, b);
    assert_eq!(layout, Layout::pretty(b"  ", b"  ", false));
    let array_job = |filter: &str, threads: u32, layout: &Layout| Job {
        offset: a,
        index: None,
        spill: None,
        pieces: vec![Piece {
            buf: Buf::Orig,
            start: a,
            len: b - a,
        }],
        sink: Some(Sink {
            path: PathBuf::new(),
            format: SinkFormat::Array(layout.clone()),
        }),
        ..stream_job(&path, b, Mode::Elements, filter, threads)
    };
    let filter =
        "if .id % 2 == 1 then empty elif .id % 3 == 0 then ({id}, {v}) else {id, w: [.v]} end";
    let mut want = Vec::new();
    for i in 0..n {
        if i % 2 == 1 {
        } else if i % 3 == 0 {
            want.push(serde_json::json!({"id": i}));
            want.push(serde_json::json!({"v": 1.5}));
        } else {
            want.push(serde_json::json!({"id": i, "w": [1.5]}));
        }
    }
    let mut first: Option<String> = None;
    for threads in [1, 15] {
        let out = fresh(&format!("arr.out{threads}.json"));
        let r = run_full(
            array_job(filter, threads, &layout),
            CAPS,
            Some(out.clone()),
            |_, _| {},
        );
        assert_eq!(r.outcome, Some(Outcome::Done { halt: None }));
        let text = read(&out);
        assert!(
            text.starts_with(
                "[\n  {\n    \"id\": 0\n  },\n  {\n    \"v\": 1.50\n  },\n  {\n    \"id\": 2,\n    \"w\": [\n      1.50\n    ]\n  },"
            ),
            "{}",
            &text[..200]
        );
        assert!(text.ends_with("\n  }\n]\n"));
        let got: Vec<serde_json::Value> = serde_json::from_str(&text).unwrap();
        assert_eq!(got, want, "threads {threads}");
        assert!(!client::export_tmp(&out).exists());
        match &first {
            Some(f) => assert_eq!(&text, f, "the same bytes on every thread count"),
            None => first = Some(text),
        }
    }

    // A compact array gives a compact file; no outputs give an empty array.
    let compact = r#"[{"id":1},{"id":2,"x":[true]},{"id":3}]"#;
    let cpath = tmp("carr.json", compact.as_bytes());
    let (csrc, _, _) = open_edited(&cpath, compact, Format::Json);
    let clayout = Layout::of_range(&csrc, 0, compact.len() as u64);
    assert_eq!(clayout, Layout::compact());
    for (filter, want) in [
        (".id", "[1,2,3]\n"),
        ("select(.x) | ., .x", "[{\"id\":2,\"x\":[true]},[true]]\n"),
        ("empty", "[]\n"),
    ] {
        let out = fresh("carr.out.json");
        let mut j = stream_job(&cpath, compact.len() as u64, Mode::Elements, filter, 3);
        j.sink = Some(Sink {
            path: PathBuf::new(),
            format: SinkFormat::Array(clayout.clone()),
        });
        let r = run_full(j, CAPS, Some(out.clone()), |_, _| {});
        assert_eq!(r.outcome, Some(Outcome::Done { halt: None }), "{filter}");
        assert_eq!(read(&out), want, "{filter}");
        std::fs::remove_file(&out).unwrap();
    }

    // An empty pretty array export: `[]` too.
    let out = fresh("arr.empty.json");
    let r = run_full(
        array_job("empty", 2, &layout),
        CAPS,
        Some(out.clone()),
        |_, _| {},
    );
    assert_eq!(r.outcome, Some(Outcome::Done { halt: None }));
    assert_eq!(read(&out), "[]\n");

    // Cancelled: neither the file nor its temporary remains.
    let out = fresh("arr.cancel.json");
    let mut cancelled = false;
    let r = run_full(
        array_job("def f: f; f", 2, &layout),
        CAPS,
        Some(out.clone()),
        |ev, h| {
            if matches!(ev, QueryEvent::Progress(_)) && !cancelled {
                cancelled = true;
                h.cancel();
            }
        },
    );
    assert_eq!(r.outcome, Some(Outcome::Cancelled));
    assert!(!out.exists() && !client::export_tmp(&out).exists());

    // halt: the array is closed where the run stopped.
    let out = fresh("arr.halt.json");
    let r = run_full(
        array_job("if .id == 4 then halt else .id end", 4, &layout),
        CAPS,
        Some(out.clone()),
        |_, _| {},
    );
    assert_eq!(r.outcome, Some(Outcome::Done { halt: Some(0) }));
    assert_eq!(read(&out), "[\n  0,\n  1,\n  2,\n  3\n]\n");
}

/// A transformed NDJSON export: one line per output; a record without output is left out, one
/// with N outputs gives N lines; every line is valid JSON.
#[test]
fn transformed_export_of_ndjson_is_one_line_per_output() {
    let (text, _) = ndjson(20_000);
    let p = tmp("tr.jsonl", text.as_bytes());
    let out = fresh("tr.out.jsonl");
    let filter = r#"if .level == "debug" then empty elif .level == "error" then {i}, {i, again: true} else {i} end"#;
    let r = run_full(
        stream_job(&p, text.len() as u64, Mode::Lines, filter, 6),
        CAPS,
        Some(out.clone()),
        |_, _| {},
    );
    assert_eq!(r.outcome, Some(Outcome::Done { halt: None }));
    let mut want = String::new();
    for i in 0..20_000 {
        match i % 4 {
            3 => {}
            2 => want.push_str(&format!("{{\"i\":{i}}}\n{{\"i\":{i},\"again\":true}}\n")),
            _ => want.push_str(&format!("{{\"i\":{i}}}\n")),
        }
    }
    let got = read(&out);
    assert_eq!(got, want);
    assert_eq!(got.lines().count(), 20_000);
    for line in got.lines() {
        serde_json::from_str::<serde_json::Value>(line).unwrap();
    }
    assert!(!client::export_tmp(&out).exists());
}

/// Throughput on `testdata/log_1g.jsonl` (run with `--ignored --nocapture`, release): 1 thread
/// vs the default count, with and without the prefilter.
#[test]
#[ignore]
fn measure_stream_throughput() {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/log_1g.jsonl");
    let len = std::fs::metadata(&p).expect("testdata/log_1g.jsonl").len();
    let n = jv_core::jq::default_threads();
    let filters = [
        ("25 % match", r#"select(.level == "error") | .msg"#),
        ("1 match", r#"select(.user == "u2530000@pelda.hu") | .ts"#),
        ("every record", "{ts, city}"),
    ];
    println!(
        "{:<14} {:>7} {:>9} {:>11} {:>9} {:>10}",
        "filter", "threads", "prefilter", "outputs", "MiB/s", "peak RSS"
    );
    for (name, f) in filters {
        for threads in [1, n] {
            for pf in [false, true] {
                let mut j = stream_job(&p, len, Mode::Lines, f, threads);
                j.prefilter = if pf {
                    jv_core::jq::mutation::stream_literal(f)
                } else {
                    None
                };
                if pf && j.prefilter.is_none() {
                    continue;
                }
                let r = run_with(j, CAPS, |_, _| {});
                assert!(
                    matches!(r.outcome, Some(Outcome::Done { .. })),
                    "{:?}",
                    r.outcome
                );
                let mibs = len as f64 / r.elapsed.as_secs_f64() / (1u64 << 20) as f64;
                println!(
                    "{name:<14} {threads:>7} {:>9} {:>11} {mibs:>9.0} {:>7} MiB",
                    if pf { "yes" } else { "no" },
                    r.progress.outputs,
                    r.max_rss >> 20
                );
            }
        }
    }
}

// ---------------- element-wise mutation (F4-2) ----------------

/// Runs an element-wise mutation through the worker and applies its edits file as one batch,
/// as the parent will: (the document after it, or the run's error; the run).
fn mutate_via_worker(
    name: &str,
    text: &str,
    format: Format,
    filter: &str,
    threads: u32,
    prefilter: Option<Literal>,
) -> (Result<String, String>, Run) {
    let path = tmp(name, text.as_bytes());
    let (mut src, skel, cfg) = open_edited(&path, text, format);
    let keys = match format {
        Format::Json => mutation::recognize(filter).unwrap().keys,
        Format::Ndjson => Vec::new(),
    };
    let target = edits::target(&src, &skel, &cfg, &keys).unwrap();
    let file = fresh(&format!("{name}.edits"));
    let (pieces, add) = src.snapshot(target.start, target.end);
    let mode = match format {
        Format::Json => Mode::Elements,
        Format::Ndjson => Mode::Lines,
    };
    let mut j = stream_job(&path, 0, mode, filter, threads);
    j.offset = target.start;
    j.pieces = pieces;
    j.add = add;
    j.prefilter = prefilter;
    j.sink = Some(Sink {
        path: file.clone(),
        format: SinkFormat::Edits(edits::spec(&src, &target, &keys)),
    });
    let r = run(j);
    let res = match &r.outcome {
        Some(Outcome::Done { halt: None }) => {
            let ops = edits::load(&src, &skel, &cfg, &target, &file).unwrap();
            std::fs::remove_file(&file).unwrap();
            if !ops.is_empty() {
                src.edit_many(&skel, &cfg, &ops, "jq").unwrap();
            }
            Ok(String::from_utf8(all(&src)).unwrap())
        }
        Some(Outcome::Error(e)) => {
            assert!(!file.exists(), "the edits file is removed");
            Err(e.clone())
        }
        o => panic!("{filter}: {o:?}"),
    };
    (res, r)
}

/// A pretty document `{"meta": …, "items": [ {"id":…,"score":…,"tag":…}, … ]}`; `score`
/// gives each item's score.
fn items(n: usize, score: impl Fn(usize) -> usize) -> String {
    let mut s = String::from("{\n  \"meta\": {\"n\": 1},\n  \"items\": [\n");
    for i in 0..n {
        let sep = if i + 1 < n { "," } else { "" };
        s.push_str(&format!(
            "    {{\"id\": {i}, \"score\": {}, \"tag\": \"t{}\"}}{sep}\n",
            score(i),
            i % 5
        ));
    }
    s.push_str("  ]\n}\n");
    s
}

/// Only the changed records change, byte for byte; any thread count gives the same edits.
#[test]
fn a_mutation_through_the_worker_edits_only_the_changed_records() {
    let text = items(60_000, |i| i * 2); // ~3 MiB: several batches
    let want = items(60_000, |i| if i % 7 == 0 { i * 2 + 1 } else { i * 2 });
    let filter = "(.items[] | select(.id % 7 == 0)).score |= . + 1";
    for threads in [1, 4] {
        let (res, r) = mutate_via_worker("mut.json", &text, Format::Json, filter, threads, None);
        assert_eq!(r.progress.records, 60_000);
        assert_eq!(
            r.progress.outputs,
            60_000_u64.div_ceil(7),
            "changed records"
        );
        assert!(res.unwrap() == want, "threads {threads}");
    }
}

/// `|=` as jaq has it: 0 outputs delete the element, 2+ outputs all take its place.
#[test]
fn a_mutation_with_zero_and_several_outputs_follows_jaq() {
    let text = "{\"u\": [1, 2, 3, 4], \"v\": 0}\n";
    let filter = ".u[] |= (if . % 2 == 0 then empty else (., . * 10) end)";
    let (res, _) = mutate_via_worker("many.json", text, Format::Json, filter, 2, None);
    assert_eq!(res.unwrap(), "{\"u\": [1, 10, 3, 30], \"v\": 0}\n");
    let lines = "{\"a\":1}\n{\"a\":2}\n{\"a\":3}\n";
    let filter = "if .a == 2 then empty elif .a == 3 then (., {b: 1}) else . end";
    let (res, _) = mutate_via_worker("many.jsonl", lines, Format::Ndjson, filter, 2, None);
    assert_eq!(res.unwrap(), "{\"a\":1}\n{\"a\":3}\n{\"b\":1}\n");
}

/// The number prefilter skips lines without the number, yet keeps `2.5e3` (equal to 2500).
#[test]
fn the_number_prefilter_keeps_other_spellings() {
    let (mut text, _) = ndjson(30_000);
    text.push_str("{\"i\":2.5e3,\"level\":\"x\",\"msg\":\"m\"}\n");
    let filter = "(select(.i == 2500)).msg |= \"found\"";
    let (res, r) = mutate_via_worker(
        "num.jsonl",
        &text,
        Format::Ndjson,
        filter,
        4,
        Some(Literal::Int(2500)),
    );
    let res = res.unwrap();
    assert!(r.progress.skipped > 25_000, "{:?}", r.progress);
    assert!(!r.progress.prefilter_off);
    assert_eq!(r.progress.outputs, 2);
    let want_line = text.lines().nth(2500).unwrap().replace(
        "\"msg\":\"request /api/items/2500 done\"",
        "\"msg\":\"found\"",
    );
    assert!(res.lines().nth(2500) == Some(want_line.as_str()));
    assert!(res.ends_with("{\"i\":2.5e3,\"level\":\"x\",\"msg\":\"found\"}\n"));
    assert_eq!(
        res.len(),
        text.len() + 2 * "found".len() - "request /api/items/2500 done".len() - "m".len()
    );
}

/// The first failing element in file order fails the run, whatever the thread count; so do
/// too many edits; nothing is left behind.
#[test]
fn a_failing_mutation_changes_nothing() {
    let text = items(30_000, |i| i);
    let filter = ".items[] |= (if .id == 7 or .id == 25000 then error(\"bad \\(.id)\") else . end)";
    for threads in [1, 4] {
        let (res, _) = mutate_via_worker("fail.json", &text, Format::Json, filter, threads, None);
        let e = res.unwrap_err();
        assert!(e.starts_with("element 7 (at byte "), "{e}");
        assert!(
            e.contains("bad 7") && e.ends_with("nothing was changed"),
            "{e}"
        );
    }
    let plus = ".items[] |= (.score += 1)";
    let text = items(10_001, |i| i);
    let (res, _) = mutate_via_worker("over.json", &text, Format::Json, plus, 4, None);
    assert!(res.unwrap_err().contains("more than 10000 edits"));
    // Exactly the limit is fine.
    let text = items(10_000, |i| i);
    let (res, r) = mutate_via_worker("limit.json", &text, Format::Json, plus, 4, None);
    assert!(res.unwrap() == items(10_000, |i| i + 1));
    assert_eq!(r.progress.outputs, 10_000);
    // A node run cannot write edits.
    let p = tmp("single.json", b"[1]");
    let mut j = job(&p, 0, 3, ".[] |= 2");
    j.sink = Some(Sink {
        path: fresh("single.edits"),
        format: SinkFormat::Edits(Default::default()),
    });
    assert!(matches!(run(j).outcome, Some(Outcome::Error(ref e)) if e.contains("stream mode")));
}

/// A prefilter that lets most records through switches itself off after 64 MiB; the results
/// stay the same.
#[test]
fn a_useless_prefilter_switches_itself_off() {
    let (text, _) = ndjson(900_000); // ~86 MiB, "x" in almost every line
    let p = tmp("off.jsonl", text.as_bytes());
    let filter = "select(.level == \"x\") | .i";
    let mut j = stream_job(&p, text.len() as u64, Mode::Lines, filter, 4);
    j.prefilter = Some(Literal::Str(b"x".to_vec()));
    let r = run(j);
    assert_eq!(r.outcome, Some(Outcome::Done { halt: None }));
    assert!(r.progress.prefilter_off, "{:?}", r.progress);
    assert_eq!(r.progress.outputs, 0);
    assert!(r.progress.skipped < 900_000 / 20, "{:?}", r.progress);
    let _ = std::fs::remove_file(&p);
}

/// Wall time of a 10,000-edit mutation: the worker run, and loading + planning + applying its
/// edits (dense: every element changes; sparse: one in 20).
/// `cargo test --release -p jv-app --test jq_worker -- --ignored measure_mutation --nocapture`
#[test]
#[ignore]
fn measure_mutation() {
    for (name, n, every, mode) in [
        ("dense", 10_000usize, 1usize, SrcMode::Mmap),
        ("dense", 10_000, 1, SrcMode::Pread),
        ("sparse", 200_000, 20, SrcMode::Mmap),
        ("sparse", 200_000, 20, SrcMode::Pread),
    ] {
        let text = items(n, |i| i);
        let path = tmp(&format!("measure-{name}.json"), text.as_bytes());
        let (_, skel, cfg) = open_edited(&path, &text, Format::Json);
        let mut src = EditedSource::new(Source::open(&path, mode).unwrap());
        let filter = format!("(.items[] | select(.id % {every} == 0)).score |= . + 1");
        let keys = mutation::recognize(&filter).unwrap().keys;
        let target = edits::target(&src, &skel, &cfg, &keys).unwrap();
        let file = fresh(&format!("measure-{name}.edits"));
        let (pieces, add) = src.snapshot(target.start, target.end);
        let mut j = stream_job(&path, 0, Mode::Elements, &filter, 4);
        j.offset = target.start;
        j.pieces = pieces;
        j.add = add;
        j.sink = Some(Sink {
            path: file.clone(),
            format: SinkFormat::Edits(edits::spec(&src, &target, &keys)),
        });
        let r = run(j);
        assert_eq!(r.outcome, Some(Outcome::Done { halt: None }));
        let t = Instant::now();
        let ops = edits::load(&src, &skel, &cfg, &target, &file).unwrap();
        let loaded = t.elapsed();
        let planned = src.plan_many(&skel, &cfg, &ops, "jq").unwrap();
        let plan = t.elapsed() - loaded;
        src.apply_planned(&cfg, planned).unwrap();
        let apply = t.elapsed() - loaded - plan;
        println!(
            "{name:<7} {mode:?} {:>7} records {:>6} edits  worker {:>6.0} ms  load+verify {:>5.0} ms  \
             plan {:>5.0} ms  apply {:>5.1} ms",
            n,
            ops.len(),
            r.elapsed.as_secs_f64() * 1e3,
            loaded.as_secs_f64() * 1e3,
            plan.as_secs_f64() * 1e3,
            apply.as_secs_f64() * 1e3
        );
        let _ = std::fs::remove_file(&file);
    }
}

// ---------------- whole-document (lazy) mutations, F4-3 ----------------

/// A `Document` job over the edited view of `path` (8 MiB materialization limit); the index
/// snapshot and the edits file are scratch files in `dir`: (job, snapshot, edits file).
fn document_job(
    dir: &Path,
    name: &str,
    path: &Path,
    src: &EditedSource,
    skel: &jv_core::index::Skeleton,
    cfg: &IndexConfig,
    filter: &str,
) -> (Job, PathBuf, PathBuf) {
    let index = dir.join(format!("{name}.skel"));
    jv_core::jq::lazy::snapshot::write(src, skel, cfg, &index).unwrap();
    let file = dir.join(format!("{name}.edits"));
    let (pieces, add) = src.snapshot(0, src.len());
    let mut j = stream_job(path, 0, Mode::Document, filter, 1);
    j.limits.input = NODE_LIMIT;
    j.pieces = pieces;
    j.add = add;
    j.index = Some(index.clone());
    j.sink = Some(Sink {
        path: file.clone(),
        format: SinkFormat::Edits(Default::default()),
    });
    (j, index, file)
}

/// Runs `filter` on the whole document through the worker and applies its edits as the
/// parent will; `pre` edits the document first (the worker sees the edited view). The
/// snapshot is always gone afterwards, and so is the edits file after an error.
fn lazy_via_worker(
    name: &str,
    text: &str,
    filter: &str,
    pre: &[Op],
) -> (Result<String, String>, Run) {
    let path = tmp(name, text.as_bytes());
    let dir = path.parent().unwrap().to_owned();
    let (mut src, skel, cfg) = open_edited(&path, text, Format::Json);
    if !pre.is_empty() {
        src.edit_many(&skel, &cfg, pre, "pre").unwrap();
    }
    let (j, index, file) = document_job(&dir, name, &path, &src, &skel, &cfg, filter);
    let r = run(j);
    assert!(!index.exists(), "{filter}: the index snapshot is removed");
    let res = match &r.outcome {
        Some(Outcome::Done { halt: None }) => {
            let target = edits::document_target(&src);
            let ops = edits::load(&src, &skel, &cfg, &target, &file).unwrap();
            std::fs::remove_file(&file).unwrap();
            if !ops.is_empty() {
                src.edit_many(&skel, &cfg, &ops, "jq").unwrap();
            }
            Ok(String::from_utf8(all(&src)).unwrap())
        }
        Some(Outcome::Error(e)) => {
            assert!(!file.exists(), "{filter}: the edits file is removed");
            Err(e.clone())
        }
        o => panic!("{filter}: {o:?}"),
    };
    (res, r)
}

/// jaq in this process on the whole text: its single output as a JSON value.
fn jaq_value(text: &str, filter: &str) -> serde_json::Value {
    let p = jv_core::jq::engine::Program::compile(filter).unwrap();
    let input = jv_core::jq::val::parse(text.as_bytes(), 1024).unwrap();
    let mut outs = Vec::new();
    p.run(input, |o| {
        let mut t = Vec::new();
        assert!(jv_core::jq::write::write(
            &o,
            jv_core::jq::write::Style::COMPACT,
            usize::MAX,
            &mut t
        ));
        outs.push(t);
        true
    });
    assert_eq!(outs.len(), 1, "{filter}");
    serde_json::from_slice(&outs[0]).unwrap()
}

fn value_of(text: &str) -> serde_json::Value {
    serde_json::from_str(text).unwrap()
}

/// Any filter on a big document (beyond the small limit, so lazy) through the worker gives
/// jaq's value; the element engine (1 and 15 threads) gives the same bytes on an element-wise
/// filter; the worker sees the edited view.
#[test]
fn a_lazy_mutation_through_the_worker_follows_jaq() {
    let text = items(60_000, |i| i * 2); // ~3 MiB
    for filter in [
        r#".meta.n = 2"#,
        r#"(.items[] | select(.id % 1000 == 0)).score |= 0"#,
        r#"del(.items[5], .items[7])"#,
        r#".items += [{"id": -1}] | .meta += {"m": true}"#,
        r#".items[100:103] |= [{"x": 1}]"#,
        r#"walk(if type == "object" and .id == 7 then .tag = "seven" else . end)"#,
        r#"if (.items | length) > 1000 and (.items | has(59999)) then .big = true else . end"#,
        r#"setpath(["items", 2, "score"]; null) | delpaths([["items", 3]])"#,
        r#".items[] |= (if .id == 9 then {"copy": 9} elif .id == 11 then empty else . end)"#,
        r#".items |= (.[:2] + [0] + .[2:])"#,
    ] {
        let (res, _) = lazy_via_worker("lazy.json", &text, filter, &[]);
        let got = res.unwrap_or_else(|e| panic!("{filter}: {e}"));
        assert!(value_of(&got) == jaq_value(&text, filter), "{filter}");
    }
    // Element engine == lazy engine, byte for byte.
    let filter = r#"(.items[] | select(.id % 1000 == 0)).score |= . + 1"#;
    let (lazy, r) = lazy_via_worker("cross.json", &text, filter, &[]);
    assert_eq!(r.progress.records, 1);
    let lazy = lazy.unwrap();
    for threads in [1, 15] {
        let (elem, _) =
            mutate_via_worker("cross-e.json", &text, Format::Json, filter, threads, None);
        assert!(elem.unwrap() == lazy, "threads {threads}");
    }
    // The worker sees the edited view: pieces, add buffer and the flattened index.
    let new = r#"{"id": 2, "score": [1, 2, 3], "tag": "edited"}"#;
    let pre = [Op::Replace {
        path: vec![0, 1, 2],
        value: new.into(),
    }];
    let filter = r#".items[2].score[] |= . * 10 | .items[2].n = 1"#;
    let (res, _) = lazy_via_worker("pre.json", &text, filter, &pre);
    let edited = text.replacen(r#"{"id": 2, "score": 4, "tag": "t2"}"#, new, 1);
    assert!(edited != text);
    assert!(value_of(&res.unwrap()) == jaq_value(&edited, filter));
}

/// Rebuilding or materializing a container beyond 8 MiB fails cleanly (no memory-limit kill),
/// pointing to an in-place update or Transformed export; nothing is left behind.
#[test]
fn a_lazy_mutation_refuses_to_materialize_a_big_container() {
    let text = items(250_000, |i| i); // ~11 MiB
    assert!(text.len() > 9 << 20);
    for filter in [
        r#".items |= map(. + {"x": 1})"#,
        r#".items |= sort_by(.score)"#,
        r#".n = (.items | tojson | length)"#,
        r#"to_entries | from_entries"#,
        r#".items = [.items[] | select(.id > 0)]"#,
    ] {
        let (res, r) = lazy_via_worker("huge.json", &text, filter, &[]);
        let e = res.unwrap_err();
        assert!(e.contains("materialize more than 8 MiB"), "{filter}: {e}");
        assert!(e.contains("Transformed export"), "{filter}: {e}");
        assert!(r.max_rss < MEMORY_LIMIT, "{filter}");
    }
    // The same document updated in place is fine.
    let filter = r#".items[] |= (if .id == 3 then .score = -3 else . end)"#;
    let (res, _) = lazy_via_worker("huge-ok.json", &text, filter, &[]);
    assert!(
        res.unwrap()
            .contains(r#"{"id": 3, "score": -3, "tag": "t3"}"#)
    );
    // So is a rebuilt container whose result stays within the limit.
    let (res, _) = lazy_via_worker("huge-map.json", &text, ".items |= map(.score)", &[]);
    assert!(value_of(&res.unwrap())["items"].as_array().unwrap().len() == 250_000);
}

/// `walk(f)` changing more than 10,000 values stops at the edit limit; exactly 10,000 pass.
#[test]
fn a_lazy_walk_stops_at_the_edit_limit() {
    let doc = |n: usize| {
        let mut s = String::from("{\"pad\": \"x\", \"list\": [\n");
        for i in 0..n {
            let sep = if i + 1 < n { "," } else { "" };
            s.push_str(&format!("  {{\"k\": \"{i:0>40}\", \"n\": 1}}{sep}\n"));
        }
        s.push_str("]}\n");
        s
    };
    let walk = r#"walk(if type == "number" then . + 1 else . end)"#;
    let over = doc(10_001);
    assert!(over.len() > 256 << 10);
    let (res, _) = lazy_via_worker("walk-over.json", &over, walk, &[]);
    let e = res.unwrap_err();
    assert!(e.contains("more than 10000 edits"), "{e}");
    let text = doc(10_000);
    let (res, _) = lazy_via_worker("walk-limit.json", &text, walk, &[]);
    assert!(res.unwrap() == text.replace(r#""n": 1}"#, r#""n": 2}"#));
}

/// Cancel during a lazy run: neither the index snapshot nor the edits file remains, and the
/// document's directory holds the document alone, unchanged (no sidecar either).
#[test]
fn cancelling_a_lazy_mutation_leaves_nothing() {
    let text = items(20_000, |i| i);
    let dir = jv_core::scratch::root().join(format!("jv-jq-cancel-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("cancel.json");
    std::fs::write(&path, &text).unwrap();
    let (src, skel, cfg) = open_edited(&path, &text, Format::Json);
    let filter = r#".items[0] |= (reduce range(1e9) as $i (.; .))"#;
    let (j, index, file) = document_job(&dir, "cancel", &path, &src, &skel, &cfg, filter);
    assert!(index.exists());
    let mut since = None;
    let mut cancelled = false;
    let r = run_with(j, CAPS, |ev, h| match ev {
        QueryEvent::Compiled { .. } => since = Some(Instant::now()),
        QueryEvent::Progress(_)
            if !cancelled
                && since.is_some_and(|t: Instant| t.elapsed() > Duration::from_millis(300)) =>
        {
            cancelled = true;
            h.cancel();
        }
        _ => {}
    });
    assert_eq!(r.outcome, Some(Outcome::Cancelled));
    assert!(!index.exists() && !file.exists());
    let names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["cancel.json"], "nothing beside the document");
    drop(src);
    assert!(std::fs::read_to_string(&path).unwrap() == text);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A snapshot of another document, or none, is refused; the snapshot is removed anyway.
#[test]
fn a_lazy_mutation_needs_a_matching_snapshot() {
    let text = items(100, |i| i);
    let path = tmp("snap.json", text.as_bytes());
    let dir = path.parent().unwrap().to_owned();
    let (src, skel, cfg) = open_edited(&path, &text, Format::Json);
    let (mut j, index, _) = document_job(&dir, "snap", &path, &src, &skel, &cfg, ".meta.n = 2");
    // The view the job describes is shorter than the snapshot's document.
    j.pieces = vec![Piece {
        buf: Buf::Orig,
        start: 0,
        len: 10,
    }];
    let r = run(j);
    assert!(
        matches!(r.outcome, Some(Outcome::Error(ref e)) if e.contains("snapshot")),
        "{:?}",
        r.outcome
    );
    assert!(!index.exists());
    let (mut j, index, _) = document_job(&dir, "snap2", &path, &src, &skel, &cfg, ".meta.n = 2");
    j.index = None;
    let r = run(j);
    assert!(
        matches!(r.outcome, Some(Outcome::Error(ref e)) if e.contains("index")),
        "{:?}",
        r.outcome
    );
    let _ = std::fs::remove_file(index);
}

// ---------------- transformed export of a whole-file mutation ----------------

/// A mutation's transformed export through the worker: the new document, or the error (then
/// neither the export nor its temporary exists).
fn transform_via_worker(
    name: &str,
    text: &str,
    format: Format,
    filter: &str,
    threads: u32,
    prefilter: Option<Literal>,
) -> (Result<String, String>, Run) {
    let path = tmp(name, text.as_bytes());
    let (src, skel, cfg) = open_edited(&path, text, format);
    let keys = match format {
        Format::Json => mutation::recognize(filter).unwrap().keys,
        Format::Ndjson => Vec::new(),
    };
    let target = edits::target(&src, &skel, &cfg, &keys).unwrap();
    let (pieces, add) = src.snapshot(target.start, target.end);
    let mode = match format {
        Format::Json => Mode::Elements,
        Format::Ndjson => Mode::Lines,
    };
    let mut j = stream_job(&path, 0, mode, filter, threads);
    j.offset = target.start;
    j.pieces = pieces;
    j.add = add;
    j.prefilter = prefilter;
    j.sink = Some(Sink {
        path: PathBuf::new(),
        format: SinkFormat::Transformed(Box::new(
            edits::transform_spec(&src, &target, &keys).unwrap(),
        )),
    });
    let out = fresh(&format!("{name}.out"));
    let r = run_full(j, CAPS, Some(out.clone()), |_, _| {});
    let res = match &r.outcome {
        Some(Outcome::Done { halt: None }) => {
            let s = std::fs::read_to_string(&out).unwrap();
            std::fs::remove_file(&out).unwrap();
            Ok(s)
        }
        Some(Outcome::Error(e)) => {
            assert!(!out.exists(), "no export after an error");
            assert!(
                !client::export_tmp(&out).exists(),
                "no temporary after an error"
            );
            Err(e.clone())
        }
        o => panic!("{filter}: {o:?}"),
    };
    (res, r)
}

/// Far beyond the 10,000-edit limit of a mutation: the new file is exactly what the edits
/// would give (untouched elements byte for byte, the rest of the document copied), with any
/// thread count.
#[test]
fn a_transformed_export_has_no_edit_limit() {
    let text = items(60_000, |i| i * 2);
    let want = items(60_000, |i| i * 2 + 1);
    let filter = ".items[] |= (.score += 1)";
    let (res, _) = mutate_via_worker("tx-limit.json", &text, Format::Json, filter, 4, None);
    assert!(res.unwrap_err().contains("Transformed export (whole file)"));
    for threads in [1, 4] {
        let (res, r) = transform_via_worker("tx.json", &text, Format::Json, filter, threads, None);
        let res = res.unwrap();
        if res != want {
            std::fs::write("/tmp/got.json", &res).unwrap();
            std::fs::write("/tmp/want.json", &want).unwrap();
        }
        assert!(res == want, "{threads} threads");
        assert_eq!(r.progress.outputs, 60_000);
    }
    // A sparse change keeps every other byte, like the edits do.
    let filter = "(.items[] | select(.id % 7 == 0)).score |= . + 1";
    let (by_edits, _) = mutate_via_worker("tx-s.json", &text, Format::Json, filter, 4, None);
    let (res, r) = transform_via_worker("tx-s.json", &text, Format::Json, filter, 4, None);
    assert!(res.unwrap() == by_edits.unwrap());
    assert_eq!(r.progress.outputs, 60_000 / 7 + 1);
}

/// Deleted elements are left out, several results take one element's place, the layout is the
/// array's (pretty or compact, at the root or under keys); the value is jaq's.
#[test]
fn a_transformed_export_follows_jaq() {
    let pretty = items(3_000, |i| i);
    let compact = format!(
        "{{\"a\":{{\"b\":[{}]}},\"z\":true}}",
        (0..3_000)
            .map(|i| format!("{{\"id\":{i},\"v\":[{i}]}}"))
            .collect::<Vec<_>>()
            .join(",")
    );
    let root = format!(
        "[\n{}\n]\n",
        (0..3_000)
            .map(|i| format!("\t{{\"id\": {i}}}"))
            .collect::<Vec<_>>()
            .join(",\n")
    );
    for (text, filter) in [
        (&pretty, "del(.items[] | select(.id % 3 == 0))"),
        (
            &pretty,
            ".items[] |= (if .id % 2 == 0 then (., {\"copy\": .id}) else . end)",
        ),
        (
            &pretty,
            ".items |= map(select(.id > 10) | {id, s: (.score * 2)})",
        ),
        (&compact, ".a.b[] |= (.v += [1] | .n = \"x\")"),
        (&compact, "del(.a.b[] | select(.id < 2999))"),
        (&root, ".[] |= {id: (.id + 1), more: {deep: [1, 2]}}"),
        (&root, "del(.[])"),
    ] {
        let (res, _) = transform_via_worker("tx-jaq.json", text, Format::Json, filter, 4, None);
        let res = res.unwrap();
        assert!(
            value_of(&res) == jaq_value(text, filter),
            "{filter}: {res:.300}"
        );
        if !res.contains('\n') || text.ends_with('\n') {
            assert_eq!(res.ends_with('\n'), text.ends_with('\n'), "{filter}");
        }
    }
    // Layouts: a pretty array keeps its indentation, a compact one stays on one line; replaced
    // values go into the element's own bytes, a new key rewrites the element in its layout.
    let (res, _) = transform_via_worker(
        "tx-lay.json",
        &root,
        Format::Json,
        ".[] |= (if .id == 1 then .x = 1 elif .id == 2 then .id = 20 else . end)",
        1,
        None,
    );
    let want = root
        .replace("\t{\"id\": 1}", "\t{\"id\":1,\"x\":1}")
        .replace("\t{\"id\": 2}", "\t{\"id\": 20}");
    assert!(res.unwrap() == want);
    let (res, _) = transform_via_worker(
        "tx-cmp.json",
        &compact,
        Format::Json,
        "del(.a.b[] | select(.id > 0))",
        1,
        None,
    );
    assert_eq!(
        res.unwrap(),
        "{\"a\":{\"b\":[{\"id\":0,\"v\":[0]}]},\"z\":true}"
    );
    let (res, _) = transform_via_worker("tx-empty.json", &root, Format::Json, "del(.[])", 1, None);
    assert_eq!(res.unwrap(), "[]\n");
}

/// NDJSON: a record per line (none: the line goes, N results: N lines); lines the prefilter
/// skips are copied, not dropped; untouched lines keep their bytes.
#[test]
fn a_transformed_ndjson_export_keeps_every_untouched_line() {
    let (text, _) = ndjson(30_000);
    let filter = "(select(.i == 2500)).msg |= \"found\"";
    let (res, r) = transform_via_worker(
        "tx.jsonl",
        &text,
        Format::Ndjson,
        filter,
        4,
        Some(Literal::Int(2500)),
    );
    assert!(r.progress.skipped > 25_000, "{:?}", r.progress);
    let (by_edits, _) = mutate_via_worker(
        "tx.jsonl",
        &text,
        Format::Ndjson,
        filter,
        4,
        Some(Literal::Int(2500)),
    );
    assert!(res.unwrap() == by_edits.unwrap());
    let filter = "if .i % 3 == 0 then empty elif .i % 3 == 1 then (., {i: -.i}) else .i += 1 end";
    let (res, r) = transform_via_worker("tx2.jsonl", &text, Format::Ndjson, filter, 4, None);
    let res = res.unwrap();
    assert_eq!(r.progress.outputs, 30_000);
    let want: Vec<String> = text
        .lines()
        .flat_map(|l| {
            let mut v = value_of(l);
            let i = v["i"].as_i64().unwrap();
            match i % 3 {
                0 => vec![],
                1 => vec![l.to_owned(), format!("{{\"i\":{}}}", -i)],
                _ => {
                    v["i"] = (i + 1).into();
                    vec![serde_json::to_string(&v).unwrap()]
                }
            }
        })
        .collect();
    let got: Vec<&str> = res.lines().collect();
    assert_eq!(got.len(), want.len());
    for (g, w) in got.iter().zip(&want) {
        assert!(value_of(g) == value_of(w), "{g} vs {w}");
    }
    assert!(
        res.contains(text.lines().nth(1).unwrap()),
        "untouched lines keep their bytes"
    );
    // CRLF documents keep CRLF.
    let crlf = "{\"a\":1}\r\n{\"a\":2}\r\n";
    let (res, _) = transform_via_worker("tx3.jsonl", crlf, Format::Ndjson, ".a += 1", 1, None);
    assert_eq!(res.unwrap(), "{\"a\":2}\r\n{\"a\":3}\r\n");
}

/// The first failing record fails the run and leaves nothing behind.
#[test]
fn a_failing_transformed_export_writes_nothing() {
    let text = items(30_000, |i| i);
    let filter = ".items[] |= (if .id == 25000 then error(\"bad \\(.id)\") else . end)";
    for threads in [1, 4] {
        let (res, _) =
            transform_via_worker("tx-f.json", &text, Format::Json, filter, threads, None);
        let e = res.unwrap_err();
        assert!(e.starts_with("element 25000 (at byte "), "{e}");
        assert!(
            e.contains("bad 25000") && e.ends_with("nothing was written"),
            "{e}"
        );
    }
}

/// QA 1: the document is `<target>.tmp`. The export's scratch file must be a new file, never the
/// document (it was truncated under the worker, and the cleanup deleted it).
#[test]
fn export_never_writes_into_a_document_named_like_its_scratch_file() {
    let src = tmp("scratch.json.tmp", b"{\"a\":[1,2,3]}");
    let out = src.with_file_name("scratch.json");
    let _ = std::fs::remove_file(&out);
    let r = run_full(job(&src, 0, 13, ".a[]"), CAPS, Some(out.clone()), |_, _| {});
    assert_eq!(r.outcome, Some(Outcome::Done { halt: None }));
    assert_eq!(std::fs::read(&src).unwrap(), b"{\"a\":[1,2,3]}");
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "1\n2\n3\n");
    assert!(!src.with_file_name("scratch.json.1.tmp").exists());
    let _ = std::fs::remove_file(&out);
    let _ = std::fs::remove_file(&src);
}
