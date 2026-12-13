# jsonviewer

A fast viewer and editor for **huge JSON and NDJSON files** — gigabytes to tens of gigabytes —
written in Rust with an egui UI. It opens instantly, never loads the whole file into memory,
and saves edits back into the original file without copying it.

Single executable, no installer, no runtime dependencies: Windows and Linux binaries are built
by CI, and macOS has a one-command build script.

## Performance

Measured on a 16-thread desktop with 32 GiB RAM (release build, `testdata/measure.ps1`;
details in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)):

| | 1 GiB JSON | 1 GiB NDJSON | 5 GiB JSON | 50 GiB JSON |
|---|---|---|---|---|
| First rows on screen | 13–16 ms | 10–13 ms | 12–14 ms | — |
| Full index (warm cache) | 0.54–0.63 s | 0.44–0.57 s | 2.3–2.7 s | — |
| Full index, cold, from a 7200 rpm HDD | — | — | — | 360 s (142 MiB/s, disk-bound) |
| Search (whole file) | ~0.19 s | ~0.18 s | ~0.84 s | — |
| Peak memory | ~121 MiB | ~122 MiB | ~127 MiB | 73 MiB peak RSS (indexer) |
| Scroll frame CPU (p95) | < 1 ms | < 1 ms | < 1 ms | — |

- The 50 GiB row was measured with the indexer alone (`examples/index_file.rs`) on a file larger
  than RAM, so the read was truly cold; it is limited by the disk, not the CPU.
- The index is sparse — about **30 MB for a 50 GB file** (estimate from the measured formula):
  only large containers get checkpoints, everything else is parsed lazily from the visible window.
- Indexing is parallel (all cores but one) and streams results, so you can browse while it runs.
- Saving an edit **in place**: 8–11 ms on a 1 GiB file, 0 bytes copied.
- When a value grows: on ReFS / Dev Drive a block-clone (reflink) rewrite took **273 ms** for
  1 GiB (8 KiB actually written); elsewhere a crash-safe tail shift moves only the part after the
  edit.

## Features

- **Viewer:** virtualized tree for 100M+ rows, lazy expansion, JSON Path of the selection;
  copy value, JSON Path or a whole subtree; save a subtree to a file; NDJSON shown as one row per
  record.
- **Search:** background full-file search (also finds JSON-escaped text such as `\u00e9`), in
  everything or only in keys, only in values, or `key = value` members; jump to hit with context,
  F3 for the next hit.
- **jq queries** (Ctrl+J): run a jq filter with jaq, in a separate, memory-limited worker
  process: Cancel is instant, and a runaway filter cannot freeze or crash the viewer. Either on the
  selected node (up to 8 MiB), or **streamed** over every NDJSON record / array element on all
  cores (~200 MiB/s, ~800 MiB/s with the automatic prefilter of `select(.field == "text")` or
  `select(.field == 123)`; a prefilter that skips little switches itself off).
  Pending edits are part of the input; click a result to jump to its record. **Export…** writes
  every output to a JSON Lines file; a stream over an array exports one JSON array in the
  array's own layout. In editing mode, **Replace node…** rewrites the selected node with the
  filter's result (exactly one output, in the document's indentation, numbers as written) after a
  preview, as one edit that Ctrl+Z undoes. New to jq? **Examples** has ready-made filters with a
  one-line explanation each, and **?** shows the syntax in short with a link to the manual.
- **Robust input:** tolerant parser for broken / truncated files, UTF-8 BOM, UTF-16 and binary
  detection, very long strings (50 MiB tested), megabytes of whitespace, deep nesting.
- **Editing** (off by default — the app starts read-only):
  - replace, rename, insert and delete values with a strict JSON draft validator; numbers and
    strings are kept byte-exact, indentation copied from the neighbours;
  - every change goes first into a crash-safe **sidecar journal** (`<file>.jvedit`), with undo /
    redo; the original file is untouched until you commit;
  - **Commit to .json** writes the changes into the file itself: in place when they fit (padding
    with whitespace, borrowing nearby whitespace), by reflink on ReFS / Dev Drive or Linux XFS /
    Btrfs, or — after a confirmation that shows the tail size, disk space, write traffic and an
    estimated time — by a journaled tail shift that resumes after a power loss;
  - **Export…** writes the edited content to a new file instead.
- **Change detection:** notices when the file changes on disk; F5 reloads and restores the view
  (expanded branches, selection, scroll position).
- **Command line export:** `jsonviewer FILE --export OUT|-` materializes the file plus its sidecar
  without the GUI (`-` streams to stdout, e.g. `| head`).

## Keyboard

| Key | Action |
|---|---|
| Ctrl+Shift+P | Command palette: every command, searchable by name |
| F1 | All keyboard shortcuts |
| Ctrl+O | Open a file (or drag & drop) |
| Ctrl+F | Search; F3 next hit |
| F5 | Reload, keeping the view |
| ↑ ↓ PgUp PgDn Home End | Move the selection |
| → / ← | Expand / collapse (← on a collapsed row jumps to the parent) |
| Enter / Space | Toggle the selected node |
| Ctrl+C | Copy the selected value |
| Ctrl+J | Query (jq) panel; Ctrl+Enter runs the filter |
| Ctrl+E | Toggle editor mode |
| Enter / F2 (editor mode) | Edit the selected value |
| Insert / Shift+Insert (editor mode) | Insert after the selection / into the selected container |
| Delete (editor mode) | Delete the selected value |
| Ctrl+Enter (edit dialog) | Save the draft to the sidecar |
| Ctrl+Z / Ctrl+Y (or Ctrl+Shift+Z) | Undo / redo |
| Ctrl+S | Flush the sidecar and write what fits in place into the .json |
| Shift+Alt+F | Format Document: pretty-print the whole document as one edit (Ctrl+Z undoes it; Ctrl+S writes it) |
| Ctrl+← / → (text view) | Move by word (Option+← / → on macOS); add Shift to select |
| Double / triple click (text view) | Select the token / the line; Esc clears the selection |

On macOS use Cmd instead of Ctrl.

The tree and the text view are exposed to screen readers (Narrator, NVDA, Orca, VoiceOver): the
tree as a tree with the selected row announced, the text view as a read-only text field with the
lines on screen, the caret and the selection.

## Download and run

Get the files from the [Releases](https://github.com/vataiadrian/jsonviewer/releases) page.

**Windows 10/11** — `jsonviewer-windows-x86_64.exe` is the whole program (static C runtime, no
Visual C++ Redistributable needed). Run it, or pass a file: `jsonviewer-windows-x86_64.exe data.json`.
It is not code-signed, so SmartScreen may ask for confirmation on first start.

**Linux x86_64** (glibc 2.35+, e.g. Ubuntu 22.04, Fedora 36 and newer) — either the plain binary
or the AppImage:

```sh
chmod +x jsonviewer-linux-x86_64
./jsonviewer-linux-x86_64 data.json
```

Runs on Wayland and X11 (libxkbcommon and an OpenGL / EGL driver are loaded at runtime, as on every
desktop distro); file dialogs use the XDG desktop portal. To force XWayland: `env -u WAYLAND_DISPLAY
./jsonviewer-linux-x86_64`. On Unix the file is read with `pread` by default — memory-mapping
(`--mmap`) is a little faster but a file truncated by another program would crash the app (SIGBUS).

**macOS 11+** — build a universal (Apple Silicon + Intel) binary and `.app` on your Mac:

```sh
./packaging/macos/build-universal.sh   # needs Xcode Command Line Tools and rustup
```

The result is ad-hoc signed; a copy moved to another Mac needs right-click → Open (or
`xattr -d com.apple.quarantine`) the first time.

**Verifying a download.** Each release has a `SHA256SUMS` file, and every binary has a signed
build-provenance attestation that ties it to the GitHub Actions run and commit it was built from:

```sh
sha256sum -c SHA256SUMS --ignore-missing          # Windows: Get-FileHash jsonviewer-windows-x86_64.exe
gh attestation verify jsonviewer-linux-x86_64 --repo vataiadrian/jsonviewer
```

The binaries are not code-signed (hence the SmartScreen prompt); the attestation is the proof of
origin. If you would rather not trust them at all, build from source (below).

**Command line options:** `jsonviewer [FILE] [--mmap | --no-mmap] [--measure OUT.json]
[--search TEXT] [--screenshot IMAGE.png]` and `jsonviewer FILE --export OUT|-`.

## Building from source

```sh
cargo build --release -p jv-app      # → target/release/jsonviewer(.exe)
cargo test --workspace --release
```

For day-to-day work, `cargo test --workspace` (dev profile) is the quicker loop. With
[cargo-nextest](https://nexte.st) installed, `cargo nextest run --workspace` runs every test in
its own process across all test binaries at once, about a third faster here (no doctests to miss).

Rust 1.95+ (edition 2024). The workspace has two crates: `jv-core` (scanner, parallel indexer,
lazy window parser, navigation, search, editing engine) and `jv-app` (egui UI).

## Documentation

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — design, data structures, editing and commit
  protocols, platform notes and measurements.
- [docs/EDITING-RESEARCH.md](docs/EDITING-RESEARCH.md) — background study: how edits can be saved
  into multi-GB files safely (file system limits, whitespace borrowing, crash safety).
- [docs/JQ-RESEARCH.md](docs/JQ-RESEARCH.md) — background study: jq engines, process isolation,
  limits and the query plan.

## Development

This project is developed with the help of AI-based development tools.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.
