//! Stream modes of the worker (`Lines`, `Elements`): the filter runs once per record, on
//! several threads.
//!
//! - **Reader** (the worker's run thread): reads the logical range with `PieceReader`, splits it
//!   ([`super::split`]) and packs the records into ~1 MiB batches. A batch needs a token; the
//!   emitter returns it, so at most `window` batches are in flight (read, queued, running or
//!   waiting to be emitted).
//! - **jq threads** (`jv-jq-0..`): each compiles its own filter (`Val` is `Rc`-based, not `Send`),
//!   applies the prefilter, parses and runs. Records above 64 KiB first take `16 × len` from a
//!   shared parse budget (half the memory limit), so a few large records cannot exhaust the
//!   worker together.
//! - **Emitter**: puts the batch results back into file order, so the outputs, their numbers and
//!   which 10,000 of them keep their text do not depend on the thread count. It writes the sink
//!   file and stops everything at a `halt`.
//!
//! **Mutation** (`SinkFormat::Edits`, ARCHITECTURE.md §16.7): each record goes through
//! [`elementwise::mutate`] instead; a changed record becomes one encoded [`RecordEdits`] in the
//! sink. The first failing record in file order, or more than [`MAX_BATCH`] edits /
//! [`MAX_BATCH_BYTES`] of text, fails the whole run. A transformed export of a mutation
//! (`SinkFormat::Transformed`) runs the same records through [`elementwise::transform`] and
//! writes every record, changed or not, into the new document; it has no edit limit.
//!
//! **Prefilter gate**: the prefilter stays a necessary condition, but costs a scan per record.
//! Once 64 MiB of records were tested and more than half of them passed, it is switched off
//! (reported in `Progress::prefilter_off`).

use super::edits::{self, RecordEdits};
use super::elementwise::{self, Shape};
use super::engine::{Program, RunEnd};
use super::prefilter::Prefilter;
use super::proto::{self, EditsSpec, Job, Mode, Msg, Output, SinkFormat};
use super::sink::SinkWriter;
use super::split::{self, Splitter};
use super::worker::{Out, Stats, cut, send};
use super::{val, write};
use crate::edit::ops::{MAX_BATCH, MAX_BATCH_BYTES};
use crate::edit::reader::PieceReader;
use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use std::collections::BTreeMap;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};

/// Stack of a jq thread of the stream modes: 1024 nesting levels need ≤ 1.1 MiB
/// (`worker::STACK`), so 8 MiB leaves 7× for the data and ~2,000 calls of a jq-defined
/// recursive function. Many threads with 64 MiB each would inflate `RLIMIT_DATA` (Linux), which
/// counts thread stacks at their full size.
pub const STREAM_STACK: usize = 8 << 20;
/// A batch is shipped once its records reach this size.
const BATCH: usize = 1 << 20;
const READ: usize = 1 << 20;
/// Records above this size take from the shared parse budget.
const BUDGETED: usize = 64 << 10;
/// `Val` memory per JSON byte (measured ≈ 16×, `docs/JQ-RESEARCH.md` §2).
const VAL_FACTOR: u64 = 16;
/// Preview text kept per batch; outputs beyond it are counted only.
const BATCH_TEXT: usize = 1 << 20;
/// Record errors kept with their message per batch, and sent in total.
const BATCH_ERRORS: usize = 100;
const MAX_ERRORS: u64 = 1000;
/// Longest record error text.
const ERROR_TEXT: usize = 1024;
/// Record bytes the prefilter is tested on before it may switch itself off.
const PREFILTER_PROBE: u64 = 64 << 20;

/// Batches in flight for `threads` jq threads.
pub fn window(threads: usize) -> usize {
    2 * threads + 2
}

struct Rec {
    /// Position among the records of the range.
    ordinal: u64,
    offset: u64,
    start: usize,
    len: usize,
    /// The record's size when it is over the limit (its bytes were not kept), else 0.
    too_large: u64,
}

struct Batch {
    seq: u64,
    data: Vec<u8>,
    recs: Vec<Rec>,
}

enum Item {
    Out {
        offset: u64,
        text: Vec<u8>,
        truncated: bool,
    },
    /// Outputs counted without text.
    Count(u64),
    /// A changed record of a mutation: its encoded edits, their count and text bytes.
    Edits {
        bytes: Vec<u8>,
        ops: usize,
        text: usize,
    },
    /// A record of a transformed export as it goes into the new document (a changed record
    /// is counted with an [`Item::Count`] before its results).
    Record(Vec<u8>),
}

struct Done {
    seq: u64,
    items: Vec<Item>,
    errors: Vec<(u64, String)>,
    halt: Option<i32>,
    /// Mutation: the first record that failed (ordinal, offset, message); the batch ends there.
    fail: Option<(u64, u64, String)>,
}

/// Packs split records into batches (the splitter's sink).
struct Batcher<'a> {
    limit: usize,
    batch: Batch,
    /// Current record: offset, start in `batch.data`, length so far, over the limit.
    cur: Option<(u64, usize, u64, bool)>,
    /// Records ended so far.
    ordinal: u64,
    ship: &'a mut dyn FnMut(Batch) -> bool,
    stopped: bool,
}

impl Batcher<'_> {
    fn flush(&mut self) {
        if self.batch.recs.is_empty() || self.stopped {
            return;
        }
        let seq = self.batch.seq;
        let b = std::mem::replace(
            &mut self.batch,
            Batch {
                seq: seq + 1,
                data: Vec::with_capacity(BATCH + (64 << 10)),
                recs: Vec::new(),
            },
        );
        if !(self.ship)(b) {
            self.stopped = true;
        }
    }
}

impl split::Sink for Batcher<'_> {
    fn start(&mut self, offset: u64) {
        self.cur = Some((offset, self.batch.data.len(), 0, false));
    }

    fn bytes(&mut self, b: &[u8]) {
        let Some((_, start, len, over)) = &mut self.cur else {
            return;
        };
        *len += b.len() as u64;
        if *over {
            return;
        }
        if *len > self.limit as u64 {
            *over = true;
            self.batch.data.truncate(*start);
        } else {
            self.batch.data.extend_from_slice(b);
        }
    }

    fn end(&mut self) {
        let Some((offset, start, len, over)) = self.cur.take() else {
            return;
        };
        self.batch.recs.push(Rec {
            ordinal: self.ordinal,
            offset,
            start,
            len: if over {
                0
            } else {
                self.batch.data.len() - start
            },
            too_large: if over { len } else { 0 },
        });
        self.ordinal += 1;
        if self.batch.data.len() >= BATCH {
            self.flush();
        }
    }
}

/// Memory for parsing large records, shared by the jq threads.
struct Budget {
    avail: Mutex<u64>,
    cv: Condvar,
    total: u64,
}

struct Permit<'a>(&'a Budget, u64);

impl Budget {
    fn take(&self, n: u64) -> Permit<'_> {
        let n = n.min(self.total);
        let mut a = self.avail.lock().unwrap_or_else(|e| e.into_inner());
        while *a < n {
            a = self.cv.wait(a).unwrap_or_else(|e| e.into_inner());
        }
        *a -= n;
        Permit(self, n)
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut a = self.0.avail.lock().unwrap_or_else(|e| e.into_inner());
        *a += self.1;
        self.0.cv.notify_all();
    }
}

/// Tells when the prefilter lets too much through to be worth its scan.
pub(super) struct Gate {
    probe: u64,
    bytes: AtomicU64,
    tested: AtomicU64,
    passed: AtomicU64,
}

impl Gate {
    /// A gate that decides after `probe` record bytes.
    pub(super) fn new(probe: u64) -> Self {
        Self {
            probe,
            bytes: AtomicU64::new(0),
            tested: AtomicU64::new(0),
            passed: AtomicU64::new(0),
        }
    }

    /// Counts one tested record; switches the prefilter off once the probe is full and more
    /// than half passed.
    pub(super) fn note(&self, len: usize, pass: bool, off: &AtomicBool) {
        if self.bytes.load(Ordering::Relaxed) >= self.probe {
            return;
        }
        let tested = self.tested.fetch_add(1, Ordering::Relaxed) + 1;
        let passed = self.passed.fetch_add(u64::from(pass), Ordering::Relaxed) + u64::from(pass);
        let before = self.bytes.fetch_add(len as u64, Ordering::Relaxed);
        if before < self.probe && before + len as u64 >= self.probe && passed * 2 > tested {
            off.store(true, Ordering::Relaxed);
        }
    }
}

/// Runs a stream job (the filter is known to compile). Returns the `Done` message.
pub(super) fn run(job: &Job, out: &Out, stats: &Stats) -> Msg {
    let threads = (job.limits.threads as usize).clamp(1, 64);
    let window = window(threads);
    let stop = AtomicBool::new(false);
    let full = AtomicBool::new(false);
    let half = job.limits.memory / 2;
    let budget = Budget {
        avail: Mutex::new(half),
        cv: Condvar::new(),
        total: half,
    };
    let (batch_tx, batch_rx) = unbounded::<Batch>();
    let (tok_tx, tok_rx) = bounded::<()>(window);
    for _ in 0..window {
        let _ = tok_tx.send(());
    }
    let (res_tx, res_rx) = unbounded::<Done>();
    let gate = Gate::new(PREFILTER_PROBE);
    let (stop, full, budget, gate) = (&stop, &full, &budget, &gate);
    std::thread::scope(|s| {
        let mut evals = Vec::new();
        for k in 0..threads {
            let (rx, tx) = (batch_rx.clone(), res_tx.clone());
            let h = std::thread::Builder::new()
                .name(format!("jv-jq-{k}"))
                .stack_size(STREAM_STACK)
                .spawn_scoped(s, move || {
                    eval(
                        job,
                        rx,
                        tx,
                        stats,
                        &Shared {
                            stop,
                            full,
                            budget,
                            gate,
                        },
                    )
                });
            match h {
                Ok(h) => evals.push(h),
                Err(e) => {
                    stop.store(true, Ordering::Relaxed);
                    return done(None, Some(format!("cannot start a jq thread: {e}")));
                }
            }
        }
        drop((batch_rx, res_tx));
        let emitter = std::thread::Builder::new()
            .name("jv-jq-emit".into())
            .stack_size(1 << 20)
            .spawn_scoped(s, move || emit(job, res_rx, tok_tx, out, stats, stop, full));
        let emitter = match emitter {
            Ok(h) => h,
            Err(e) => {
                stop.store(true, Ordering::Relaxed);
                return done(None, Some(format!("cannot start the emitter thread: {e}")));
            }
        };
        let read_end = read(job, batch_tx, tok_rx, stats, stop);
        let panicked = evals.into_iter().any(|h| h.join().is_err());
        let emitted = emitter
            .join()
            .unwrap_or_else(|_| Err("internal error in the jq worker (emitter panic)".into()));
        match (emitted, read_end) {
            (Err(e), _) => done(None, Some(e)),
            (Ok(Some(c)), _) => done(Some(c), None), // a halt ends the run, whatever followed
            (Ok(None), Err(e)) => done(None, Some(e)),
            (Ok(None), Ok(())) if panicked => {
                done(None, Some("internal error in the jq worker (panic)".into()))
            }
            (Ok(None), Ok(())) => done(None, None),
        }
    })
}

fn done(halt: Option<i32>, error: Option<String>) -> Msg {
    Msg::Done {
        halt,
        error: error.map(|e| cut(e, 64 << 10)),
    }
}

/// Reads and splits the range; ships batches while tokens allow. `Err` for an unreadable or
/// malformed range (the records before it are still processed).
fn read(
    job: &Job,
    batches: Sender<Batch>,
    tokens: Receiver<()>,
    stats: &Stats,
    stop: &AtomicBool,
) -> Result<(), String> {
    let kind = match job.mode {
        Mode::Lines => split::Kind::Lines,
        Mode::Elements => split::Kind::Elements,
        Mode::Single | Mode::Document => return Err("not a stream job".into()),
    };
    let file = std::fs::File::open(&job.base).map_err(|e| format!("cannot read the input: {e}"))?;
    let mut r = PieceReader::from_parts(file, job.pieces.clone(), job.add.clone()).with_spill(
        job.spill
            .as_ref()
            .map(std::fs::File::open)
            .transpose()
            .map_err(|e| format!("cannot read the spill file: {e}"))?,
    );
    let mut ship = |b: Batch| -> bool {
        tokens.recv().is_ok() && !stop.load(Ordering::Relaxed) && batches.send(b).is_ok()
    };
    let limit = usize::try_from(job.limits.input).unwrap_or(usize::MAX);
    let mut batcher = Batcher {
        limit,
        batch: Batch {
            seq: 0,
            data: Vec::with_capacity(BATCH + (64 << 10)),
            recs: Vec::new(),
        },
        cur: None,
        ordinal: 0,
        ship: &mut ship,
        stopped: false,
    };
    let mut sp = Splitter::new(kind);
    let mut buf = vec![0u8; READ];
    let mut pos = job.offset;
    let total = job.len();
    let res = loop {
        if stop.load(Ordering::Relaxed) || batcher.stopped {
            return Ok(());
        }
        let n = match r.read(&mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => n,
            Err(e) => break Err(format!("cannot read the input: {e}")),
        };
        stats.bytes.fetch_add(n as u64, Ordering::Relaxed);
        if let Err(e) = sp.feed(buf.get(..n).unwrap_or(&[]), pos, &mut batcher) {
            break Err(format!("{e} (at byte {pos} or after)"));
        }
        pos += n as u64;
    };
    let res = res.and_then(|()| {
        if pos - job.offset != total {
            return Err("the file changed while reading".into());
        }
        sp.finish(&mut batcher)
    });
    batcher.flush();
    res
}

/// State the jq threads share.
struct Shared<'a> {
    stop: &'a AtomicBool,
    full: &'a AtomicBool,
    budget: &'a Budget,
    gate: &'a Gate,
}

fn eval(job: &Job, batches: Receiver<Batch>, results: Sender<Done>, stats: &Stats, sh: &Shared) {
    let Shared {
        stop,
        full,
        budget,
        gate,
    } = *sh;
    let Ok(program) = Program::compile(&job.filter) else {
        stop.store(true, Ordering::Relaxed); // the run thread reported the compile error
        return;
    };
    let prefilter = job.prefilter.as_ref().and_then(Prefilter::of);
    let mutation = match job.sink.as_ref().map(|s| &s.format) {
        Some(SinkFormat::Edits(spec)) => Some((spec, false)),
        Some(SinkFormat::Transformed(t)) => Some((&t.edits, true)),
        _ => None,
    };
    let style = if job.pretty {
        write::Style::PRETTY
    } else {
        write::Style::COMPACT
    };
    let preview = (job.limits.preview as usize).min(proto::MAX_FRAME - 1024);
    let depth = job.limits.depth as usize;
    let sink = job.sink.is_some();
    let format = job.sink.as_ref().map(|s| &s.format);
    let sink_layout = format.map(SinkWriter::item_layout).unwrap_or_default();
    let sink_limit = format.map_or(usize::MAX, SinkWriter::text_limit);
    let mut scratch = Vec::new();
    for b in batches {
        let mut d = Done {
            seq: b.seq,
            items: Vec::new(),
            errors: Vec::new(),
            halt: None,
            fail: None,
        };
        if let Some((spec, transform)) = mutation {
            mutate_batch(
                job,
                spec,
                transform,
                &program,
                &b,
                &mut d,
                stats,
                sh,
                prefilter.as_ref(),
            );
            if results.send(d).is_err() {
                return;
            }
            continue;
        }
        let mut kept_text = 0usize;
        let mut kept = 0u64;
        for rec in &b.recs {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            stats.records.fetch_add(1, Ordering::Relaxed);
            if rec.too_large > 0 {
                error(&mut d, stats, rec.offset, || {
                    format!(
                        "the record is {} bytes, more than the {} byte limit",
                        rec.too_large, job.limits.input
                    )
                });
                continue;
            }
            let bytes = b.data.get(rec.start..rec.start + rec.len).unwrap_or(&[]);
            if !prefilter_pass(prefilter.as_ref(), bytes, &mut scratch, gate, stats) {
                continue;
            }
            let _permit =
                (bytes.len() > BUDGETED).then(|| budget.take(bytes.len() as u64 * VAL_FACTOR));
            let v = match val::parse(bytes, depth) {
                Ok(v) => v,
                Err(e) => {
                    error(&mut d, stats, rec.offset, || {
                        format!(
                            "not valid JSON: {} at byte {}",
                            e.msg,
                            rec.offset + e.offset as u64
                        )
                    });
                    continue;
                }
            };
            let items = &mut d.items;
            // A panic must not lose the batch: the emitter waits for every sequence number.
            let end = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                program.run(v, |o| {
                    stats.outputs.fetch_add(1, Ordering::Relaxed);
                    let keep_text = sink
                        || (!full.load(Ordering::Relaxed)
                            && kept_text < BATCH_TEXT
                            && kept < job.limits.max_outputs);
                    if keep_text {
                        let mut text = Vec::new();
                        // With a sink the text is the sink's (its preview is cut from it).
                        let complete = if sink {
                            write::write_layout(&o, &sink_layout, sink_limit, &mut text)
                        } else {
                            write::write(&o, style, preview, &mut text)
                        };
                        kept_text += text.len();
                        kept += 1;
                        items.push(Item::Out {
                            offset: rec.offset,
                            text,
                            truncated: !complete,
                        });
                    } else if let Some(Item::Count(n)) = items.last_mut() {
                        *n += 1;
                    } else {
                        items.push(Item::Count(1));
                    }
                    true
                })
            }))
            .unwrap_or_else(|_| RunEnd::Error("internal error in jaq (panic)".into()));
            match end {
                RunEnd::Finished | RunEnd::Stopped => {}
                RunEnd::Error(e) => error(&mut d, stats, rec.offset, || e),
                RunEnd::Halted(c) => {
                    d.halt = Some(c);
                    break;
                }
            }
        }
        if results.send(d).is_err() {
            return;
        }
    }
}

/// Whether a record goes on to jq (counts a skipped one).
fn prefilter_pass(
    pf: Option<&Prefilter>,
    bytes: &[u8],
    scratch: &mut Vec<u8>,
    gate: &Gate,
    stats: &Stats,
) -> bool {
    let Some(pf) = pf else { return true };
    if stats.prefilter_off.load(Ordering::Relaxed) {
        return true;
    }
    let pass = pf.may_match(bytes, scratch);
    gate.note(bytes.len(), pass, &stats.prefilter_off);
    if !pass {
        stats.skipped.fetch_add(1, Ordering::Relaxed);
    }
    pass
}

/// The mutation of one batch: every changed record becomes an [`Item::Edits`] (`transform`:
/// every record an [`Item::Record`], changed or not); the first failing record ends the batch
/// with [`Done::fail`].
#[allow(clippy::too_many_arguments)]
fn mutate_batch(
    job: &Job,
    spec: &EditsSpec,
    transform: bool,
    program: &Program,
    b: &Batch,
    d: &mut Done,
    stats: &Stats,
    sh: &Shared,
    prefilter: Option<&Prefilter>,
) {
    let shape = Shape {
        keys: match job.mode {
            Mode::Elements => Some(&spec.keys),
            _ => None,
        },
        prefix: &spec.prefix,
        doc_head: &spec.doc_head,
        depth: job.limits.depth as usize,
    };
    let mut scratch = Vec::new();
    for rec in &b.recs {
        if sh.stop.load(Ordering::Relaxed) {
            break;
        }
        stats.records.fetch_add(1, Ordering::Relaxed);
        if rec.too_large > 0 {
            stats.errors.fetch_add(1, Ordering::Relaxed);
            d.fail = Some((
                rec.ordinal,
                rec.offset,
                format!(
                    "the record is {} bytes, more than the {} byte limit",
                    rec.too_large, job.limits.input
                ),
            ));
            break;
        }
        let bytes = b.data.get(rec.start..rec.start + rec.len).unwrap_or(&[]);
        // A record that keeps its bytes: left alone by the prefilter or by the filter.
        let keep = |d: &mut Done| {
            if transform {
                let end = bytes
                    .iter()
                    .rposition(|c| !c.is_ascii_whitespace())
                    .map_or(0, |i| i + 1);
                d.items
                    .push(Item::Record(bytes.get(..end).unwrap_or(&[]).to_vec()));
            }
        };
        if !prefilter_pass(prefilter, bytes, &mut scratch, sh.gate, stats) {
            keep(d);
            continue;
        }
        let _permit =
            (bytes.len() > BUDGETED).then(|| sh.budget.take(bytes.len() as u64 * VAL_FACTOR));
        if transform {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                elementwise::transform(program, bytes, &shape)
            }))
            .unwrap_or_else(|_| Err("internal error in jaq (panic)".into()));
            match res {
                Ok(None) => keep(d),
                Ok(Some(texts)) => {
                    stats.outputs.fetch_add(1, Ordering::Relaxed);
                    d.items.push(Item::Count(1));
                    d.items
                        .extend(texts.into_iter().map(|t| Item::Record(t.into_bytes())));
                }
                Err(e) => {
                    stats.errors.fetch_add(1, Ordering::Relaxed);
                    d.fail = Some((rec.ordinal, rec.offset, cut(e, ERROR_TEXT)));
                    break;
                }
            }
            continue;
        }
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            elementwise::mutate(program, bytes, &shape)
        }))
        .unwrap_or_else(|_| Err("internal error in jaq (panic)".into()));
        match res {
            Ok(e) if e.is_empty() => {}
            Ok(e) => {
                stats.outputs.fetch_add(1, Ordering::Relaxed);
                let r = RecordEdits {
                    ordinal: rec.ordinal,
                    offset: rec.offset,
                    edits: e,
                };
                d.items.push(Item::Edits {
                    ops: r.op_count(),
                    text: r.text_len(),
                    bytes: edits::encode(&r),
                });
            }
            Err(e) => {
                stats.errors.fetch_add(1, Ordering::Relaxed);
                d.fail = Some((rec.ordinal, rec.offset, cut(e, ERROR_TEXT)));
                break;
            }
        }
    }
}

fn error(d: &mut Done, stats: &Stats, offset: u64, msg: impl FnOnce() -> String) {
    stats.errors.fetch_add(1, Ordering::Relaxed);
    if d.errors.len() < BATCH_ERRORS {
        d.errors.push((offset, cut(msg(), ERROR_TEXT)));
    }
}

/// Text of a complete output cut to `max` bytes on a character boundary: (text, cut).
fn preview_of(text: &[u8], max: usize) -> (String, bool) {
    let s = String::from_utf8_lossy(text);
    if s.len() <= max {
        return (s.into_owned(), false);
    }
    let mut i = max;
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    (s.get(..i).unwrap_or("").to_owned(), true)
}

/// Emits the batch results in file order. Returns the halt code, if a record halted.
fn emit(
    job: &Job,
    results: Receiver<Done>,
    tokens: Sender<()>,
    out: &Out,
    stats: &Stats,
    stop: &AtomicBool,
    full: &AtomicBool,
) -> Result<Option<i32>, String> {
    let mut sink = match job.sink.as_ref().map(SinkWriter::create).transpose() {
        Ok(s) => s,
        Err(e) => {
            stop.store(true, Ordering::Relaxed);
            // Drain, so the reader and the jq threads can finish.
            for _ in results.iter() {
                let _ = tokens.try_send(());
            }
            return Err(e);
        }
    };
    let preview = (job.limits.preview as usize).min(proto::MAX_FRAME - 1024);
    let max = job.limits.max_outputs;
    let mut pending: BTreeMap<u64, Done> = BTreeMap::new();
    let (mut next, mut emitted, mut errors_sent) = (0u64, 0u64, 0u64);
    let mut halt = None;
    let mut failed: Option<String> = None;
    let (mut ops, mut text_bytes) = (0usize, 0usize);
    for d in results.iter() {
        pending.insert(d.seq, d);
        while let Some(d) = pending.remove(&next) {
            next += 1;
            let _ = tokens.try_send(());
            if halt.is_some() || failed.is_some() {
                continue;
            }
            for item in d.items {
                match item {
                    Item::Out {
                        offset,
                        text,
                        truncated,
                    } => {
                        if let Some(w) = &mut sink
                            && let Err(e) = w.put(&text, !truncated)
                        {
                            failed = Some(e);
                            stop.store(true, Ordering::Relaxed);
                            break;
                        }
                        if emitted < max {
                            let (text, cut) = if sink.is_some() {
                                preview_of(&text, preview)
                            } else {
                                (String::from_utf8_lossy(&text).into_owned(), false)
                            };
                            send(
                                out,
                                &Msg::Output(Output {
                                    offset,
                                    ordinal: emitted,
                                    truncated: truncated || cut,
                                    text,
                                }),
                                false,
                            );
                        }
                        emitted += 1;
                    }
                    Item::Count(n) => emitted += n,
                    Item::Edits {
                        bytes,
                        ops: n,
                        text,
                    } => {
                        ops += n;
                        text_bytes += text;
                        let res = if ops > MAX_BATCH {
                            Err(format!(
                                "more than {MAX_BATCH} edits — too many for one undo step; use \
                                 Transformed export (whole file)… to write the result to a new \
                                 file"
                            ))
                        } else if text_bytes > MAX_BATCH_BYTES {
                            Err(format!(
                                "the changes are more than {} MiB of new text — too much for \
                                 one undo step; use Transformed export (whole file)… to write \
                                 the result to a new file",
                                MAX_BATCH_BYTES >> 20
                            ))
                        } else if let Some(w) = &mut sink {
                            w.put(&bytes, true)
                        } else {
                            Ok(())
                        };
                        if let Err(e) = res {
                            failed = Some(e);
                            stop.store(true, Ordering::Relaxed);
                            break;
                        }
                        emitted += 1;
                    }
                    Item::Record(bytes) => {
                        if let Some(w) = &mut sink
                            && let Err(e) = w.put(&bytes, true)
                        {
                            failed = Some(e);
                            stop.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                }
            }
            if failed.is_none()
                && let Some((ordinal, offset, msg)) = d.fail
            {
                let what = if job.mode == Mode::Lines {
                    "record"
                } else {
                    "element"
                };
                let nothing = match job.sink.as_ref().map(|s| &s.format) {
                    Some(SinkFormat::Transformed(_)) => "nothing was written",
                    _ => "nothing was changed",
                };
                failed = Some(format!(
                    "{what} {ordinal} (at byte {offset}): {msg} — {nothing}"
                ));
                stop.store(true, Ordering::Relaxed);
            }
            if failed.is_some() {
                continue;
            }
            if emitted >= max && sink.is_none() {
                full.store(true, Ordering::Relaxed);
            }
            for (offset, msg) in d.errors {
                if errors_sent < MAX_ERRORS {
                    errors_sent += 1;
                    send(out, &Msg::RecordError { offset, msg }, false);
                }
            }
            if let Some(c) = d.halt {
                halt = Some(c);
                stop.store(true, Ordering::Relaxed);
            }
        }
    }
    stats.outputs.store(emitted, Ordering::Relaxed);
    if let Some(e) = failed {
        return Err(e);
    }
    if let Some(w) = sink {
        w.finish()?;
    }
    Ok(halt)
}
