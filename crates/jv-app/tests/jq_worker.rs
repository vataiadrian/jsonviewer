//! The `--jq-worker` process with the real binary: results, Cancel, contained crashes (stack
//! overflow, memory limit), deep input, output caps, and the logical (edited) view.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use jv_core::edit::ops::Op;
use jv_core::edit::{Buf, EditedSource, Piece};
use jv_core::jq::client::{self, Caps, Outcome, QueryEvent};
use jv_core::jq::proto::{Job, Limits, MAX_FRAME, Mode};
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
}

/// Runs a job to its end; `act` sees every event and the handle (for Cancel).
fn run_with(
    job: Job,
    caps: Caps,
    mut act: impl FnMut(&QueryEvent, &client::QueryHandle),
) -> Run {
    let t = Instant::now();
    let h = client::spawn(exe(), job, caps, || {}).unwrap();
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
            QueryEvent::Progress(p) => r.max_rss = r.max_rss.max(p.rss),
            QueryEvent::Finished(o) => {
                r.outcome = Some(o);
                r.elapsed = t.elapsed();
                return r;
            }
            QueryEvent::Compiled { .. } | QueryEvent::RecordError { .. } => {}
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
    assert!(r.offsets.iter().all(|&o| o == a), "outputs carry the node offset");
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
    let r = run_with(whole("loop.json", "null", "def f: f; f"), CAPS, |ev, h| {
        match ev {
            QueryEvent::Compiled { .. } => since_compile = Some(Instant::now()),
            QueryEvent::Progress(_)
                if cancelled_at.is_none()
                    && since_compile.is_some_and(|t| t.elapsed() > Duration::from_millis(300)) =>
            {
                cancelled_at = Some(Instant::now());
                h.cancel();
            }
            _ => {}
        }
    });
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
    let r = run_with(whole("tcap.json", "null", r#"range(30) | "abcdefghij""#), caps, |_, _| {});
    assert_eq!(r.outputs.len(), 4, "4 × 12 bytes fit in 50");
    assert_eq!(r.dropped, 26);
}

#[test]
fn input_over_the_limit_is_refused() {
    let mut j = whole("big.json", &format!("[{}]", "1,".repeat(100) + "1"), "length");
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
    src.edit(&skel, &cfg, &Op::Delete {
        path: vec![0, 0, 3],
    })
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
