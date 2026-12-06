//! jq queries with jaq, in a separate `--jq-worker` process (ARCHITECTURE.md §16,
//! `docs/JQ-RESEARCH.md`).
//!
//! - [`val`]: bytes → `jaq_json::Val`, iterative, nesting-limited.
//! - [`write`]: `Val` → JSON text, iterative.
//! - [`engine`]: compile (full `jaq-std` without `env`) and run.
//! - [`proto`]: parent ↔ worker frames; the job carries a snapshot of the logical (edited) range.
//! - [`edits`]: the parent side: the target array, the edits file, the batch.
//! - [`elementwise`]: one record of such a mutation → edits of that record.
//! - [`mutation`]: recognizes a whole-file mutation that runs element by element.
//! - [`lazy`]: any whole-document mutation, on a lazy view of the document, single-threaded.
//! - [`layout`]: compact / pretty layout of a result written into a document or an export;
//!   `sink`: the output file (JSON Lines, one array, or one replacement value).
//! - [`worker`]: the worker process; [`client`]: the parent side; [`sandbox`]: limits.
//! - [`stream`]: per-record mode on several threads; [`split`]: NDJSON lines / array elements;
//!   [`prefilter`]: byte prefilter.

pub mod client;
pub mod edits;
pub mod elementwise;
pub mod engine;
pub mod layout;
pub mod lazy;
pub mod mutation;
pub mod prefilter;
pub mod proto;
pub mod sandbox;
mod sink;
pub mod split;
pub mod stream;
pub mod val;
pub mod worker;
pub mod write;

#[cfg(test)]
mod mutation_tests;
#[cfg(test)]
mod stream_tests;
#[cfg(test)]
mod tests;

/// Hard memory limit of the worker process.
pub const MEMORY_LIMIT: u64 = 256 << 20;
/// Largest selected node a query runs on (`Val` takes ≈ 16× the JSON size).
pub const NODE_LIMIT: u64 = 8 << 20;
/// Nesting limit of the input converter.
pub const DEPTH_LIMIT: u32 = 1024;
/// Largest record of the stream modes (a larger one is a record error).
pub const RECORD_LIMIT: u64 = 8 << 20;
/// Text kept per output of the stream modes.
pub const STREAM_PREVIEW: u32 = 1 << 10;

/// jq threads of a stream run: one core is left for the reader and the UI.
pub fn default_threads() -> u32 {
    let n = std::thread::available_parallelism().map_or(1, |n| n.get());
    u32::try_from(n.saturating_sub(1).clamp(1, 15)).unwrap_or(1)
}
