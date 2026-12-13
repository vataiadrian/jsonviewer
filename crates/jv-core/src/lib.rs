//! jv-core: memory-efficient JSON / NDJSON indexing and navigation engine.
//!
//! Layout (see `docs/ARCHITECTURE.md`):
//! - [`scan`]: 64-byte block structural classifier (Pass A parity, Pass B tokens)
//! - [`index`]: token state machine → [`index::Skeleton`] (big containers + checkpoints),
//!   parallel driver
//! - [`window`]: lazy window parser → 12-byte [`window::Node`] tape
//! - [`nav`]: child access, `locate(offset)`, JSON Path
//! - [`rows`]: virtualized row model (tree of expanded nodes)
//! - [`jq`]: jq queries in a separate worker process
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic
    )
)]

pub mod bytes;
pub mod config;
pub mod edit;
pub mod error;
pub mod index;
pub mod jq;
pub mod nav;
pub mod pool;
pub mod rows;
pub mod scan;
#[doc(hidden)]
pub mod scratch;
pub mod search;
pub mod source;
pub mod text;
pub mod window;

pub use config::{Format, IndexConfig};
pub use error::{CoreError, ErrorKind, ParseError};
