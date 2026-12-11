//! Indexing: sequential and parallel (reader → rayon Pass A/B → order-preserving builder)
//! drivers.

mod builder;
mod parallel;
mod skeleton;

pub use builder::{Builder, LineCounts};
pub use parallel::{Stage2Chunk, local_stage2};
pub use skeleton::{
    BigContainer, Checkpoint, ContainerKind, ContainerUpdate, INLINE_MAX_SPAN, LONG_LINE, LineCkpt,
    LineMark, LongLine, OPEN_END, PrettyLines, Skeleton, SkeletonDelta,
};

use crate::config::{Format, IndexConfig};
use crate::error::CoreError;
use crate::scan::{self, ChunkParity, ChunkTokens, ScanState};
use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use std::collections::BTreeMap;
use std::io::Read;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Events sent to the UI.
#[derive(Debug)]
pub enum IndexEvent {
    Delta(SkeletonDelta),
    Failed(String),
}

/// UTF-8 BOM.
pub const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

pub fn has_bom(bytes: &[u8]) -> bool {
    bytes.starts_with(&BOM)
}

/// The indexer sees a UTF-8 BOM at the start of the file as spaces: a valid JSON saved
/// with a BOM still shows up, and positions do not shift. Only copies a chunk touching the
/// first 3 bytes.
fn mask_bom(start: usize, chunk: &[u8], file_bom: bool) -> std::borrow::Cow<'_, [u8]> {
    if !file_bom || start >= BOM.len() {
        return std::borrow::Cow::Borrowed(chunk);
    }
    let mut v = chunk.to_vec();
    for b in v.iter_mut().take(BOM.len() - start) {
        *b = b' ';
    }
    std::borrow::Cow::Owned(v)
}

/// Reference index: byte-by-byte tokenization, single pass. For tests (oracle).
pub fn index_reference(bytes: &[u8], cfg: &IndexConfig) -> Skeleton {
    let ndjson = cfg.format == Format::Ndjson;
    let masked = mask_bom(0, bytes, has_bom(bytes));
    let toks = scan::reference::tokenize_reference(&masked, ScanState::default(), ndjson);
    let mut b = Builder::new(cfg, bytes.len() as u64);
    let mut resets = toks.string_resets.iter().peekable();
    for &p in &toks.positions {
        let reset = resets.next_if_eq(&&p).is_some();
        let byte = usize::try_from(p)
            .ok()
            .and_then(|i| bytes.get(i))
            .copied()
            .unwrap_or(b' ');
        b.token(p, byte, reset);
    }
    let mut lines = LineCounts::default();
    LineCounts::compute(bytes, 0, cfg.line_stride, &mut lines);
    b.add_lines(0, &lines);
    b.finish(toks.exit);
    b.into_skeleton()
}

fn chunk_bounds(len: usize, cfg: &IndexConfig) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut size = cfg.first_chunk_size;
    while start < len {
        let end = start.saturating_add(size).min(len);
        out.push((start, end));
        start = end;
        size = cfg.chunk_size;
    }
    out
}

/// Sequential block-based index over in-memory data (small files, tests).
pub fn index_slice(bytes: &[u8], cfg: &IndexConfig) -> Result<Skeleton, CoreError> {
    cfg.validate()?;
    let file_bom = has_bom(bytes);
    let ndjson = cfg.format == Format::Ndjson;
    let mut b = Builder::new(cfg, bytes.len() as u64);
    let mut state = ScanState::default();
    let mut toks = ChunkTokens::default();
    let mut lines = LineCounts::default();
    for (s, e) in chunk_bounds(bytes.len(), cfg) {
        let chunk = bytes.get(s..e).unwrap_or(&[]);
        let chunk = &*mask_bom(s, chunk, file_bom);
        toks.clear();
        state = scan::tokenize(chunk, state, ndjson, &mut toks);
        LineCounts::compute(chunk, s as u64, cfg.line_stride, &mut lines);
        b.feed_chunk(chunk, s as u64, &toks, &lines);
    }
    b.finish(state);
    Ok(b.into_skeleton())
}

/// Same as the parallel pipeline (chunk-local Stage 2 + stitch), but single-threaded and
/// deterministic — for differential tests and the benchmark.
pub fn index_slice_staged(bytes: &[u8], cfg: &IndexConfig) -> Result<Skeleton, CoreError> {
    cfg.validate()?;
    let file_bom = has_bom(bytes);
    let ndjson = cfg.format == Format::Ndjson;
    let mut b = Builder::new(cfg, bytes.len() as u64);
    let mut state = ScanState::default();
    let mut toks = ChunkTokens::default();
    let mut lines = LineCounts::default();
    for (s, e) in chunk_bounds(bytes.len(), cfg) {
        let chunk = bytes.get(s..e).unwrap_or(&[]);
        let chunk = &*mask_bom(s, chunk, file_bom);
        toks.clear();
        state = scan::tokenize(chunk, state, ndjson, &mut toks);
        LineCounts::compute(chunk, s as u64, cfg.line_stride, &mut lines);
        let st = local_stage2(chunk, s as u64, &toks, cfg);
        b.apply_stage2(chunk, s as u64, &toks, &st, &lines);
    }
    b.finish(state);
    Ok(b.into_skeleton())
}

/// A chunk's journey through the pipeline. The buffer lives until the builder → the pool size
/// bounds RAM.
struct Work {
    buf: Vec<u8>,
    toks: ChunkTokens,
    lines: LineCounts,
    stage2: Stage2Chunk,
}

enum Msg {
    PassA {
        k: usize,
        start: u64,
        work: Work,
        parity: ChunkParity,
    },
    PassB {
        k: usize,
        start: u64,
        work: Work,
        exit: ScanState,
    },
    ReaderDone {
        chunks: usize,
        bytes: u64,
    },
    ReaderError(std::io::Error),
    Panic(String),
}

fn panic_message(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_owned())
}

fn read_full<R: Read>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let Some(dst) = buf.get_mut(filled..) else {
            break;
        };
        match reader.read(dst) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

fn reader_loop<R: Read>(
    mut reader: R,
    cfg: &IndexConfig,
    free: &Receiver<Work>,
    msgs: &Sender<Msg>,
    cancel: &AtomicBool,
) {
    let ndjson = cfg.format == Format::Ndjson;
    let mut k = 0usize;
    let mut offset = 0u64;
    // The first chunk is at least 3 bytes so the BOM is seen whole (chunk boundaries do not
    // affect the result).
    let mut size = cfg.first_chunk_size.max(BOM.len());
    loop {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let Ok(mut work) = free.recv() else { return };
        work.buf.resize(size, 0);
        let n = match read_full(&mut reader, &mut work.buf) {
            Ok(n) => n,
            Err(e) => {
                let _ = msgs.send(Msg::ReaderError(e));
                return;
            }
        };
        work.buf.truncate(n);
        if k == 0 && has_bom(&work.buf) {
            // UTF-8 BOM → spaces: positions don't shift; the tokenizer sees whitespace.
            if let Some(head) = work.buf.get_mut(..BOM.len()) {
                head.fill(b' ');
            }
        }
        if n == 0 {
            let _ = msgs.send(Msg::ReaderDone {
                chunks: k,
                bytes: offset,
            });
            return;
        }
        let tx = msgs.clone();
        let start = offset;
        crate::pool::spawn(move || {
            let r = catch_unwind(AssertUnwindSafe(|| scan::pass_a(&work.buf, ndjson)));
            let _ = match r {
                Ok(parity) => tx.send(Msg::PassA {
                    k,
                    start,
                    work,
                    parity,
                }),
                Err(p) => tx.send(Msg::Panic(panic_message(p.as_ref()))),
            };
        });
        k += 1;
        offset += n as u64;
        size = cfg.chunk_size;
    }
}

/// Parallel indexing from a reader. Blocks until done; deltas go to `sink`.
///
/// Threads: 1 reader (sequential `read`), rayon pool (Pass A, Pass B), the calling thread
/// runs the builder. RAM ceiling: `in_flight × (chunk + tokens)`; a buffer is only returned
/// after the builder.
pub fn index_stream<R: Read + Send>(
    reader: R,
    file_len: u64,
    cfg: &IndexConfig,
    cancel: &AtomicBool,
    mut sink: impl FnMut(SkeletonDelta),
) -> Result<Skeleton, CoreError> {
    cfg.validate()?;
    let ndjson = cfg.format == Format::Ndjson;
    let (msg_tx, msg_rx) = unbounded::<Msg>();
    std::thread::scope(|s| {
        let (free_tx, free_rx) = bounded::<Work>(cfg.in_flight);
        for _ in 0..cfg.in_flight {
            let work = Work {
                // The buffer reading the first (larger) block grows once; the rest match the
                // chunk size.
                buf: Vec::with_capacity(cfg.chunk_size),
                // Pre-sized to the expected size (typically ~0.27 tokens/byte in JSON), so
                // doubling growth doesn't allocate 2× as much per chunk.
                toks: ChunkTokens {
                    positions: Vec::with_capacity(cfg.chunk_size / 3),
                    string_resets: Vec::new(),
                },
                lines: LineCounts::default(),
                stage2: Stage2Chunk::default(),
            };
            if free_tx.send(work).is_err() {
                return Err(CoreError::Internal("buffer pool initialization".into()));
            }
        }
        let reader_tx = msg_tx.clone();
        s.spawn(move || reader_loop(reader, cfg, &free_rx, &reader_tx, cancel));
        // Pass B tasks send on this same channel; the builder thread holds the sender, so the
        // channel never closes — cancellation is noticed via a timeout.
        let b_tx = msg_tx;

        let mut builder = Builder::new(cfg, file_len);
        let mut state = ScanState::default();
        let mut pending_a: BTreeMap<usize, (u64, Work, ChunkParity)> = BTreeMap::new();
        let mut pending_b: BTreeMap<usize, (u64, Work, ScanState)> = BTreeMap::new();
        let (mut next_a, mut next_b) = (0usize, 0usize);
        let mut total_chunks: Option<usize> = None;
        let mut since_delta = 0u64;
        let mut first = true;

        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(CoreError::Cancelled);
            }
            if total_chunks == Some(next_b) {
                break;
            }
            let msg = match msg_rx.recv_timeout(std::time::Duration::from_millis(50)) {
                Ok(m) => m,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    return Err(CoreError::Internal("the indexer channel closed".into()));
                }
            };
            match msg {
                Msg::PassA {
                    k,
                    start,
                    work,
                    parity,
                } => {
                    pending_a.insert(k, (start, work, parity));
                    // Sequential prefix: one state transition (2 bits) per chunk, O(1).
                    while let Some((start, mut work, parity)) = pending_a.remove(&next_a) {
                        let entry = state;
                        state = parity.apply(state);
                        let k = next_a;
                        let tx = b_tx.clone();
                        let stride = cfg.line_stride;
                        let task_cfg = cfg.clone();
                        crate::pool::spawn(move || {
                            let r = catch_unwind(AssertUnwindSafe(|| {
                                work.toks.clear();
                                let exit = scan::tokenize(&work.buf, entry, ndjson, &mut work.toks);
                                LineCounts::compute(&work.buf, start, stride, &mut work.lines);
                                // Parallel Stage 2: the chunk's local build happens here, on
                                // the worker.
                                work.stage2 = local_stage2(&work.buf, start, &work.toks, &task_cfg);
                                exit
                            }));
                            let _ = match r {
                                Ok(exit) => tx.send(Msg::PassB {
                                    k,
                                    start,
                                    work,
                                    exit,
                                }),
                                Err(p) => tx.send(Msg::Panic(panic_message(p.as_ref()))),
                            };
                        });
                        next_a += 1;
                    }
                }
                Msg::PassB {
                    k,
                    start,
                    work,
                    exit,
                } => {
                    pending_b.insert(k, (start, work, exit));
                    while let Some((start, work, _exit)) = pending_b.remove(&next_b) {
                        builder.apply_stage2(
                            &work.buf,
                            start,
                            &work.toks,
                            &work.stage2,
                            &work.lines,
                        );
                        since_delta += work.buf.len() as u64;
                        // The buffer goes back to the pool; fine if the reader has already exited.
                        let _ = free_tx.send(work);
                        next_b += 1;
                        if first || since_delta >= cfg.delta_bytes {
                            sink(builder.take_delta());
                            since_delta = 0;
                            first = false;
                        }
                    }
                }
                Msg::ReaderDone { chunks, bytes } => {
                    total_chunks = Some(chunks);
                    if bytes != file_len {
                        // The file shrank while reading: the actually read length counts.
                        builder.set_file_len(bytes);
                    }
                }
                Msg::ReaderError(e) => return Err(CoreError::Io(e)),
                Msg::Panic(p) => return Err(CoreError::Internal(p)),
            }
        }
        builder.finish(state);
        sink(builder.take_delta());
        Ok(builder.into_skeleton())
    })
}

/// Opens a file for sequential reading by the indexer / search.
///
/// Deliberately NO `FILE_FLAG_SEQUENTIAL_SCAN` on Windows: measured (`examples/diskread.rs`,
/// 7200 rpm HDD, 32 GiB RAM), Windows did not keep pages read with the flag in the cache —
/// a second open of a 1 GiB file also came from disk (199 MiB/s), without the flag from the
/// cache (8 GiB/s). The flag did not change cold read speed (134–197 MiB/s on alternating
/// ranges in both cases, varying with disk location).
pub fn open_sequential(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

/// Background indexing handle. Stops the indexer on drop.
pub struct IndexHandle {
    pub events: Receiver<IndexEvent>,
    cancel: Arc<AtomicBool>,
}

impl IndexHandle {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Drop for IndexHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Indexes the file on a background thread; events arrive on the returned channel.
/// `file_len`: length at open time (as mmapped) — we never read more than this.
pub fn spawn_index_file(
    path: &Path,
    file_len: u64,
    cfg: IndexConfig,
    notify: impl Fn() + Send + 'static,
) -> Result<IndexHandle, CoreError> {
    cfg.validate()?;
    let file = open_sequential(path)?;
    let (tx, rx) = unbounded::<IndexEvent>();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel2 = Arc::clone(&cancel);
    std::thread::Builder::new()
        .name("jv-indexer".into())
        .spawn(move || {
            let tx2 = tx.clone();
            let r = catch_unwind(AssertUnwindSafe(|| {
                index_stream(file.take(file_len), file_len, &cfg, &cancel2, |d| {
                    let _ = tx2.send(IndexEvent::Delta(d));
                    notify();
                })
            }));
            match r {
                Ok(Ok(_)) | Ok(Err(CoreError::Cancelled)) => {}
                Ok(Err(e)) => {
                    let _ = tx.send(IndexEvent::Failed(e.to_string()));
                }
                Err(p) => {
                    let _ = tx.send(IndexEvent::Failed(panic_message(p.as_ref())));
                }
            }
            notify();
        })?;
    Ok(IndexHandle { events: rx, cancel })
}

#[cfg(test)]
mod pretty_tests;
#[cfg(test)]
pub(crate) mod tests;
