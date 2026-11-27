//! jv-core: memóriatakarékos JSON / NDJSON indexelő és navigációs motor.
//!
//! Felépítés (lásd `docs/ARCHITECTURE.md`):
//! - [`scan`]: 64 bájtos blokkos strukturális osztályozó (Pass A paritás, Pass B tokenek)
//! - [`index`]: token-állapotgép → [`index::Skeleton`] (nagy konténerek + checkpointok), párhuzamos driver
//! - [`window`]: lusta ablak-parser → 12 bájtos [`window::Node`] tape
//! - [`nav`]: gyerek-elérés, `locate(offset)`, JSON Path
//! - [`rows`]: virtualizált sor-modell (kinyitott csomópontok fája)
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
pub mod nav;
pub mod pool;
pub mod rows;
pub mod scan;
pub mod search;
pub mod source;
pub mod text;
pub mod window;

pub use config::{Format, IndexConfig};
pub use error::{CoreError, ErrorKind, ParseError};
