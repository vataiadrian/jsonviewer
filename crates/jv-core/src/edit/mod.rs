//! Szerkesztés (E1): darablista + szerkezeti folt a változatlan Skeleton és fizikai `Source`
//! fölött, szigorú vázlat-validálás, érték-szintű műveletek, tartós sidecar-napló.
//! Lásd `docs/EDITING-PLAN.md` és `docs/ARCHITECTURE.md` 15. fejezet.

pub mod guard;
pub mod inplace;
pub mod map;
pub mod ops;
pub mod patch;
pub mod pieces;
pub mod reader;
pub mod reflink;
pub mod shift;
pub mod sidecar;
pub mod validate;
pub mod view;

pub use map::{EditMap, Facts, RowSplice, Snapshot, SpanRange, Txn, Written};
pub use patch::{ContainerId, FROZEN_BIT, OVERLAY_BIT, OverlayContainer, StructPatch};
pub use pieces::{Anchor, Buf, Piece, PieceTable};
pub use view::{CView, EditedSource, IndexView};

#[cfg(test)]
mod tests;
