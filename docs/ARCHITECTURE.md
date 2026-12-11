# jsonviewer — architecture

Engineer-facing description of the current design. User-facing overview: `README.md`.
Editing background and alternatives considered: `docs/EDITING-RESEARCH.md`; jq queries:
`docs/JQ-RESEARCH.md`.

Goals: first rows of multi-ten-GB JSON / NDJSON files in well under 100 ms, 60+ FPS scrolling,
resident memory ~0.1–1 % of the file size, and value edits without rewriting the file whenever
possible.

## 1. Overview and key decisions

**No full per-node index.** In compact JSON a node is ~12 bytes of file, so *any* per-node index is
~1:1 with the file. Measured on 1,000,000 nodes (11.8 MB file):

| Representation | Size | Ratio to file |
|---|---|---|
| `serde_json::Value` | 94.9 MB heap | 8.1× |
| Dense tape, 12 B/node | 12.0 MB | 1.02× |
| Skeleton (big containers + checkpoints + line table) | ~7 KB | 0.06 % |

Hence a **two-level index**:

1. **Skeleton (global, built in the background):** only containers spanning ≥ `T` = 256 KiB, plus,
   among each big container's children, a checkpoint at least every `C` = 64 KiB. Memory ≤
   `size / C × 16 B + size / T × ~80 B`.
2. **Window tape (local, lazy, uncached):** a dense 12 B/node tape of just the visible range, parsed
   for every child query and dropped afterwards. Only the on-screen rows are cached (by the app,
   keyed by position and model version).

Other load-bearing decisions:

- **Node identity is the ordinal path** from the virtual root (`Vec<u64>`): 50 GB can hold far more
  than 2³² nodes. `u32` exists only inside a window and as a big-container index.
- **Indexing reads with `read()`; display reads through `Source`** (mmap or pread, §4). Indexing
  never maps the file, so it does not inflate the working set and its I/O stays sequential.
- **Everything is iterative** (explicit stacks, iterative drop): a 50,000-level `[[[[…` is fine.
- **The UI thread owns all state.** Background threads send results over channels and wake the UI;
  no shared locks on the render path.
- **Edits never modify the Skeleton or the physical source.** A piece table + structural patch
  presents the logical document on top (§10); writing to the `.json` is a separate crash-safe step
  (§11).

## 2. Crates and modules

`jv-core` has no GUI dependencies (testable and benchmarkable without egui); `jv-app` is the eframe
UI, binary `jsonviewer`.

| Module | Responsibility |
|---|---|
| `jv-core/src/scan/` | 64-byte block classifier (SSE2 on x86_64, portable elsewhere; scalar reference = oracle), escape parity, Pass A, Pass B, SIMD whitespace skip |
| `jv-core/src/index/` | `Builder` (token state machine → Skeleton), `parallel.rs` (chunk-local Stage 2 + stitch), `skeleton.rs`, reference / staged / streaming drivers |
| `jv-core/src/window/` | Lazy, tolerant window parser → 12-byte `Node` tape |
| `jv-core/src/nav.rs` | `Doc`: child access, `locate(offset)`, JSON Path, adaptive windows, `skip_gap` |
| `jv-core/src/rows.rs` | `RowModel`: virtualized expand tree |
| `jv-core/src/search.rs` | Background search |
| `jv-core/src/source.rs` | `Source` (mmap / pread + LRU page cache), `sniff_content`, `detect_format` |
| `jv-core/src/bytes.rs`, `text.rs` | `ByteSource` / `Bytes` views with absolute offsets; bounded string decoding, JSON Path segments |
| `jv-core/src/pool.rs`, `config.rs` | Worker pool; `IndexConfig` defaults and validation |
| `jv-core/src/edit/` | Editing engine and commit paths (§10, §11) |
| `jv-core/src/jq/` | jq filters with jaq in the `--jq-worker` process: converter, writer, engine, protocol, worker, parent side, limits (§16) |
| `jv-app/src/app.rs` | Toolbar, search bar, status bar, notices, commit / export / finalize orchestration |
| `jv-app/src/doc.rs` | `OpenDoc`: Source + delta-built Skeleton + RowModel + path→`NodeRef` cache + visible-row cache |
| `jv-app/src/tree.rs` | Custom virtualized tree list (`u64` row index) |
| `jv-app/src/editing.rs`, `edit_ui.rs` | Edit session (sidecar, lock, undo/redo, commit, recovery), draft editor, `--export` |
| `jv-app/src/finalize.rs` | Tail-shift confirmation / progress windows, `jv-shift` thread |
| `jv-app/src/watch.rs`, `restore.rs` | External change detection; semantic view restore |
| `jv-app/src/query.rs` | Query (jq) panel: target, job, live status, results (§16.4) |
| `jv-app/src/measure.rs` | `--measure` scenario runner (driven by `testdata/measure.ps1`) |

Workspace lints deny `unwrap_used` / `expect_used`, warn on `panic` / `indexing_slicing`. Release:
fat LTO, 1 codegen unit, `panic = "unwind"` (worker panics are caught), stripped. Renderer `glow` by
default (smaller, faster start); `--features wgpu` is available. `serde_json` is a test oracle only.

## 3. Threading and data flow

```
 Disk ─▶ reader (sequential read(), buffer pool of in_flight) ─▶ worker pool: Pass A, Pass B, local Stage 2
                         ▲ empty buffers                                     │ (any order)
                         └──────────── jv-indexer: ordered prefix + stitch ◀─┘
                                             │ SkeletonDelta (crossbeam) + notify()
 UI thread: applies deltas at frame start, reads only the visible rows through Source
```

| Thread | Role |
|---|---|
| UI | Owns `OpenDoc`; applies deltas; renders ~50 visible rows; never waits on background work |
| `jv-indexer` + scoped reader | Streaming index (§5), order-preserving stitch; cancelled via `Arc<AtomicBool>` when the `IndexHandle` drops |
| `jv-worker-N` | Dedicated rayon pool of `available_parallelism − 1` threads, so one core stays with the UI (a saturated global pool measurably delayed first frames). Used by indexing and search |
| `jv-search` | Sequential 8 MiB reads; sub-slices searched (and scoped) on the worker pool |
| `jv-watch` | Change detection (§9.4) |
| `jv-unmap` | Drops the old `Mmap` during an in-place commit; joined only when the file shrinks (Windows cannot truncate a mapped file) |
| `jv-export`, `jv-shift` | Export of the logical document; tail shift (§11.5) |
| `jv-jq`, `jv-jq-send`, `jv-jq-err` | jq worker process: reads its messages, sends the job then holds stdin open, collects stderr (§16). The worker itself runs jaq on a 64 MiB-stack thread (node query), or reads on its run thread and runs jaq on `jv-jq-0..N` (8 MiB stacks) with `jv-jq-emit` restoring file order (stream, §16.5) |

- **Wake-ups:** background threads call `notify` (`request_repaint`) per event — no polling. While
  work runs, a 250 ms safety heartbeat; while a view restore is pending, 100 ms. Idle: 0 % CPU.
- **Progressive open:** the first chunk is 1 MiB and its delta is sent at once; later deltas every
  32 MiB. `OpenDoc::open` waits ≤ 25 ms for the first delta, so the first frame already shows rows.
- **Panic isolation:** worker tasks and background threads run under `catch_unwind`; indexer
  failures arrive as `IndexEvent::Failed`. jq filters run in a separate process (§16).
- **Open lifecycle (`App::open_with`):** cancel search → drop the doc (index cancelled, mapping /
  handle closed, sidecar flushed, lock released) → only then `Source::open`. Open errors (sharing
  violation 32/33, not found, permission) offer "Retry (F5)" and keep the saved view.

## 4. Source: mmap vs pread

| | mmap | pread |
|---|---|---|
| Access | zero-copy; a window is a slice of the whole mapping | positioned reads, LRU cache of 64 × 64 KiB pages (4 MiB) |
| Navigation | fastest | slightly slower; a short window is retried ×4 up to 64 MiB (§6.4) |
| External truncation | Windows: refused (`ERROR_USER_MAPPED_FILE`, 1224) — also breaks editors that save by rewriting. Unix: **SIGBUS** | safe; others may truncate, delete or rewrite |
| Default | Windows | Unix |

- **Why pread on Unix:** a mapping touched past the new end of a truncated file raises SIGBUS.
  Catching it is not attempted: the only exit from the handler is `siglongjmp`, which skips
  destructors (UB in Rust). pread costs next to nothing (Linux field test: 102 ms open, 7.78 ms
  scroll frame). The Unix preference uses its own storage key (`pread_unix`), so an older stored
  mmap choice does not carry over.
- **Mitigation under `--mmap` on Unix:** when `jv-watch` sees the file shrink, the mapping is
  released and the file reopened in pread for the session. This narrows the window only: the
  watcher polls every 1.5 s and only while focused.
- **Selection:** `--mmap` / `--no-mmap` or the persisted "No mmap" toolbar option (next open). A
  failed mapping falls back to pread automatically, with the reason recorded. The status bar shows
  the mode; reloads and commits keep it.

## 5. Scanning and indexing

### 5.1 Scanner: Pass A and Pass B

Each chunk is read from disk once and scanned twice while hot. simdjson's stage-1 technique on
64-byte blocks: bitmasks for `"`, `\`, structurals and whitespace; escaped quotes removed via
backslash-run parity. `simd-json` / `sonic-rs` are not used: they build value trees, we need offsets.

- **Pass A — quote parity for all 4 entry states** (`in_string` × `escaped`), parallel. `in_string`
  only XORs the parity; `escaped` matters only for the leading backslash run of length `L`: if
  `L < len` the escape status of `chunk[L]` flips (parity flips iff it is `"`), otherwise only the
  exit escape state flips. One pass yields `quote_odd[2]` and `exit_escaped[2]`
  (`ChunkParity::apply`). In NDJSON a chunk containing `\n` has an entry-independent exit state.
- **Ordered prefix:** one `(in_string, escaped)` pair per chunk, sequentially — negligible.
- **Pass B:** with the entry state known, positions of `{ } [ ] , :` (and NDJSON `\n`) outside
  strings as `u32` chunk-relative offsets; the kind is the byte itself.

### 5.2 Pipeline parameters

- `IndexConfig` defaults: chunk 512 KiB (first chunk 1 MiB), `T` 256 KiB, `C` 64 KiB, line stride
  1 MiB, 1000 stored errors, delta every 32 MiB, `in_flight = min(workers, 16) + 2`. Validation
  requires `T ≥ C` and `T, C ≤ 256 MiB` (so the window budget fits in `u32`).
- Pipeline RAM ≈ `in_flight × (chunk + 4 B × tokens)`; a buffer returns to the pool after the
  stitch. 512 KiB × 17 beat 4 MiB × 6 and 1 MiB × 18 on speed and peak RSS (§12).
- No `FILE_FLAG_SEQUENTIAL_SCAN`: measured, it made repeated opens read from disk instead of the
  page cache (199 MiB/s vs 8 GiB/s) and did not speed up cold reads.
- If the file shrinks while being read, the actually read length becomes `file_len`.

### 5.3 Parallel Stage 2: segments and stitch

A container opened inside a chunk is fully known from its opening on, so the worker computes its
interior (child count, checkpoints, `T` promotion, errors, recovery) with the same `Builder` code —
a **segment**. The stitcher replays only tokens at relative depth 0 (frames open at chunk start;
2–4 % of tokens) and splices segments in: outer-frame promotion up to the segment's last token, the
opening's `value_start`, the segment's containers with index / parent / depth offsets (bit-identical
thanks to pre-order), errors in order under the global limit, and a tail segment's open frames onto
the global stack.

When a local decision needs outside knowledge — an unmatched closing bracket, or an NDJSON line end
inside an open local frame — the chunk falls back to **raw replay** from the segment start: correct,
slower, only on malformed input. NDJSON uses one segment per line. Equivalence:
`index_slice_staged` (deterministic) and `index_stream` (parallel) ≡ `index_reference`.

### 5.4 Skeleton: big containers, checkpoints and the C-rule

```rust
pub struct BigContainer {      // span ≥ T, pre-order (sorted by start)
    pub start: u64,            // '{' / '[' offset; virtual root: 0
    pub end: u64,              // after the closing bracket; OPEN_END (u64::MAX) while open
    pub child_count: u64,      // NDJSON root: number of lines
    pub parent: u32,           // root: u32::MAX
    pub kind: ContainerKind,   // Root (virtual, element 0) | Object | Array
    pub depth: u32,
    pub truncated: bool,       // closed by an error (EOF, NDJSON line end, mismatched bracket)
    pub checkpoints: Vec<Checkpoint>, // { offset: u64, ordinal: u64 } — 16 B
}
```

**C-rule:** the first child is always a checkpoint; afterwards a child gets one if
`child_start − last_checkpoint ≥ C`. A checkpoint is only `(offset, ordinal)` — "the `ordinal`-th
child starts here" (members: at the key's quote). Finding child `k` = binary search + forward scan
of < `C` bytes. Since `T ≥ C`, the sibling after any big child — or after any scalar or whitespace
run ≥ `C` — is guaranteed to be a checkpoint, so navigation never scans across one.

NDJSON: the root is a virtual array separated by `\n` (a raw newline cannot occur inside a JSON
string, so `\n` is always a record boundary).

### 5.5 Line table and errors

- `line_table`: one `LineMark { offset, newlines_before }` per 1 MiB; explicit offsets so marks
  survive rebasing. `line_of(offset)` = binary search + counting ≤ 1 MiB. 16 B per MiB.
- A grammar state machine over structural tokens (`{,`, `[:` …) records the first 1000 errors with
  offset (line / column lazily); the counter keeps running. NDJSON resynchronizes at the next `\n`;
  JSON closes to the nearest matching frame on a mismatched bracket and marks containers
  `truncated`. Open at EOF → "truncated file, N unclosed containers"; the tree stays usable up to
  what was read. Scalar contents are validated lazily by the window parser.

### 5.6 Content and format detection

- **UTF-8 BOM:** the indexer sees it as three spaces (positions unchanged, chunk-boundary safe);
  `detect_format` skips it.
- **`sniff_content`** (first 8 KiB): UTF-16 BOM, NUL ratio and even/odd NUL distribution, control
  characters → `Text | Utf16Le | Utf16Be | Binary`. Non-text is not indexed; an info bar offers
  "Open anyway (as text)".
- **`detect_format`:** `.ndjson` / `.jsonl` / `.ldjson` → NDJSON; otherwise NDJSON iff the first
  value parses completely and a newline plus another value follow.

## 6. Window parser and tape

### 6.1 Tape and `u32` safety

```rust
#[repr(C)]
pub struct Node {   // 12 B, pre-order: every subtree is a contiguous range
    off: u32,       // window-relative; object members: the KEY's opening quote
    skip: u32,      // subtree size in nodes → next sibling = i + skip
    info: u32,      // kind:3 | key:1 | partial:1 | big:1 | n:26 (children / scalar length, saturating)
}
```

No text, parent or expansion state: parents come from top-down resolution, text is decoded only for
visible rows, expansion lives in `RowModel`. A big child is a stub (`big` flag, via `BigLookup`).

Budget = `2 × (T + C)` = 640 KiB (window = budget + 64 KiB for the value after a key). All positions
are `usize`/`u64`; `off` is formed only within `base..=base + budget` by checked conversion.

- *Soft limit* (`budget / 2`): new siblings start only below it, so a small (< `T`) one always fits.
- *Hard limit* (`budget`): whatever extends past it — only a scalar larger than `T`, e.g. a 5 GiB
  string — gets `partial` and the parse stops; the next sibling is reached via its checkpoint.

### 6.2 Tolerance and string scanning

- **Tolerant:** an invalid scalar becomes an `Invalid` node and parsing continues; control
  characters and unknown escapes in strings are accepted; missing comma / colon / key / value,
  extra comma and mismatched brackets use the builder's recovery, so child counts agree. Only EOF
  and (NDJSON) end of line inside a value are fatal. The first error is recorded on the tape.
- **`STRING_SCAN_CAP` = 16 MiB**, measured from the string's own start, not the window: a 1 MiB key
  or a string straddling the window edge is complete; longer ones become `partial`. A level-0 value
  gets its own budget (`limit` = value start + budget), so a small container after a long key or
  whitespace run is complete.
- `decode_string` reads only what it outputs, so a 50 MB string costs nothing per frame. Display
  caps: keys 60 characters, values 400; bad escapes / UTF-8 → U+FFFD.

### 6.3 Whitespace budget

Between siblings (level 0) whitespace is skipped with the SSE2 classifier (~10 GB/s; byte loop for
short runs), but bounded to `budget / 2`. A longer run stops with `Stop::Budget`; as the run is
≥ `C`, the next child is a checkpoint and the caller jumps there instead of reading megabytes of
whitespace every frame.

### 6.4 Adaptive windows and `skip_gap`

- **pread:** if a sibling parse ran out of window before EOF without progress (or the last element
  is partial), `Doc::siblings_adaptive` retries with a 4× window, up to 64 MiB. On mmap the window
  is the whole file.
- **`Doc::skip_gap`:** commit padding can leave a long whitespace run whose C-rule checkpoint was
  lost (e.g. when a reindexed overlay froze). If the parse stops inside whitespace, `skip_gap` steps
  linearly over it (and at most one comma) to the next value: slower, always correct; the next
  reopen's fresh index restores the checkpoint.

## 7. Navigation, row model and view restore

### 7.1 `Doc` and `NodeRef`

`nav::Doc` works over any `ByteSource` and an `IndexView` (`Doc::new` = plain Skeleton,
`Doc::with_index` = edited view, §10). `NodeRef::Big(u32)` is a Skeleton (or overlay) index, 0 =
virtual root; `NodeRef::Small(u64)` is the value's offset.

- `children(node, from, n)`: big → nearest checkpoint ≤ `from`, then sibling scan in batches of
  4096; small → parse the value's window. Consecutive visible rows need one window parse.
- `locate(offset)` only *reads*: down the Skeleton via `checkpoint_for_offset`, window parse →
  ordinal path, plus whether the offset is in a key, a value or punctuation.
- JSON Path: `$.users[42].email`; non-identifier keys as `['a b']` with control characters
  escaped; `$` → `['$']`.

Outside the Skeleton, file offsets live only in `NodeRef::Small` and the app's path→`NodeRef` cache
(`OpenDoc::refs`, dropped after every edit).

### 7.2 `RowModel`

Stores only **expanded** nodes: per node `child_count`, expanded `kids` sorted by ordinal, prefix
sums of their visible rows, and `rows = child_count + Σ rows(expanded kids)`. Memory follows what the
user expanded, not the file.

- `resolve(row)` → ordinal path in O(depth × log E). No closing-bracket rows (`▸ users [ 1 204 331 ]`).
- `reveal(path)` expands only the target's ancestors (search jumps); `expand_all` is bounded to
  10,000 new containers or 5 levels; `set_count` follows big containers growing during indexing;
  `splice_children` adjusts expanded branches after an edit.
- All mutations and drop are iterative.

### 7.3 View restore (reload, commit, tail shift)

`jv-app/src/restore.rs` saves a **semantic** view and replays it on the new content:

- Paths: members by key (+ old ordinal as a hint for duplicate keys), elements / NDJSON lines by
  index — a key inserted at the front does not shift the view.
- Saved: ≤ 300 expanded branches in pre-order (ancestor-closed prefix), the selection, and the top
  row with its sub-row pixel offset.
- Key lookup: within ±32 of the old position, then from the start over ≤ 4096 children; otherwise
  stop at the parent.
- Progressive: unindexed means "pending", not "deleted". A child list is final when its container
  is a closed big one, or a small one whose `start + T` is indexed. Retries every 150 ms with an
  8 ms budget per step; vanished nodes resolve to the nearest existing parent (selected, centred).
- The top row stays anchored; restoring stops at the user's first scroll, click or jump.

## 8. Search

- Patterns: raw (also matches structure like `"email":`), JSON-escaped (`"` → `\"`) and
  ASCII-escaped (`é` → `\u00e9`, Python's default; either hex case), deduplicated into one
  aho-corasick automaton. Case-insensitive mode folds ASCII only.
- `jv-search` reads sequentially in 8 MiB blocks into a buffer allocated once (bounded working
  set, HDD-friendly) and searches 1 MiB sub-slices in parallel, overlapping boundaries by
  `longest pattern − 1`. 8 MiB measured faster than 16 MiB: the block stays in cache across the
  passes below.
- **Scope** (`search::Scope`, the bar's All | Key | Value | Key=Value) is applied in the worker,
  before the hit cap and the count, so a value hit after 10,000 key hits is still found.
  - String structure without parsing: simdjson stage 1 on 64-byte words
    (`scan::classify_strings` + `EscapeScanner`). A `"` after an even backslash run is a
    delimiter; the in-string state is the delimiter parity. 256 KiB chunks run in parallel, their
    entry states come from a prefix over the chunks, and the state is carried across blocks. A raw
    `\n` cannot occur inside a valid string, so it ends one: a truncated NDJSON line does not
    invert the rest of the file.
  - Key or value: a hit must lie inside one string; the first non-whitespace byte after the
    closing quote is `:` for a key. Outside strings only a run of number / literal bytes is a
    value. Hits in a string still open at the block end wait for the next block (`Pending`).
  - Key=Value searches the value; each candidate's member key is checked backwards
    (`"key" ws : ws`, the whole key, any of its escape forms), using 64 KiB of history kept
    before each block; a value in flight at a block boundary carries its result. One hit per
    member, at the first occurrence; scalar values only (string, number, literal: an array
    element is not a member value). Empty value: every member with exactly that key; empty key: a
    value search.
  - Tests: an independent recursive tokenizer as oracle (`search/tests.rs`, random documents,
    pretty / compact / ASCII-escaped, NDJSON, random block / sub-slice / history sizes), the word
    layer against a byte-by-byte reference, and the edited view (`PieceReader`) with `locate`.
- ≤ 10,000 hit offsets kept (80 KB); the total keeps counting. The UI drains hits with `try_recv`
  and jumps to the first. Jump = `locate` → `RowModel::reveal` → scroll; hits in punctuation are
  skipped; a hit in the unindexed part reports "not indexed yet".
- Hit context: ±40 bytes under the search bar, trimmed to whole UTF-8 characters
  (`util::utf8_bounds`), highlighted with the length of the variant that matched (for
  Key=Value: the value).
- An edited document is searched through `PieceReader` (logical offsets). After a reload or edit
  hits are marked stale ("Search again"); no automatic re-search (on 50 GiB it would fight the
  indexer for the disk).

## 9. UI and UX

### 9.1 Tree rendering

- `tree.rs` is a custom virtualized list with a `u64` row index and its own scrollbar:
  `ScrollArea::show_rows` uses an f32 content height that loses ~128 px resolution at 100 M rows.
- 20 px rows; 16 px indent capped at 24 levels (deeper: `»<depth>`); per-row clip; syntax colours
  via `LayoutJob`; persisted dark / light theme.
- Fonts: egui defaults + eframe `system_fonts`, loaded only for missing glyphs (Hebrew, Arabic, CJK,
  emoji). Toolbar labels contain no emoji: a missing glyph on the first frame costs 3–6 ms.
- Copy JSON Path / value / subtree (context menu, Ctrl+C); above 16 MiB (the same limit as a text view selection) a "Not copied" message, never a dialog; "Save subtree to file…" in the context menu writes any size. Drag & drop
  opens a file.

### 9.2 Viewer vs editor mode and keyboard

Viewer mode is the default: no modification, no sidecar, no lock. **Edit** / Ctrl+E toggles editor
mode; a valid sidecar found on open enters it automatically.

| Keys | Action |
|---|---|
| Ctrl/Cmd+O; Ctrl/Cmd+F; F5 | Open; search (Enter / F3 next, Shift+Enter previous); reload |
| ↑ ↓ PgUp PgDn Home End; → / ← | Move; expand / collapse or go to parent |
| Enter / Space (viewer); Ctrl+C | Toggle expand; copy |
| Enter / F2 / double-click (editor) | Draft window: key + value, live validation with line:column; Ctrl+Enter saves, Esc cancels |
| Insert / Shift+Insert; Delete | New item after / at container start; delete |
| Ctrl+Z; Ctrl+Y or Ctrl+Shift+Z | Undo; redo |
| Ctrl/Cmd+J; Ctrl+Enter (in the filter) | Query (jq) panel; run the filter (§16.4) |
| Ctrl+S | Flush the sidecar; in editor mode with a complete index also commit everything writable in place (§11.2–11.3) |

The full commit (reflink / tail shift) is button-only (**Commit to .json**): Ctrl+Shift+S was
swallowed by a system-wide hotkey on the development machine.

### 9.2.1 Discoverability: one action table

`actions.rs` holds every user-facing action as one row: command, group, name, shortcuts, help, and
whether the app-wide handler takes the keys (`global`) or a view / field handles them itself (tree
arrows, Ctrl+G, Ctrl+Enter in the jq filter). Everything that shows or dispatches a shortcut reads
this table, so they cannot drift:

- **Command palette** (Ctrl/Cmd+Shift+P): fuzzy search over names, groups and keys; ↑ ↓ Enter Esc.
  A command that cannot run now is greyed out with the reason (Enter flashes it). The palette and
  the F1 sheet count as modal: the views get no keys while they are open.
- **Shortcut sheet** (F1): every row by group. Ctrl+/ was rejected: it is Ctrl+Shift+6 on a
  Hungarian keyboard; F2 is taken by editing.
- **Toolbar tooltips** and the context menu labels take their shortcut text from the table
  (`tip`, `shortcut`); the global key handler (`actions::pressed`) consumes the most specific
  chord first (Ctrl+Shift+Z before Ctrl+Z, since egui ignores an extra Shift).
- **Welcome screen** (no file open): Open plus four clickable tips (palette, F1, jq, search).

Shortcuts are shown as "Ctrl+…" (Cmd on macOS); arrows keep their names because egui's arrow
symbols are not in every font.

### 9.3 Status bar and notices

- **Status bar:** file, size, format, mmap / pread, element count, index progress, errors (click
  jumps to the first), startup time, UI frame CPU, RAM (working set / RSS, peak, private). Linux
  "private" = `Anonymous` from `/proc/self/smaps_rollup` (fallback `RssAnon`): `VmSize` counts the
  whole mapping and `Private_Clean` counts touched file pages.
- **Notices:** changed on disk (± size), deleted / renamed (view keeps the content as of opening),
  unavailable — each with "Reload (F5)" and "Hide" (mutes that kind until the next open); non-UTF-8
  content; sidecar conflict (red: "Set sidecar aside (.bak)" / "Open without it", no editing until
  chosen); lock warning (yellow; the sidecar still works).
- **Pending bar** (orange): "● N uncommitted modifications (sidecar) — the .json on disk is still
  unchanged." with **Commit to .json** (tooltip names any blocker: indexing, export, conflict),
  **Export…**, **Discard sidecar…** (confirmation, then reopen with view restore). After a partial
  commit a second line lists what stayed in the sidecar, by JSON Path and reason.

### 9.4 Change detection and reload

- No automatic reindexing and no filesystem notifications: we never read a half-written save on our
  own, and a growing log does not spin the CPU. Rereading is the user's choice (F5 / "Reload").
- Fingerprint: size + mtime, taken **before** opening, so a racing write can cause a spurious
  notice but never a missed one. A same-size rewrite within the timestamp resolution (NTFS 100 ns,
  FAT 2 s) is invisible.
- `jv-watch`: one `metadata()` every 1.5 s while focused (outside any lock — a slow network drive
  cannot stall the UI), immediate check on focus gain, condvar sleep when unfocused, UI wake-up only
  on change. A generation counter discards results for a previous file.
- Our own commits are not reported: the watcher is detached during a commit and re-armed with the
  new fingerprint.

## 10. Editing engine

Edits are value-level and live in the `<file>.jvedit` sidecar until committed. The Skeleton and the
physical `Source` stay in original coordinates; the logical document is assembled on top.

### 10.1 Layers (`jv-core/src/edit/`)

| Module | Content |
|---|---|
| `pieces.rs` | `PieceTable`: Orig / Add pieces, prefix sums of logical starts; `Anchor` (`Orig(o)`, `Add(o)`, `End`) ↔ logical offset by binary search; `logical_floor_orig` for removed bytes. Adjacent pieces merge, so a full undo is the identity byte for byte |
| `patch.rs` | `StructPatch`: child-count deltas, extra checkpoints, overlay containers, commit epochs; `resolve()` after every change, O(E log P) |
| `map.rs` | `EditMap` + `Txn`: a transaction stores its splices (one, or a batch, §10.7) **and** their structural facts, so redo and replay recompute nothing; `materialize` folds committed sections into the base |
| `view.rs` | `IndexView` (containers, checkpoints, `big_at` in logical coordinates; `BigLookup` for the parser), `EditedSource` (logical `ByteSource`). Without edits both pass through |
| `validate.rs` | Strict RFC 8259 validator (iterative, independent of the tolerant parser), key encoding, NDJSON newline flattening |
| `ops.rs` | `Replace`, `Rename`, `Insert`, `Delete`: whole values with their separators, so lexer state and bracket depth are unchanged and existing checkpoints stay valid. Drafts kept byte for byte; indentation and post-`:` style copied from a neighbour |
| `sidecar.rs`, `guard.rs`, `reader.rs` | Journal (§10.4); `BaseGuard` (§10.5); `PieceReader: Read` for search / export / pipe |
| `inplace.rs`, `reflink.rs`, `shift.rs` | Commit paths (§11) |

### 10.2 Structural patch and checkpoints after edits

- **Child deltas:** a delta at `pos` affects children whose logical start is `> pos` (insert) or
  `≥ pos` (delete). So for a live child `D(p)` = preceding logical siblings − original ordinal, and a
  live checkpoint's logical ordinal is `ordinal + D(pos)`.
- **Dead checkpoints** (content removed) are keyed `ordinal + D_strict(floor)` — deltas *at* the
  position excluded — so dead and live keys stay monotonic (two deletes at one point would
  otherwise misorder the binary search).
- Each edit adds **extra checkpoints** on the edited / inserted child and the next sibling, so the
  C-rule holds around the change. If every earlier checkpoint is dead, parsing starts after the
  opening bracket.
- **Promotion:** if a small ancestor's logical span reaches `T`, or an inserted value is itself a
  ≥ `T` container, `index_slice` runs over its logical bytes and the result becomes an **overlay**
  container with anchors (its ≤ span / C checkpoints are searched linearly).
- `NodeRef::Big` encodes overlays as `OVERLAY_BIT | k` (pending) and `OVERLAY_BIT | FROZEN_BIT | k`
  (committed); base indices stay below, since the base vector grows during indexing.
- **`ContainerId`** for facts: `Root`, `Base(start offset)`, `Overlay(k)`, `Frozen(k)`. Start offsets
  instead of Skeleton indices let pending facts find their container after a reopen.

### 10.3 Commit epochs, relocation and frozen overlays

After an in-place commit (§11) the written region melts back into an Orig piece (logical view = disk
byte for byte), but the in-memory Skeleton still describes the old content. Instead of reindexing:

- Each commit appends `Epoch { stale, relocs }` to `StructPatch.epochs`. Skeleton entries in
  `stale` (overwritten) ranges are dead. A class B region adds `Reloc { a, b, r1, stolen }`: inside
  `[b, r1)`, `fwd(o) = o + Δ − |{s ∈ stolen : s < o}|`; stolen bytes have no counterpart.
  `skel_fwd` / `skel_fwd_floor` / `skel_inv` translate across all epochs; a base container's key is
  its **current** physical start.
- Facts of written sections move to `committed_*`, their overlays to `frozen` (session only — a
  fresh index contains them natively). Pending facts are normalized so logical ordinals do not
  change: `D_total` applies to Skeleton checkpoints and child counts, `D_pending` to pending extras
  and overlays. `materialize` rekeys `Base`-keyed facts through relocations, except those of
  overlays freezing in the same commit (already in new coordinates).
- A further edit inside a frozen overlay reindexes it into a pending overlay; otherwise a reopen
  would see a logically big container as small.
- After a tail shift (§11.5) the whole tail moved, so the file is simply reindexed (~0.6 s per GiB
  warm).

### 10.4 Sidecar format and replay

- Location: `<file>.jvedit`; if the directory is not writable, `%LOCALAPPDATA%` / `$XDG_STATE_HOME`
  / `~/.local/state` + `jsonviewer/sidecar/<file id + volume>.jvedit`.
- Layout: two 4 KiB header slots, higher `seq` wins (a new header always goes to the slot **not**
  holding the current one, so the old stays valid until the new one is durable); records from byte
  8192 as `[u32 len][u8 kind][payload][u32 crc32(kind ‖ payload)]`, ≤ 64 MiB each (`Add` payloads
  are written in 32 MiB chunks).
- Version: a sidecar is written as version 2 until its first batch; then the header is rewritten as
  version 3 before the `Batch` record, so an older build refuses the file instead of misreading it.
  Readers accept 2 and 3.
- Records: `Add`, `Txn` (one splice), `Batch` (version 3: a `Txn` with n splices and n row splices),
  `Undo`, `Redo`, `Snapshot` (pending state after a commit), `Intent` (in-place pre-images), `Shift`
  (tail-shift plan), `Step`, `Replace` (reflink commit point).
- Fingerprint: size + mtime + volume / file id + CRC32 of 64 × 4 KiB content samples. Open checks
  only the metadata part (~0.2 ms); samples are read only if a sidecar exists. On mismatch the
  sidecar is **not applied** (red notice).
- Replay stops at the first bad or inapplicable record; the file is truncated there and writing
  continues after the last intact record.
- Durability: created at the first valid edit; every edit / undo / redo is written immediately
  (survives a process crash); Ctrl+S flushes (`FlushFileBuffers` / `fsync`, survives power loss).
  With nothing pending (all undone, discarded or fully committed) the sidecar is deleted and the
  lock released at once. A commit compacts the log into a `Snapshot`, so earlier steps can no longer
  be undone individually.

### 10.5 `BaseGuard`

Held while modifications are pending. **Windows:** read-only handle with `FILE_SHARE_READ |
FILE_SHARE_DELETE` — foreign writers fail with error 32, foreign readers work. Write access is
deliberately not requested: next to a write handle, readers that only allow read sharing (.NET
`File.ReadAllText`) fail too. **Unix:** plain read handle, no mandatory lock; the fingerprint and
`jv-watch` protect instead. If the guard cannot be acquired, the sidecar still works (yellow warning).

### 10.6 Editability rules and limits

- Only fully indexed values are editable; inserting into a still-open big parent is allowed (deltas
  are relative); appending at the end of NDJSON needs a complete index.
- The single JSON root value can be replaced but not deleted; nothing can be inserted beside it.
- Drafts ≤ 16 MiB; values > 256 KiB are not loaded into the editor (the text field re-lays out on
  every keystroke) — replace or delete only; live validation ≤ 1 MiB, larger on save (16 MiB ≈
  17 ms); duplicate keys checked synchronously up to 4096 members.
- Renaming a key and replacing its value in one window are two transactions (two undo steps).
- Export (`Export…`, or `jsonviewer FILE --export OUT|-`) writes the logical document (`.tmp` →
  fsync → rename); it refuses the original as target and files with an interrupted tail shift. `-`
  streams to stdout (also from the GUI-subsystem Windows exe); a closed pipe (`EPIPE` /
  `ERROR_NO_DATA`) ends it quietly with exit 0.
- A batch (§10.7) holds ≤ 10,000 edits and ≤ 64 MiB of new bytes.

### 10.7 Batches (`EditedSource::edit_many`)

The whole-file jq mutation produces thousands of edits that must be **one** undo step. A batch is
one `Txn` with n splices; its result is defined as applying the ops one by one **back to front**
(descending position), every op planned against the pre-batch document. The proptest oracle checks
exactly this (bytes, structural `check()`, sidecar replay, undo → identity, redo).

- **Planning:** every op is planned on the unchanged `Doc`. A per-parent set of deleted ordinals
  (`BatchCtx`) fixes the separator choice: a delete whose later siblings all go too takes the comma
  *before* it (the last-child form), and an append into a parent losing all its children gets no
  leading comma. A next-sibling extra checkpoint is skipped if that sibling is deleted.
- **Refusals:** overlapping splices, two splices at one position, and two inserts / renames claiming
  one key in one object fail the whole batch with nothing changed (`edit N: …` names the op).
- **`Layout`:** maps a pre-batch position to final coordinates. `map` uses child-start semantics
  (an insertion exactly at the position is the child starting there), `map_byte` byte semantics
  (after the insertions; used for promotion region starts); a position strictly inside another
  splice is dead. `delta_within` counts splices strictly inside a container.
- **Facts:** child deltas and extras are mapped to final coordinates; an extra's ordinal adds the
  child-count deltas of lower splices in the same container. Promotion takes the outermost
  qualifying region; overlays are built once, after the splices.
- **Pieces:** `PieceTable::splice_many` applies all splices in one pass (one rebuild of the prefix
  sums); undo and redo use it too, so a 10,000-op batch is O(P + n) instead of O(n · P).
- **Rows (GUI):** the outcome carries one `RowSplice` per op in application order; undo returns the
  inverses in reverse order.
- **`Op::ReplaceMany { path, values }`:** an array element (or an NDJSON line) becomes m + 1 ≥ 2
  values in one splice, joined by `,` and the element whitespace (`\n` for lines) — what jq's `|=`
  does with several outputs. Facts: the old child's extra, `+m` children at the second value, an
  extra per new value and the next sibling's extra shifted by m. Refused for object members and the
  JSON root. A new element's whitespace after its `,` is copied from the element it precedes,
  except at index 0, where the second element's is taken (the first one's is the bracket's).
- **`Op::InsertMany { parent, at, items }`:** n ≥ 1 new children inserted at one position in one
  splice — what the lazy engine (§16.8) emits for `.[2:2] = […]` or several new members. Joined
  like n single inserts (`,` plus the element whitespace, the last element's before it on append,
  `\n` at the NDJSON root); facts: one `+n` delta, an extra per new child and the next sibling's
  extra shifted by n. Refused: nothing to insert, a key missing or given twice, the JSON root. A
  proptest checks it against n single inserts.
- **Planning order and cursors:** `plan_many` plans in path order; `Doc` keeps a cursor (child
  ordinal → start) for up to 16 big containers, and `children()` resumes from it when it is nearer
  than the checkpoint. Consecutive ordinals then cost a few children instead of a walk from the
  last checkpoint (dense 10,000-op batch over 64 MiB: 1.49 s → 0.20 s).
- **Off the UI thread:** `plan_many` returns a `Planned` (plans, warnings, the map version);
  `apply_planned` refuses it if the map changed meanwhile ("the document changed while the edits
  were prepared"). `EditedSource::planning_copy` gives a `Send` copy of the map without its undo
  history; the planning thread opens its own `Source` (a pread `Source` is not `Send`). The app's
  `OpenDoc::plan_batch` / `plan_mutation` plan there and `commit_planned` applies and journals the
  result as one transaction.
- **Sparse batches: count-only skipper and small windows.** Edits farther apart than `C`
  (64 KiB) cannot reuse the cursor, so each lookup starts at the nearest checkpoint (C/2 = 32 KiB
  away on average, a hundred-odd small elements). `children` now steps over those siblings with
  `window::skip_siblings` (no tape: bracket / string / scalar grammar only, strict; anything in
  the tolerant parser's recovery territory, a window end or the parent's closer returns `None`
  and the tape scan runs as before) and parses only the target. With pread, short runs
  (≤ 64 children) and small containers are first parsed over a 64 KiB window instead of the
  704 KiB budget window; the result is taken only if the run ended inside it with nothing
  partial and no error (or ended on a big stub whose end lies past the full window too), so it
  equals the full-window tape. A finished `children` run no longer looks for where the run would
  continue (that cost a `skip_gap` pass at the JSON root per lookup). Measured
  (`editing::measure_mutation_planning`, 9,000 edits spread evenly over a 900 MB generated
  `users` file, 4 M users, 4 cores): load + verify / plan mmap 0.60 / 0.61 s → 0.29 / 0.35 s,
  pread 0.89 / 2.5 s → 0.49 / 0.68 s. `jq_worker::measure_mutation` sparse pread plan
  2.04 s → 0.28 s. Left: dense pread plan (0.62 s, the cursor path still parses full windows).

## 11. Committing to the .json

**Commit to .json**: (1) everything writable in place — classes A, D, B (Ctrl+S does only this);
(2) if grown sections remain, a **reflink probe** and, if supported, the reflink splice without
asking; (3) otherwise the tail-shift **confirmation window**. Requires editor mode, a complete
index, no running export and no conflict; a running search is stopped (hits become stale).

### 11.1 Classification

Unit: the **dirty section** — the maximal non-identity run between two consecutive Orig pieces,
original gap `[a, b)` with logical content `L`.

| Class | Condition | Physical write |
|---|---|---|
| A / D (replace, delete) | `len(L) ≤ b − a` | `L` at `a`, rest `0x20`. If only a comma and whitespace up to the LF follow, the comma moves behind `L` and padding goes before the LF (`"x",␠␠␠\n`). Brackets never move (Skeleton ends point at them) |
| D at EOF (append, last NDJSON line deleted, replace at EOF) | `b` = EOF | `L` at `a`, `set_len(a + len(L))` |
| B | grew by ≤ 64 KiB, borrowable whitespace within ≤ 4 MiB | in place, length unchanged (§11.3) |
| C | grew, no room | reflink (§11.4) or tail shift (§11.5), else stays in the sidecar |

NDJSON delete in the middle: the record **and its LF** become spaces (no empty line); the spaces
stick to the next line, and a later delete also takes that leading whitespace. Neighbouring line +
padding ≤ 16 MiB. Pre-images per commit ≤ 64 MiB; the rest goes with the next commit.

### 11.2 Classes A / D: in-place protocol

1. Plan; write an `Intent` record (pre-images of all affected 4 KiB-aligned blocks + post-image
   CRCs); flush. Only then is the `.json` touched.
2. Detach the mapping (`jv-unmap`, joined if the file shrinks); no live mmap slice during the write.
3. **Gapless write access:** release `BaseGuard` and immediately open an RW handle (Windows:
   `FILE_SHARE_READ | FILE_SHARE_DELETE`). If a foreign writer got in (error 32) or the length /
   pre-image check fails, nothing is written: intent truncated away, mapping and lock restored.
4. Write, adjust length, flush, new fingerprint.
5. **Commit point:** atomically replace the sidecar (`.tmp` → flush → rename) with a `Snapshot` of
   the remaining pending state and the new fingerprint — or delete it if nothing is pending.
6. Reopen the source in the same mode, reacquire the lock if needed, re-arm `jv-watch`.

### 11.3 Class B: whitespace borrowing

A section grown by `need = len(L) − (b − a)` steals whitespace behind it and rewrites `[a, r1)` in one
block under the same protocol. Limits: `MAX_STOLEN` = 64 KiB, `MAX_SLACK_REGION` = 4 MiB, and the
region must not reach the next section.

- Steal order: earlier padding → trailing space / CR → space after `:` → indentation → other
  inter-token space. Never an LF, a byte inside a string, or the last whitespace between two value
  tokens; within a run, from its end.
- Only from the section's own container or an ancestor (relative depth = running minimum): stealing
  inside a sibling container could make it small in a fresh index and orphan sidecar facts keyed to
  it.
- In-session coordinates are fixed by the epoch's `Reloc` (§10.3).

### 11.4 Class C fast path: reflink splice

- **Probe:** two temporary files in the target directory, one cluster of
  `FSCTL_DUPLICATE_EXTENTS_TO_FILE` (Windows; cluster from `GetDiskFreeSpaceW`) or `FICLONERANGE`
  (Linux; block size from `statvfs` `f_bsize`), verified byte for byte — capability, not
  filesystem name. Works on ReFS / Dev Drive and on XFS (reflink=1) / Btrfs / bcachefs; ext4,
  NTFS, tmpfs, network shares and macOS return `None`, and the tail shift runs.
- **Splice:** `.jvnew` in the same directory, sized up front. Unchanged cluster-aligned ranges are
  **cloned** (≤ 2 GiB per call); a cluster-aligned **bridge** around each changed section is written
  physically and ends (after `L`, at a token boundary) with enough spaces that the next clone target
  is cluster-aligned (< 1 cluster per bridge). The partial last cluster is copied.
- **Commit:** flush `.jvnew` → `Replace(new length)` record + flush (commit point) → atomic rename
  over the original → delete the sidecar → reopen with view restore.
- The result is a new file: the original's custom ACLs, alternate data streams, xattrs and hard
  links are lost; on Unix the mode bits are copied, owner / group become the committing user's. ReFS credits the old file's clusters back with a delay (6–20 s observed); no lasting double
  allocation.

### 11.5 Class C last resort: tail shift

- **Plan:** `p` = first dirty original offset, `N` = old length, `Δ` = growth. `[p, N)` is written to
  its final place **back to front** in 64 MiB steps (`shift::CHUNK`). Shrinking sections were already
  written in place, so every target lies at or after its source and a step can only overwrite its
  own source.
- **Crash protection:** the plan (with the piece list) is a `Shift` record; before each step a
  `Step { t0, t1, slot }` record + flush. If `Δ < step`, source and target overlap, so the step first
  goes to the two-slot `.jvshift` ring journal (CRC'd header, flush): traffic ≈ 2 × (N − p). With
  `Δ ≥ step` there is no journal (≈ 1 × (N − p)); an interrupted step is rewritten from its source.
- **Confirmation window:** tail size and share of the file; size old → new; extra space (≤ Δ + 2 ×
  64 MiB journal, no full copy) vs free space; write traffic (the 2× case explained); drive type ×
  conservative throughput (NVMe 1500, SSD 450, HDD 150, unknown 300 MB/s) as a 40–100 % time band;
  warnings (power loss is resumable, lock semantics, close protection). **Start** (disabled without
  enough space) / **Keep in sidecar** / **Save to new file…** (export).
- **Run:** the document releases mapping, lock, sidecar writer and index; `jv-shift` opens the file
  exclusively, retrying sharing / lock errors ≤ 5 s (`retry_busy`; our own `jv-unmap` or a stopping
  search may still hold it — only before anything is written). Modal progress (%, MB/s, remaining
  time); closing is intercepted ("I'll wait" / "Close anyway" → resumes on next open). On success
  sidecar and journal are deleted, the file is reindexed and the view restored.

### 11.6 Recovery on open

`recover_before_open` runs **before** the `Source` (and any mapping) exists:

| Leftover state | Action |
|---|---|
| `.jvnew` without a `Replace` record | delete it; original untouched |
| `Replace` record | roll forward: rename `.jvnew` over the file, delete the sidecar |
| Sidecar ends with an `Intent` | write the pre-images back (idempotent), truncate the intent; if size / id / samples match the old content, refresh the header mtime. Old `.json`, edits still in the sidecar |
| Unfinished `Shift` | do not open (file is inconsistent); offer "Continue"; export refuses |

### 11.7 Platform differences

| Aspect | Windows | Unix |
|---|---|---|
| Default source | mmap | pread (§4) |
| `BaseGuard` | share-mode lock (foreign writers: error 32) | none (fingerprint + `jv-watch`) |
| Tail-shift open | share mode 0: nobody can even read | advisory `flock(LOCK_EX \| LOCK_NB)`: stops only `flock` users (e.g. a second jsonviewer); the dialogs say so |
| `retry_busy` codes | 5, 32, 33 | `EWOULDBLOCK` |
| Drive type | `IOCTL_STORAGE_QUERY_PROPERTY` | Linux: `st_dev` → `/sys/dev/block/<maj>:<min>`; if not a block device (btrfs, overlay: major 0) the mount source from `/proc/self/mountinfo` → `/sys/class/block/<name>`; partition → parent disk's `queue/`, dm / md → first slave; `rotational` 1 = HDD, `nvme*` = NVMe, else SSD. macOS: unknown |
| Free space | `GetDiskFreeSpaceExW` | `statvfs` (`f_bavail × f_frsize`) |
| Reflink | ReFS / Dev Drive | Linux: `FICLONERANGE` (XFS reflink, Btrfs, bcachefs); macOS: not implemented (tail shift) |

## 12. Memory and performance

**Machine:** Windows 11 developer box, 16 logical cores, 32 GiB RAM; release build, glow; warm page
cache unless noted; D: 7200 rpm SATA HDD; E: 100 GB ReFS Dev Drive (4 KiB clusters). App numbers
from `testdata/measure.ps1` (`--measure`), library numbers from `cargo bench` /
`examples/index_file.rs`.

| Metric | Result |
|---|---|
| Process start → first frame | 117–145 ms |
| Open → first rows (tiny / JSON 1 GiB / NDJSON 1 GiB / JSON 5 GiB) | 3–4 / 13 / 10–11 / 12 ms |
| Full index, warm (JSON 1 GiB / NDJSON 1 GiB / JSON 5 GiB) | 0.54 / 0.45 / 2.3 s (≈ 1.9 / 2.3 / 2.2 GiB/s) |
| Index pipeline, `cargo bench` (64 MiB) | 1.66–1.69 GiB/s; Pass A 9.9 GiB/s, Pass B ~2 GiB/s per thread; stitch 6.9 / 5.8 GiB/s, 2.1 / 3.9 % of tokens replayed (JSON / NDJSON) |
| Chunk tuning (`index_file`, 1 GiB) | 512 KiB × 17: 1904 MiB/s, 36 MiB peak RSS (4 MiB × 6: 1202 MiB/s, 80 MiB) |
| Cold, HDD | 1–5 GiB: 183–187 MiB/s; **50 GiB** (> RAM): 360 s, 142 MiB/s, first delta 4.3 ms, peak RSS 73 MiB |
| Search, first hit / full (JSON 1 GiB / NDJSON 1 GiB / JSON 5 GiB) | 99 / 187, 100 / 184, 16 / 840 ms (3.58 M hits) |
| Scoped search, 1 GiB warm (`examples/search_bench.rs`; All for comparison) | All 120–150 ms; Value / Key / Key=Value 145–250 ms, up to ~420 ms with millions of candidates (a key in every record) |
| Jump to hit (`locate` + `reveal`) | 0.6–0.9 ms |
| Scroll CPU per frame, p95 (mmap) | 0.14–0.74 ms of the 16.7 ms budget |
| pread, 1 / 5 GiB | first rows 13 / 15 ms, scroll p95 1.21 / 1.09 ms, jump 0.9 / 1.2 ms, memory as mmap |
| Working set: empty app / after index / peak while indexing | ~84 MiB (egui + GL driver) / 84–98 MiB / 121–127 MiB |
| Navigation microbench (64 MiB) | 50 children from a checkpoint 126–130 µs, `locate` 0.70 ms, small object 0.50–0.65 µs |
| Edited navigation (`benches/editmap.rs`, `children(…, 50)`; 1 / 1,001 / 10,001 / 20,001 / 30,001 pieces) | mmap 85 / 135 / 140 / 138 / 142 µs, pread 250 / 211 / 301 / 439 / 523 µs; anchor translation 8.8–18.7 ns (binary search over prefix sums, no further index needed) |
| One 10,000-op batch (`edit_many`, replaces spread evenly over a 64 MiB array) | 1.44 s before the planning cursors, 0.20 s with them (~20 µs / op); one op per > 64 KiB gap ~80 µs / op; its undo 2.2 ms |
| Element-wise mutation, 10,000 edits (`jq_worker::measure_mutation`, 4 threads; dense: 10,000 elements all changed, sparse: 1 in 20 of 200,000) | worker 0.16–0.18 / 0.58 s; load + verify + plan + apply: mmap 55 / 111 ms, pread 1.5 / 2.2 s (window copies from the page cache; on the planning thread) |
| Whole-file mutation, 1 GiB JSON, element engine with number prefilter (`(.users[] \| select(.id == 2530000)).score \|= 999`, 15 threads; app, `--mutate`) | worker 1.28 s (5,073,685 of 5,073,894 elements skipped), worker peak 24.9 MiB; planning 16 ms, apply 32 ms, undo 0.3 ms; save: in place |
| Whole-file mutation, 1 GiB JSON, element engine, 5,021 edits (`select(.id % 1000 == 0)`, no prefilter: every element parsed) | worker 7.6 s, peak 64 MiB; planning 2.3 s (pread, on the planning thread), apply 70 ms, undo 1.2 ms; save: in place, 5,021 sections |
| Whole-file mutation, 1 GiB JSON, general engine (`del(.users[5]) \| .meta.version = 2`) | index snapshot 4 ms, worker 0.17 s, peak 15.2 MiB; planning 17 ms, apply 63 ms |
| Whole-file mutation, 1 GiB NDJSON, per line with string prefilter (`(select(.user == "u2530000@pelda.hu")).level = "audit"`) | worker 0.51 s (5,060,023 of 5,060,024 lines skipped), peak 23.5 MiB; planning 49 ms, apply 54 ms; +1 B on a minified line: save is a tail shift of 512.5 MiB (HDD, no reflink) |
| In-place save, 1 GiB JSON (pread, one value shortened) | **8.3–10.8 ms**, 0 bytes copied |
| Reflink, 1 GiB on ReFS Dev Drive | **273 ms**, 8.1 KiB written, 1.0 GiB cloned (incl. rename + reopen) |
| Tail shift, 1 GiB NDJSON on HDD (+395 B, minified) | estimate 21–54 s; actual ~8–9 s (file in page cache) |
| Torture: 64 MiB whitespace run | first rows 63 ms, jump 7.3 ms |
| Linux field test (Fedora 44, Intel HD 4000, 5400 rpm HDD, pread) | open 102 ms, scroll frame 7.78 ms, private memory ~31 MiB |

Index memory: ~7 KB for the 1 M-node file. For 50 GB (formula): checkpoints ≤ 12.2 MB, big
containers ≤ ~16 MB (only if the file is many > 256 KiB containers), line table ~0.8 MB → ~30 MB,
plus the 4 MiB pread cache. The working set also counts touched mapping pages (shared,
reclaimable), hence the separate "private" figure. Measurement trap: a freshly copied file has dirty
cache pages, and the first commit's flush writes out the whole copy (seconds).

## 13. Portability and builds

| Platform | Artifact | Notes |
|---|---|---|
| Windows 10+ x86_64 (aarch64 configured) | single `jsonviewer.exe` | `+crt-static` (`.cargo/config.toml`): no `VCRUNTIME140` / UCRT, only system DLLs (22 imports, checked by `tools/pe_imports.py` in CI); +171 KiB, no measurable speed cost. Needs OpenGL 2+; unsigned → SmartScreen |
| Linux x86_64 | ELF + AppImage | built on `ubuntu-22.04` → glibc ≥ 2.35 (CI prints `ldd` and the highest `GLIBC_` symbol). X11 / Wayland / EGL / GL / libxkbcommon are `dlopen`ed at runtime (so no musl). `rfd` via XDG portal, no GTK. AppImage (`packaging/linux`) runs without FUSE2 |
| macOS 11+ | Universal `.app` (zip) | not in CI; `packaging/macos/build-universal.sh`: `aarch64` + `x86_64` → `lipo`, ad-hoc signed, `MACOSX_DEPLOYMENT_TARGET=11.0`, bundle id `io.github.jsonviewer.app`. Gatekeeper quarantines it; a smooth launch needs Developer ID + notarization |

- Every `windows-sys` / `std::os::windows` use is behind `#[cfg(windows)]` with a Unix counterpart
  (positioned I/O, file id, lock, drive type, free space, reflink probe → `None`); `windows-sys` and
  `libc` are target-specific dependencies.
- CI (`.github/workflows/release.yml`, `v*` tags or manual): clippy `-D warnings` + release tests on
  `windows-latest` and `ubuntu-22.04`; Windows exe with import check; Linux binary + AppImage;
  GitHub Release on tags.
- jq (§16) adds ~2.5 MiB to the Windows exe (12.0 MB release), no new import; the worker is the
  same executable started with `--jq-worker`.
- XWayland: winit 0.30 ignores `WINIT_UNIX_BACKEND`; run `env -u WAYLAND_DISPLAY jsonviewer file.json`.

## 14. Testing

- **Scanner / indexer:** backslash runs at every chunk split × 4 entry states vs the byte-by-byte
  reference; SIMD vs scalar classifier; deep nesting; UTF-8 split at boundaries; BOM with 1–11-byte
  chunks; malformed JSON / NDJSON. Differential proptests (random JSON × chunk 1 B–64 KiB, garbage
  with 0–5 `max_errors`, corrupted / truncated JSON, mismatched brackets across boundaries,
  3000-level nesting with 1–7-byte chunks): `index_stream` ≡ `index_slice_staged` ≡
  `index_reference` (20,000 cases with `PROPTEST_CASES=5000 cargo test --release stage2`).
- **Window / navigation:** tape values ≡ `serde_json`; pread ≡ mmap on every torture case and a
  40,000-element document; `huge_scalar_does_not_overflow_window`,
  `reveal_expands_only_the_target_ancestors`, LRU eviction.
- **Editing oracle proptests** (`jv-core/src/edit/tests.rs`): random edits with random commits in
  between; JSON compact / pretty and NDJSON; mmap and pread; small `T` / `C`. After every step: tree
  and `locate` of every value byte ≡ fresh index of the materialized bytes; valid JSON; undo restores
  each previous state byte for byte; redo and sidecar replay agree; after each commit the disk is
  valid and in-session navigation ≡ fresh index ≡ reopen. Also class B relocation, tail shift (step
  ∈ {3, 7, 64, 4096} B, with / without journal, random mid-step crash + resume) and reflink with a
  simulated cluster-checking cloner (cluster ∈ {1, 4, 16, 64, 4096}, crash after the commit point +
  roll-forward). Routinely run with `PROPTEST_CASES=3000` (~9 min); seeds in
  `crates/jv-core/proptest-regressions/`.
- **Crash simulations:** in-place write cut mid-block → rollback on open; B-region crash →
  rollback; interrupted journaled step → resume from the ring; sidecar truncated / corrupted at
  every byte position.
- **Platform / lifecycle:** `foreign_writer_is_blocked_while_readers_work`,
  `foreign_writer_blocks_commit_without_writing`, `dropping_the_doc_releases_the_mapping`,
  `commit_writes_in_place_and_releases_the_lock`, watcher (no wake-ups without change, generation
  isolation), view restore after external rewrite / append, broken-pipe export (unit + real-binary
  integration test), UTF-8 context trimming, `dev_t` split, mountinfo unescaping, `smaps_rollup`
  parsing, fake sysfs drive classification (Linux-only tests run in the ubuntu CI job).
- **Torture tests** (`tests/torture.rs`, cases in `tests/common/torture.rs`; `examples/gen_torture.rs`,
  `examples/torture_report.rs`, `testdata/torture_ui.ps1`): 500-level nesting, 1 MiB keys, 50 MiB
  strings, 64 MiB whitespace, BOM, UTF-16, binary, invalid scalars, raw control characters, special
  keys, RTL / emoji / Zalgo, surrogates; index ≡ reference on every input.
- **Live reflink tests** (Windows; skipped unless `JV_REFLINK_DIR` names a ReFS / Dev Drive
  directory): `live_reflink_with_real_block_clone` (the reflink oracle with real cloning) and
  `live_reflink_large_file_clones_almost_everything` (non-cluster-multiple length, ≤ 4 clusters
  written).
- **jq** (`jq/tests.rs`, `tests/jq_worker.rs`): converter and writer ≡ serde_json (proptest, compact
  and pretty), escapes and surrogates, 100,000-level input, `env` / `$ENV` / imports refused, `halt`
  and errors, protocol round trip with a > 1 MiB add buffer, snapshot of random edited ranges; with
  the real binary: Cancel, stack overflow, memory limit, deep input, output caps, the edited view;
  `measure_stack_per_level` (ignored) bisects the stack need. Stream (`jq/stream_tests.rs`,
  `tests/jq_worker.rs`): the prefilter never drops a match (proptest against jaq, escaped keys and
  values), escape decoding ≡ the parser, the literal derivation's accepted and refused shapes,
  splitting at every chunk boundary; with the real binary: identical ordered outputs for 1, 4 and
  15 threads, array elements, prefilter skip counts, record errors, `halt`, export (and no file
  after Cancel), the edited view; `measure_stream_throughput` (ignored) on `log_1g.jsonl`.
  Replacement and transformed export (`jq/tests.rs`, `tests/jq_worker.rs`, `query.rs`): layout
  detection (unit, base, tabs, CRLF, BOM, NDJSON, fallbacks) and writing; with the real binary:
  the replacement text keeps the layout and number literals (2-space pretty, tab + CRLF, NDJSON
  line), applied as one `Op::Replace` it is undone (and redone) byte for byte; 0 / 2+ outputs,
  a > 16 MiB result, a jq error and Cancel are refused and leave no file; an array export is one
  valid array (0 / N outputs per element, same bytes on 1 and 15 threads, compact source → compact
  file, `[]`, `halt` closes it, Cancel leaves no file or `.tmp`); an NDJSON export gives one valid
  line per output. On the `OpenDoc`: commit + `undo_edit` (Ctrl+Z) restores every byte and
  deletes the sidecar, the `.json` is never written, an older result no longer matches.
- **Benchmarks:** `benches/index.rs`, `benches/editmap.rs`; app scenarios via `--measure`.

## 15. Known limitations

- Search: case folding is ASCII-only; a hit in the unindexed part waits for indexing.
  Key=Value does not match array elements, nor a key whose text plus the whitespace before its
  value exceeds 64 KiB.
- Change detection misses a same-size rewrite within the timestamp resolution.
- `--mmap` on Unix can still die with SIGBUS if the file is truncated before the next poll (or
  while unfocused).
- No bidi reordering (egui); RTL text renders joined but in logical order.
- Edits: add buffer in memory (≤ 16 MiB per draft); undo only back to the last commit; values
  > 256 KiB can only be replaced or deleted.
- After an in-place NDJSON delete that blanks an LF, error line numbers may be off by a line until
  reopen (the in-memory line table is not rebased). The leftover leading spaces may surprise strict
  line filters (`^{`); JSON parsers accept them.
- Class B steals ≤ 64 KiB within 4 MiB, only from its own container or ancestors.
- Reflink: Windows (ReFS / Dev Drive) and Linux (`FICLONERANGE`: XFS reflink, Btrfs …); macOS
  clones are not used. A reflink commit replaces the file (ACLs, ADS, xattrs, hard links lost;
  Unix mode bits kept).
- The tail shift cannot be cancelled gracefully (only by closing; resumed on next open); meanwhile
  the file is locked (advisory on Unix) and invalid JSON. The time estimate is a coarse model.
- No NDJSON "delete + append new version at end" mode (it would reorder records).
- Binaries are unsigned (SmartScreen / Gatekeeper); Linux needs glibc ≥ 2.35 and an XDG portal for
  file dialogs.
- jq: the worker's memory limit is soft on macOS (RSS watchdog); the Linux / macOS limits are
  compiled and clippy-checked but were run only on Windows so far. A filter that recurses (or an
  input nested) past the 64 MiB stack ends the worker, not the app.
- jq stream: records up to 8 MiB; the filter sees one record at a time (no `sort` or `reduce`
  across records — use the node scope up to 8 MiB). A record the prefilter skips is not checked
  for validity.
- jq replacement: the node is rewritten in jq's own spacing (`"k": v` pretty, no spaces compact):
  a single-line container written as `{"a": 1}` comes back as `{"a":1}`, and duplicate keys inside
  the node collapse to the last one (jq semantics). A transformed export leaves out the elements
  / records that had a record error (they are counted and the first is shown).

## 16. jq queries

jq filters run with jaq (`jaq-core` 3.1, `jaq-std` 3.0, `jaq-json` 2.0) in a **separate worker
process**: `jsonviewer --jq-worker`, the same executable. Background and alternatives:
`docs/JQ-RESEARCH.md`. In-process execution is ruled out: `def f: f; f` never returns and calls no
value hook, `def f: [f]; f` overflows any stack, and a 100,000-level input overflows jaq's own
parser (all measured). A killed process is the only reliable Cancel.

### 16.1 Engine (`jv-core/src/jq/`)

| Module | Content |
|---|---|
| `val.rs` | Bytes → `jaq_json::Val`: strict RFC 8259, iterative, nesting limit 1024 (deeper = error, not a crash); the limit also bounds the recursive `Drop` / `Display` of `Val`. Numbers keep their literal (`Num::Dec`: `1.10` stays `1.10`, big integers exact); invalid UTF-8 is kept; lone surrogates → U+FFFD |
| `write.rs` | `Val` → JSON, iterative, compact or pretty, cut at a byte limit on a UTF-8 boundary. Always valid JSON: NaN → `null`, ±Infinity → ±1.7976931348623157e+308 (as jq). `write_layout` writes with a `Layout` (§16.6) |
| `layout.rs`, `sink.rs` | The layout of a result written into the document or an export (§16.6); the worker's output file: JSON Lines, one array, or exactly one value |
| `engine.rs` | Compile and run. Full `jaq-std` (regex, time, math, formats) **without `env`**; `$ENV` is not bound; module and data imports (`import`, `include`, `import … as $x`) are refused, so a filter cannot read files; `input` / `inputs` do not exist. Exceptions go through `Exn::get_err` / `get_halt` — never `unwrap_valr`, which calls `process::exit` on `halt` (a test scans the sources) |
| `proto.rs` | Frames `[u32 len][u8 kind][payload]` ≤ 1 MiB, hand-encoded |
| `worker.rs`, `client.rs`, `sandbox.rs` | The worker process; the parent side (export file rename); limits |
| `split.rs`, `stream.rs`, `prefilter.rs` | Stream modes (§16.5): record splitter, the multi-threaded pipeline, the byte prefilter |
| `mutation.rs`, `elementwise.rs`, `edits.rs` | Element-wise mutation (§16.7): the recognizer on jaq's AST, the per-record run and diff, the edits file and the parent side |
| `lazy/` | Whole-document mutation (§16.8): the lazy value `Lv`, the 8 rewritten natives, result → edits, the index snapshot |

Full `jaq-std` vs a slim build (core natives + a reduced `defs.jq`, no `jiff`), measured on the
release binary: +2.21 MiB vs +1.30 MiB; the 0.92 MiB difference buys regex, dates, `@base64` /
`@uri` / `@html` / `@sh`, math and `debug`. **No new DLL**: the Windows import list stays at the
same 22 system DLLs (`tools/pe_imports.py`). Linux size not measured yet.

### 16.2 Worker protocol

Parent → worker: a `Job` frame (base path, logical offset, mode — `Single`, `Lines`,
`Elements` or `Document` —, filter, limits, thread count, prefilter — a string or an integer —,
output file and its format — JSON Lines, array or value with a layout, or edits with the array's
keys, the first record's indentation and the document's head —, the path of an index snapshot
(`Document` only, §16.8), snapshot sizes; protocol version 5), then the
snapshot in 512 KiB `Pieces` / `Add` frames, then `End`; stdin then stays open and EOF
means the parent is gone. Worker → parent: `Compiled` / `CompileError`, `Progress` every 100 ms
(bytes, records, outputs, record errors, records skipped by the prefilter, whether the prefilter
switched itself off, the worker's own RSS), `Output` (record offset, ordinal, text preview,
truncated flag), `RecordError`, `Done` (halt code or error).

- **The worker reads the file itself.** The job carries a snapshot of the logical range: the
  pieces covering `[a, b)` (`EditedSource::snapshot`) with only the add-buffer bytes inside the
  range, rebased. The worker reads them through `PieceReader::from_parts` with pread (no mmap, so
  no SIGBUS on Unix). Pending sidecar edits are therefore part of every query, and nothing passes
  through the UI process twice. An add buffer can exceed a frame (drafts go up to 16 MiB), hence
  the chunking; `read_job` checks the announced sizes and that every add piece lies inside the
  buffer.
- **Snapshot semantics.** Edits made during a run do not affect it. Any edit, undo, redo, commit,
  reload or open stops a running query (dropping the handle kills the worker) and marks the
  results stale; an in-place commit would otherwise overwrite bytes the worker reads.

### 16.3 Limits and Cancel

| Limit | Value | Where |
|---|---|---|
| Worker memory | 256 MiB | Windows: Job Object (`PROCESS_MEMORY`, `KILL_ON_JOB_CLOSE`, `DIE_ON_UNHANDLED_EXCEPTION`, one process), assigned before the job is sent (the worker blocks on reading it). Linux: the worker sets `RLIMIT_DATA` (memory + the sum of the jq thread stacks + 32 MiB; not `RLIMIT_AS`, which malloc arenas and stack reservations would trip), `RLIMIT_CORE = 0`, `PR_SET_PDEATHSIG`; `MALLOC_ARENA_MAX=2`. macOS: `RLIMIT_DATA` is not enforced; the parent kills on reported RSS > limit + 64 MiB (soft) |
| Input value | 8 MiB: the node (node query), one record (stream) | `Val` takes ≈ 16× the JSON size; a larger record is a record error |
| Nesting | 1024 levels | `val.rs` |
| jq thread stack | node query: one thread, 64 MiB; stream: (threads + 1) × 8 MiB | reserved, committed as used; see below. `RLIMIT_DATA` counts stacks at full size: 15 stream threads → 256 + 128 + 32 = 416 MiB, where 64 MiB each would have added 960 MiB |
| Stream threads | cores − 1, 1–15 | `jq::default_threads` |
| Stream parse budget | half the memory limit | a record > 64 KiB first takes 16 × its size; large records queue instead of exhausting the worker together |
| Stream batches in flight | 2 × threads + 2, ~1 MiB each | the reader waits for a token the emitter returns |
| Outputs with text | 10,000; ≤ 64 KiB each (node), ≤ 1 KiB (stream); ≤ 16 MiB in total; ≤ 1 MiB of text per stream batch | worker cuts the text; the parent enforces both caps and counts the rest. An export file has no cap |
| Record errors with text | 1,000 (100 per batch), 1 KiB each | the rest are counted |
| Frame | 1 MiB | a larger or malformed frame kills the worker |

**Stack per level** (release, `jq_worker::measure_stack_per_level`, 1024-deep input): parse +
drop + write 143 B, `[paths]` 463 B, `walk(.)` 911 B, `tojson` 1,103 B (jaq's recursive
`Display`), a jq-defined recursive function 3.5 KB per call. 1024 levels of `tojson` need
~1.1 MiB — more than a default 1 MiB Windows thread — so the jaq thread gets 64 MiB: ~58× margin
for data recursion, ~18,000 calls of user recursion, and a runaway recursion overflows it well
below the memory limit. A stream thread's 8 MiB still covers 1024 levels 7×, and ~2,000 calls of
user recursion per record.

**Outcome classification** (parent): `Done` → done / `halt n`; no `Done` and the stream ended:
Cancel → *cancelled*; "has overflowed its stack" on stderr or `STATUS_STACK_OVERFLOW` → *stack
overflow*; "memory allocation of … failed" → *memory limit*; anything else → *crashed* with the
exit status and the end of stderr.

Measured with the real binary (`tests/jq_worker.rs`, release; debug in parentheses): Cancel of
`def f: f; f` → finished in 1 ms; `def f: [f]; f` → stack overflow reported after ~100 ms
(~230 ms); `[range(1e9)]` → memory limit after ~380 ms (~1.4 s); compile 3 ms.

### 16.4 Query panel (`jv-app/src/query.rs`)

A bottom panel, **Query (jq)** in the toolbar or Ctrl/Cmd+J; Ctrl+Enter runs, Esc closes.

- Scope: **Selected node** (the selection, or the root): its logical byte range is the input, up
  to 8 MiB; a larger node disables Run with the reason. **Stream** (§16.5): every element of the
  selected array, or of the nearest array around the selection (so jumping to a result keeps the
  target); in NDJSON, without an array inside a record, every record.
- Stream adds a **Prefilter** field: empty means automatic (its hint shows the literal taken from
  `select(.field == "text")` or `select(.field == 123)`, or "none"); typed text is a manual
  prefilter. The record count says when the prefilter switched itself off (§16.5).
- **Examples** per scope (13 node, 8 stream), each with a one-line explanation and its input
  stated (selected node / one record); picking one fills the field. A unit test runs every example
  through the engine on a typical input, so none teaches a filter jaq rejects. The **?** button
  shows a short syntax guide and links the jaq manual (`actions::JQ_MANUAL`), which marks where jaq
  and jq differ.
- **Export…** (node) / **Transformed export…** (stream) asks for a file (default
  `<name>.jq.jsonl`, for a stream over an array `<name>.jq.json`; never the open document) and runs
  the filter with every output written there, without the 10,000 cap (formats in §16.6). The
  worker writes and syncs `<file>.tmp`; the parent renames it only after `Done` and deletes it on
  Cancel or failure.
- **Replace node…** (node scope, editing mode only; otherwise disabled with the reason): runs the
  filter, shows a preview and on Apply replaces the node (§16.6).
- **Whole-file mutation…** (editing mode, fully indexed; otherwise disabled with the reason): runs
  the filter on the whole file with the engine it fits (§16.9), plans its edits, shows a preview
  and on Apply commits them as one transaction (one Ctrl+Z).
- **Transformed export (whole file)…** (fully indexed; editing mode not needed): the same filter
  as a whole-file mutation, its result written to a new file instead (§16.10).
- Live line while running: elapsed time, bytes read and MiB/s, records (skipped by the
  prefilter), record errors, outputs, worker RSS. Afterwards: output count, time, compile time,
  worker peak; jq errors, compile errors, stack overflow, memory limit and crashes in red, each
  stating that the document is unaffected. The first record error is shown with a Go button.
- Results: a virtualized list (one line per output, compact) and the selected output
  pretty-printed beside it (computed once per selection); Copy, Copy all (when nothing was cut or
  dropped). Clicking an output jumps to its input record (`locate` → `reveal`).
- Any edit, undo, redo, commit, reload or open stops a running query and marks its results
  stale. While the filter field has focus, the tree, undo / redo / save and F3 keys stay with it.
- The UI thread only drains a channel; the worker wakes it per event.

### 16.5 Stream mode (`split.rs`, `stream.rs`, `prefilter.rs`)

The filter runs once per record: `Lines` (every non-blank NDJSON line) or `Elements` (every
element of one array). The input of a run is a record, so there is no size limit for the whole
range and the memory stays per record; jq programs that need all records at once (`sort_by`
across records, a `reduce` over everything) belong to the node scope.

- **Reader** (the worker's run thread): reads the logical range with `PieceReader` in 1 MiB
  chunks and splits it. Lines: `memchr` for `\n`, leading whitespace skipped (the record offset is
  its first byte). Elements: a string-aware depth scanner (`memchr2` over string bodies); a `,` or
  the closing `]` at element level ends a record. Records go into ~1 MiB batches; a record over
  8 MiB keeps no bytes and becomes a record error. Shipping a batch needs a token.
- **jq threads** `jv-jq-0..N` (8 MiB stack): each compiles its own filter (`Val` is `Rc`-based, not
  `Send`), prefilters, parses and runs every record of a batch. A jq error or an invalid record is
  a record error and the run goes on (as jq does with several inputs); `halt` ends the run at that
  record. A panic inside jaq becomes a record error instead of a lost batch.
- **Emitter** `jv-jq-emit`: puts batch results back into file order (a `BTreeMap` by sequence
  number), numbers the outputs, sends the first 10,000 with text, writes the export file, and
  returns the token. So the outputs, their order, which of them keep their text and where a
  `halt` cuts are the same for 1 or 15 threads (tested); once 10,000 are out, the jq threads stop
  writing text and only count.

**Prefilter.** A string value `v` appears in a record either verbatim or with a backslash
somewhere in its JSON text. So a record runs when its raw bytes contain `v` (`memmem`), or when it
contains a backslash and its escape-decoded bytes contain `v`, decoded exactly as `val.rs` does
(surrogate pairs, lone surrogates → U+FFFD); an escape the decoder does not know lets the record
through. This keeps the prefilter a necessary condition for escaped keys and values alike
(proptest: random literals and keys, every character raw, short-escaped or `\uXXXX` in either
case, checked against jaq's own result). The literal is taken automatically only from
`select(PATH == "lit" [and …]) [| rest]` (`PATH` a plain path; the longest literal of a
conjunction); `or`, `!=`, `,` / `//` / `|=` / `as` / `?` after the select, interpolation, a
leading `def` and anything else get no automatic prefilter. A skipped record yields neither
outputs nor errors (an invalid record that cannot match is not reported). A manual prefilter
uses the same test with the typed text.

**Number prefilter.** `select(PATH == 2530000)` (also written `2.53e6`; any integer below 2^53
in magnitude, taken from jaq's AST) prefilters on number tokens. An integer token equal to n is
written exactly as n's decimal digits, so the record runs when they occur as a **whole token**:
no digit, `.`, `e` / `E` or `+` before them (nor a `-`, except for 0: `-0` equals it), no digit,
`.` or exponent after them — `17`, `70`, `7000`, `47.0007` and `1e7` do not let 7 through. Every
other token equal to n has a fraction or an exponent (a `.` between digits, or an `e` / `E` after
a digit and before a digit or a sign): it is cut out (sign, mantissa, exponent), parsed as an
`f64` and compared with `n as f64`, as jaq compares — `7.0`, `7e0`, `0.7e1`, `70E-1` pass for 7,
`7.7`, `0.7`, `70.0`, `-7.0` do not. A token with more than 15 significant digits (beyond `f64::DIGITS`,
kept on the safe side) or one that does not parse lets the record through; inside strings the tests only add false positives. Records full of fractions
(`"score": 893.17`, coordinates) and small ids among other numbers are therefore skipped. A
proptest writes the value as an integer, `n.0`, `d.ddde±k`, `n0e-1` … beside fraction noise and
checks the prefilter against jaq's own `==`; another puts one random token (integer, fraction,
exponent) in a record and requires the prefilter to equal jaq's `select(.v == n)` exactly.

**Self-disable.** The prefilter costs a scan of every record. The jq threads share counters of
tested bytes, tested and passed records; once 64 MiB of records were tested and more than half
passed, the prefilter is switched off for the rest of the run (`Progress::prefilter_off`; the
status line says so). It stays a necessary condition either way, so the results do not change.

Measured on `testdata/log_1g.jsonl` (1 GiB, ~5 M records of ~200 B, every one containing an
escaped `\"`; release, 16 logical cores, page cache warm, `jq_worker::measure_stream_throughput`):

| Filter | Outputs | 1 thread | 1 thread + prefilter | 15 threads | 15 threads + prefilter |
|---|---|---|---|---|---|
| `select(.level == "error") \| .msg` (25 % match) | 1,265,006 | 35 MiB/s | 131 MiB/s | 219 MiB/s | 795 MiB/s |
| `select(.user == "u2530000@pelda.hu") \| .ts` (1 match) | 1 | 35 MiB/s | 2,189 MiB/s | 232 MiB/s | 2,190 MiB/s |
| `{ts, city}` (every record) | 5,060,024 | 31 MiB/s | — | 209 MiB/s | — |

15 threads on 8 physical cores (SMT) give 6.3–6.6×; the prefilter adds 3.7× at 25 % selectivity
and ~60× for a rare value. With one match the run is bound by the prefilter itself: every record
of this file holds a backslash, so each one is escape-decoded once (~2.2 GiB/s); a file without
escapes would be bound by `memmem`. Peak worker RSS: 13–18 MiB with one thread, 56–58 MiB with 15.
On a weaker 2-core laptop CPU (Linux) Stream mode without a prefilter runs at about 25–40 MiB/s
in all: a 1 GiB file takes 30–40 s there, so the prefilter (or a narrower filter) matters most
on such machines.

### 16.6 Replacing a node, transformed export (`layout.rs`, `sink.rs`)

The worker writes every output of a run with an output file into it (`SinkWriter`, the same
code for the node run and the stream emitter, which hands outputs over in file order). Formats:

| Format | Content | Used by |
|---|---|---|
| JSON Lines | every output compact, one per line | Export… of a node; Transformed export… of NDJSON records (a record without output is left out, N outputs give N lines); an array stream into a `.jsonl` / `.ndjson` name |
| Array | `[`, the outputs in order separated by `,`, `]` and a line break; pretty elements are one level deep from no indentation, in the source array's layout | Transformed export… of an array stream. 0 outputs → `[]`; `halt` closes the array where the run stopped |
| Value | exactly one output, ≤ 16 MiB, in the layout of the replaced node | Replace node… A second output stops the run at once; none, a larger one or a jq error fails it |

**Layout** (`Layout::detect`, from at most 64 KiB of the value, 64 KiB before it and the
document's first 64 KiB; `Layout::of_range` reads them from the edited view):

- A value spanning lines stays pretty: the base is the indentation of the line it starts on, the
  unit is its second line's indentation beyond the base (else the document's, else 2 spaces), the
  line breaks are its own (`\n` or `\r\n`). Tabs work as units.
- A non-empty container on one line stays compact.
- A scalar or an empty container follows the document: pretty with the root's unit (the
  indentation after the root's opening bracket, BOM skipped) if the root's first member is on its
  own line, compact otherwise (NDJSON, minified JSON).
- A root NDJSON line is always compact (the edit would flatten line breaks anyway).
- Number literals stay as written (`1.10`, big integers) unless the filter computes them; key
  order is jaq's (insertion order).

**Replace node…** (`query.rs`): editing mode, node ≤ 8 MiB. The run is a normal node run whose
output file is a fresh temporary (`jsonviewer-jq-<pid>-<n>.json`; the client removes it unless the
run ends with `Done`, the UI removes it after reading or when the run is dropped). After `Done`
the parent reads it (≤ 16 MiB) and validates it with `check_draft` — exactly as `Op::Replace`
will — then a preview shows `old → new size (± delta) · layout` and the first 32 KiB of the
current and the new text side by side. Apply commits **one `Op::Replace`** through
`OpenDoc::commit` (one sidecar transaction; Ctrl+Z undoes it, byte for byte). The preview is
modal; any change of the document drops it, and Apply refuses a result whose run started on
other edits (`edit_key`: the applied transactions' count and last sequence number). `halt` or a
failed run replaces nothing; the status line says why ("Not replaced: the filter produced more
than one output …").

### 16.7 Element-wise mutation (`mutation.rs`, `elementwise.rs`, `edits.rs`)

A whole-file `|=` / `=` / `del` over the elements of one array (or every NDJSON line) runs in
the stream pipeline and comes back as **one batch of local edits** (§10.7): one undo step, and the
untouched bytes of the file stay as they are. The UI is §16.9.

- **Recognizer** (jaq's own parser, `load::parse(…, term)`): `LHS (|= | = | op= | //=) RHS`,
  `del(LHS)` and `P |= map(f)` / `map_values(f)`, a leading `def` peeled. `LHS` is `P[]` followed
  by a path or pipe stages (`(.users[] | select(.id == 5)).score`); `P` is object keys only (the
  array is found by key, a duplicate key refuses). For `=` and `op=` the right side must be
  constant (it would otherwise see the whole document). The prefilter literal comes from a
  `select(PATH == lit [and …])` stage on the left side only — a string before an integer, the
  longer string first.
- **Per record:** the original filter runs on `{k1: {k2: [record]}}`, so the semantics are jaq's
  by construction. It must give exactly one output, which unwraps through the same keys to an
  array: its values replace the record — 0 values delete it, 1 is diffed, 2+ become an
  `Op::ReplaceMany`. NDJSON: the filter runs on the line, its outputs are the values. A filter
  that changes anything outside the array fails ("changed outside").
- **Diff:** jq-equal subtrees keep their bytes; objects are matched by key, so the file's key
  order stays; exactly one new key is an `Insert` after the last member, in its layout; two or
  more new keys, a duplicate or non-UTF-8 key, or arrays of different length replace that node;
  more than 16 edits replace the whole record. New text is written with the layout of the node it
  replaces (§16.6).
- **Worker:** `SinkFormat::Edits` sends each record of a batch through the above instead of
  printing outputs; a changed record becomes one encoded entry. The emitter writes them in file
  order and fails the run at the first failing record in file order (`element N (at byte X): … —
  nothing was changed`; also too large, invalid or `halt`), or once more than 10,000 edits or
  64 MiB of new text are reached (Transformed export… is the way out). 1 or 15 threads give the
  same file.
- **Edits file:** `JVEDITS2`, then per changed record `[u64 ordinal][u64 offset][u32 n]` and n
  edits — Replace (path, text), Delete (path), Insert (parent, index, key, text), ReplaceMany
  (path, texts; the element engine's path is empty: the record itself), InsertMany (parent,
  index, `[u32 n]` × (key, text)); paths `[u32 len][u64…]`, texts `[u64 len][bytes]`,
  little-endian. Decoding enforces the batch limits.
- **Parent:** `edits::target` finds the array (complete index needed), `edits::spec` gives the
  worker the first record's indentation and the document's head, `edits::load` decodes the file,
  checks that every record still starts where the worker read it (ascending ordinals: one pass)
  and returns the ops. `OpenDoc::plan_mutation` does this and the planning on a background
  thread (§10.7); a document changed meanwhile refuses the batch.

Tested against jaq itself: proptests over 26 filter shapes (`|=` with 0 / 1 / 2+ outputs, `=`,
`+=`, `//=`, `del`, `map`, `select`ed paths, new keys, type changes; JSON at the root and under
keys, with tiny index thresholds, and NDJSON) parse the document after `edit_many` and compare
it with jaq's whole-document result, errors included (10,000 cases each in a soak run); examples
check that the untouched bytes stay byte for byte; `jq_worker` runs the real binary end to end
(1 vs 4 threads, the number prefilter, the first-error stop, the 10,000-edit limit, the
prefilter switching off).

### 16.8 Whole-document mutation (`lazy/`)

Any filter on the whole JSON document — not only the element-wise shapes of §16.7 — whose single
result is the document with changes. jaq's evaluator is generic over the value type
(`jaq_core::ValT` + `jaq_std::ValT`); `Engine<V: Value>` compiles the same filter for `Val` or
for the lazy `Lv`, so the semantics stay jaq's. Single-threaded; the engine context lives in a
thread-local for the run.

- **`Lv`:** `V(Val)` for everything small, `N(Rc<Node>)` for a big container of the skeleton
  (§5.4). A node reads its children on access (512 at a time, from the edited view) and is never
  materialized as a whole: `.[]`, `.[i]`, `.[a:b]`, `.k`, `keys`, `length`, `has` are lazy, and
  updates (`|=`, `=`, `del`, `setpath`, object `+ {…}`, array `+ […]`) become a **patch** over it
  (array: `ordinal → values` plus a tail; object: `ordinal → value | deleted` plus new members).
  The file's key order is kept: deleted members go, new ones come last. Comparisons of arrays
  run element by element and empty containers are decided by length — jaq-std's `type`,
  `isarray`, `isobject` compare with `[]` / `{}`.
- **Limits:** building or materializing more than 8 MiB of a big container in one operation
  (`map`, `sort_by`, `tojson`, `to_entries`, `[.[] | …]`, comparing two big objects…) fails with
  "would materialize more than 8 MiB … update it in place instead (`.[] |= f`, …), or use
  Transformed export…". Infallible jaq calls poison the run instead; the poison becomes its error.
  More than 4 × 10,000 patch entries alive stop it too (`walk(f)` over a huge file).
- **Natives:** the 8 `jaq-json` natives (`length`, `has`, `contains`, `tojson`, `fromjson`,
  `indices`, `bsearch`, `tobytes`) are rewritten for `Lv` (lazy where it matters, otherwise
  through the 8 MiB budget), so `jaq_json::defs()` runs unchanged.
- **Result → edits:** the result must be the root node (or a plain value); a node's patch is
  walked in file order: unchanged children keep their bytes, a changed small value is diffed as
  in §16.7, a new value is written with the layout of the node it replaces, gaps of inserted
  values become `Insert` / `InsertMany`, several values in one array slot `ReplaceMany`. More
  than 10,000 edits or 64 MiB of new text fail ("Transformed export…"). The edits go into the
  same `JVEDITS2` file as one record at offset 0; `edits::document_target` loads them.
- **Index snapshot:** the worker must not index 50 GB again. The parent flattens the logical
  index (`IndexView::flatten`: big containers and checkpoints of the edited view) into a scratch
  file — `JVSKEL01`, the index config, the document length, the containers — and the job carries
  its path. The worker reads it, **removes it at once**, and checks that its length matches the
  view it was given ("it is for another document"); the parent's `RemoveOnDrop` removes it too
  when the run ends, is cancelled or cannot start.

Tested: proptests compare the applied edits with jaq on the whole document (about 60 filters:
`|=`, `=`, `+=`, `del`, `setpath`, `delpaths`, `if … else . end`, `walk`, `length`, `has`,
`contains`, slices, new keys) on unedited and edited documents with tiny thresholds — value
equality, key order, unchanged bytes for no-ops (10,000 cases in a soak run) — and the element
engine against the lazy one byte for byte. `jq_worker` runs the real binary: jaq equality and
1 / 15-thread element-engine equality on a 3 MiB document, an edited view, the clean refusal on
an 11 MiB document under the 256 MiB memory limit, the `walk` 10,000-edit limit, Cancel leaving
neither the snapshot nor an edits file nor anything beside the document, a mismatched snapshot.

### 16.9 Whole-file mutation in the app (`jv-app/src/mutate.rs`)

**Whole-file mutation…** in the Query panel (editing mode, complete index) runs `self.text` on
the whole file and changes the document with the result.

- **Engine choice** (`mutate::choose`): JSON whose filter the recognizer accepts (§16.7) over an
  array that exists → the element engine (`Mode::Elements`, `default_threads()` threads, the
  prefilter of the left side's `select`); NDJSON → always the element engine per line, with the
  prefilter of `mutation::line_literal` — only from `select(…)` stages on the left side of
  `|=` / `=` / `op=` / `del`, since `select(…) | .x = 1` deletes the lines it does not select and a
  prefilter would keep them; anything else (`.meta.x = 1`, `del(.users[5])`, `setpath`, `walk`,
  a missing array) → the general engine (§16.8): the parent writes the `JVSKEL01` snapshot into
  the temp folder first (timed), then a `Mode::Document` job on one thread.
- **Run:** the status line names the engine ("element mode, 15 threads, prefilter 2530000
  (number)" / "general engine (single thread)") with time, bytes and MiB/s, records skipped by
  the prefilter, worker RSS, the snapshot time; Cancel kills the worker (§16.8 for the scratch
  files). Errors say "Not changed: …".
- **Planning** (`OpenDoc::plan_mutation_preview`, background thread): the edits file is loaded
  and checked (§16.7), planned (`plan_many`) and previewed on a private copy of the pending
  state; the copy then applies the plan (`Planned` is `Clone`) and `inplace::plan` classifies the
  result for the save cost. Nothing on the UI thread but `commit_planned` (milliseconds).
- **Preview** (modal): the filter, "N edits (k replace, j delete, …) · ±B", the save cost — "in
  place (n sections written)", "n sections in place, then m grown sections by block cloning
  (ReFS reflink)" or "a tail shift rewrites X after byte P" (with every pending edit, as the
  commit will find them) —, run / snapshot / planning times and the worker peak, warnings, and
  the first 200 edits as JSON Path, old → new (one line each, cut at 160 characters), and
  Apply / Cancel / **Transformed export…** (§16.10; disabled with the reason on the general
  engine). More than 10,000 edits never get here: the worker stops with the "Transformed export
  (whole file)…" hint.
- **Apply:** `commit_planned` → one `K_BATCH` transaction in the sidecar, labelled `jq: <filter>`
  (shortened); one Ctrl+Z undoes it. A document changed since the planning refuses it ("the
  document changed while the edits were prepared"); any edit meanwhile drops the run, the plan
  and the preview (`QueryUi::invalidate`).
- **Measure mode:** `--mutate FILTER` adds a phase after the search: run, preview, apply and undo,
  with the engine, snapshot / run / planning / apply / undo times, the worker peak, the edit
  count, the save cost and the first edit (`testdata/measure.ps1`, §12).

### 16.10 Transformed export of a whole-file mutation (`edits::transform_spec`, `stream.rs`)

The way out when a whole-file mutation is too big for one undo step (more than 10,000 edits or
64 MiB of new text): the filter runs exactly as in §16.9, and the changed document goes into a new
file instead of the edit engine. **Transformed export (whole file)…** in the Query panel, or
**Transformed export…** in the mutation preview, asks for the file (default `<name>.jq.<ext>`,
never the open document) and starts it; the document is not touched, so editing mode is not
needed.

- **Engine:** the element engine only (§16.7: element-wise shapes on JSON, any filter on
  NDJSON), same threads, same prefilter. The general engine's result is a lazily patched document
  that only becomes edits, so it is refused with the reason.
- **Sink** (`SinkFormat::Transformed`): `head`, then per record `lead` + text + `term` (`sep`
  between records), `close` if any record was written, then `tail`. JSON: `head` is the document
  up to and including the array's `[`, `tail` from its `]` to the end (together at most 64 MiB,
  else refused), elements on their own lines with the array's indentation when it is pretty, on
  one line when compact. NDJSON: no head or tail, every record a line with the document's line
  break (`\r\n` if its first line has one). Head and tail travel in `Head` / `Tail` frames
  after the snapshot (protocol version 6).
- **Records** (`elementwise::transform`): a record the filter (or the prefilter) leaves alone is
  copied byte for byte; one whose changes are only replaced values gets them spliced into its own
  bytes; anything else (deletions, a new key, several results, more than 16 changes) is written
  whole in its layout (§16.6). 0 results leave the record out, N results give N records.
- **No edit limit;** the first failing record in file order fails the run ("… — nothing was
  written"); the worker writes `<file>.tmp`, the parent renames it after `Done` and removes it
  otherwise, as for every export.
- **Status:** "Transformed export (engine) running…", then "Transformed export done … · N records
  changed · written to <file>"; errors say "Not written: …".

Tested (`jq_worker`): 60,000 changed elements (the mutation stops at 10,000) give the same bytes
as editing would, with 1 and 4 threads; deleted / multiplied / rebuilt elements, compact and
pretty arrays at the root and under keys equal jaq's value; NDJSON keeps untouched and
prefilter-skipped lines and CRLF; a failing element leaves neither the file nor its temporary.
