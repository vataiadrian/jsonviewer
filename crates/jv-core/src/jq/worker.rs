//! The `--jq-worker` process: reads one job from stdin, writes messages to stdout
//! ([`super::proto`]). Everything here may die at any moment (stack overflow, memory limit,
//! kill on Cancel); the parent classifies the exit.

use super::engine::{Program, RunEnd};
use super::proto::{self, Job, Mode, Msg, Output, Progress};
use super::sink::SinkWriter;
use super::{lazy, sandbox, stream, val, write};
use crate::edit::reader::PieceReader;
use crate::edit::{EditedSource, PieceTable};
use crate::source::{Mode as SourceMode, Source};
use std::io::{self, BufWriter, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Stack of the thread that parses, runs jaq and drops the values: reserved, committed only as
/// used. Measured need (release, `jq_worker::measure_stack_per_level`) on a 1024-deep input:
/// ≤ 1.1 KB per level (`tojson`; `walk` 0.9, `paths` 0.5, parse + drop + write 0.14), so 1024
/// levels need ~1.1 MiB — more than a default 1 MiB Windows thread. A jq-defined recursive
/// function costs ~3.5 KB per call: 64 MiB allows ~18,000 calls, and a runaway recursion
/// overflows it quickly, well below the memory limit.
pub const STACK: usize = 64 << 20;
/// The parent closed our stdin (or died).
pub const EXIT_PARENT_GONE: i32 = 70;
/// The job could not be read.
pub const EXIT_BAD_JOB: i32 = 71;
/// The limits could not be applied; nothing ran.
pub const EXIT_NO_SANDBOX: i32 = 72;

/// Longest error text sent in one message.
const MAX_TEXT: usize = 64 << 10;

#[derive(Default)]
pub(super) struct Stats {
    pub bytes: AtomicU64,
    pub records: AtomicU64,
    pub outputs: AtomicU64,
    pub errors: AtomicU64,
    pub skipped: AtomicU64,
    /// The prefilter switched itself off ([`stream`]).
    pub prefilter_off: AtomicBool,
}

impl Stats {
    fn snapshot(&self) -> Progress {
        Progress {
            bytes: self.bytes.load(Ordering::Relaxed),
            records: self.records.load(Ordering::Relaxed),
            outputs: self.outputs.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            skipped: self.skipped.load(Ordering::Relaxed),
            rss: memory_stats::memory_stats().map_or(0, |m| m.physical_mem as u64),
            prefilter_off: self.prefilter_off.load(Ordering::Relaxed),
        }
    }
}

pub(super) type Out = Arc<Mutex<BufWriter<io::Stdout>>>;

pub(super) fn send(out: &Out, m: &Msg, flush: bool) {
    let ok = out
        .lock()
        .is_ok_and(|mut w| proto::write_msg(&mut *w, m).is_ok() && (!flush || w.flush().is_ok()));
    if !ok {
        std::process::exit(EXIT_PARENT_GONE);
    }
}

pub(super) fn cut(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut i = max;
        while !s.is_char_boundary(i) {
            i -= 1;
        }
        s.truncate(i);
        s.push('…');
    }
    s
}

/// Entry point of `jsonviewer --jq-worker`; returns the exit code.
pub fn main() -> i32 {
    let mut input = io::stdin();
    let job = match proto::read_job(&mut input) {
        Ok(j) => j,
        Err(e) => {
            eprintln!("jq worker: {e}");
            return EXIT_BAD_JOB;
        }
    };
    // `JV_JQ_STACK` (bytes): override for measuring the stack need per nesting level.
    let (stack, stacks) = if job.mode.is_stream() {
        // The run thread reads and splits; every jq thread gets its own (smaller) stack.
        let threads = (job.limits.threads as u64).clamp(1, 64);
        let s = stream::STREAM_STACK;
        (s, (threads + 1) * s as u64)
    } else {
        let s = std::env::var("JV_JQ_STACK")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(STACK);
        (s, s as u64)
    };
    if let Err(e) = sandbox::limit_self(job.limits.memory, stacks) {
        eprintln!("jq worker: cannot apply the limits: {e}");
        return EXIT_NO_SANDBOX;
    }
    // EOF on stdin = the parent is gone: do not outlive it (Windows: the job kills us too).
    let watch = std::thread::Builder::new()
        .name("jv-jq-stdin".into())
        .stack_size(64 << 10)
        .spawn(move || {
            let mut b = [0u8; 64];
            loop {
                match input.read(&mut b) {
                    Ok(0) | Err(_) => std::process::exit(EXIT_PARENT_GONE),
                    Ok(_) => {}
                }
            }
        });
    if watch.is_err() {
        return EXIT_NO_SANDBOX;
    }
    let out: Out = Arc::new(Mutex::new(BufWriter::with_capacity(
        256 << 10,
        io::stdout(),
    )));
    let stats = Arc::new(Stats::default());
    let stop = Arc::new(AtomicBool::new(false));
    let ticker = {
        let (out, stats, stop) = (out.clone(), stats.clone(), stop.clone());
        std::thread::Builder::new()
            .name("jv-jq-progress".into())
            .stack_size(256 << 10)
            .spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                    send(&out, &Msg::Progress(stats.snapshot()), true);
                }
            })
    };
    let run = {
        let (out, stats) = (out.clone(), stats.clone());
        std::thread::Builder::new()
            .name("jv-jq-run".into())
            .stack_size(stack)
            .spawn(move || execute(&job, &out, &stats))
    };
    let done = match run.map(|h| h.join()) {
        Ok(Ok(done)) => done,
        Ok(Err(_)) => Msg::Done {
            halt: None,
            error: Some("internal error in the jq worker (panic)".into()),
        },
        Err(e) => Msg::Done {
            halt: None,
            error: Some(format!("cannot start the jq thread: {e}")),
        },
    };
    stop.store(true, Ordering::Relaxed);
    if let Ok(t) = ticker {
        let _ = t.join();
    }
    send(&out, &Msg::Progress(stats.snapshot()), false);
    send(&out, &done, true);
    0
}

fn done_error(msg: impl Into<String>) -> Msg {
    Msg::Done {
        halt: None,
        error: Some(cut(msg.into(), MAX_TEXT)),
    }
}

fn execute(job: &Job, out: &Out, stats: &Stats) -> Msg {
    if job.mode == Mode::Document {
        return document(job, out, stats);
    }
    let t = Instant::now();
    let program = match Program::compile(&job.filter) {
        Ok(p) => p,
        Err(e) => {
            send(out, &Msg::CompileError(cut(e, MAX_TEXT)), true);
            return Msg::Done {
                halt: None,
                error: None,
            };
        }
    };
    let micros = u64::try_from(t.elapsed().as_micros()).unwrap_or(u64::MAX);
    send(out, &Msg::Compiled { micros }, true);

    let edits = matches!(
        job.sink.as_ref().map(|s| &s.format),
        Some(proto::SinkFormat::Edits(_))
    );
    match job.mode {
        Mode::Single if edits => done_error("an element-wise mutation needs a stream mode"),
        Mode::Lines | Mode::Elements => stream::run(job, out, stats),
        Mode::Document => done_error("internal error: a document job in the node path"),
        Mode::Single => {
            let len = job.len();
            if len > job.limits.input {
                return done_error(format!(
                    "the input is {len} bytes, more than the {} byte limit",
                    job.limits.input
                ));
            }
            let bytes = match read_all(job, len) {
                Ok(b) => b,
                Err(e) => return done_error(format!("cannot read the input: {e}")),
            };
            stats.bytes.store(len, Ordering::Relaxed);
            let value = match val::parse(&bytes, job.limits.depth as usize) {
                Ok(v) => v,
                Err(e) => {
                    stats.errors.store(1, Ordering::Relaxed);
                    return done_error(format!(
                        "the input is not valid JSON: {} at byte {}",
                        e.msg,
                        job.offset + e.offset as u64
                    ));
                }
            };
            drop(bytes);
            stats.records.store(1, Ordering::Relaxed);
            let mut sink = match job.sink.as_ref().map(SinkWriter::create).transpose() {
                Ok(s) => s,
                Err(e) => return done_error(e),
            };
            let mut sink_error = None;
            let end = run_one(job, &program, value, out, stats, &mut sink, &mut sink_error);
            if let Some(e) = sink_error {
                return done_error(e);
            }
            // After a jq error the run is not `Done`: the parent removes the file.
            if !matches!(end, RunEnd::Error(_))
                && let Some(w) = sink
                && let Err(e) = w.finish()
            {
                return done_error(e);
            }
            match end {
                RunEnd::Finished | RunEnd::Stopped => Msg::Done {
                    halt: None,
                    error: None,
                },
                RunEnd::Halted(c) => Msg::Done {
                    halt: Some(c),
                    error: None,
                },
                RunEnd::Error(e) => done_error(e),
            }
        }
    }
}

/// `Document`: the lazy engine on the whole document; its edits go to the sink.
fn document(job: &Job, out: &Out, stats: &Stats) -> Msg {
    // The index snapshot is read once: remove it at once, whatever comes next.
    let snapshot = match &job.index {
        Some(path) => {
            let s = lazy::snapshot::read(path, job.len());
            let _ = std::fs::remove_file(path);
            s
        }
        None => return done_error("a whole-document mutation needs the document's index"),
    };
    let snapshot = match snapshot {
        Ok(s) => s,
        Err(e) => return done_error(format!("cannot read the index snapshot: {e}")),
    };
    let Some(sink) = job
        .sink
        .as_ref()
        .filter(|s| matches!(s.format, proto::SinkFormat::Edits(_)))
    else {
        return done_error("a whole-document mutation writes edits");
    };
    if job.offset != 0 {
        return done_error("a whole-document mutation runs on the whole document");
    }
    let t = Instant::now();
    let program = match lazy::LazyProgram::compile(&job.filter) {
        Ok(p) => p,
        Err(e) => {
            send(out, &Msg::CompileError(cut(e, MAX_TEXT)), true);
            return Msg::Done {
                halt: None,
                error: None,
            };
        }
    };
    let micros = u64::try_from(t.elapsed().as_micros()).unwrap_or(u64::MAX);
    send(out, &Msg::Compiled { micros }, true);
    let base = match Source::open(&job.base, SourceMode::Mmap) {
        Ok(s) => s,
        Err(e) => return done_error(format!("cannot open the document: {e}")),
    };
    let base_len = base.len();
    let mut src = EditedSource::new(base);
    src.map.pieces = PieceTable::from_pieces(base_len, &job.pieces);
    src.map.add = job.add.clone();
    let len = src.len();
    if len != job.len() {
        return done_error("the document changed while the query started");
    }
    let d = lazy::Document {
        src,
        skel: snapshot.skel,
        cfg: snapshot.cfg,
        depth: job.limits.depth as usize,
        limit: job.limits.input,
    };
    let rec = match lazy::mutate(&program, d) {
        Ok(r) => r,
        Err(e) => {
            stats.errors.store(1, Ordering::Relaxed);
            return done_error(e);
        }
    };
    stats.bytes.store(len, Ordering::Relaxed);
    stats.records.store(1, Ordering::Relaxed);
    stats.outputs.store(1, Ordering::Relaxed);
    let mut w = match SinkWriter::create(sink) {
        Ok(w) => w,
        Err(e) => return done_error(e),
    };
    if let Some(r) = rec
        && let Err(e) = w.put(&super::edits::encode(&r), true)
    {
        return done_error(e);
    }
    if let Err(e) = w.finish() {
        return done_error(e);
    }
    Msg::Done {
        halt: None,
        error: None,
    }
}

fn read_all(job: &Job, len: u64) -> io::Result<Vec<u8>> {
    let file = std::fs::File::open(&job.base)?;
    let mut r = PieceReader::from_parts(file, job.pieces.clone(), job.add.clone())
        .with_spill(job.spill.as_ref().map(std::fs::File::open).transpose()?);
    let mut buf = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    r.read_to_end(&mut buf)?;
    if buf.len() as u64 != len {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the file changed while reading",
        ));
    }
    Ok(buf)
}

/// Runs the program on the selected node; sends the first `max_outputs` outputs with their
/// text and writes every output to the sink, if any.
fn run_one(
    job: &Job,
    program: &Program,
    input: jaq_json::Val,
    out: &Out,
    stats: &Stats,
    sink: &mut Option<SinkWriter>,
    sink_error: &mut Option<String>,
) -> RunEnd {
    let offset = job.offset;
    let style = if job.pretty {
        write::Style::PRETTY
    } else {
        write::Style::COMPACT
    };
    let preview = (job.limits.preview as usize).min(proto::MAX_FRAME - 1024);
    let format = job.sink.as_ref().map(|s| &s.format);
    let sink_layout = format.map(SinkWriter::item_layout);
    let sink_limit = format.map_or(usize::MAX, SinkWriter::text_limit);
    let mut full = Vec::new();
    program.run(input, |v| {
        let n = stats.outputs.fetch_add(1, Ordering::Relaxed);
        if let (Some(w), Some(layout)) = (sink.as_mut(), &sink_layout) {
            full.clear();
            let complete = write::write_layout(&v, layout, sink_limit, &mut full);
            if let Err(e) = w.put(&full, complete) {
                *sink_error = Some(e);
                return false;
            }
        }
        if n < job.limits.max_outputs {
            let mut text = Vec::new();
            let complete = write::write(&v, style, preview, &mut text);
            let text = String::from_utf8(text)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
            send(
                out,
                &Msg::Output(Output {
                    offset,
                    ordinal: n,
                    truncated: !complete,
                    text,
                }),
                false,
            );
        }
        true
    })
}
