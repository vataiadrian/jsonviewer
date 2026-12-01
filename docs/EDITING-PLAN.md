# Editing and writing — E0 plan (E1–E3)

Basis: `docs/EDITING-RESEARCH.md` (4-layer hybrid), code: `e816abf`. Notation: **[CODE]** = read from the
repo / verified by a test; **[PLAN]** = proposal; **[ESTIMATE]** = not measured.

## 0. In brief

- The Skeleton and the physical `Source` stay untouched. An `EditMap` sits on top of them: a piece list and
  a structural patch. `nav::Doc` sees the index through an `IndexView`, and the bytes through an `EditView`
  (`ByteSource`). Without edits, both are the identity.
- Every commit goes to the `.jvedit` sidecar immediately (append). The `.json` is untouched in E1.
- E2 writes in place (classes A and D) with an undo log. E3 brings class B, reflink, and the
  tail shift started behind a warning.
- **Clarification of the spec (E3):** the tail shift really does not need a second file, and the
  extra disk space really is only the growth. The crash-safe variant, however, journals the overlapping chunks,
  so if Δ < chunk, the write traffic is **≈ 2 × (N − p)**. The confirmation dialog must
  state this (see 8.3).

## 1. Answers to the E0 questions

| Question | Answer | Location |
|---|---|---|
| Can `parse_siblings` start directly after `{` / `[` (if the checkpoint of child 0 is deleted)? | **Yes.** The `FirstOrClose` state skips whitespace. Empty container: `Complete`, no error. It is also flawless over members and NDJSON lines filled with spaces ("deleted in place"). **Started from a comma, however, it returns an `ExpectedValue` error**, so translation must never start from a separator. An overlay checkpoint is **not needed**: on a dead checkpoint, use the previous live checkpoint, and as a last resort `start + 1` with ordinal 0. | `window/mod.rs:653-870`; test: `window/tests.rs` `siblings_can_start_right_after_open_bracket_and_over_blanked_members` **[CODE, green]** |
| Does the C rule (checkpoint after a child that cannot be scanned past within the window) survive deletion? | Yes. With in-place deletion the distances do not change; with sidecar deletion they only shrink. On a `Budget` stop, `nav` jumps to `checkpoint_exactly(ord)`, which works when translated with a logical ordinal. | `nav.rs:59-66, 211-220` [CODE] |
| `index/parallel.rs` | Editing does not affect it, because the builder only runs in original space. The single point of contact: `apply_stage2 → add_lines` (the format change of `line_table`). | `parallel.rs:216-273`, `builder.rs:167` [CODE] |
| `tree.rs` / `doc.rs` | `refs: HashMap<path, NodeRef>` is offset-dependent because of `NodeRef::Small(offset)`, so it must be dropped on edit (rebuilt lazily). The row cache is keyed by `version`; `version++` is enough. `parent_kind` reads with a logical offset and is correct through the `EditView`. | `doc.rs:54, 63, 248-259, 388-403` [CODE] |
| `line_table` consumers | A single consumer: the line number in the error list (`app.rs:714`). The stride-keyed table survives in-place writes (Δ = 0); it does not survive the tail shift. | `skeleton.rs:112-131` [CODE] |

Further facts that shape the plan:

- **mmap and piece boundaries.** In mmap mode, `Source::window` returns the whole file (`source.rs:258-268`), and
  `Bytes::window(data, base, file_len)` handles an arbitrary base (`bytes.rs:26-32`). So the
  `EditView` serves within a piece without copying, with a rebased slice. For a window spanning a piece
  boundary it copies ≤ 704 KiB (`nav.rs:78-80`).
- **`Source` is not `Send`** (`Rc`/`RefCell` in the pread cache, `source.rs:32-43`). For the E2 worker-thread
  unmap, the `Mmap` must be extracted from it (`Source::detach_map() -> Option<Mmap>`).
- **Search.** `search_reader_with<R: Read>` (`search.rs:118`) works with a reader. Logical
  search is therefore just a `PieceReader: Read`; the search core does not change.
- **Stdout pipe.** In release, `windows_subsystem = "windows"` (`main.rs:2`). With redirected stdout
  the inherited handle is expected to work [INFERENCE, to verify in E1]. If not, a separate
  console `jv-export` bin is needed.
- **Dependencies.** `windows-sys 0.61.2` and `crc32fast` are already in `Cargo.lock`
  (transitively). As direct dependencies they bring no new downloads. `reflink-copy` is only added
  in E3.
- **Doc debt.** The contradictions flagged by the research (`line_stride` 1 MiB, T = 256 KiB,
  `Root` kind) are fixed by the E1 ARCHITECTURE update.

## 2. Modules

| Module | Crate | Responsibility | Phase |
|---|---|---|---|
| `edit/anchor.rs` | jv-core | `Anchor` (original or add-buffer coordinate) | E1 |
| `edit/pieces.rs` | jv-core | `PieceTable`: piece list, prefix sums, logical ↔ anchor translation, splice | E1 |
| `edit/patch.rs` | jv-core | `StructPatch`: stale ranges, overlay containers, child deltas, relocations | E1 (relocation: E3) |
| `edit/view.rs` | jv-core | `EditView: ByteSource`, `IndexView` (+ `BigLookup`), `PieceReader: Read` | E1 |
| `edit/validate.rs` | jv-core | Strict RFC 8259 validator for drafts (does not affect the tolerant window parser) | E1 |
| `edit/ops.rs` | jv-core | Productions: value replace, key rename, insert, delete, NDJSON line; `Txn`, undo/redo | E1 |
| `edit/sidecar.rs` | jv-core | `.jvedit` format, fingerprint, write/replay, truncation | E1 (+E2/E3 records) |
| `edit/guard.rs` | jv-core | `BaseGuard`: a handle to the base file without `FILE_SHARE_WRITE`, also the write handle | E1 |
| `edit/inplace.rs` | jv-core | Class A/D: dirty spans, padding, undo log, recovery | E2 |
| `edit/slack.rs` | jv-core | Class B: stealing order, region rewrite | E3 |
| `edit/reflink.rs`, `edit/shift.rs` | jv-core | Class C: capability probe + splice; tail shift with a progress journal | E3 |
| `index/skeleton.rs` | jv-core | `line_table` → `Vec<LineMark>`; `Skeleton::rebase` (E3) | E1 / E3 |
| `rows.rs` | jv-core | `RowModel::splice_children` | E1 |
| `edit_ui.rs` | jv-app | Draft editor, orange bar, export dialog, in E3 confirmation dialog and progress | E1–E3 |

## 3. Data structures (E1)

```rust
// edit/anchor.rs — durable position: never moves, the logical offset is computed from it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Anchor { Orig(u64), Add(u64) }

// edit/pieces.rs
#[derive(Clone, Copy, Debug)]
pub struct Piece { pub buf: Buf, pub start: u64, pub len: u64, pub nl: u64 } // Buf = Orig | Add
pub struct PieceTable {
    pieces: Vec<Piece>,
    lstart: Vec<u64>,     // logical start (prefix sum); partition_point → O(log P)
    nl_before: Vec<u64>,  // '\n' prefix sum (logical line number)
    orig_ix: Vec<u32>,    // indices of the Orig pieces — MONOTONIC by original offset (v1: no moves)
    add_ix: Vec<u32>,     // indices of the Add pieces, sorted by add offset
    len: u64,
}
impl PieceTable {
    pub fn identity(file_len: u64) -> Self;               // 1 Orig piece; fast path: is_identity()
    pub fn anchor(&self, l: u64) -> Anchor;               // logical → anchor
    pub fn logical(&self, a: Anchor) -> Option<u64>;      // None: the byte is deleted
    pub fn logical_floor(&self, a: Anchor) -> u64;        // deleted → the deletion point (monotonic key)
    pub fn splice(&mut self, at: u64, remove: u64, insert: &[Piece]) -> Vec<Piece>; // → removed pieces
}

// edit/patch.rs — everything in which the logical structure differs from the Skeleton.
pub struct StructPatch {
    /// Original ranges about which the Skeleton no longer tells the truth (sorted, merged).
    /// In E1 = the removed Orig ranges; in E2 the ranges overwritten in place also go here.
    stale: Vec<Range<u64>>,
    overlay: Vec<OverlayContainer>,
    child_delta: Vec<ChildDelta>,            // per container, sorted by logical position
    relocations: Vec<(u64, u64)>,            // E3/B: anchors shifted within a region (old → new)
}
pub struct OverlayContainer {               // promoted small container or mini-index of a large paste
    pub start: Anchor, pub last: Anchor,     // last = the closing bracket (end = logical(last) + 1)
    pub kind: ContainerKind, pub child_count: u64, pub parent: ContainerId,
    pub checkpoints: Vec<(Anchor, u64)>,
}
pub struct ChildDelta { pub container: ContainerId, pub at: Anchor, pub delta: i64 }
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ContainerId { Base(u32), Overlay(u32) }
// In NodeRef::Big(u32): overlay = 0x8000_0000 | k. The base Vec grows during indexing, so
// the "index ≥ base length" scheme would collide.

pub struct EditMap {
    pub pieces: PieceTable,
    pub add: Vec<u8>,                        // append-only add buffer (v1: in memory, ≤ 256 MiB)
    pub patch: StructPatch,
    undo: Vec<Txn>, redo: Vec<Txn>,
    pub version: u64,
}
pub struct Txn {
    pub seq: u64, pub at: u64, pub removed: Vec<Piece>, pub inserted: Vec<Piece>,
    pub patch: PatchDelta,                   // child deltas, new overlay, new stale ranges
    pub rows: RowSplice,                     // { parent_path, at_ordinal, removed, inserted }
    pub label: String,                       // „$.users[5].email átírva” ("$.users[5].email rewritten")
}

// edit/view.rs
pub struct EditView<'a> { src: &'a Source, map: &'a EditMap }      // impl ByteSource
pub struct IndexView<'a> { skel: &'a Skeleton, map: Option<&'a EditMap> } // impl BigLookup
// container(id) → CView { start, end, child_count, kind } with logical values;
// checkpoint_for_ordinal / _for_offset / _exactly: binary search on the ORIGINAL checkpoint Vec,
// with a monotonic translated key (ordinal + Σdelta, or logical_floor), then stepping back over dead
// entries. A value-level commit kills at most 1 checkpoint per parent, so the
// step-back is O(edits).

// index/skeleton.rs — explicit pairs instead of the stride key (+0.4 MB at 50 GB) [ESTIMATE].
pub struct LineMark { pub offset: u64, pub newlines_before: u64 }
```

**Switching `nav::Doc` over.** `Doc<'a, S> { src: &S, ix: IndexView<'a>, budget }`. The `skel.container(..)`,
`big_at`, `checkpoint_*` and `BigLookup for Skeleton` calls all go through the `IndexView`.
With `map = None` every branch is the identity. Regression is measured by `measure.ps1` and the existing benchmark.

**`ByteSource for EditView`.** If `[start, start + len)` is within one piece, zero-copy:
`Bytes::window(piece_slice, logical_start, logical_len)`. If the window spans a piece
boundary, it returns a `Win::Owned` copy (≤ 704 KiB, on mmap too). For the identity, direct delegation.

**Translation calls per frame.** A visible window is about 1–4 `children` calls, and each is
at most a few translations (checkpoint + `big_child` per child). For the 50 visible rows that comes to
≤ ~200 × O(log P).

## 4. Edit productions (E1)

Every operation replaces a **complete value or member** with a complete one, together with its separators. So the
lexer state and the depth at the end of the edit are the same as before. The draft goes through the
strict validator in `validate.rs`; numbers and strings are kept byte-exact (N1 forbidden).

| Operation | Removed logical range | Inserted bytes | Structural patch |
|---|---|---|---|
| Replace value | `[value, value_end)` | the draft | old large container and its descendants `stale`; new large value: overlay mini-index |
| Rename key | `[key, key_end)` | JSON string | — (duplicate key: forbidden in a small container, warning above 4096 members) |
| Insert after sibling k | empty, `at = end(k)` | `,` + the whitespace before sibling k + draft | parent: `ChildDelta +1`; rows: `splice_children(+1)` |
| Insert into empty container | empty, `at = start + 1` | draft | same |
| Delete (not last) | `[start(k), start(k+1))` | — | `ChildDelta −1`; checkpoint k is dead |
| Delete (last, k > 0) | `[end(k−1), end(k))` (with the preceding comma) | — | same |
| Edit / delete / append NDJSON line | the line's value / the line + `\n` / empty at the logical EOF | draft / — / (`\n` if needed) + record + `\n` | root `ChildDelta` |

- **When is it editable?** If the target value is fully indexed (`value_end ≤ indexed_until`). Inserting into an open
  (`OPEN_END`) parent is allowed: the delta is relative and is added on top of the indexer's absolute
  `child_count`.
- **Promotion.** If the logical span of a small ancestor is ≥ T, `index_slice` runs on its logical bytes
  (≤ T + draft), and the result becomes an overlay container with anchors. The same mini-index serves a large
  paste.
- **`RowModel::splice_children(path, at, removed, inserted)`.** Expanded children with an ordinal above `at + removed`
  shift, those in between drop out, and `child_count` adjusts. O(expanded
  children).
- **Undo/redo.** The inverse splice puts back the removed pieces (references, not bytes), together with the inverse
  of the patch and the row splice. Every commit drops the `refs` cache.

## 5. Sidecar: `.jvedit` (E1 core; extended with E2/E3 records)

**Location.** Next to the file, named `<name>.jvedit`. If the directory is not writable:
`%LOCALAPPDATA%\jsonviewer\sidecar\<fileid-hex>.jvedit`.

**Header.** Two 4 KiB slots (A/B). Both contain `seq` and a CRC32; the valid slot with the higher `seq`
wins, so a header update is never left half-done.

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | magic `JVEDIT\0\x1A` |
| 8 | 2 + 2 | format version (1), flags (e.g. NDJSON "delete + new version at EOF") |
| 16 | 8 | `seq` |
| 24 | 8 + 8 | base file size, mtime (ns) |
| 40 | 8 + 16 | volume serial number + 128-bit FileId (`FILE_ID_INFO`); on Unix dev + ino |
| 72 | 4 × 64 | CRC32 of 64 samples (4 KiB samples: first, last, evenly spaced; per sample, so that after our own in-place write the unaffected samples can be checked separately) |
| 4092 | 4 | CRC32 of the slot |

**Records** (from 8192): `[u32 len][u8 kind][payload][u32 crc32(kind ‖ payload)]`.

| Kind | Payload | Phase |
|---|---|---|
| 1 `AddBytes` | add offset, bytes | E1 |
| 2 `Txn` | seq, at, remove_len, inserted piece references (`Orig{start,len}` / `Add{start,len}`), `PatchDelta`, `RowSplice`, label | E1 |
| 3 `Undo` / 4 `Redo` | seq | E1 |
| 10 `InPlaceIntent` / 11 `InPlaceDone` | id, region aligned to 4 KiB, pre-/post-CRC, pre-image / id | E2 |
| 12 `Materialized` | which transactions went into the .json, add → orig mapping | E2 |
| 20–23 `Shift*` | intent (p, Δ, N, chunk), journal slot, progress, done | E3 |

**Writing and durability.**
- Every commit is immediately a `write` to the sidecar, so it survives a process crash.
- `Ctrl+S` calls `FlushFileBuffers` (against power loss); the same happens on close.
  At interactive pace this is a few KB, under a ms.
- The sidecar is created at the first commit; then flush (on Unix, the directory's too).

**Opening.**
1. If there is a sidecar: header → fingerprint (size + mtime + FileId + 64 samples).
2. On mismatch: **never applied**. Bar: „A .json megváltozott a sidecar óta. [Sidecar
   félretétele] [Megnyitás nélküle]” ("The .json has changed since the sidecar. [Set sidecar aside] [Open without it]").
3. On match: replay up to the first bad or truncated record, truncating there.

The structural patch (child deltas, overlay) is a fact stored in the record, not recomputed. So
replay does not need a finished index.

**Lock (`BaseGuard`).** Lives from the first commit until the sidecar is emptied (or the app
closes). The handle is read-write (if possible) and shared as `FILE_SHARE_READ | FILE_SHARE_DELETE`:
- An external writer cannot open the file (error 32). Our own indexer and reader handles are
  compatible. E2's writes go through this same handle, so there is no self-inflicted sharing conflict.
- If the guard cannot be opened because someone else already holds the file for writing: yellow bar, „Más program írásra nyitva tartja
  a fájlt — a módosítások a sidecarban maradnak, a helyben írás tiltva.” ("Another program holds the file open for writing — changes stay in the sidecar, in-place writing is disabled.")
- On Unix there is no mandatory lock. There, a jv-watch fingerprint mismatch shows a red bar, and in-place writing
  is disabled.

## 6. E1 — implementation, tests, measurement

**Order (one commit at the end):**
1. `LineMark` + `RowModel::splice_children`. Existing tests stay green unchanged.
2. `PieceTable` + proptest (random splice sequence ⇔ naive `Vec<u8>`: bytes, `anchor`/`logical`
   round trip, line number).
3. `StructPatch` + `IndexView` + `EditView`, then switching `nav::Doc` over.
   **Main oracle (proptest):** after random value-level edits, `children` / `locate` /
   `child_count` over `EditView + IndexView` ≡ the same on the materialized bytes, freshly
   indexed. With small T/C, so that large containers, checkpoints and promotion also occur.
4. `validate.rs` (proptest against `serde_json`) + `ops.rs` + undo/redo.
5. `sidecar.rs`:
   - Test: replay ≡ in-memory state.
   - Test: tail truncated or corrupted at every byte position → recovers up to the last intact
     record.
   - Test: does not apply on fingerprint mismatch.
   - Plus `BaseGuard` (Windows test: foreign write handle → error 32).
6. `PieceReader` + export / „Mentés másként” ("Save As") (worker, `catch_unwind`, `.tmp` → fsync → rename; not allowed
   onto the base file) + CLI: `jsonviewer FILE --export OUT|-`.
7. UI:
   - Editing: `Enter`/`F2` edits, `Insert` inserts after the selection, `Delete` deletes;
     `Ctrl+Z` / `Ctrl+Y`.
   - Draft editor with live validation (error location underlined).
   - Orange bar: „● N nem véglegesített módosítás (Sidecar) — A lemezen lévő .json még
     változatlan. [Véglegesítés a .json-ba] [Exportálás]” ("● N uncommitted changes (Sidecar) — The .json on disk is still unchanged. [Commit to the .json] [Export]"). In E1, „Véglegesítés” ("Commit") is **disabled**,
     with an „E2-ben érkezik” ("Coming in E2") tooltip, because without a full copy it has nothing to do yet.
8. `benches/editmap.rs` + `measure.ps1` + ARCHITECTURE.md chapter 15.

**Mandatory measurement (criterion):**
- `anchor()` and `logical()` with 1,000 and 10,000 pieces.
- `children(…, 50)` on an edited large array, in mmap and pread modes.
- Materializing a 704 KiB window across a piece boundary.
- **Criterion:** the extra CPU per scroll frame is < 1 ms at 10,000 pieces. Without edits, the
  `measure.ps1` numbers stay within noise relative to §13.

**Done when:** all tests and proptests are green; clippy is clean (no `unwrap`/`expect`); 0% CPU
when idle; the measurements above are in ARCHITECTURE; a separate commit has been made.

## 7. E2 — in-place writing (classes A and D)

- **Unit: the "dirty span", not the transaction.** The maximal non-identity run between two adjacent Orig pieces:
  original gap `[a, b)` and logical content `L`.
  - **Class A:** if `|L| ≤ b − a`, `L` goes in its place and the remainder is `0x20`. The padding
    goes on the line after the following `,` / `}`, before the LF (the separators in between slide left). If the
    line has no LF, directly after the value.
  - **Class D:** line replacement works the same way. On deletion the record and the `\n` become spaces, but only
    if the surviving adjacent line is ≤ 16 MiB (configurable). EOF append: `SetEndOfFile` + write. The
    optional "delete + new version at EOF" lives in a header flag.
- **The Ctrl+S sequence (one batch).**
  1. Precondition: indexing is complete, search is cancelled (results marked stale).
  2. Per span, a pre-image aligned to 4 KiB (pread on the guard handle) → `InPlaceIntent`
     (pre-, post-CRC) → **sidecar flush**.
  3. `Source::detach_map()` → drop of the `Mmap` on a worker thread (unmap 10–291 ms, [research EXP]).
     No slice derived from the `Mmap` is alive during the write.
  4. `watch.unwatch()`.
  5. `WriteFile` per span on the guard handle → **base flush** → `InPlaceDone` + `Materialized`
     → new header slot (new fingerprint) → sidecar flush.
  6. Remap on the UI thread (≈ 0.1 ms), then `watch.watch(new stamp)`. Because of the new generation, our own
     write does not trigger an "external change" notice.
  7. The piece list merges back into the identity. `StructPatch.stale` keeps the overwritten
     ranges until reindexing happens.
  8. Status bar: „Mentve helyben (X ms, 0 GB másolás)” ("Saved in place (X ms, 0 GB copied)").
- **Recovery on open.** If there is an `Intent` without `Done`, the region's CRC decides:
  - post → done;
  - pre → not written;
  - other → write back the pre-image + flush, idempotently.

  In all three cases the transaction stays in the sidecar; no data is lost. If it was interrupted before the header update:
  the FileId and the size match, the unaffected samples match, the affected region's CRC is
  pre or post → acceptable.
- **Not writable in place** (longer `L`, minified, Δ > 0 in the middle of the file): stays in the sidecar, per the
  bar's counter.
- **Tests:**
  - Crash simulation after every step (fault-injecting writer) → after recovery the .json is either the
    old or the new one. The sidecar's logical view is identical in both cases.
  - mmap → pread → mmap cycle; no jv-watch self-notification.

## 8. E3 — classes B and C

### 8.1 Class B (slack borrowing)

Stealing order per the research:
1. earlier padding;
2. trailing spaces;
3. CRLF `\r`;
4. space after `:`;
5. indentation, level by level.

Never the LF or a byte inside a token. The region is ≤ 4 MiB, with at most 64 KiB stolen; the file length is
unchanged, with the same undo log. Anchors within the region shift: the
`StructPatch.relocations` gets old → new pairs (≤ ~64 checkpoints + a few containers), and the pieces
merge back. Before that, sampling on real files (research, open question 1).

### 8.2 Class C, fast path

Capability probe on the same volume: temporary file, 2 clusters, single-cluster clone with
`reflink-copy`'s `ReflinkBlockBuilder`. We do not rely on the file system's name. The splice:
- clone `[0, a)`;
- bridge: `[a, p)` + new content + old bytes up to s + whitespace to a multiple of B;
- tail clone (on ReFS < 4 GB/call).

Then flush → rename (`std::fs::rename`, POSIX semantics) → reopen `Source` →
`Skeleton::rebase` on a worker (o → o + cumΔ, merging in the patch, shifting the `LineMark`s).

### 8.3 Class C, tail shift

**Confirmation dialog** for the „Véglegesítés a .json-ba” ("Commit to the .json") button. It only appears if neither A/D, nor
B, nor reflink applies. Contents:
- the size of the tail to shift (N − p_min, e.g. „38,4 GB”);
- extra disk space: Δ + 128 MiB journal space in the sidecar; no second file;
- **write traffic:** (N − p), or ≈ 2 × (N − p) if Δ < chunk (see below);
- estimated time from the drive type (`IOCTL_STORAGE_QUERY_PROPERTY` seek penalty → NVMe / SATA SSD /
  HDD), as a range (e.g. „~1–4 perc” ("~1–4 min")), refined after the first GiB of the run;
- warning: the .json is invalid JSON during the shift; after a power loss or close, the
  next open resumes from the journal; no other program should read it meanwhile;
- buttons: **[Indítás] [Maradjon a Sidecarban] [Mentés új fájlba…]** ("[Start] [Keep in Sidecar] [Save to new file…]").

**Execution.**
- Without mmap, back to front, in 64 MiB chunks.
- If Δ ≥ chunk, the destination does not overlap the not-yet-copied source: no journal, only a `ShiftProgress` record
  and a flush per chunk.
- If Δ < chunk, the overlapping part of the chunk (c − Δ bytes) first goes into the sidecar's two-slot journal
  ring. Order: flush → write → base flush → progress. This is a physical constraint: without flush ordering, the
  source of a half-written chunk cannot be restored any other way.
- Progress bar: %, MB/s, time remaining.
- On window close, `CancelClose` + warning. „Szüneteltetés” ("Pause") stops at a chunk boundary, and the
  file is invalid until resumed; we state this next to the button.
- At the end, `Skeleton::rebase`.

## 9. Decisions that need your approval (with a default proposal)

| # | Question | Proposal |
|---|---|---|
| 1 | What does `Ctrl+S` do? | Every commit is written to the sidecar immediately (write). In E1 `Ctrl+S` is a flush; from E2 on, flush + A/D in-place write. „Véglegesítés a .json-ba” ("Commit to the .json") tries everything (E3: B/C too). |
| 2 | Where should the sidecar live? | Next to the file, `<name>.jvedit`; `%LOCALAPPDATA%` fallback. |
| 3 | Can you edit while indexing? | Only fully indexed values. In-place writing only with a complete index. |
| 4 | Locking | From the first commit until the sidecar is emptied, the .json is held open without `FILE_SHARE_WRITE`: an external editor cannot save until then. |
| 5 | Line breaks in NDJSON drafts | Line breaks between tokens automatically become spaces (only whitespace changes); numbers and strings are not touched. |
| 6 | Draft size | ≤ 16 MiB; above 1 MiB validation runs on a worker. |

## 10. Risks

| Risk | Mitigation |
|---|---|
| `IndexView` enters every nav call → regression without edits | The identity fast path; `measure.ps1` and the existing criterion benchmark in every phase |
| Subtle bugs in overlay promotion and the C rule (silently missing children) | The 6.3 oracle proptest with small T/C; torture files after editing |
| The sidecar fingerprint after our own in-place write | Per-sample CRC + two-slot header; crash-injection test (E2) |
| The stdout pipe with the GUI subsystem | Verified in E1; if it does not work, a separate console bin |
| The benefit of class B on real files is unknown | Sampling before E3; if the target files are minified or NDJSON, B can be dropped |
