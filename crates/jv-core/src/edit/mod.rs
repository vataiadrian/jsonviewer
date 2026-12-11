//! Editing (E1): piece table + structural patch over the unchanged Skeleton and physical
//! `Source`, strict draft validation, value-level operations, durable sidecar journal.
//! See `docs/ARCHITECTURE.md` §10–11.

pub mod format;
pub mod guard;
pub mod inplace;
pub mod map;
pub mod ops;
pub mod patch;
pub mod pieces;
pub mod reader;
pub mod reflink;
pub mod save;
pub mod shift;
pub mod sidecar;
pub mod target;
pub mod validate;
pub mod view;

pub use map::{
    EditError, EditMap, Facts, Group, Rebased, RowSplice, SavedStash, Snapshot, SpanRange, Splice,
    Step, Structure, TextChange, Txn, Written,
};
pub use patch::{ContainerId, FROZEN_BIT, OVERLAY_BIT, OverlayContainer, StructPatch};
pub use pieces::{Anchor, Buf, Piece, PieceTable};
pub use view::{CView, EditedSource, IndexView};

#[cfg(test)]
mod tests;
#[cfg(test)]
mod text_tests;
