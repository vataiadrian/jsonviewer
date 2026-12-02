# jsonviewer — architecture (phase 1, for approval)

Goal: open multi-ten-GB JSON / NDJSON files in <100 ms up to the first rows, 60+ FPS scrolling,
resident memory ~0.1–1 % of the file size.

## 0. The most important decision: NO full per-node index

Measured data (serde_json 1.0.154, release, counting allocator):

| Representation | 1,000,000 nodes (11.8 MB file) | Ratio to file |
|---|---|---|
| `serde_json::Value` | **94.9 MB** heap (+ `size_of::<Value>() == 32`) | 8.1× |
| Dense tape, 12 B/node (see 3.2) | **12.0 MB** | 1.02× |
| Global skeleton + checkpoints (3.1) | **~4 KB** | 0.03 % |

Lesson: in compact JSON made of small values, a node is ~12 bytes in the file. *Any* per-node
index will be ~1:1 — the "far below 1:1" requirement can only be met with a **two-level** index:

1. **Skeleton (global, built in the background):** only the large (≥ `T` = 256 KiB) containers + child checkpoints
   every ≥ `C` = 64 KiB. Memory ≤ `file size / C × 16 B` + `file size / T × ~80 B`.
2. **Window tape (local, lazy):** a dense, 12 B/node tape of the actually visible range (≤ 64 KiB + one < 256 KiB
   child). The tape is **not cached**: every `Doc::children` call reparses the
   window (0.4–130 µs, see 9.); the app only keeps the most recently drawn rows (3.4).

> **Refinements after phase 1 (incorporated in phase 2):**
> 1. Pass A handles all 4 entry states (`in_string` × `escaped`) — an odd backslash run split at a
>    chunk boundary is also correct (4.).
> 2. `T` 1 MiB → **256 KiB**: dense containers between 64 KiB and 1 MiB no longer cause a large window parse either.
>    Overflow of the `u32` window offset is ruled out by construction (3.2).
> 3. A search jump expands only the ancestors of the selected match (`RowModel::reveal`, 3.3, 5.).

## 1. Crate layout (workspace)

```
jsonviewer_rust/
├─ Cargo.toml                 # workspace, shared lints
├─ crates/
│  ├─ jv-core/                # 0 GUI dependencies: scanner, indexer, window parser, row model, search
│  │  ├─ src/scan/            # structural classifier: scalar reference + SIMD (SSE2/AVX2/NEON)
│  │  ├─ src/index/           # skeleton, checkpoint, line-number table, parallel chunk stitching
│  │  ├─ src/window.rs        # window parser → Tape (12 B/node)
│  │  ├─ src/rows.rs          # virtualized row model (expand tree), JSON Path
│  │  ├─ src/search.rs        # parallel memmem / aho-corasick
│  │  ├─ src/source.rs        # Source: mmap (default) + pread with a small LRU page cache (12./13. F11)
│  │  └─ src/edit/            # editing (15–16.): piece list, patch, sidecar, lock, in-place write
│  └─ jv-app/                 # eframe UI, binary name: jsonviewer
```

`jv-core` is testable and benchmarkable without a UI; egui's compile time does not slow down the TDD cycle.

## 2. Thread model and data flow

```
           ┌──────────────┐  8 MiB blocks (pool: threads+2)    ┌───────────────────┐
 Disk  ──▶ │ Reader thread│ ───────── bounded channel ──────▶ │ rayon pool        │
           │ sequential   │                                   │ Pass A: parity    │
           │ read()       │ ◀──────── empty buffers ───────── │ Pass B: structure │
           └──────────────┘                                   └─────────┬─────────┘
                                                                        │ ChunkSummary (in order)
                                                              ┌─────────▼─────────┐
                                                              │ Stitcher thread   │ global container stack,
                                                              │ (order-preserving)│ skeleton building
                                                              └─────────┬─────────┘
                                                                        │ IndexDelta (crossbeam)
 ┌─────────────────────────────────────────────────────────────────────▼─────────┐
 │ UI thread (egui): applies deltas at frame start, reads only visible rows       │
 │ from mmap, window parse on demand. Never waits on a lock, never reads much.    │
 └───────────────────────────────────────────────────────────────────────────────┘
```

- **Indexing with `read()`, not mmap.** Reason: mmap'd pages count towards the process working set
  (Task Manager / Activity Monitor would show GBs), and sequential I/O is not guaranteed through page
  faults. Explicit `read()` with a fixed buffer pool: bounded RAM (e.g. 10 × 8 MiB = 80 MiB peak during indexing),
  purely sequential reads even on HDD. On Windows `FILE_FLAG_SEQUENTIAL_SCAN`
  (`OpenOptionsExt::custom_flags`, no extra dependency).
- **Display with mmap** (`memmap2`): random access, zero-copy, only the pages of the visible window.
- **Progressive open:** the first block is 4 MiB (not 8); the stitcher sends the first `IndexDelta` at its end
  immediately. The root's child count grows while indexing runs; the scrollbar covers the already known part
  + an "indexing… 37 %" row.
- **Panic isolation:** every worker runs under `catch_unwind`; a failure reaches the UI as `IndexEvent::Failed`.
- **Cancellation:** `Arc<AtomicBool>` cancel flag; opening a new file stops the previous indexer.

## 3. Data structures

### 3.1 Skeleton (global)

```rust
/// Only containers with span ≥ T (256 KiB), in pre-order (sorted by start).
/// Their count ≈ file size / T (× depth for a pathological deep chain).
pub struct BigContainer {
    pub start: u64,          // '{' / '[' offset (the virtual root: 0)
    pub end: u64,            // closing bracket offset + 1 (during indexing: OPEN_END = u64::MAX)
    pub child_count: u64,    // NDJSON root: number of lines
    pub parent: u32,         // index into the containers array, root: u32::MAX
    pub kind: ContainerKind, // Root | Object | Array (Root is virtual, element 0 in both JSON and NDJSON)
    pub depth: u32,
    pub truncated: bool,     // closed due to an error (truncated file, NDJSON line end, mismatched bracket)
    pub checkpoints: Vec<Checkpoint>,
}

#[repr(C)]
pub struct Checkpoint { pub offset: u64, pub ordinal: u64 } // 16 B

pub struct Skeleton {
    pub format: Format,
    pub file_len: u64,
    pub containers: Vec<BigContainer>,
    pub line_table: Vec<LineMark>, // { offset, newlines_before }: explicit pairs (section 15)
    pub line_stride: u64,          // default: 1 MiB (IndexConfig::line_stride)
    pub errors: Vec<ParseError>,   // offset + reason; line/column lazily from line_table
    pub error_count: u64,
    pub indexed_until: u64,
    pub complete: bool,
}
```

During indexing, `line_table` gets one `LineMark { offset, newlines_before }` pair per `line_stride`
(with an explicit offset since E1: a stride key would not survive rebasing after a length-changing save).
`line_of(offset)` = binary search over the marks + counting newlines over at most `line_stride` bytes.
Memory: 16 B / MiB (≈ 0.8 MB at 50 GB).

**Checkpoint rule:** the first child is always a checkpoint; after that the `k`-th child gets a checkpoint if
`child_start − last_checkpoint ≥ C`. A checkpoint stores only an `(offset, ordinal)` pair, no parser
state: the context is implicit ("the container's `ordinal`-th child starts here"), and checkpoints
are stored in a separate vector per container.
Consequence: finding the `k`-th child = binary search on ordinal + forward scan over < `C` bytes.
Skipping a huge child needs no scanning either, because the child following it is guaranteed to be a checkpoint.

NDJSON is the same: the root is a virtual array, the child separator is `\n` (a raw newline is invalid
inside a JSON string, so `\n` is always a record boundary) → chunking is trivially parallel, with no parity phase.

### 3.2 Window tape (local, lazy)

```rust
/// Full tape of a bounded byte range. Pre-order → every subtree is a contiguous range.
#[repr(C)]
pub struct Node {
    pub off: u32,  // window-relative offset; for an object member, the opening quote of the KEY
    pub skip: u32, // subtree size in nodes (scalar = 1) → next sibling = i + skip
    pub info: u32, // kind:3 | key:1 | partial:1 | big:1 | n:26 — container: child count; scalar: byte length (saturating)
}
const _: () = assert!(std::mem::size_of::<Node>() == 12);
```

**Ruling out `u32` overflow (refinement 2):** every position is `usize`/`u64`; `off` is only formed within
`base..=base + budget` (`u32::try_from`, not `as`), and `budget: u32`
(by default `2 × (T + C)` = 640 KiB). There are two limits:
- *soft* (`budget / 2`): a new sibling is only started within this → a small (< T) sibling starting there
  is guaranteed to fit within the hard limit;
- *hard* (`budget`): whatever extends beyond it — which can only be a scalar larger than T, e.g. a 5 GiB
  string — gets the `partial` flag, and the parse stops. Due to the checkpoint rule the next sibling is
  guaranteed to be a checkpoint, so we never scan across it. Test: `huge_scalar_does_not_overflow_window`.

Not included: text, key copy, parent pointer, expanded/collapsed state.
- **Parent:** row resolution goes top-down from the root, so the parent chain comes for free (also for JSON Path).
- **Key/value text:** only for visible rows, from mmap, at most a 4 KiB prefix decoded
  (escape resolution + `from_utf8_lossy` cut at a character boundary). Even a 500 MB base64 string does not slow things down.
- **Expanded/collapsed:** in a separate structure (3.3), by ordinal path — no global node ordinal needed.

### 3.3 Virtualized row model (expand tree)

Node identifier = the **ordinal path** from the virtual root (`Vec<u64>`). The row model stores
no offsets; to access children, navigation resolves the path to a `NodeRef`:

```rust
pub enum NodeRef {
    Big(u32),   // index of a large container in the skeleton (0 is the virtual root)
    Small(u64), // small container: start byte offset of the value ('{' / '[')
}

// rows.rs — private, internals of RowModel
struct Exp {
    child_count: u64,
    kids: Vec<(u64 /*ordinal*/, Exp)>, // expanded children, sorted by ordinal
    prefix: Vec<u64>,                  // prefix[i] = total visible rows of the subtrees of kids[..i]
    rows: u64,                         // visible rows under this node (excluding itself)
}
// rows(X) = X.child_count + Σ rows(expanded child)
```

So file offsets live in only two places outside the skeleton: in `NodeRef::Small` and in the app's
path → `NodeRef` cache (`OpenDoc::refs`).

`row → ordinal path` (`RowModel::resolve`): binary search among the expanded children per level
→ O(depth × log E). Memory is proportional to the number of nodes *expanded by the user*,
not to the file. `ScrollArea::show_rows` requests only the ~50 visible rows; consecutive rows need a single
window parse. There are no closing-bracket rows (tree-view style: `▸ users  [ 1 204 331 ]`).

"Expand all": only within the current node's subtree, capped at 10,000 newly expanded containers
or 5 levels — whichever comes first (`RowModel::expand_all`).

**Search jump (refinement 3):** `Doc::locate(offset)` only *reads* and returns a path;
expanding is the job of `RowModel::reveal(path)`, which expands only the target's ancestors, not the target
itself and not other branches. The 10,000 stored matches are just offsets (80 KB) — expansion happens only for
the one the user jumps to. Test: `reveal_expands_only_the_target_ancestors`.
Every mutation is iterative (a 50,000-level deep chain tested), drop included.

### 3.4 Memory, for 1 million nodes (measured file: 11.8 MB, 1,000,000 nodes)

| Item | Calculation | Bytes |
|---|---|---|
| Skeleton: large containers | 11.8 MB / 256 KiB ≈ 45 × ~80 B | ~3.6 KB |
| Checkpoints | 11.8 MB / 64 KiB ≈ 180 × 16 B | ~2.9 KB |
| Line table | 12 × 8 B | 96 B |
| **Resident index total** | | **~7 KB** |
| Window tape, if *every* node were in a tape at once | 1,000,000 × 12 B | 12,000,000 B (11.4 MiB) |
| Window tape in practice | no cache: one window per call (budget 640 KiB), dropped at the end of the call | transient |
| Visible-row cache (`OpenDoc::cache`) | rows of the most recent `(top, n, version)` request | ~50 rows |

For a 50 GB file (estimate with the same formula): checkpoints ≤ 50 GB / 64 KiB × 16 B ≈ **12.2 MB**,
large containers ~200,000 × 80 B ≈ 16 MB (upper estimate, only if the file consists of many containers over 256 KiB),
line table 50 GB / 1 MiB × 8 B ≈ 0.4 MB → **~30 MB index**; there is no tape cache. In pread mode the
4 MiB page cache (64 × 64 KiB, 13. F11) is added on top.
Total process RSS target: < 150 MB (egui+renderer ~40–80 MB — estimate, to be measured in phase 3).

## 4. Parallel indexing and chunk boundaries

Two passes per chunk (4 MiB, the first 1 MiB) while the chunk is hot in cache
(read from disk once, from RAM twice):

**Pass A — quote parity, for 4 entry states (chunk-local, parallel):**
bitmasks per 64-byte block (`"`, `\`), escaped quotes filtered out using the parity of backslash
runs (simdjson method). The effect of `in_string` is trivial (XOR with the parity), and the effect of
`escaped` depends only on the backslash run at the start of the chunk. Let `L` be the run length:
- `L < len`: with entry `escaped = true` the escape status of byte `chunk[L]` flips, everything else
  is identical → the parity flips exactly when `chunk[L] == '"'`;
- `L == len` (all backslashes): there is no quote, the exit escape state flips.

So after a single pass, `quote_odd[2]` and `exit_escaped[2]` describe the transitions of all 4 states
(`ChunkParity::apply`). In NDJSON, if the chunk contains a `\n`, the exit state is independent of the entry state
(computed from the segment after the last line end). Test: every split point × 4 entry states compared against
the byte-by-byte reference (`all_four_entry_states_match_reference`, `pass_a_four_states`).

**Ordered prefix (sequential, O(number of chunks) ≈ 12,800 at 50 GB):** per chunk the
`(in_string, escaped)` entry state. This is a single bit pair per chunk — not a bottleneck.

**Pass B — structural scan (parallel, with known entry state):** `{ } [ ] , :` and (NDJSON) `\n`
outside strings, with a local container stack. **Small** containers that open and close within the chunk
are dropped, **large** ones are passed on as complete records; levels spanning the chunk boundary as partial
records (`child count`, `checkpoints`, `min. relative depth`). On top of that, a cheap grammar
state machine over the structural tokens (e.g. `{,` or `[:` → error with offset). The content of scalars is
validated by the lazy window parser.

**Stitcher:** stitches the partial records with the global stack in chunk order, sends `IndexDelta`.

> **Phase 4:** Stage 2 became parallel too; the sequential part only replays 2–4% of the tokens — see 11.
>
> **Implemented (phase 2) — simpler than above:** Pass B only yields token positions (`u32`
> chunk-relative; the kind is given by the byte itself), and the skeleton is built from the tokens by a single sequential
> `Builder` (stage 2) — this is simdjson's stage1/stage2 split. The builder runs at token
> speed, not byte speed. Whether it is a bottleneck is shown by the benchmark (9.); a parallel stage 2 built
> on chunk-local partial records (per line in NDJSON) is only added if measurement
> justifies it. Pipeline RAM: `in_flight × (chunk + 4 B × token)`;
> a buffer only returns to the pool after the builder.

**Malformed / truncated file:** the first N (=1,000) errors are recorded with offset; indexing resynchronizes there
(NDJSON: next `\n`; JSON: the container holding the error is marked as erroneous). Containers open at EOF:
"truncated file, 3 unclosed containers" — the tree is usable up to the part read.

**SIMD strategy:** 1) scalar reference implementation (also the test oracle), 2) a 64-byte block classifier written
for autovectorization, measurement, 3) explicit `std::arch` SSE2 (always available on x86_64) /
AVX2 (runtime detect) / NEON. Every SIMD path is checked against the scalar one by a differential proptest.
An own scanner is needed: sonic-rs / simd-json produce a value tree, not source offsets; we adopt their
techniques, not the crate.

## 5. Search

- Background thread, same reader + buffer pool, `memchr::memmem::Finder` per chunk (rayon),
  with `needle.len() − 1` overlap at the boundaries. Case-insensitive: `aho-corasick` (ASCII case-fold).
- The needle is searched in two forms if it requires JSON escaping (`"`, `\`, control character, non-ASCII
  → also as `\uXXXX`), because it may appear in the file in either form.
- Match = offset → `locate(offset)`: down the skeleton (binary search over checkpoints) → window parse
  → ordinal chain → expand parents → row index → `scroll_to_row`. Key/value/punctuation classification
  happens here too; a "match" inside punctuation is skipped.
- The offsets of the first 10,000 matches are stored (80 KB); the counter keeps running.

## 6. UX elements → implementation

| Feature | Solution |
|---|---|
| Tree view, numbered array elements | 3.3 row model; ordinal comes from the resolution |
| Syntax highlighting | `egui::text::LayoutJob`, theme-dependent palette |
| Search (`Ctrl/Cmd+F`) | `egui::Modifiers::COMMAND` (Cmd on macOS) |
| Copy JSON Path | ordinal chain + keys → `$.users[42].email` (non-identifier key: `$['a b']`) |
| Copy value / subtree | `ctx.copy_text` (eframe `clipboard` feature); > 64 MiB → "Save to file…" |
| Drag & Drop | `ctx.input(|i| i.raw.dropped_files)` |
| Status bar | file size, child count/element count, index progress, error count, line:column |
| Theme | egui dark/light + `persistence` (theme, window size, recent files) |

## 7. Cargo.toml (workspace)

Versions: `cargo search` / `cargo info` from the crates.io index, 2026-11-26. Toolchain: rustc 1.100.0;
eframe 0.37.0's MSRV is 1.95.

```toml
# Cargo.toml (workspace root)
[workspace]
resolver = "3"
members = ["crates/jv-core", "crates/jv-app"]

[workspace.package]
edition = "2024"
rust-version = "1.95"
license = "MIT OR Apache-2.0"

[workspace.lints.clippy]
unwrap_used = "deny"      # the "never unwrap/expect" rule enforced by the compiler
expect_used = "deny"
panic = "warn"
indexing_slicing = "warn" # get() / checked slicing on the parser path

[profile.release]
lto = "fat"
codegen-units = 1
panic = "unwind"          # worker panic can be caught, the UI stays alive
strip = true

[profile.bench]
inherits = "release"
debug = true              # for profiling
```

```toml
# crates/jv-core/Cargo.toml
[package]
name = "jv-core"
version = "0.1.0"
edition.workspace = true
rust-version.workspace = true

[lints]
workspace = true

[dependencies]
memmap2 = "0.9.12"
memchr = "2.8.3"
aho-corasick = "1.1.5"
rayon = "1.12.0"
crossbeam-channel = "0.5.17"
thiserror = "2.0.21"

[dev-dependencies]
proptest = "1.12.0"
criterion = "0.8.2"
serde_json = "1.0.154"    # test oracle ONLY: checking validity and value equality

[[bench]]
name = "index"
harness = false
```

```toml
# crates/jv-app/Cargo.toml
[package]
name = "jv-app"
version = "0.1.0"
edition.workspace = true
rust-version.workspace = true

[[bin]]
name = "jsonviewer"
path = "src/main.rs"

[lints]
workspace = true

[features]
default = ["glow"]
glow = ["eframe/glow"]
wgpu = ["eframe/wgpu"]

[dependencies]
jv-core = { path = "../jv-core" }
eframe = { version = "0.37.0", default-features = false, features = [
    "accesskit", "clipboard", "default_fonts", "persistence", "wayland", "x11",
] }
rfd = "0.18.0"
crossbeam-channel = "0.5.17"
```

Deliberately left out: `arboard` (eframe's `clipboard` feature already brings it), `parking_lot` (the UI thread
owns the index and receives deltas over a channel — no shared lock), `serde_json` from the release binary,
`simd-json` / `sonic-rs` (see 4.).

**Renderer:** `glow` (OpenGL) is the default instead of `wgpu` (eframe 0.37 default): smaller binary,
faster startup, less RAM — inference, to be measured in phase 3. OpenGL is deprecated on macOS
but works; if it becomes a problem, `--no-default-features --features wgpu`.

## 8. Known pitfalls

- **mmap + external truncation on Unix = SIGBUS.** If another process shortens the opened file
  (logrotate), the read kills the process instead of returning an `Err`. That is why `Mmap::map` is `unsafe`; the
  pread mode: `Source::Pread` (section 13, F11) — automatic fallback, `--no-mmap`, UI option. Windows forbids
  truncating a mapped file in the first place.
- **A u32 node count is not enough globally** (50 GB can be ≫ 4.29 billion nodes) — hence the global
  identifier is the ordinal path (with `u64` elements), a small container is referenced by a `u64` offset; `u32` exists only
  within a window and as the index of large containers.
- **Very deep nesting** (e.g. 10⁶ levels `[[[[…`): every traversal is iterative, with an explicit stack; no recursion.

## 9. Test and benchmark plan (phase 2)

- Unit: escaped quotes (`"a\\\"b"`, `\\\\"` parity), odd/even backslash run
  exactly at a chunk boundary, deep nesting (10⁵ levels), UTF-8 (multi-byte character split at a chunk boundary,
  BOM), malformed JSON (missing comma, `]` vs `}` mix-up, truncated EOF), NDJSON (empty lines,
  `\r\n`, malformed line in the middle).
- Differential proptest: random JSON × random chunk size (1 B … 64 KiB) → the parallel
  skeleton ≡ the single-threaded reference; the window tape's values ≡ `serde_json` decoding.
- Criterion: Pass A, Pass B GB/s on one core; full index on 1 GB synthetic JSON and NDJSON;
  `locate(offset)` and `row → node` latency.
- Targets (not measured, plan): Pass A+B ≥ 1.5 GB/s/core; first rows < 100 ms; `row → node` < 50 µs.

### Measured results (phase 2, `cargo bench -p jv-core`, 64 MiB synthetic data, developer machine, Windows)

| Step | JSON | NDJSON |
|---|---|---|
| Pass A (parity), 1 thread | 9.9 GiB/s | ~0 (only the segment after the last line end) |
| Pass B (tokenization), 1 thread | 1.98 GiB/s | 2.03 GiB/s |
| **Stage 2 builder, 1 thread** | **583 MiB/s** | **637 MiB/s** |
| Full index, sequential | 439 MiB/s | 481 MiB/s |
| Full index, parallel pipeline | 496 MiB/s | 546 MiB/s |
| Skeleton size | 16.7 KiB (0.026 %) | 16.6 KiB (0.025 %) |

| Navigation (64 MiB, 412,000-element array) | Time |
|---|---|
| 50 children from the start of the array | 14.7 µs |
| 50 children from the middle of the array (checkpoint + < 64 KiB scan) | 105 µs |
| `locate` for a match in the middle of the file | 551 µs |
| Small object window parse | 0.42 µs |

**Inference (phase 2; solved in phase 4, see 11.):** the parallel pipeline is **builder-bound** (~0.5 GB/s): stage 1 is much faster,
but the sequential stage 2 is not. On NVMe (3+ GB/s) this means ~100 s of indexing for 50 GB. The next
step is a parallel stage 2: per line in NDJSON (chunk-local builder + ordered stitching),
in JSON with chunk-local partial container records (the original plan of 4.). This does not block the UI;
scrolling works during indexing too.

## 10. Phase 3: egui UI — implementation and measured results

**Structure (`crates/jv-app`):**
- `doc.rs` — `OpenDoc`: mmap + delta-based skeleton + `RowModel` + path→`NodeRef` cache. It fetches the visible
  rows with a single `children()` call per parent, and only recomputes them when the
  position or the model version changed.
- `tree.rs` — **custom virtualized list** with a `u64` row index. Deliberately not `ScrollArea::show_rows`:
  with an f32 content height, 100 M rows × 20 px ≈ 2·10⁹ px, where f32 resolution is ~128 px. Own scrollbar,
  mouse wheel, keys (↑↓, PgUp/PgDn, Home/End, ←→ expand/collapse/parent, Enter, Ctrl+C), context menu.
- `app.rs` — toolbar, `Ctrl/Cmd+F` search bar (Enter/F3: next, Shift+Enter: previous), status bar
  (file, size, format, element count, index progress, errors + jump to the first, startup time, frame CPU,
  RAM: working set/RSS + peak + private), drag & drop, dark/light theme (persisted).
- **Background search** (`jv_core::search`): own thread, sequential `read` in 16 MiB blocks,
  rayon-parallel aho-corasick within a block, with overlap at the boundaries. The UI thread only takes the
  matches with `try_recv` (non-blocking); it automatically jumps to the first match. 10,000 offsets stored,
  the count keeps running. 0 % CPU when idle (repaint only during background work, 20 Hz).
- `measure.rs` — `--measure out.json [--search X] [--screenshot shot.png]`: plays through a scenario
  in a real window and writes the measured values to JSON. Run: `testdata/measure.ps1`.

**Measured results** (release, Windows 11, glow; the files were measured right after generation, so
they were in the OS page cache — from a cold disk, indexing and search will be I/O-bound):

| | tiny (31 B) | JSON 1 GiB | NDJSON 1 GiB | JSON 5 GiB |
|---|---|---|---|---|
| Process start → first frame | 110 ms | 111 ms | 108 ms | 110 ms |
| Open → first rows | 47 ms | 48 ms | 50 ms | 50 ms |
| Full index | — | 1.67 s (613 MiB/s) | 1.33 s (773 MiB/s) | 8.05 s (636 MiB/s) |
| Scrolling (frame CPU, avg / p95) | 0.10 / 0.19 ms | 0.47 / 0.56 ms | 0.46 / 0.54 ms | 0.48 / 0.59 ms |
| Search: first match / full | 16 ms / 1 ms | 133 / 254 ms | 133 / 242 ms | 16 / 1162 ms (3.58 M matches) |
| Jump to match (locate + reveal) | <0.01 ms | 0.62 ms | 0.57 ms | 0.87 ms |
| Working set after index | 83 MiB | 90 MiB | 92 MiB | 92 MiB |
| Private memory after index | 99 MiB | 102 MiB | 103 MiB | 108 MiB |
| Working set peak (during indexing) | 92 MiB | 140 MiB | 137 MiB | 143 MiB |

Interpretation:
- **Baseline ≈ 83 MiB working set / 99 MiB private** — that is what an empty egui + glow + GPU driver
  process costs on this machine. The 5 GiB file adds **+9 MiB** to that after indexing (0.17 %).
- The +50 MiB during indexing is the pipeline's buffer pool (`in_flight` = min(threads, 4) + 2 chunks + tokens);
  it is freed when indexing ends.
- The worst case for scrolling (a ~1000-row jump every frame, with no cache hits) is 0.6 ms CPU —
  ~4 % of the 16.7 ms 60 FPS frame.
- The working set also includes the currently touched pages of the mmap'd file (shared, the OS can reclaim them);
  that is why the status bar also shows private memory.

**Known limitations:** case-insensitive search only applies to ASCII; jumping to a match in the not-yet-indexed
part gives a "not indexed yet" message (it works once indexing ends); egui's
default fonts have no emoji icons, so the buttons are text. Parallelizing Stage 2 is
phase 4 (optional speedup).

## 11. Phase 4: parallel Stage 2

**Idea (`jv_core::index::parallel`):** the state of a container opened within a chunk is known locally
from its opening on, so its entire interior (child count, checkpoints, `T` promotion, errors and
recovery) can be computed on the worker, with code identical to the sequential one — this is the **segment**. The stitcher
only replays on the real builder what affects the unknown outer frame open at the start of the chunk
(tokens at relative depth 0), and splices in the segments' results:
1. promotion of the outer frames up to the segment's last token,
2. the opening token's `value_start` on the outer frame,
3. the segment's containers with index, parent and depth offsets (bit-identical thanks to pre-order),
4. errors in order with the global limit (`error_floor`: at most `max_errors` stored per segment),
5. for a tail segment, the frames left open go onto the global stack.

Where a local decision would need outside knowledge — an unmatched local closing bracket with no local pair, or
an NDJSON line end inside an open local frame — **raw replay** follows from the start of the segment to the end of the chunk:
correct, just slower, and it only occurs with malformed input. For NDJSON, the same mechanism is the
"chunk-local build + ordered stitching": one segment per line and one replayed line end.

**Equivalence proof (tests):** `index_slice_staged` (deterministic, single-threaded) and
`index_stream` (truly parallel) ≡ `index_reference`, the skeleton built from the deltas included.
Proptests: random JSON with 1 B–64 KiB chunks, NDJSON, garbage input with 0–5 `max_errors`, corrupted
and truncated valid JSON; targeted tests: mismatched brackets spanning chunk boundaries (every split point),
unterminated NDJSON lines, 3000-level deep nesting with 1–7-byte chunks, default `T`/`C`
on a multi-megabyte document where containers over 256 KiB span chunk boundaries. Deeper run:
`PROPTEST_CASES=5000 cargo test --release stage2` → 20,000 random cases, 0 mismatches.

**Tuning (measured, `examples/index_file.rs`, 1 GiB JSON, warm cache, 16 threads):**

| Chunk × in_flight | Speed | Peak RSS (process) |
|---|---|---|
| 4 MiB × 6 (phase 3 setting) | 1202 MiB/s | 80 MiB |
| 1 MiB × 18 (global rayon pool) | 1673 MiB/s | 67 MiB |
| **512 KiB × 17 (own pool, n − 1 threads)** | **1904 MiB/s** | **36 MiB** |

New defaults: `chunk_size` = 512 KiB (the first block stays 1 MiB), `in_flight` = workers + 2,
own worker pool with `n − 1` threads (one core always belongs to the UI), the token vector pre-sized, compact
(36 B) segment record. The indexer and the search wake the UI with a `notify` callback (no polling),
and opening waits at most 25 ms for the first delta so that the very first frame already shows content.

**Benchmark (`cargo bench`, 64 MiB, same machine):**

| | Phase 3 | Phase 4 |
|---|---|---|
| Stage 2, sequential part (JSON / NDJSON) | 583 / 637 MiB/s (full builder) | **6.9 / 5.8 GiB/s** (stitch only) |
| Share of replayed tokens | 100% | 2.13% / 3.85% |
| Full parallel index (JSON / NDJSON) | 496 / 546 MiB/s | **1.69 / 1.66 GiB/s** |

**In the app's measurement mode (`testdata/measure.ps1`, warm page cache, release, Windows 11):**

| | JSON 1 GiB (3. → 4.) | NDJSON 1 GiB (3. → 4.) | JSON 5 GiB (3. → 4.) |
|---|---|---|---|
| Open → first rows | 48 → **11 ms** | 50 → **9 ms** | 50 → **10 ms** |
| Process start → first rows | 158 → **127 ms** | 159 → **124 ms** | 158 → **129 ms** |
| Full index | 1.67 → **0.59 s** | 1.33 → **0.48 s** | 8.05 → **2.56 s** |
| Index speed | 613 → **1733 MiB/s** | 773 → **2156 MiB/s** | 636 → **1998 MiB/s** |
| Working set peak | 140 → **128 MiB** | 137 → **128 MiB** | 143 → **134 MiB** |
| Working set / private after index | 90 / 102 → 93 / 108 MiB | 92 / 103 → 93 / 109 MiB | 92 / 108 → 97 / 118 MiB |
| Scrolling (CPU/frame, p95) | 0.56 → 0.76 ms | 0.54 → 0.90 ms | 0.59 → 0.62 ms |
| Search / jump | unchanged | unchanged | unchanged |

Notes:
- The first frame comes 10–15 ms later (opening waits for the first delta), but already with content;
  from process start to the first visible rows it is ~30 ms faster overall.
- The slight rise in scrolling p95 is measurement noise on the 16-thread machine (0.6–0.9 ms of the 16.7 ms frame).
- **Cold disk:** D: is a 7200 rpm SATA HDD (~200 MB/s). Without cache, indexing is disk-bound
  (sequential read, no head seeking): the 1–5 GiB files ran at 183–187 MiB/s. **Measured, 50 GiB
  JSON (larger than the 32 GiB RAM, so a truly cold read):** 360 s, 142 MiB/s, first delta 4.3 ms,
  0 errors, peak RSS 73 MiB (`examples/index_file.rs`, still with 1 MiB chunks; the speed is limited by the disk,
  not the chunk size).
### 11.1 Fix: `FILE_FLAG_SEQUENTIAL_SCAN` removed

Symptom (user report): in the release exe the same 1 GiB file was indexed in ~5.5 s on every open
— i.e. always from the HDD, never from the cache. Measured (`examples/diskread.rs`,
reading the same range twice): with the flag the second read also came from disk (199 MiB/s),
without the flag from the cache (8012 MiB/s). The flag did not speed up the cold read (alternating,
untouched ranges: 134–197 MiB/s in both cases). Request size (512 KiB–16 MiB) does not matter on HDD either.

The flag had been there since phase 2; earlier fast measurements were fast because the files had entered the
cache with normal priority when generated (written). After the fix, in the app, the same
1 GiB file three times in a row: **5.93 s (cold HDD) → 0.62 s → 0.65 s**.
## 12. Torture tests (structural and content extremes)

Tools: `tests/common/torture.rs` (cases), `tests/torture.rs` (automatic; known bugs marked with
`#[ignore = "ismert hiba ..."]` ("known bug ..."), run with `--include-ignored`), `examples/gen_torture.rs`
(files), `examples/torture_report.rs` (diagnostics), `testdata/torture_ui.ps1` (real app,
measurement mode + screenshot).

**What passed:** none of the cases hung (the process responded in every case, with idle CPU), the
index matches the reference bit for bit on every input — the binary files included. The 500-level deep
`locate` (0.18 ms, 501-element path), the `é` → `\u00e9` search, decoding of surrogate pairs and a lone
surrogate (U+FFFD), the truncated file's error report and NDJSON empty lines are all fine.
While running: appending is OK (the length at open time is kept); Windows refuses truncation and deletion
while the file is mapped.

**Bugs found:**

| # | Case | Symptom | Proposal |
|---|---|---|---|
| F0 ✅ | ws_1_5mib | For a string starting beyond the window, the length subtraction underflowed: **panic** in debug, wrong value in release | fixed (saturating subtraction) |
| F1 ✅ | UTF-8 BOM | Valid JSON, **empty view**, 0 errors | skip the BOM (tokenizer, detection) |
| F2 ✅ | binary / UTF-16 | Empty view, 200,000+ meaningless errors | content sniffing on open, clear message |
| F3 ✅ | invalid scalar / raw control character | The local parser stops, the container's remaining elements **disappear**, "truncated/invalid" indication, while the index shows 0 errors | tolerant window parser: `Invalid` node and continue |
| F4 ✅ | 1 MiB key, 50 MiB string, 1.5 MiB ws | For a key extending beyond the window (640 KiB) the member and the ones after it disappear; a valid value shows "truncated/invalid" | string scanning bounded from the string's own start; `children()` jumps to a checkpoint if the tape cannot be continued |
| F5 ✅ | 64 MiB ws, 50 MiB string | First rows 477 ms, jump 236 ms; `decode_string` scans the remaining 25–50 MB of the string every frame (3 ms/frame, +50 MiB WS) | SIMD whitespace skipping, bounded `decode_string`, checkpoint jump |
| F6 ✅ | 500 levels | 16 px/level indent → above ~60 levels the text runs off, rows look empty | indent cap + depth indicator |
| F7 ✅ | special keys | JSON Path does not escape control characters; `$` key → `$.$` | fix `key_segment` |
| F8 ✅ | Hebrew, Arabic, emoji, Zalgo | Tofu (□) — the default egui fonts have no such glyphs; Zalgo marks bleed into neighbouring rows; no bidi | eframe `system_fonts` feature (system fonts as fallback), per-row clip; bidi: egui limitation |
| F9 ✅ | 400 KiB key | The key fills the row, the value is not visible | key display with a shorter cap |
| F10 ✅ | match 25 MB inside a string | The jump is right, but the row does not show where the match is | context of the match (±60 B) in the search bar |
| F11 ✅ | pread fallback | Not implemented (the plan claimed it). On Windows, mmap blocks other processes from truncating/deleting the file; on Unix, external truncation = SIGBUS | `Source::Pread` (positioned read + small page cache), for network drives / as an option |
## 13. F1–F11 fixes and re-measurement

| # | Solution |
|---|---|
| F1 | The indexer sees a UTF-8 BOM at the start of the file as **whitespace** (positions do not shift, equivalence is independent of chunk boundaries — tested with 1–11-byte chunks); `detect_format` skips it. |
| F2 | `sniff_content`: only the first 8 KiB (UTF-16 BOM, ratio / even-odd distribution of NUL bytes, control characters). For non-text the indexer does not start; an info bar with a "Open anyway" button. |
| F3 | Tolerant window parser: invalid scalar → `Invalid` node and continue; control character / unknown escape in a string accepted; missing comma/colon/key/value, extra comma, mismatched bracket → the same recovery as the builder's, the error is recorded, the parse does not stop. Only end of file and (in NDJSON) end of line remain fatal. |
| F4 | String and key scanning from the string's OWN start up to `STRING_SCAN_CAP` = 16 MiB; a level-0 value gets its own budget. `Doc` jumps to the next ordinal's checkpoint if the tape cannot be continued. `u32` offset safety is provided by the checked conversion of `rel()`. |
| F5 | SIMD whitespace skipping (`scan::skip_whitespace`, byte by byte for short runs), at level 0 the whitespace run length is bounded (→ checkpoint jump); `decode_string` only scans the needed length. |
| F6 | Indentation stops at 24 levels, above that a `»<depth>` indicator. |
| F7 | `key_segment`: control characters escaped (`\n`, `\u0000`), `$` key → `['$']`, only ASCII identifiers use dot notation. |
| F8 | eframe `system_fonts` (on-demand system font fallback, loads only for a missing glyph), per-row clip. Hebrew and Arabic (joined), emoji and Zalgo render correctly. |
| F9 | Key display up to 60 characters, the value is always visible. |
| F10 | The match context (±40 B, match highlighted) in the row below the search bar; the pattern length comes from the variant that actually matched (e.g. the one with `é`). |
| F11 | `Source` with two modes: **mmap** (default, zero-copy) and **pread** (positioned read, 64 × 64 KiB LRU). Navigation runs on a `ByteSource` abstraction (`Bytes` view with absolute offsets); in pread the `Doc` requests a window, and if it runs out before the end of the file, retries with a four-times-larger window (max. 64 MiB). Automatic fallback if mapping fails; `--no-mmap`; "without mmap" UI option (persisted); the status bar shows the mode. |

Tests: 81 (jv-core 61 unit + 2 integration + **12 torture, 0 `#[ignore]`**, jv-app 6). New: pread ≡ mmap
navigation for every torture case and on a 40,000-element document, BOM equivalence with tiny chunks,
tolerant error handling, content sniffing, LRU eviction. Stage 2 equivalence: 5000 cases/proptest, 0 mismatches.

**Re-measurement (`testdata/measure.ps1`, warm cache; phase 4 → now, range of two runs):**

| | tiny | JSON 1 GiB | NDJSON 1 GiB | JSON 5 GiB |
|---|---|---|---|---|
| Process start → first frame | 122 → 117–119 ms | 123 → 123 ms | 119 → 121–128 ms | 125 → 133–145 ms |
| Open → first rows | 3 → 3 ms | 11 → 11–15 ms | 9 → 9–10 ms | 10 → 12–13 ms |
| Full index | — | 0.59 → 0.61–0.63 s | 0.48 → 0.51–0.52 s | 2.56 → 2.60–2.62 s |
| Scrolling p95 (CPU/frame) | 0.22 → 0.28 ms | 0.76 → 0.74 ms | 0.90 → 0.69 ms | 0.62 → 0.83 ms |
| WS after index | 82.9 → **84.2 MiB** | 93.0 → 93.0 MiB | 92.9 → 93.6 MiB | 96.8 → 97.7 MiB |
| WS peak | 92.4 → 93.4 MiB | 128.3 → **120.1 MiB** | 127.7 → **118.4 MiB** | 133.7 → **125.9 MiB** |

- **F8 (`system_fonts`):** startup and baseline RAM did not change materially (first frame ±10 ms, at the edge of
  the variance; baseline WS +1.3 MiB). Fonts load on demand — only when a character has no
  glyph (on the special-keys file: first rows 3 ms, WS 96 MiB). The binary 7.19 → 7.79 MiB.
- The ±5% on the index is measurement noise: per `cargo bench` the pipeline is 1.66–1.67 GiB/s (phase 4: 1.66–1.69).
- **Navigation microbench:** 50 children 110 → 126–130 µs, `locate` 0.58 → 0.70 ms, small object
  0.44 → 0.50–0.65 µs (+15–45%) — the price of the tolerant state machine and the view abstraction. Not visible
  in the UI (scrolling p95 < 1 ms of the 16.7 ms frame).
- **pread mode** (`--no-mmap`): 1 GiB / 5 GiB — first rows 13 / 15 ms, scrolling p95 1.21 / 1.09 ms,
  jump 0.9 / 1.2 ms, memory identical to mmap.
- **Torture in the UI:** ws_64mib first rows 477 → **63 ms**, jump 236 → **7.3 ms**; longkey_bigstr scrolling
  p95 2.98 → **0.24 ms**, WS peak 161 → **126 MiB**; JSON with BOM is displayed; binary / UTF-16 / exe →
  info bar. Remaining: the WS peak of ws_64mib is 233 MiB — these are the mmap'd,
  shared (reclaimable) pages of the 64 MiB whitespace runs, touched when skipping the whitespace between a key and its value; the
  private memory stays ~100 MiB.
## 14. F5: reload and external change watching

**Principle:** no automatic reindexing (we do not read in a half-written save on our own, an active
log does not spin the CPU). On a change only an indicator appears; rereading is the user's decision
(F5, the toolbar's "Reload", or the bar's button).

**Change watching (`jv-app/src/watch.rs`):**
- Fingerprint: `metadata()` → size + `modified()`. Taken **before** opening, so a write happening
  in between can at most cause a spurious indicator, never a missed one. Known limitation: a same-size rewrite
  within the timestamp resolution (NTFS 100 ns, FAT 2 s) is not visible.
- `FileWatch`: a sleeping thread named `jv-watch`. When focused, one `metadata()` every 1.5 s, and it wakes the UI
  **only on change** (`request_repaint`). Without focus it sleeps on the condvar. On gaining
  focus it checks immediately. `metadata()` runs without the lock (even a slow network drive does not hold up the UI).
  The first version checked from the frame loop and repainted every 1.5 s for that:
  this cost ~140 ms CPU over 20 s while focused and idle. With the thread it is **0 ms**.
- Generation counter: after a reopen, a result concerning the old file does not leak through.
- Indicators: *changed* (with +/− size difference), *deleted / renamed* (the view shows the content as
  of opening — with an open handle / mmap the data stays readable), *unreachable*.
  "Hide" silences that kind until the next open (with an active log it would come back otherwise).

**Lifecycle (`App::open_with`):** drop the search handle (cancel) → `doc = None` (the `IndexHandle`'s
Drop cancels; the `Source`'s Drop unmaps / closes the handle) → **only then** the new `Source::open`. The
mmap / pread choice comes from the user setting (`--no-mmap` and "without mmap" are kept). Open
error (locking: Windows 32/33, `NotFound`, `PermissionDenied`) → understandable message + "Retry (F5)";
the saved view is kept in this case too, and the next successful attempt restores it.

> **Windows pitfall (mmap mode):** while the file is mapped, other programs cannot **truncate** it
> (`ERROR_USER_MAPPED_FILE`, os error 1224): editors that save by rewriting get an error, appending
> works. Test: `dropping_the_doc_releases_the_mapping`. For a live, rewritten file, pread mode is the right one.

**View restore (`jv-app/src/restore.rs`):**
- **Semantic path**: for an object member, key + the old ordinal as a hint (for a duplicated key the hint
  decides), for an array element/NDJSON line, the index. So a key inserted at the front does not shift the view.
- Save: max. **300 expanded branches** in pre-order (`RowModel::expanded_paths`, the prefix is always
  ancestor-closed), the selected row and the row at the top of the screen (+ sub-row pixel offset). Cost:
  ~1 child query per branch, memoized.
- Key lookup: first within ±32 of the old position, then from the start over at most 4096 children.
  In larger objects, a key that moved far away is not searched further; in that case it stops at the parent.
- **Progressive:** during indexing, the "not yet indexed" part does not mean "deleted". A node's
  child list is final if it is a closed Big container, or a Small one whose `start + T` range is already
  indexed. It waits for the pending element (parent before child), retries every 150 ms, with an 8 ms
  time budget per step. For whatever is gone for good, it stops at the **nearest existing parent** (selected, scrolled to the middle).
- The top of the screen is anchored to the saved row (branches expanding above it do not shift it). After the user's
  first scroll / click / jump, restoring stops: we do not yank the view around.
- Search: old offsets are meaningless in the new content → matches are cleared, the query stays,
  the bar indicates they are stale ("Search again" / Enter). It does not search again automatically (on 50 GiB this would
  compete with the indexer for the disk for minutes).

**Tests (jv-app 6 → 15):** modification detection (size, mtime only, rename, delete, recreate);
background thread: 0 checks without focus, 0 wakeups without change, exactly 1 on change, generation
isolation, immediate shutdown; pread F5 after an external **rewrite** (key inserted at the front → every ordinal shifts:
branches, selection and top of screen are restored) and after an external **append** (NDJSON, +500 lines, position
kept); deleted target → nearest parent; staying pending on a 25 MiB file still being
indexed; the 300 limit and restore stopping on scroll; dropping the `Source` releases the mapping.

**Measurement (release, Windows, 2,000-line NDJSON, pread mode):** F5 reload 11 ms (open → first rows
11 ms). CPU while idle over 20 s: in the background **0 ms**, focused **0 ms**. After an external append the bar
appears within ≤ 1.5 s, and immediately on the focus change when returning from the background.


## 15. E1: editing — EditMap, sidecar, edit mode

Plan and background: `docs/EDITING-PLAN.md` (E0), `docs/EDITING-RESEARCH.md`. In E1 the .json is
**not touched**: every modification goes into the `<file>.jvedit` sidecar, and the logical view is assembled on top
of the physical file.

**Layers (`jv-core/src/edit/`):**

| Module | Content |
|---|---|
| `pieces.rs` | `PieceTable`: Orig/Add pieces, prefix sum of logical starts, `Anchor` (`Orig(o)`, `Add(o)`, `End`) ↔ logical translation with binary search; `logical_floor_orig` for a removed byte (monotone). Adjacent pieces are merged: a full undo returns to the identity byte for byte. |
| `patch.rs` | `StructPatch`: child-count deltas (`ChildDelta`, inclusive/non-inclusive rule), extra checkpoints, overlay containers; `resolve()` resolves them to current coordinates after every change. |
| `map.rs` | `EditMap` + `Txn`: a transaction stores the splice AND the structural facts too (rebinding deltas with removed anchors, removed checkpoints, overlays), so redo and sidecar replay recompute nothing. |
| `view.rs` | `IndexView` (container, checkpoint and `big_at` queries in logical coordinates, `BigLookup` for the parser) and `EditedSource` (logical `ByteSource`). Without edits both call the base. |
| `validate.rs` | Strict RFC 8259 validator (iterative, does not touch the tolerant window parser), key encoding, NDJSON line break → space. |
| `ops.rs` | Productions: `Replace`, `Rename`, `Insert`, `Delete` (JSON member / array element / NDJSON line); keeps the draft byte for byte (numbers, strings), copies indentation and the style after `:` from the neighbour. |
| `sidecar.rs` | `.jvedit`: two-slot 4 KiB header (fingerprint), CRC'd records (`Add`, `Txn`, `Undo`, `Redo`), replay up to the first bad record. |
| `guard.rs` | `BaseGuard`: lock while there are pending modifications. |
| `reader.rs` | `PieceReader: Read` (search, export, pipe), `export` (`.tmp` → fsync → rename). |

**Navigation switchover.** `nav::Doc` sees the index through an `IndexView` (`Doc::with_index`);
`Doc::new` is the old behaviour (`IndexView::plain`). The `Skeleton` and the physical `Source` (mmap / pread
page cache) stay in original coordinates; editing does not invalidate them. `NodeRef::Big(u32)` encodes an overlay with the
top bit (`ContainerId`), because the base Vec grows during indexing.

**Checkpoints after editing (the essential part):**
- A live original checkpoint's logical ordinal is `ordinal + D(pos)`, where `D(p)` is the sum of the container's
  deltas whose position is `< p` (insertion) or `≤ p` (deletion).
- The key of removed (dead) checkpoints is `ordinal + D_strict(floor)`: deltas at their position are not
  counted. Without this, two deletes at the same spot moved the dead key below the previous live one, and the binary search
  returned the wrong checkpoint (found by the proptest; regression test:
  `two_deletes_at_the_same_point_keep_checkpoint_order`).
- On edit, an extra checkpoint is placed on the edited / inserted child and on the next sibling, so the
  C rule also holds in the modified neighbourhood. If every earlier checkpoint is dead, the parse starts after the opening
  bracket (E0 test).
- Promotion: if a small ancestor's logical span becomes ≥ T, or the inserted value itself is a ≥ T container,
  `index_slice` runs over the region's logical bytes, and the result becomes an overlay container with anchors.

**Sidecar and lock:**
- The sidecar is created at the first valid commit. Every commit / undo / redo is an immediate `write` (survives a process
  crash); **Ctrl+S** does `FlushFileBuffers` (against power loss).
- When the pending modifications run out (everything undone, or "Discard sidecar"), the sidecar is deleted,
  and the lock is released **immediately**. A redo after that opens a new sidecar.
- On open we look only with metadata (`Fingerprint::quick`, ~0.2 ms). The CRC of the 64 content samples is only
  read if there is a sidecar.
  - With a mismatching fingerprint the sidecar is **not applied**. Red bar: "Set sidecar aside (.bak)" /
    "Open without it"; until then editing is disabled.
  - Damaged tail: truncated at the last intact record.
- `BaseGuard`: **read access only**, `FILE_SHARE_READ | FILE_SHARE_DELETE`. A foreign writer cannot open it
  (32); a foreign reader can.
  - The first version also requested write access. The UI trial showed that next to a writer handle, even readers
    requesting read-only sharing fail (.NET `File.ReadAllText`). Test: `foreign_writer_is_blocked_while_readers_work`.
  - If the lock cannot be acquired (someone else already holds it for writing), the sidecar still works, with a yellow warning.

**UI (`jv-app/src/editing.rs`, `edit_ui.rs`):**
- **Reader mode by default.** Enter expands/collapses, Delete/Insert do nothing, no sidecar, no lock.
  The "✏ Edit" button / **Ctrl+E** switches. If a valid sidecar exists on open, it automatically
  enters edit mode (the status bar indicates it).
- In edit mode: Enter / F2 / double-click (on a scalar) → draft window (key + value, live validation with line:column
  error, Ctrl+Enter saves); Insert = new element after; Shift+Insert = new element at the start of the container;
  Delete = delete; Ctrl+Z / Ctrl+Y (Ctrl+Shift+Z); the operations are in the right-click menu too.
- Orange bar while modifications exist only in the sidecar: "● N uncommitted modifications (Sidecar) — The .json on disk is still unchanged. [Commit to .json] [Export…] [Discard sidecar…]".
  - Commit is disabled in E1, with a tooltip: without a full copy there is nothing for it to do yet.
  - Discarding asks for confirmation, then reopens with view restore.
- Export on a background thread (`catch_unwind`, progress, cancellable); it does not allow exporting onto the original file.
- CLI: `jsonviewer FILE --export OUT|-` (`-` = stdout; works from the GUI-subsystem release exe too,
  verified in a PowerShell pipeline and with `cmd` redirection).
- After an edit the offset-dependent `refs` cache is dropped, `RowModel::splice_children` adjusts the
  expanded branches, and search matches are marked stale.

**Editability:**
- Only fully indexed values can be edited.
- Inserting into an open large parent is allowed: the delta is relative.
- In NDJSON, appending at the end of the file is only possible with a complete index.
- The single root value of a JSON document can be rewritten but not deleted, and no new value can be inserted next to the root.

**Tests (91 → 112):**
- Main oracle proptest: random edit sequences on JSON (compact / pretty) and NDJSON, in mmap and pread
  mode, with small T/C (large containers, checkpoints, promotion too). It checks:
  - the full tree and the `locate` of every value byte ≡ a fresh index of the materialized bytes;
  - the materialized bytes are valid JSON;
  - every undo step yields the previous state byte for byte, and the identity at the end;
  - redo and sidecar replay yield the same.

  Also run with 4,000 cases, no mismatches.
- Further tests:
  - `PieceTable` ⇔ naive model;
  - validator ⇔ `serde_json` (the RFC allows an out-of-range number, serde does not — not an oracle there);
  - sidecar truncated / corrupted at every byte position;
  - fingerprint on a same-size rewrite;
  - lock sharing matrix.
- App level: lifecycle in mmap and pread mode (reader mode: no lock; first commit: sidecar + lock; full undo:
  delete + immediate release; redo + reopen: replay; discard). Also: conflict + set aside,
  NDJSON line adjustment + export + search in the logical content.

**Measurement (release, Windows 11):**

| `benches/editmap.rs` (64 MiB JSON, evenly scattered value replacements) | identity | 1,001 pieces | 10,001 pieces |
|---|---|---|---|
| one `anchor()` / `logical()` translation | — | 8.7 / 8.5 ns | 14.7 / 11.2 ns |
| `children(large array, 50)` — core of one scroll frame, mmap | 82 µs | 122 µs | 131 µs |
| same, pread (noisy) | 303 µs | 232 µs | 355 µs |
| 704 KiB window across a piece boundary, mmap / pread | 5.6 ns (zero-copy) / 15 µs | — | 20 µs / 135 µs |
| validating a 16 MiB draft | 17 ms (939 MiB/s) | | |

- The criterion (scrolling overhead < 1 ms at 10,000 pieces) holds: the worst overhead is ~50 µs.
- According to `measure.ps1` (warm cache, two runs) E1 is within the noise:
  - **E1** in the "open → first rows" metric: 6–7 / 18–21 / 14–17 / 18–19 ms (tiny / JSON 1 GiB /
    NDJSON 1 GiB / JSON 5 GiB);
  - the **`e816abf`** (F5) build in the same session: 7 / 19 / 15 / 19 ms;
  - scrolling p95: 0.17–0.21 / 0.71–0.80 / 0.71–0.77 / 0.74–0.80 ms;
  - index time and WS (85–100 MiB after index, ~122–128 MiB peak) did not change.
- The +4–7 ms in "open → first rows" compared to §13 came from the F5 commit. The cause (measured with timestamped
  tracing): the toolbar's "🔄" (and later E1's "✏") emoji loaded a system
  emoji font on the **first frame** (`system_fonts`, missing glyph), costing 3–6 ms; opening itself (Source, format
  detection, sidecar lookup, first index delta) is unchanged. Fix: toolbar labels without emoji.
  After that (two runs): **3–4 / 15 / 10–11 / 12–14 ms** — back at the §13 level.

**Deviations from the E0 plan:**
- A draft over 1 MiB is not validated by a worker; validation runs synchronously on save (16 MiB = 17 ms).
- At most a 256 KiB value is loaded into the editor. The egui text field re-wraps on every keystroke;
  with a larger value this would be noticeably slow. Above that, only replace or delete.
- Renaming the key and replacing the value from one window are two transactions (two undo steps).
- Lookup in overlay checkpoints is linear (≤ span / C elements per container).

**Known limitations (for E2):**
- Commit does not exist yet; modifying the .json requires export. *(Solved in E2: section 16.)*
- The add buffer lives in memory (≤ 16 MiB per draft).
- Undo history stays in the sidecar until it is discarded / undone. No compaction yet.
- On Unix the lock could only be advisory; there, jv-watch's change indicator and the sidecar fingerprint protect.


## 16. E2: in-place write to the .json (classes A and D) with an undo log

Code: `jv-core/src/edit/inplace.rs` (plan, log, write, rollback, commit), `map.rs::materialize`,
`sidecar.rs` (format 2), `jv-app/src/editing.rs::commit_in_place`. The "Commit to .json" button
and **Ctrl+S** (in edit mode, with a complete index) start the same thing.

**What is written in place (classification per dirty section).** Section = the maximal non-identity run
between two consecutive original pieces: original gap `[a, b)` → logical content `L`.

| Case | Condition | Physical write |
|---|---|---|
| A / D-replace / D-delete | `len(L) ≤ b − a` | `L` at the start of the gap, the rest `0x20`. If after the gap the line holds only a comma and whitespace up to the LF, the comma moves behind `L` and the padding goes before the LF (`"x",␠␠␠\n`). A bracket never moves. |
| End of file (D-append, deleting the last NDJSON line, replace at end of file) | `b` = end of file | `L` at `a`, `set_len(a + len(L))` |
| Stays in the sidecar | grew in the middle | — (E3: whitespace borrowing / tail shift); the report says with a JSON Path what remained and why |

NDJSON delete in the middle: the record **and its LF** become spaces (no empty line), the spaces stick to the start of the
next line; a later delete also takes the leading whitespace of the line (otherwise a spaces-only line
could remain). The neighbouring line together with the padding is at most 16 MiB. The pre-images of one commit
total at most 64 MiB; whatever does not fit goes with the next commit.

**Commit steps and crash protection:**
1. Plan; the pre-image of the affected 4 KiB-aligned blocks and the post-image CRC go **into the sidecar as an `Intent`
   record**, `FlushFileBuffers`. Only then do we touch the .json.
2. Detaching the mapping: the `Mmap` is dropped on a `jv-unmap` thread (for a shrinking file size we
   wait for it — Windows does not truncate a mapped file, 1224). During our own write there is no live mmap slice.
3. **Write access without a gap:** the `BaseGuard` (read access only, no write sharing) would lock
   us out too, so we release it and **immediately** open an RW handle with `FILE_SHARE_READ | FILE_SHARE_DELETE`
   sharing. If a foreign writer opened the file in the gap, this fails with 32; if someone wrote in the gap,
   the length and pre-image check fails. In both cases we **do not write**, the intent is removed from the log,
   the lock and the mapping are restored (test: `foreign_writer_blocks_commit_without_writing`).
4. Write, length adjustment, `FlushFileBuffers`; new fingerprint.
5. **Commit point:** atomic replacement of the sidecar (`.tmp` → flush → rename) with a snapshot of the remaining pending
   state (`Snapshot` record, with the new base-file fingerprint) — or, if no pending
   modification remains, deleting the sidecar (the lock is then released for good).
6. New mapping on the UI thread (the mode — mmap / pread — is kept), the lock back (if anything is pending).
7. The change watcher is detached for the duration of the commit, then keeps watching with the new fingerprint: our own
   write is not an "external change" (test: `commit_writes_in_place_and_releases_the_lock`).

If the process dies between steps 4 and 5, the sidecar contains the old transactions and the intent.
The next open writes back the pre-images **before the `Source` (and the mapping)** (idempotent),
cuts off the intent, and — if the content (size, identifier, samples) is the old one — updates the header mtime.
The .json is the old one, the modifications are in the sidecar: no data is lost (test: `crash_during_write_is_rolled_back_on_open`,
"crashing" after half a block of writing at blocks 0, 1, 2).

**The logical view after commit (without reindexing).** The written region melts back into an original piece (together with the
padding: the logical view is byte for byte the disk), but the old Skeleton still describes the old content:
- `StructPatch.epochs` (still `stale` in E2): per commit, the overwritten original ranges — the
  Skeleton containers / checkpoints there are invalid (the `IndexView` treats them as dead); since E3 an
  epoch also contains class B region relocations (section 17);
- the facts of the written sections go into the `committed_*` vectors, their overlays into `frozen` (they live only
  for the session); `D_total` affects the Skeleton's checkpoints, `D_pending` affects the pending extras / overlays.
  On transfer the bases are normalized so that the logical ordinals do not change;
- the container identifier is the base container's **start offset** (`ContainerId::Base(u64)`, sidecar format
  2): pending facts point to the same container even after a reopen (fresh index).
  A frozen overlay's fact key is also its start offset — on reopen the native large container will be there;
- a further edit inside a frozen overlay reindexes the container (it becomes a pending overlay,
  in the sidecar too); otherwise on reopen a logically large container would appear small.

**UI:** in the orange bar, "Commit to .json" is active (the tooltip gives the reason when it is not possible: indexing,
export, conflict). On success the status bar shows: "Saved in place: N sections, X B (Y ms, 0 GB copied)"; whatever
stayed in the sidecar is listed in the bar's second line with JSON Path and reason. After a full commit
the sidecar is deleted and the lock released. Steps before the commit can no longer be undone individually (the
log is compacted into a snapshot); "Discard sidecar" discards the remaining pending modifications and does not
touch what was already written.

**Tests (E2):**
- Main oracle proptest extended: random edits **with random commits in between**, JSON
  (compact / pretty) and NDJSON, mmap and pread. After every commit:
  - the value of the logical content did not change;
  - the disk is valid JSON / NDJSON, and on a full commit byte-for-byte the logical view;
  - in-session navigation (old Skeleton + committed facts) ≡ fresh index;
  - reopened (fresh index + the sidecar's snapshot) the same.
- Targeted tests: moving the comma before the LF; NDJSON delete in the middle / of the last line with truncation /
  append at end of file; a longer value stays in the sidecar, the rest is written; crash during write →
  rollback; foreign writer → we do not write; regressions (two deletes at the same spot, dead overlay checkpoint,
  pending edit after reopen).
- App: in-place write in mmap and pread mode, file length unchanged, lock released, no external-change
  indicator, mode kept, editable again; growth reported with JSON Path, on reopen it comes
  from the sidecar.

**Measurement (release, Windows 11, warm cache):**
- In-place save on a 1 GiB JSON (pread mode, one shortened value, per the UI status bar):
  **8.3–10.8 ms**, file length unchanged, 0 bytes copied. This includes the log flush, the
  write, `FlushFileBuffers`, the new fingerprint and deleting the sidecar. The manual UI trial (1 GiB
  copy) saw the sidecar disappear within ~2 ms after `Ctrl+S`.
  - Measurement trap: the pages of a freshly copied file are still dirty in the cache; in that case the commit's
    `FlushFileBuffers` writes out the whole copy (seconds). This is not typical in real use.
- `benches/editmap.rs`, `children(…, 50)` on mmap: 85 / 142 / 146 µs (identity / 1,001 / 10,001 pieces).
  E1's values were 82 / 122 / 131 µs; the overhead comes from the persistent container identifier and the overwritten-range
  check. The 1 ms criterion is still met with a wide margin.
- `measure.ps1` (two runs): first rows 3–4 / 13–14 / 10–11 / 12–15 ms, scrolling p95 0.14–0.80 ms, WS at the
  §13–15 level. Without editing, E2 does not slow anything down.

**Known limitations / not included (for E3 and later):**
- Classes B and C (a value that grew in the middle of the file): stayed in the sidecar in E2 — since E3 see
  section 17.
- The optional NDJSON "delete + new version at the end of the file" mode is not implemented (it changes order;
  it would only make sense as an explicit per-file opt-in).
- After a commit, the remaining pending modifications can no longer be undone individually (snapshot).
- The in-memory Skeleton's line-number table (`line_table`) may be off by a line or two in error line numbers
  after an in-place write (NDJSON delete that blanks an LF), until the next reopen.
- With NDJSON deletes, the spaces sticking to the start of the next line may be unusual for tools that filter lines strictly
  (`^{` regex); JSON parsers (Python, Node, serde) accept them.

## 17. E3: grown values into the .json — whitespace borrowing (B), reflink and tail shift (C)

Code: `jv-core/src/edit/inplace.rs` (`steal`, B in the commit), `patch.rs` (`Epoch`, `Reloc`),
`map.rs::materialize` (relocation), `shift.rs` (tail shift, log, drive estimate), `reflink.rs`
(probe, splice, installation, recovery), `sidecar.rs` (`Shift`, `Step`, `Replace` records),
`jv-app/src/finalize.rs` (confirmation and progress window, background thread), `app.rs::finalize`.

**What happens on the "Commit to .json" button:**
1. E2 + class B in place (**Ctrl+S** performs only this one step and never starts a tail shift).
2. If a grown section remains: **reflink probe** in the file's directory (two temporary files, one
   cluster of `FSCTL_DUPLICATE_EXTENTS_TO_FILE`, verified byte for byte — we do not look at the file system name).
   Success → reflink splice, without asking (no large write).
3. Otherwise the **confirmation window**; tail shift only after "Start".

### 17.1 Class B: whitespace borrowing in place

If a section grew by `need = len(L) − (b − a)` bytes, we steal from the whitespace behind it:
- condition: `need ≤ 64 KiB`, the region `[a, r1) ≤ 4 MiB`, and it does not reach into the next section;
- stealing order (class): earlier padding (≥ 2 spaces) → trailing space at line end → `\r` from CRLF → space after
  `:` → indentation. **Never an LF or a byte inside a token**; between two value tokens 1 byte always remains;
  within a run we steal from its end (in front of the next token);
- **only from the section's own container or one of its ancestors** (relative bracket depth = the minimum so far).
  Stealing from inside a sibling container would shrink it, and in a fresh index it could become "small" — the
  pending facts (sidecar) keyed to it would be orphaned on reopen (proptest regression).

The region is written in one block, with the same E2 protocol (pre-images in an `Intent` record, flush,
write, commit point). The file length does not change.

**Relocation within the session.** The old Skeleton points at the shifted bytes in the region. Every
commit adds an `Epoch { stale, relocs }` epoch to the `StructPatch`; `Reloc { a, b, r1, stolen }`:
in `[b, r1)`, `fwd(o) = o + Δ − |{s ∈ stolen : s < o}|`, a stolen byte → has no counterpart.
`skel_fwd` / `skel_fwd_floor` / `skel_inv` translate across epochs between Skeleton coordinates and today's
physical offset. A base container's key is its **current** physical start (`skel_fwd_floor`);
`materialize` rekeys the old `Base`-keyed facts through the relocation — but not those of the overlays freezing now
(they are already in the new coordinates; regression).

### 17.2 Class C, fast path: reflink splice (Windows: ReFS / Dev Drive)

A new file in the same directory (`.jvnew`): the unchanged, cluster-aligned sections are **clones**
(metadata), and a cluster-aligned **bridge** around the sections is written physically; at the end of the bridge (after the section's
`L`, at a token boundary) enough spaces are added for the next clone's target to fall on a cluster boundary too
(< 1 cluster per bridge; ≤ 4,095 B with 4 KiB clusters). The tail's last, partial cluster is
copied physically. Then: `.jvnew` flush → **commit point: `Replace(new length)` record into the sidecar +
flush** → atomic rename over the old one → deleting the sidecar → reopen (the view is kept).

Crash: before the commit point the original is untouched, and a leftover `.jvnew` is deleted on the next open;
after it, opening **rolls forward** (rename + sidecar deletion).

Limitations: Windows only. The proptests run with a simulated cloner that checks cluster alignment;
real block cloning is verified by live tests on a ReFS Dev Drive and a UI trial (18.1). The rename puts a new file in the old one's place:
the original's custom ACL, alternate data streams and hard links are not inherited. Linux (XFS / Btrfs
`FICLONERANGE`) and macOS: the probe is `None`, the tail shift runs there.

### 17.3 Class C, last resort: tail shift after confirmation

**Plan (`ShiftPlan`).** `p` = the first dirty original offset, `N` = the old length, `Δ` = growth. The
`[p, N)` tail is written to its final place back to front, in 64 MiB blocks (the target is always behind the
source, the source still untouched). Without mmap, with an exclusive open (no sharing).

**Log and crash protection.** Before starting, the plan (with the piece list) goes into the sidecar as a `Shift` record.
Before every block, a `Step { t0, t1, slot }` record + flush. If `Δ < block`, a block's source overlaps
its target (during the write we would overwrite what still needs to be read): in that case the block is first written **into the ring log**
(`.jvshift`, two slots, CRC'd header) with a flush, and only then to its place — hence the write traffic is
**≈ 2 × (N − p)**. With `Δ ≥ block` there is no overlap, no log, and an interrupted step can be rewritten from its source
(≈ 1 × (N − p)). After an interruption, opening does **not** open the file (it is internally
inconsistent) but offers to continue; the CLI export refuses it too. On success the sidecar and the log
are deleted and the file is **reindexed** (deviation from the plan: instead of relocating the Skeleton — the whole tail
moved, a fresh index is simpler and ~0.6 s on 1 GiB).

**Confirmation window** (nothing happens until you choose):

| Row | Content |
|---|---|
| Tail to shift (N − p) | size and what % of the file it is |
| File size | old → new (+Δ) |
| Extra disk space | ≤ Δ + 2 × 64 MiB log (deleted at the end), free space; **no full file copy** |
| Write traffic | `≈ 2 × (N − p) = X (data + log)` if `Δ < block` — with a separate explanation of why it is double; otherwise `≈ 1 × (N − p)` |
| Read, estimated time | drive type (`IOCTL_STORAGE_QUERY_PROPERTY`: NVMe / SSD / HDD) × conservative MB/s, range: 40–100 % |

Warnings: power cut / battery (resumable from the log), the file is exclusively locked and meanwhile
invalid JSON, close protection. Buttons: **[Start] [Keep in sidecar] [Save to new file…]**
(the latter is the export: the full logical content into a new file, the original untouched). "Start" is disabled
if the free space is less than needed.

**Run:** the document (mapping, lock, sidecar writer, index) lets go; a `jv-shift` background thread
(`catch_unwind`; if one of our own threads that is just shutting down — `jv-unmap`, search — still holds the file, the
exclusive open waits up to 5 s with `retry_busy`; nothing is written before that). Modal
progress window: %, MB/s, remaining time, done / total. **Close protection:** closing the window
(`close_requested`) is cancelled (`CancelClose`), replaced by "I'll wait / Close anyway" — with the latter, the
next open resumes. On completion, reopen while keeping the view (expanded branches, selection, position);
the change watcher does not flag our own write.

### 17.4 Navigation fallback

A commit's padding can leave a long whitespace run between two siblings; by the C rule there
must be a checkpoint there. If such an old checkpoint got lost when a reindexed (overlay) container froze,
sibling traversal used to stop. Now `Doc::skip_gap` linearly steps over the
whitespace (and one comma) to the next value: slower, but correct; the fresh index of the next reopen
puts a checkpoint there again (proptest regression).

### 17.5 Tests (E3)

- **Oracle proptests:** the main E2 proptest (random edits with random commits in between,
  JSON compact / pretty, NDJSON, mmap / pread) now also exercises class B (relocation within the session
  and after reopen); tail shift on JSON and NDJSON, block ∈ {3, 7, 64, 4096} B (with / without
  log), with a **random "crash"** in the middle of a step (half a block written) and resumption — the disk is
  byte for byte the logical document, the fresh index yields the same tree; reflink splice with a simulated clone,
  cluster ∈ {1, 4, 16, 64, 4096}, with / without E2 before it, **with a crash after the commit point** and
  roll-forward. Also run with 3000 cases (`PROPTEST_CASES=3000`).
- **Targeted:** a longer e-mail in place in a pretty file (length unchanged, correct after reopen too);
  crash while writing the B region → rollback; log only when `Δ < block`; resuming an interrupted logged
  step from the ring; reflink: almost everything cloned, only the bridges are written.
- **App:** class B in a pretty file (no sidecar, length unchanged); in a minified file the growth is
  reported with JSON Path; the numbers of the offer (`N − p`, `≈ 2 × (N − p)`, extra space, estimate);
  crash → opening asks to resume, export refuses → completion on a background thread → reopen;
  an uninterrupted background run.

### 17.6 Measurement (release, Windows 11)

- **Tail shift, UI trial** (1 GiB NDJSON copy on volume D: — Seagate HDD, detection
  correctly "HDD"; minified, no whitespace to steal; one record +395 B): the window showed a 1024 MiB
  tail, `≈ 2 × (N − p) = 2,0 GiB` of writing and a 21–54 s estimate. The real run took about 8–9 s
  (from the screenshot timings; the freshly copied file was in the page cache, hence faster than the
  estimate). The file +395 B, 5,060,024 lines, the sampled lines are valid JSON, sidecar and
  log deleted, the view (selection) restored. During the run, close protection brought up the "I'll wait / Close anyway" question; the "Keep in sidecar" branch left the .json untouched.
- **`measure.ps1`** (two runs, no editing): first rows 3–4 / 13 / 10–11 / 12 ms, scrolling
  p95 0.14–0.74 ms, index 537–541 / 442–453 / 2,282–2,319 ms, WS peak 121–127 MiB — at the E2 level.
- **`benches/editmap.rs`**, `children(…, 50)` on mmap: 89 / 191 / 199 µs (1 / 1,001 / 10,001 pieces).
  On the same day HEAD (E2) in a separate worktree measured 91 / 208 / 164 µs: the E2 section's
  85 / 142 / 146 µs cannot be reproduced today; the difference is machine state / noise, not E3's code. The 1 ms
  criterion is met with a wide margin.
- Proptests **with 3000 cases** (`PROPTEST_CASES=3000`, 35 edit tests, ~9 minutes): green. Earlier
  3000-case rounds found four bugs, all fixed, seeds in `proptest-regressions`:
  wrong relocation of the facts of a freezing overlay; whitespace stolen from a sibling container (orphaned
  facts on reopen); a lost C-rule checkpoint after padding (`skip_gap`); and a race:
  the background `jv-unmap` still held the file when the tail shift opened it exclusively —
  `retry_busy` (on a sharing error max. 5 s wait, only before a write operation).

### 17.7 Known limitations

- Reflink only on Windows (verified live on ReFS / Dev Drive: 18.1).
- The tail shift cannot be stopped "gracefully" while running — only by closing, in which case the next
  open resumes it. The file is exclusively locked meanwhile.
- The estimate is a rough model (drive type × conservative MB/s); with a warm page cache the real time can be
  much shorter.
- Class B steals at most 64 KiB in a ≤ 4 MiB region, only from its own container / an ancestor.
- There is no separate key for the full commit: on the development machine Ctrl+Shift+S was swallowed by a system-wide
  hotkey (the keypress never reached the window), so the button is the only way.

## 18. E3.2: reflink live (ReFS Dev Drive) and single-file portable builds

### 18.1 Reflink on a real ReFS Dev Drive (E:, 100 GB)

**Volume:** ReFS, `DevDrive` label, **4 KiB cluster** (`Get-Volume … AllocationUnitSize`). The
capability probe (`reflink::probe`) returns `Some(4096)` here — a real `FSCTL_DUPLICATE_EXTENTS_TO_FILE`.

**Live tests** (`JV_REFLINK_DIR=<a directory on a ReFS / Dev Drive volume>`; skipped when unset,
compiled only on Windows):
- `live_reflink_with_real_block_clone`: the reflink oracle (random edits, with / without E2
  before, crash after the commit point, mmap / pread) **with real block cloning**, 64 cases; run 7
  times, all green;
- `live_reflink_large_file_clones_almost_everything`: ~3.6 MB JSON, **with a length that is not a cluster
  multiple** (partial-cluster tail), mmap and pread: the clone is almost the whole file, the physical write is
  ≤ 4 clusters, after installation and reopen the content matches by value.

**UI trial on 1 GiB files** (release exe, with the "Commit to .json" button):

| File | Mode | Edit | Result |
|---|---|---|---|
| minified NDJSON, 1,073,741,880 B | pread | record 1 +~420 B | reflink, **without the confirmation window**; the file +4,096 B (the bridge-end padding up to the cluster boundary); 5,060,024 lines, the sample lines are valid |
| minified JSON array, 1,073,741,881 B | **mmap** | `[1]` +~430 B | reflink without asking; 5,060,024 elements, reindexing error-free, head / tail fine, the view (selection) restored |
| same, second round | mmap | `[2]` +~450 B | **"Reflink: 273 ms · 8.1 KiB written · 1.0 GiB cloned"** (splice + flush + commit point + rename + reopen combined) |

**Free space** (`Get-Volume E`, before → after): net −120 KiB / +61 KiB / +12 KiB — **no
double copy**. Observation: right after the replacement the free space is temporarily ~1 GiB lower,
and recovers within 6–20 s; the same is visible after a plain file deletion too (after deleting the 1 GiB test file
it returned to the initial 105,316,155,392 B after ~20 s). Inference: ReFS credits back freed
clusters (here: those belonging only to the old file) with a delay; the replacement does not occupy
space permanently.

Quirks found and fixed:
- the progress indicator of the reindexing after reopen (~8 s on a cold cache) covered the "Saved with reflink …" message → the message is now visible during indexing too (in place of the element count), and the numbers
  moved to the front ("Reflink: 273 ms · 8.1 KiB written · …");
- no ReFS-specific bug (alignment, `SetEndOfFile` ordering, Dev Drive filter) **showed up**: the
  `.jvnew` length is set before the clones (`set_len`), every clone target is cluster-aligned, the
  partial-cluster tail is copied physically.

### 18.2 Single-file, install-free builds

**Windows (done, measured).** `.cargo/config.toml`: `+crt-static` (x86_64 and aarch64 MSVC). According to
`tools/pe_imports.py` (dependency-free PE import reader, also run by CI):
- before: 29 DLLs, including `VCRUNTIME140.dll` and 6 `api-ms-win-crt-*` (UCRT);
- after: 22 DLLs, **only parts of Windows** (kernel32, user32, gdi32, opengl32, dwrite, combase,
  uiautomationcore, …); no `VCRUNTIME` / `api-ms-win-crt-*`.
- Size: 9,149,440 → **9,324,544 B** (+171 KiB).
- Trial: a single `jsonviewer.exe` in an empty folder, with `PATH=C:\Windows\System32;C:\Windows`,
  `--measure` / `--search` / `--screenshot`: runs, first rows 4 ms, search + jump fine.
- Performance: A/B (same code with `-crt-static`, measured alternately) — index 1 GiB JSON
  562–569 vs 569–574 ms, NDJSON 467–492 vs 464–475 ms, 5 GiB 2,501–2,524 vs 2,555–2,641 ms,
  search identical: **no measurable difference** (within run-to-run variance).

**Linux and macOS (cross-checked, not linked).** The `x86_64-unknown-linux-gnu` and
`aarch64-apple-darwin` targets are installed; for both, `cargo check --workspace --all-targets` and
`cargo clippy --workspace --all-targets -- -D warnings` are **clean**. There was a single finding: the test module of
`guard.rs` stayed empty on Unix (unused import) → the module is `#[cfg(all(test, windows))]`.
The criterion dev dependency (`alloca`) wants a C compiler in its build script; from Windows the installed LLVM
`clang` is the cross compiler (`CC_<target>=clang`, `AR_<target>=llvm-ar` — only locally, CI uses a native
compiler). No linking / running (that would need the target system's libc / SDK) — CI
does that. What I checked:
- every `windows-sys` / `std::os::windows` use is behind `#[cfg(windows)]`, and each has a
  `#[cfg(unix)]` / `#[cfg(not(windows))]` counterpart (positioned I/O, file identifier, lock, drive type,
  free space, reflink probe → `None`); `windows-sys` is a `cfg(windows)`-only dependency;
- `rfd` is explicitly `default-features = false, features = ["xdg-portal", "wayland"]` — on Linux
  XDG portal (D-Bus, pure Rust), **without GTK**;
- eframe's `x11` / `wayland` / `glow` path loads the system libraries (libxkbcommon, libwayland,
  libX11 / xcb, libEGL / libGL) at runtime with `dlopen` — at link time the binary depends only on
  glibc (inference from the dependencies' features; CI checks with `ldd`);
- the live reflink tests and the test that waits on a sharing error are `#[cfg(windows)]`.

`.github/workflows/release.yml` (tag `v*` or manual trigger): test + clippy on all three OSes, then
- **Windows:** `jsonviewer-windows-x86_64.exe` (`+crt-static`, with import-table check);
- **Linux:** `jsonviewer-linux-x86_64` built on `ubuntu-22.04` (glibc ≥ 2.35; the log prints the
  `ldd` output and the highest required `GLIBC_` symbol) + **AppImage** (`packaging/linux`,
  `packaging/jsonviewer.png`, `appimagetool` continuous);
- **macOS:** removed from CI (the hosted macOS runner took 10+ minutes to become available); locally, on your own Mac,
  `packaging/macos/build-universal.sh`: `aarch64` + `x86_64` → `lipo` **Universal** binary and `.app`
  (zip), with ad-hoc signing
  (`MACOSX_DEPLOYMENT_TARGET=11.0`, bundle ID `io.github.jsonviewer.app`);
- on a tag, a GitHub Release with the files.

I have not run the workflow yet. Action versions per the GitHub API `releases/latest` (2026-12-01):
`checkout@v7` (v7.0.1), `upload-artifact@v7` (v7.0.2), `download-artifact@v8` (v8.0.2; a hash mismatch
now fails), `action-gh-release@v3` (v3.0.5, Node 24). Runners per the `actions/runner-images` README:
`macos-14` is gone (the macOS job has since been removed from CI), `ubuntu-22.04`
is still available, but there are at most two GA images, so its retirement is expected.

**Real limits of portability:**

| Platform | What is single-file | What is not / limitation |
|---|---|---|
| Windows 10+ | the whole program is one `.exe`, static CRT | needs an OpenGL 2+ driver (`opengl32.dll` is part of the system; under RDP / VM software GL can be slow); SmartScreen warns about an unsigned exe |
| Linux | one ELF, only glibc at link time | **glibc ≥ that of the build machine** (22.04 → 2.35; with musl it could be fully static, but the OpenGL / X11 / Wayland `dlopen` does not work under musl); at runtime needs X11 or Wayland, libxkbcommon, libEGL / libGL (present in every desktop distro); the file dialog needs an XDG portal service (`xdg-desktop-portal`) |
| macOS 11+ | Universal binary / `.app` | only system frameworks (AppKit, OpenGL — the latter deprecated but working); **Gatekeeper**: with ad-hoc signing the downloaded app is quarantined (right-click → Open, or `xattr -d com.apple.quarantine`); a smooth launch needs Developer ID signing + notarization |

## 19. Linux field test and fixes

**Setup.** The first green CI build of the Linux x86_64 binary / AppImage on an old Dell Latitude:
Fedora 44, KDE Plasma (Wayland), Intel HD 4000, 5400 rpm HDD.

**What worked as-is:** native Wayland, the AppImage without FUSE2 (extract-and-run), file dialogs
through the XDG portal (no GTK), `--export -` into a pipe, and editing classes A / B / C / D
(in place, whitespace borrowing, tail shift, append).

**Findings and fixes:**

| # | Finding | Fix |
|---|---|---|
| 4.1 | With mmap, another process truncating the open file killed the app with SIGBUS (exit 135). With `--no-mmap` it survived, at practically the same speed (open 102 ms, scroll frame 7.78 ms). | **pread is the default on Unix**; mmap only by explicit request (`--mmap`, or unticking "No mmap", which warns about SIGBUS). Windows keeps mmap: it refuses to truncate a mapped file (ERROR_USER_MAPPED_FILE), so the risk doesn't exist there. If mmap is in use on Unix and the change watcher sees the file shrink, the mapping is released and the file reopened in pread for the rest of the session. This is only a mitigation: `FileWatch` polls every 1.5 s and only while the window is focused, so a truncation that the app touches before the next poll (e.g. within the same second, or while unfocused) still raises SIGBUS under `--mmap`. Catching SIGBUS is deliberately not attempted — the only way out of the handler is `siglongjmp`, which skips destructors (UB in Rust) — and that is why pread is the Unix default. The Unix preference uses a new storage key (`pread_unix`), so an older stored `false` doesn't keep mmap. |
| 4.2 | "private" in the status bar showed 1–2 GiB: `memory_stats().virtual_mem` (VmSize) counts the whole file mapping; the real anonymous memory was ~23–52 MiB. | Linux reads `Anonymous` from `/proc/self/smaps_rollup` (fallback: `RssAnon` from `/proc/self/status`, then the old value). `Private_Clean` is deliberately not used: it also counts mapped file pages touched only by this process. |
| 4.3 | Tail-shift dialog on Linux: drive type always "unknown", free space missing, and the "nobody else can read or write it" lock claim was Windows-only. | `drive_of`: `st_dev` → `/sys/dev/block/<major>:<minor>`; if that isn't a block device (btrfs — Fedora's default — reports major 0), the mount source from `/proc/self/mountinfo` → `/sys/class/block/<name>`; partitions are resolved to the parent's `queue/`, device-mapper / md devices to their first slave; `rotational` 1 = HDD, `nvme*` = NVMe, otherwise SSD. `free_space`: `statvfs` (`f_bavail × f_frsize`). Lock: `flock(LOCK_EX \| LOCK_NB)` after opening; the dialog and progress window say it is advisory on Unix. `retry_busy` now uses per-platform error codes (on Unix the old Windows codes 5 / 32 / 33 meant EIO / EPIPE / EDOM). |
| 4.4 | The search hit context (`context_at`, offset ± N bytes) could cut a multi-byte character (`"日本…"` rendered with U+FFFD). | `util::utf8_bounds` trims the cut slice to whole characters (skips leading continuation bytes, drops a trailing incomplete sequence; at most 3 bytes per side). Tests: every sub-slice of a mixed CJK / accented / emoji string; `context_at` with every window size around a hit inside CJK text (fails without the fix). |
| 4.5 | `--export - \| head -3` printed "Export failed: Broken pipe" and exited 1. | A closed pipe (`BrokenPipe`: `EPIPE` on Unix — Rust ignores SIGPIPE —, `ERROR_NO_DATA` on Windows) ends the export quietly with exit 0. Tests: a writer that fails with `BrokenPipe` after 100 bytes; an integration test that runs the real binary, reads 64 bytes and hangs up (fails without the fix with "os error 232" on Windows). |

**XWayland note.** With winit 0.30, `WINIT_UNIX_BACKEND=x11` no longer has any effect. To run
under XWayland, unset the Wayland display: `env -u WAYLAND_DISPLAY jsonviewer file.json`.

**Verification of these fixes.** Unit and integration tests above; `cargo clippy --workspace
--all-targets -D warnings` for `x86_64-pc-windows-msvc`, `x86_64-unknown-linux-gnu` and
`aarch64-apple-darwin`; the Linux-only unit tests (`dev_split`, mountinfo unescaping,
`smaps_rollup` parsing) run in the CI's ubuntu-22.04 job.

**Re-test on the laptop (build `5150eea`).** Green: pread by default, real private memory
(~31 MiB), `statvfs` free space, the advisory-lock wording, the UTF-8 context cut (28 / 28
cases) and the quiet broken pipe. Under `--mmap`, a truncation within the watcher's 1.5 s window
still ends in SIGBUS — expected, see 4.1.

One bug left, fixed afterwards: `drive_of` returned "unknown" for every **partition** (`/dev/sda5`,
btrfs and ext4 alike). `classify` found the disk's `queue/` as `<partition>/../queue/rotational`
and then took `file_name()` of `<partition>/..`, which is `None` for a path ending in `..`. Now the
disk directory is the canonical partition directory's parent, with no `..` in the path. Test: a
fake sysfs tree with HDD / SSD / NVMe disks and partitions (also reached through a `..` path),
plus a device-mapper device that follows its slave symlink (Unix). The `linux` module is compiled
for tests on every platform; note that on Windows the original bug does not reproduce, because
`canonicalize` returns a verbatim `\\?\` path in which `..` is an ordinary component — the
regression is guarded by the CI's Linux job.
