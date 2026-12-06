# Embedding a jq engine (jaq) in jsonviewer: a feasibility study

Do not start with a full lazy value type. Start with stock `jaq_json::Val` in a separate worker
process, with two scopes (selected subtree, per-element stream); a lazy, provenance-tracking value
type is needed only for mutations, and there it works.

Status: F0–F4 of §9 are implemented (worker process and limits, node queries, parallel stream
mode with prefilter and export, node replacement and the streamed transformed export; F4: the
batched `Txn`, the element-wise and the lazy whole-document mutation engines, and the whole-file
mutation in the app with engine choice, preview and one-step undo); the design as built is
`docs/ARCHITECTURE.md` §10.7 and §16. The study below is kept as written; editing background:
`docs/EDITING-RESEARCH.md`.

## 1. Scope and method

The question: can a jq-compatible query and mutation engine be added so that 50 GB files still run
in ~100–200 MB of RAM at a useful speed?

- **Crates examined (source read, then measured):** `jaq-core` 3.1.2, `jaq-std` 3.0.4, `jaq-json`
  2.0.3.
- **Environment:** rustc 1.100, Windows 11, 16 logical cores, 32 GiB RAM, `+crt-static`, fat LTO,
  1 codegen unit, `panic = "unwind"`, stripped — the release profile of this workspace.
- **Proof of concept:** three throwaway binaries built outside the repository (deleted afterwards):
  stock jaq over a whole value, stock jaq per NDJSON record with an optional `memmem` prefilter,
  and a ~600-line lazy value type over raw bytes (no Skeleton) with edit provenance.
- **Inputs:** `testdata/users_1g.json` (5,073,894 users), the first 256 MiB of
  `testdata/log_1g.jsonl` (1,268,940 records, ~200 B each), and 16 / 256 MiB slices of the former.

Statements below are marked as measured, read from source, or inferred where it matters.

## 2. Measurements

| What | Result |
|---|---|
| Full materialization into `jaq_json::Val`, 16 MiB JSON | 275 MiB peak working set, parse 284 ms |
| Full materialization, 256 MiB JSON | 4,246 MiB peak, parse 4.5 s (≈ 16× the file size) |
| `sort_by(.score)` on the materialized 256 MiB | 4,383 MiB peak, 13.1 s |
| Per-record jaq on NDJSON, one thread | 41–45 MiB/s (≈ 204,000 records/s) |
| Same with a `memmem` prefilter, 25 % of records match | 159 MiB/s |
| Same, one record matches | 9,024 MiB/s (bounded by `memmem`) |
| Filter compile | 0.7–1.7 ms |
| Lazy PoC, `.users[5].name \|= "Béla"` on 1 GiB | one `Replace bytes[1718..1735)`, 30 bytes parsed, ~0 heap |
| Lazy PoC, `del(.users[5].tags)` | one `Delete` with the member's byte range |
| Lazy PoC, `.users[] \|= (.active = true)` | 1,691,298 leaf edits (only values that actually change), +1 GiB RAM |
| Lazy PoC, `.users[] \|= (if .id % 100000 == 0 then .score = 1 else . end)` | 51 leaf edits, 7.3 s, ~0 heap |
| `reduce` / `foreach` over 30 M elements | 5 MiB peak; `[range(30000000)]` 518 MiB |
| Interpreter cost per element | ≈ 0.4 µs (`reduce`) to 1.3 µs (`select`), non-LTO build |
| Binary size on an isolated binary | +2.71 MB with full `jaq-std`, +1.49 MB slim |
| Cold release build of the jaq tree | 43 s (≈ 27 s of it the fat-LTO link) |

The lazy PoC had no index, so every access to `.users` scanned the 1 GiB value linearly (≈ 0.64 s
per pass). With the Skeleton that step is a checkpoint lookup; the PoC timings say nothing about
navigation speed, only about what the interpreter touches.

## 3. jaq-core and a lazy value type

### 3.1 What `ValT` demands (from source)

`jaq_core::ValT` is the whole integration surface: `Clone + Display + PartialEq + PartialOrd`,
arithmetic operators, `From<bool | isize | String | Range<Self>>`, `FromIterator<Self>`, and the
methods `index`, `range`, `values`, `key_values`, `map_index`, `map_values`, `map_range`,
`as_bool`, `into_string`, `from_num`, `from_map`. A hybrid type — lazy reference for untouched file
nodes, materialized value for computed ones — fits. Three constraints shape it:

- **`values()` and `key_values()` return `'static` iterators.** The value must own its source
  (`Arc<Source>` plus a Skeleton snapshot); it cannot borrow from `Doc<'a>`.
- **`length`, `has`, `contains`, `tojson`, `fromjson`, `indices`, `bsearch`, `tobytes` exist only
  for `Val`** (`jaq_json::funs` requires `DataT<V = Val>`). A custom type reimplements them, plus
  the definitions in `jaq-json`'s `defs.jq` that depend on them.
- **`jaq_std::ValT` requires `Ord` and `as_bytes(&self) -> Option<&[u8]>`.** Scalars must be
  materialized on access; only containers can stay lazy.

### 3.2 What stays lazy at 50 GB

| Operation | What jaq calls | Behaviour |
|---|---|---|
| `.a.b`, `.[i]`, `first(...)`, `limit` | `index`, `values` | Lazy. Array index is a checkpoint lookup; key lookup in a big object is a linear scan (there is no key index) |
| `length` | native function | O(1) for a big container (`child_count`), once reimplemented |
| `.[] \| select(...)`, `reduce`, `foreach`, `paths`, `..` | `values`, `key_values` | Streams in O(1) memory (measured for `reduce` / `foreach`) |
| `==`, `<` | `PartialEq` / `Ord` on references | The implementer decides: same offset is O(1), otherwise a streamed comparison can be written |
| `[...]`, `map`, `to_entries`, `keys`, `add` | `FromIterator` | Materializes, O(output) |
| `sort_by`, `group_by`, `unique`, `min_by`, `max_by`, `reverse` | `into_seq` → `Vec<V>` → `from_iter` | O(n) elements in RAM. Even as lazy references (~32 B each, estimate) 10⁹ elements are 32 GB |

`..` and `paths` recurse natively with the data depth; see §5.

### 3.3 Fork, or a prefilter?

No fork is needed for laziness. The best investment is an index-guided byte prefilter: the
measured gain is 4× at 25 % selectivity and two orders of magnitude for rare matches. The patterns
of `search::patterns_for` (raw, JSON-escaped, ASCII-escaped) can serve as a necessary condition.
Derive a prefilter automatically only from the shape `select(.k == "literal")`; otherwise expose
it as a separate input field, because a wrong prefilter silently drops results.

## 4. Mutations and the bridge to `EditMap`

### 4.1 How jaq updates (from source)

`p |= f` compiles to `Id::update`, which walks the path through `Path::update` and calls
`ValT::map_index` / `map_values` / `map_range` recursively with a closure. `=`, `+=` and `//=` are
the same mechanism with a constant or arithmetic closure; `del(p)` is `p |= empty`; `walk(f)` is
`.. |= f` (bottom-up `map_values` over every node).

The update is therefore implemented by the value type itself, so provenance tracking needs no
fork: a lazy container returns a "patched" node holding the untouched base reference plus the
changed children, and a closure result identical to its input records nothing.

### 4.2 What the PoC showed

- **Exact edits fall out.** The patched root yields `Replace` / `Delete` / `Insert` with ordinal
  and byte range, a 1:1 match for `edit::ops::Op`. Siblings are never parsed.
- **Only real changes are recorded.** `.users[] |= (.active = true)` produced edits for the
  1,691,298 users that were not already active, not for all 5,073,894.
- **Memory is O(number of edits).** ~600 B per edit in the naive representation; a bulk mutation
  cannot be held as a patch.

### 4.3 What loses provenance

`.items |= map(...)`, `with_entries`, `to_entries` and anything else that builds a new container
turn the whole container into one `Replace`. `.items[] |= ...` keeps per-element provenance. The
UI should preview "N edits, X bytes rewritten" before applying, so the difference is visible.

### 4.4 What is missing in the edit engine

- **A batched transaction.** `EditedSource::edit` performs one splice and one undo step. N edits
  from one query should be one `Txn`, applied in descending ordinal order within each container.
  (Inferred from the signatures in `edit/map.rs`; the bodies were not studied.)
- **A bound on edit count.** Sparse edits (suggested: ≤ ~10,000) go to `EditMap`, where in-place
  writing and the reflink splice work unchanged. Navigation is benchmarked only up to 10,001
  pieces; a million pieces is untested.
- **A streamed alternative for bulk changes:** a "transformed export" to a new file, record by
  record, on the existing `.tmp` → fsync → rename path.

In mutation mode accept exactly one output that derives from the root; `.a = (1,2)` yields two
documents.

## 5. Resource protection and cancellation

`jaq-core` has no cancellation, step or depth limit (nothing in the source). Measured with hooks
in the value type (`resume_unwind` on a cancel flag, plus a stack-pointer probe):

| Case | Result |
|---|---|
| `last(repeat(1))`, long `.[]` traversal | cancellable |
| `def f: 1 + f; f` | caught by the stack probe in `From<isize>` |
| `def f: f; f` | **not cancellable** — calls no value hook at all |
| `def f: [f]; f` | **stack overflow, the process dies** |
| 100,000-level nested input | the `jaq-json` parser itself overflows the stack |

Value-type hooks are therefore not enough. Recommended design:

- **A worker process from the same executable** (`--jq-worker`, like `--export`). Cancel kills the
  process; the memory limit is a Job Object on Windows and `setrlimit` on Linux; output count and
  byte caps live in the parent.
- **A cooperative tick inside the worker** for clean error messages, and our own depth-limited
  bytes → `Val` converter instead of the recursive parser.

If it must run in-process: a vendored `jaq-core` with a tick at the top of `Id::run` (~10 lines),
a large-stack thread and unwinding. There is no hard memory cap that way — an allocation failure
aborts — only accounting.

Landmines:

- `unwrap_valr` calls `std::process::exit` on `halt`; use `Exn::get_err` / `get_halt` instead.
- `env` exposes the environment to query output and exports; remove it from the function list.
- `jaq-json` deletes object members with `swap_remove`, which changes key order.

## 6. Dependency cost

- **No C dependency:** no `cc` or `-sys` crate in the jaq tree; all three crates are
  `#![forbid(unsafe_code)]`. MSRV 1.69 / 1.70, no conflict with the workspace's 1.95.
- **The slim build needs its own `defs.jq`:** `jaq_std::defs()` references the regex / time / math
  / format natives and does not compile without them.
- **Not measured:** the Linux binary size, and whether `jiff` adds imports to the list checked by
  `tools/pe_imports.py`.

## 7. UI concept

A docked "Query (jq)" panel at the bottom:

1. Editor line, scope selector (selected node / every element streamed), optional prefilter
   field, Run and Cancel.
2. Live counters: records read, hits, MiB/s, worker RAM.
3. Virtualized hit list capped at 10,000 as in search; click → `locate` → `reveal`. In stream
   mode the offset of the input record is known exactly.
4. Templates: filter by field, count and group with `reduce`, field extract; "Filtered export"
   on the existing export path.
5. For mutations a preview ("N edits, X bytes"), then Apply as one undo step, or Export.

## 8. Options compared

| Option | RAM at 50 GB | jq compatibility | Risk |
|---|---|---|---|
| Selected subtree, stock `Val` | 16× the subtree, needs a cap | full | low |
| Per-element stream + prefilter | one record × 16 | full within a record; no cross-record `sort` | low |
| Lazy type for mutations only (big containers lazy, small ones `Val`) | O(number of edits) | full, natives rewritten | medium |
| Full lazy value type from the root | O(1) to O(n), query-dependent | full, but unpredictable cost | high |

## 9. Suggested order

1. **F0:** worker process, protocol, limits, Cancel.
2. **F1:** query on the selected node. Cap at 8 MiB, not 16: the 16 MiB draft limit means 275 MiB
   and overshoots the 200 MB target.
3. **F2:** stream mode over NDJSON lines and the elements of a big array, prefilter, jump to hit,
   filtered export. Parallelizable with one compiled filter per worker thread; a ~15× gain on this
   machine is an estimate, not a measurement. At one thread 50 GB takes ≈ 20 minutes.
4. **F3:** mutation on a small selected subtree as a single `Op::Replace`, plus the streamed
   transformed export.
5. **F4, only on demand:** the provenance-tracking lazy type and the batched `Txn`.

A full lazy value type rooted at the document is not worth building: what it adds
(`.users[5].name`) the tree and JSON Path already provide, and it does not rescue the expensive
cases (`sort_by`, `[...]`).

## 10. Open questions

- Multi-threaded stream throughput and where the disk becomes the limit (HDD cold read is
  142 MiB/s, so 50 GiB is ≥ 6 minutes regardless of CPU).
- Piece-table and sidecar behaviour with 10⁴–10⁶ edits in one transaction.
- Number fidelity when a materialized small subtree is re-serialized (untouched values keep their
  bytes only through provenance).
- Linux size and the Windows import list with `jiff`.
