//! jq queries with jaq, in a separate `--jq-worker` process (ARCHITECTURE.md §16,
//! `docs/JQ-RESEARCH.md`).
//!
//! - [`val`]: bytes → `jaq_json::Val`, iterative, nesting-limited.
//! - [`write`]: `Val` → JSON text, iterative.
//! - [`engine`]: compile (full `jaq-std` without `env`) and run.
//! - [`proto`]: parent ↔ worker frames; the job carries a snapshot of the logical (edited) range.
//! - [`worker`]: the worker process; [`client`]: the parent side; [`sandbox`]: limits.

pub mod client;
pub mod engine;
pub mod proto;
pub mod sandbox;
pub mod val;
pub mod worker;
pub mod write;

#[cfg(test)]
mod tests;

/// Hard memory limit of the worker process.
pub const MEMORY_LIMIT: u64 = 256 << 20;
/// Largest selected node a query runs on (`Val` takes ≈ 16× the JSON size).
pub const NODE_LIMIT: u64 = 8 << 20;
/// Nesting limit of the input converter.
pub const DEPTH_LIMIT: u32 = 1024;
