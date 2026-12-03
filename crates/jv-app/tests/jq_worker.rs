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
use jv_core::jq::layout::Layout;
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
    let dir = std::env::temp_dir().join(format!("jv-jq-{}", std::process::id()));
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
    with.prefilter = jv_core::jq::prefilter::derive(filter);
    assert_eq!(with.prefilter.as_deref(), Some(&b"error"[..]));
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
                    jv_core::jq::prefilter::derive(f)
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
