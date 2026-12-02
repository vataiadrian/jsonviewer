# Saving edits into huge JSON files: a technical study

On NTFS the journal and the whitespace save you, not reflink.

## 1. Introduction

### 1.1 Scope and the problem

jsonviewer is a Rust viewer and editor for multi-GB JSON and NDJSON files. Viewing rests on an index (the Skeleton) keyed by absolute byte offsets in the original file, read through mmap or pread. Editing raises one hard question: how can an edit be saved into a 10–50 GB file safely and quickly, when a length-changing edit in the middle of the file would, naively, move every byte after it?

This study examines four families of answers and their interplay:

1. file-system primitives that could move or share bytes without copying them (block cloning / reflink, insert-range) — §2;
2. keeping the edit outside the file (piece table, sidecar journal) and projecting a virtual, edited file to external programs through a VFS — §3 and §5;
3. absorbing length changes inside the JSON text itself by borrowing whitespace, with NDJSON as the favorable case — §4;
4. keeping the absolute-offset index valid after an edit without rewriting it — §5.

Crash safety and the interaction with the live memory map cut across all four and are treated in §6. Unresolved items and the resulting order of work are in §7. The primary target platform is Windows 11 on NTFS; Linux (ext4, XFS, Btrfs), macOS (APFS) and ReFS / Dev Drive are covered for comparison and as fast paths.

### 1.2 Notation

**[FACT]** = the cited source states it; **[PROJ]** = read from the project repository (file:line), at the code state of the research; **[EXP]** = single-machine experiment (Windows 11 Pro 25H2, build 10.0.26200, NTFS, sometimes a single run — the behavior of the current build, not a documented guarantee); **[OWN MEASUREMENT]** = the research's local script on synthetic corpora and on 204 real JSON files shipped with npm (no external corpus was downloaded), or a later live test of the project, as marked; **[SNIPPET]** = only from a search-result excerpt, the page could not be fetched; **[FROM MEMORY]** = not re-verified; **[INFERENCE]** = the researcher's inference; **[ESTIMATE]** = calculated, not measured; **[UNCONFIRMED]** = searched for, no reliable source.

### 1.3 Summary of conclusions

An innovative path exists, but on the primary target platform (Windows 11, NTFS) the file system does not provide it: NTFS has neither block cloning nor insert-range ([ReFS overview](https://learn.microsoft.com/en-us/windows-server/storage/refs/refs-overview), [Raymond Chen](https://devblogs.microsoft.com/oldnewthing/20101201-00/?p=12153)), so there a length-increasing edit in slack-free (minified) JSON is a **hard wall: O(tail) writing**, which no kernel call improves. The recommended design is a four-layer hybrid. (1) The Skeleton stays untouched in original coordinates, a piece list (`EditMap`) goes on top of it, and the durable node identifier is a (buffer, offset) anchor — "revalidating the index" is thus not a transformation but the insertion of a few elements into a sorted list, estimated at microseconds **[ESTIMATE, not measured]**. (2) The durable state of the edit is an append-only sidecar journal of a few KB with CRCs; the 50 GB original is at zero risk on power loss. (3) Where physics allows, the app also rewrites the .json in place immediately: same-length and shrinking values with whitespace padding, small growth with bounded slack borrowing (pretty-printed JSON is ≈ 20–80% whitespace **[OWN MEASUREMENT]**), NDJSON records with in-line padding — always with an undo log, because a multi-sector overwrite is not atomic on any of the file systems examined. (4) With a capability probe, on ReFS/Dev Drive, XFS and Btrfs, a reflink splice, padded to a block boundary with whitespace: of the 50 GB only the "bridge" and the new content are physically written **[INFERENCE; no 50 GB measurement]**. A VFS projection for external programs on Windows and macOS is not recommended (ProjFS and Cloud Files hydrate the whole file to disk, WinFsp/Dokany are external kernel drivers); instead, a pipe/stdout export. In minified, single-line 50 GB JSON, slack borrowing finds 0 bytes: there only same-length and shrinking edits work in place; everything else stays in the sidecar, or becomes an explicit, batched O(N − p) tail shift.

### 1.4 Comparison matrix: on NTFS six strategies are alive, reflink and insert-range are not

**Where it actually works**

| # | Strategy | Win 11 NTFS | ReFS / Dev Drive | Linux ext4 | Linux XFS | Linux Btrfs | macOS APFS |
|---|---|---|---|---|---|---|---|
| 1a | Reflink splice + whitespace padding to a block boundary | **No** — "Block clone: NTFS ❌" ([source](https://learn.microsoft.com/en-us/windows-server/storage/refs/refs-overview)) | Yes: cluster boundary, < 4 GB/call, same volume ([source](https://learn.microsoft.com/en-us/windows/win32/fileio/block-cloning)) | No (EOPNOTSUPP) [SNIPPET] ([source](https://lists.openwall.net/linux-ext4/2025/07/22/7)) | Yes (reflink default since xfsprogs 5.1.0, [source](https://bugzilla.redhat.com/show_bug.cgi?id=1650453)) | Yes ([source](https://btrfs.readthedocs.io/en/latest/Reflink.html)) | Whole file only (`clonefile`); no range clone ([source](https://keith.github.io/xcode-man-pages/clonefile.2.html)) |
| 1b | `FALLOC_FL_INSERT_RANGE` / `COLLAPSE_RANGE` | **No** | No Windows equivalent | Yes, on extent files, 4.2+ ([source](https://man7.org/linux/man-pages/man2/fallocate.2.html)) | Yes, 4.1+ | No (−EOPNOTSUPP, [source](https://raw.githubusercontent.com/torvalds/linux/master/fs/btrfs/file.c)) | No — Apple: "No" (2019, [source](https://groups.google.com/g/darwin-dev/c/u8plOUPA0M4)) |
| 1c | Sparse / hole punching | Yes, but it does not move offsets; 0x00 is not JSON whitespace → useless for editing [INFERENCE] | same | same | same | same | same (`F_PUNCHHOLE`) |
| 2a | In-app piece table + sidecar journal | Works | Works | Works | Works | Works | Works |
| 2b | VFS projection for an external program | ProjFS / Cloud Files: full hydration to disk; WinFsp/Dokany: external kernel driver | same (cldflt NTFS only) | FUSE without privileges | FUSE | FUSE | macFUSE kext: Reduced Security + 2 reboots; FSKit slower; FileProvider sync replica |
| 2c | Pipe / stdout export | Works (sequential only) | same | same | same | same | same |
| 3a | Same-length / shrinking in-place write + padding | Works | Works | Works | Works | Works | Works; also an atomic clone + overwrite + rename variant |
| 3b | Slack borrowing in a bounded region | FS-independent; depends on the format | same | same | same | same | same |
| 3c | NDJSON: in-line padding, delete merging into the neighbor, append | FS-independent | same | same | same | same | same |
| 3d | In-place tail shift, O(N − p) | "Works" — this is the wall, not a solution | Unnecessary (1a) | Avoidable with 1b | Unnecessary (1a) | Unnecessary (1a) | This is the wall |
| 4 | `EditMap` over an unchanged Skeleton | OS-independent | same | same | same | same | same |

**Conflict with the active mmap, power loss, real limit**

| # | mmap conflict | Power loss / crash | Real limit |
|---|---|---|---|
| 1a | A new file is created; after the swap the old view shows the old file [EXP] → reopening the `Source` is mandatory. On Windows, a foreign handle without `FILE_SHARE_DELETE` blocks every swap variant (32 / 5) [EXP] | Before the rename the original is intact [INFERENCE] | Does not exist on NTFS, ext4, or for ranges on APFS; ReFS is rare on end-user machines [INFERENCE, no statistics] |
| 1b | XFS writes back and invalidates the page cache from the offset to EOF under `XFS_MMAPLOCK_EXCL` ([source](https://raw.githubusercontent.com/torvalds/linux/master/fs/xfs/xfs_bmap_util.c)); after collapse, `SIGBUS` on the tail [INFERENCE] → remap + offset recomputation mandatory | Not crash-atomic at the application level: a series of rolled transactions [INFERENCE] → an intent journal is needed | Block multiples, cannot reach EOF; ext4 bug history ([source](https://bugzilla.kernel.org/show_bug.cgi?id=194739)) |
| 2a | None: we do not write the original | Original at zero risk; at most the last, unflushed journal record is lost [INFERENCE] | An external program does not see the edit until materialization |
| 2b | — | Provider death: read error or hanging handle at the consumer; the error codes [UNCONFIRMED] | VS Code does not open 50 GB on any file system; `json.load` reads everything in |
| 3a, 3b | Windows: the write succeeds alongside the mapping [EXP], but coherence is documented as not guaranteed [FACT], and under a live `&[u8]` it is UB → drop the `Mmap` or use pread for the duration of the write, remap afterwards. Unix: `MAP_SHARED` is coherent in practice; the UB is the same | A multi-sector overwrite can tear → undo log mandatory | 3b: 0 bytes in minified; slack is not a renewable resource |
| 3c | Append succeeds, but the view's size is fixed until remap; it cannot be undone by truncation while anyone maps it (1224) [EXP] | A torn last line is possible | In compact NDJSON there is nothing to borrow from for growth |
| 3d | The whole tail changes → unmap or pread mandatory | Half-shifted file = invalid JSON; without a progress journal the only copy is corrupted | Expected 25 GB written for a 50 GB file [ESTIMATE] |
| 4 | The physical mmap / pread cache stays in original coordinates; editing does not invalidate it [INFERENCE] | The piece list is restored by replaying the journal | Only balanced, value-level commits; a window spanning a piece boundary needs a copy |

### 1.5 The recommended hybrid: four layers, four edit classes

**Layers** (all proposals at the time of the research; ARCHITECTURE.md then contained no editing, saving or sidecar plan [PROJ]):

| Layer | Content | Coordinates | On edit |
|---|---|---|---|
| L0 | Physical `Source` (mmap or pread + 4 MiB cache) and the Skeleton | Original file (anchor) | Nothing changes; the background indexer may keep sending `SkeletonDelta`s meanwhile |
| L1 | `EditMap`: piece list (with byte and newline prefix sums) + append-only add buffer + small overlay (mini-index of pasted text, promoted containers, extra checkpoints, per-container ordinal deltas); **this implements `ByteSource` in logical space** | Logical, valid for one `version` | List splice + overlay append, µs [ESTIMATE] |
| L2 | Sidecar journal: header (magic, version, base-file fingerprint) + `[len][op][payload][CRC]` records | — | Append + `FlushFileBuffers` per commit |
| L3 | Write-through to the .json, by edit class (below) | Physical | Undo log → in-place write → flush → remap |

**Edit classes**

| Class | Win 11 NTFS (primary) | Capability-probed fast path | Physical write | Crash protection |
|---|---|---|---|---|
| A. Same-length / shrinking value | Overwrite in place; the freed bytes go as spaces to the end of the line (after the `,`, before the LF) | APFS: `clonefile` → overwrite in the clone → `F_FULLFSYNC` → `rename`: atomic, without an undo log [INFERENCE] | A few KB, 1–2 clusters | Undo log (pre-image + CRC in the sidecar) |
| B. Small growth, slack available | Rewrite of one contiguous, **unchanged-length** region; cap: ≤ 1–4 MiB region, ≤ 64 KiB stolen whitespace | — (FS-independent) | S ≈ Δ/ρ | Undo log, size = the region |
| C. Large growth / minified | **Wall.** Default: the edit stays in the sidecar (the app's logical view is correct, the .json is the old one), pipe export for external consumers. Near EOF, tail shift. On explicit request: batched O(N − p) tail shift with a progress journal | ReFS / Dev Drive, XFS, Btrfs: reflink splice + padding to a block boundary, new file + rename | On the fast path ≈ \|new content\| + ≤ 2 blocks [INFERENCE]; on NTFS N − p | On the fast path rename-atomic; on NTFS a progress journal |
| D. NDJSON record | Edit, if it fits: in-line, with trailing spaces before the LF. Delete: the record **and its newline** overwritten with spaces; the dead bytes become whitespace of the neighboring record. Append: at EOF. Growth without slack: class C, or a per-file opt-in "delete + new version at EOF" | — | 1–2 clusters | Undo log; for append, recording the old EOF [INFERENCE] |

**Explicitly out of scope:** ProjFS, Cloud Files API, FileProvider, bundled WinFsp/Dokany/macFUSE drivers; free-text editing across value boundaries; zero-copy moving or duplicating of large subtrees; rewriting numbers (`1` ↔ `1.0`), overwrites with duplicate keys, empty-line NDJSON tombstones; `RWF_ATOMIC`, TxF; ext4 insert-range in the first version (not crash-atomic, has a bug history — on ext4 the NTFS path runs) [engineering judgment]; accepting writes from external programs through any projection.

Fitting class B together with L1 [INFERENCE, the notes do not discuss these together]: after an unchanged-length region rewrite, every original offset outside the region stays valid, and the checkpoint and container anchors inside the region shift by at most Δ; these must be fixed locally, and then the pieces covering the region merge back into a single Original piece. This must be verified in a prototype.

## 2. Limits of file systems

Block cloning exists only on ReFS, XFS and Btrfs; there is no range splice on NTFS and APFS.

### 2.1 Primitives per file system

**[FACT, unless marked otherwise]**

| File system | Range clone | Insert / collapse | Constraints |
|---|---|---|---|
| NTFS | No; block cloning is "only on the ReFS file system" ([source](https://learn.microsoft.com/en-us/windows/win32/fileio/block-cloning)) | No: "there is no 'slide down' file system function" ([source](https://devblogs.microsoft.com/oldnewthing/20101201-00/?p=12153)) | `FSCTL_SET_ZERO_DATA` does not change the file size or the offsets ([source](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ni-winioctl-fsctl_set_zero_data)); `FSCTL_MOVE_FILE` requires a volume handle, which only an administrator gets ([source](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ni-winioctl-fsctl_move_file), [source](https://learn.microsoft.com/en-us/windows/win32/fileio/defragmenting-files)); `SetFileValidData` requires the `SE_MANAGE_VOLUME_NAME` privilege and only saves the zeroing ([source](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-setfilevaliddata)); TxF is being deprecated ([source](https://learn.microsoft.com/en-us/windows/win32/fileio/deprecation-of-txf)) |
| ReFS / Dev Drive | `FSCTL_DUPLICATE_EXTENTS_TO_FILE` | No | Source and destination start and end on cluster boundaries; the cloned region < 4 GB; same ReFS volume; the destination cannot extend past EOF (`SetEndOfFile` first); cluster 4 KB by default, 64 KB optional; writing 1 byte to a shared cluster duplicates the whole cluster ([source](https://learn.microsoft.com/en-us/windows/win32/fileio/block-cloning)). `ByteCount` is also a cluster multiple, otherwise `STATUS_INVALID_PARAMETER` ([source](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fsa/4623bf0a-ab5f-4ab6-9c03-b8372c7aa06b)). At most 8175 references per physical region ([source](https://learn.microsoft.com/en-us/windows-server/storage/refs/block-cloning)); a Microsoft blog says 8176 ([source](https://devblogs.microsoft.com/engineering-at-microsoft/copy-on-write-performance-and-debugging/)) |
| ext4 | No [SNIPPET] ([source](https://lists.openwall.net/linux-ext4/2025/07/22/7)); the reflink request's status is NEW ([source](https://bugzilla.kernel.org/show_bug.cgi?id=219341)) | Yes, only on extent files | Offset and length must be multiples of the logical block size, otherwise `EINVAL`; the range cannot reach EOF ([source](https://man7.org/linux/man-pages/man2/fallocate.2.html)) |
| XFS | `FICLONERANGE` | Yes | Reflink: range starts are block-aligned; the length too, except for a partial block ending at the source's EOF, if it lands at or past the destination's EOF ([source](https://raw.githubusercontent.com/torvalds/linux/master/fs/remap_range.c)); overlapping ranges within the same file do not work ([source](https://man7.org/linux/man-pages/man2/ioctl_ficlonerange.2.html)) |
| Btrfs | `FICLONERANGE` | No ([source](https://raw.githubusercontent.com/torvalds/linux/master/fs/btrfs/file.c)) | No reflink across file systems; the same NOCOW/checksum status is required ([source](https://btrfs.readthedocs.io/en/latest/Reflink.html)) |
| APFS | Whole file only: `clonefile`, `COPYFILE_CLONE` | No | None of the `clonefile` signatures takes an offset or length; the destination must not exist ([source](https://keith.github.io/xcode-man-pages/clonefile.2.html)); `F_PUNCHHOLE` is block-aligned and does not change the file size ([source](https://keith.github.io/xcode-man-pages/fcntl.2.html)) |

A curiosity that sharpens the wall: the Linux `ntfs3` driver implements collapse- and insert-range on NTFS volumes ([source](https://raw.githubusercontent.com/torvalds/linux/master/fs/ntfs3/file.c)), meaning the NTFS on-disk format could express the operation — Windows `ntfs.sys` provides no API for it [INFERENCE]. The existence of an undocumented, private FSCTL cannot be ruled out [UNCONFIRMED].

### 2.2 ReFS cannot be relied on

Creating a Dev Drive requires Windows 11 build 10.0.22621.2338 or newer, at least 50 GB of free space and local administrator rights; C: cannot be designated, an existing volume cannot be converted; block cloning on Dev Drive is supported from 24H2; Windows uses NTFS by default for the system drive and most non-removable drives ([source](https://learn.microsoft.com/en-us/windows/dev-drive/)). So the app can only *use* an existing ReFS volume, not create one [INFERENCE]. The capability must be probed at runtime (a single-cluster clone, or the `check_reflink_support` call of the `reflink-copy` 0.1.33 crate, which also provides block-range cloning with `ReflinkBlockBuilder` — [source](https://docs.rs/reflink-copy/latest/reflink_copy/)), not inferred from the file system's name [INFERENCE]. `copy_file_range` is no substitute for this: it does not guarantee sharing and silently falls back to a physical copy ([source](https://man7.org/linux/man-pages/man2/copy_file_range.2.html)), which is fatal for a 50 GB tail [INFERENCE].

### 2.3 The block-aligned reflink splice

**The block-aligned hybrid save is feasible — where a clone primitive exists [INFERENCE, no published implementation].** Let B be the block size, p the edit position, Δ the net length change, N the file size; a = ⌊p/B⌋·B, s = the first block boundary after the end of the replaced span. The range [0, a) is cloned; physically a "bridge" is written: old bytes [a, p) + new content + old bytes up to s + w bytes of whitespace, where w ∈ [0, B − 1] is chosen so that the bridge length is a multiple of B; the tail [s, N) is cloned to destination offset s + D, D = Δ + w, which is a multiple of B. On Linux the EOF exception allows the tail's last partial block; on ReFS the last partial cluster must be written physically (whether ReFS in practice accepts a rounded-up final range: [UNCONFIRMED]). Physical I/O ≈ |new content| + at most 2·B. For 50 GB on ReFS this is at least 13 FSCTL calls (< 4 GB per call) [INFERENCE]. The recipe: new file on the same volume → clones → bridge → flush → atomic rename; a crash before the rename leaves the original untouched.

### 2.4 Whitespace padding to a block boundary

**Whitespace padding bridges the 4 KB / 64 KB conflict, but does not create a primitive.** Per RFC 8259, whitespace (0x20, 0x09, 0x0A, 0x0D) is allowed before and after the six structural characters, and at the beginning and end of the text ([source](https://www.rfc-editor.org/rfc/rfc8259)); since every inserted or replaced value borders a structural character or the end of the document, there is always a legal place next to the bridge — never inside a number, literal or string [INFERENCE]. The cost is at most B − 1 bytes of growth per edit (≤ 4095 B at 4 KiB, ≤ 65,535 B at 64 KiB); 10,000 growing edits average ≈ 20 MB (4 KiB) or ≈ 320 MB (64 KiB) of whitespace [ESTIMATE], which only a full rewrite reclaims, but later nearby edits can consume it as slack. Roughly +2 extent boundaries arise per save [INFERENCE]. On NTFS and APFS the padding does not help with insertion, because there is nothing to align: there it only enables zero-shift (shrinking, same-length) in-place writes [INFERENCE]. In NDJSON the padding should be spaces or tabs within the line, not newlines [INFERENCE].

### 2.5 Timing and prior art

We found no 50 GB `FICLONERANGE` or `FSCTL_DUPLICATE_EXTENTS_TO_FILE` measurement. Reflink time grows with the number of extents: on XFS roughly 10–11 s per reflink at about 850,000 extents [SNIPPET; lore.kernel.org returned 403, the attribution to the thread is approximate] ([source](https://lore.kernel.org/all/20201230062836.GA2695485@onthe.net.au/T/)); a sub-second clone for a freshly written, mostly contiguous 50 GB file is an extrapolation, not a measurement [INFERENCE]. The pattern itself is proven in production: Veeam Fast Clone builds large files from cloned ranges of old files the same way on ReFS and XFS [SNIPPET] ([source](https://helpcenter.veeam.com/docs/vbr/userguide/backup_repository_block_cloning.html)). We found no editor that saves text or JSON with reflink or insert-range — absence is not evidence.

**Later live confirmation on ReFS [OWN MEASUREMENT].** A later live test of the implemented splice confirmed the estimate at 1 GiB scale: on a ReFS Dev Drive with 4 KiB clusters, a 1 GiB minified JSON file with a small growing edit (+~450 B) was rewritten by reflink in 273 ms (splice + flush + commit point + rename + reopen combined), with 8.1 KiB physically written and 1.0 GiB cloned; the volume's free space showed no lasting extra consumption (a temporary ~1 GiB dip recovered within 6–20 s). Details: docs/ARCHITECTURE.md §11.4 and §12. The 50 GB timing is still unmeasured.

### 2.6 Insert-range (ext4, XFS)

**[INFERENCE]** `fallocate(INSERT_RANGE, s, D)` → write the bridge → `fsync`: no second file, the cost is proportional to the number of extents after s, but it is not crash-atomic — a crash between the insert and the bridge write leaves a hole of zeros (invalid JSON), and an interrupted shift leaves a partially shifted tail. On XFS the shift is a loop of rolled transactions under exclusive IO and mmap locks ([source](https://raw.githubusercontent.com/torvalds/linux/master/fs/xfs/xfs_bmap_util.c)); there is no documented claim about the crash atomicity of the whole operation. On XFS the 1a recipe is strictly safer.

### 2.7 Hard walls: what does not work on today's OSes and file systems

**When saving, nobody gets around physics.** Hex Fiend v2 saves a single byte inserted at the start of a 340 MB file in 22 seconds, without temporary disk space ([source](https://ridiculousfish.com/blog/posts/im-bringing-hexy-back.html)); according to WinHex, a temporary file is "unavoidable" when the file size changes ([source](https://documentation.help/WinHex-X-Ways/topic11.htm)). We found no editor that avoids an O(tail) save on an ordinary file system.

| Wall | What is behind it | The least bad bounded variant |
|---|---|---|
| Length-increasing edit without slack on NTFS, APFS, ext4 without reflink | No insert-range, no range clone; the tail moves physically. At a uniformly random position, an expected 25 GB of 50 GB: ≈ 50 s at 500 MB/s, ≈ 170 s at 150 MB/s; at 1% from the end, 500 MB ≈ 1–3 s [ESTIMATE] | Not a recommendation, just what remains: the edit lives in the sidecar; if the .json itself must carry it, **a single batched, in-place tail shift from the earliest growing edit** (I/O = N − p, without temporary space), back to front, with a durable progress pointer (if the chunk ≤ Δ, the destination does not overlap the not-yet-copied source), with unmap/pread, with exclusive open. During the shift the file is invalid JSON [INFERENCE; not implemented or measured]. Copying the whole file to a .tmp is always N bytes and N free space — not recommended |
| Multiple mixed-sign edits in one in-place save | Later pieces may reference bytes to be overwritten; Hex Fiend solves this with a dependency graph, strongly connected components and topological order, growth first, truncation last ([source](https://raw.githubusercontent.com/HexFiend/HexFiend/master/framework/sources/HFByteArray_FileWriting.m)) — that is not crash-atomic either [INFERENCE] | The same, with an intent journal; per the index analysis (§5), Δ ≠ 0 in-place rewriting without this ordering is forbidden |
| Minified / compact input | 0 bytes of inter-token whitespace [OWN MEASUREMENT]; even `true` → `false` (+1 B) is growth | Same-length and shrinking edits in place (the file is then no longer strictly minified); S1 un-escape, if the producer escaped; previously deposited padding |
| "A real, contiguous .json for the external program, without copying" on Windows | ProjFS and Cloud Files hydrate; without a driver there is no range serving | Pipe/stdout for sequential consumers; on ReFS a cloned real file |
| Multi-block atomic overwrite | No API on Windows and macOS; device promises are not reliable either | Undo log, with blocks aligned to 4 KiB |
| Isolation from external readers during in-place writes | A byte-range lock does not stop the mapped view ([source](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-lockfileex)) | A single write of at most a few MiB → a millisecond window |
| Unbalanced text edit in < 1 ms | String parity and depth are thrown off up to EOF | Draft buffer + validated value-level commit |

## 3. Why a VFS / projection approach cannot finish the job

The idea: keep the edit outside the file and present external programs a virtual, already-edited file. On Windows every built-in mechanism turns out to be a disguised full copy.

### 3.1 Projection mechanisms

| Mechanism | Ranges on demand, without materialization? | Privileges / driver | Verdict |
|---|---|---|---|
| Windows ProjFS | **No.** The provider's data is written to the local file system ("hydrated placeholder", [source](https://learn.microsoft.com/en-us/windows/win32/projfs/providing-file-data)); the maintainer in 2021: "The API is designed to support partial hydration, but the platform doesn't do it right now." — no answer to the 2024 follow-up question ([source](https://github.com/microsoft/ProjFS-Managed-API/discussions/72)) | Optional component, elevated `Enable-WindowsOptionalFeature … Client-ProjFS` ([source](https://learn.microsoft.com/en-us/windows/win32/projfs/enabling-windows-projected-file-system)) | Excluded. Opened for writing it becomes a "full file", detached from the provider's view ([source](https://learn.microsoft.com/en-us/windows/win32/projfs/cache-state)). 24H2/25H2 status: [UNCONFIRMED] |
| Cloud Files API | **No.** "CF_HYDRATION_POLICY_PARTIAL policy is not currently supported"; with PROGRESSIVE the platform pulls down the full content in the background ([source](https://learn.microsoft.com/en-us/windows/win32/api/cfapi/ne-cfapi-cf_hydration_policy_primary)) | `cldflt.sys` NTFS only; sync root registration, Explorer node ([source](https://learn.microsoft.com/en-us/windows/win32/cfapi/build-a-cloud-file-sync-engine)) | Excluded |
| WinFsp | Yes [INFERENCE; the `Read` callback signature from memory, not fetched] | Kernel-mode FSD; GPLv3, otherwise a commercial license: 6,000 USD / 3 years for organizations ([source](https://github.com/winfsp/winfsp), [source](https://winfsp.dev/com/)); the `winfsp-sys` crate license is GPL-3.0 ([source](https://docs.rs/crate/winfsp-sys/0.2.2+winfsp-2.0/source/Cargo.toml)) | Not recommended: external driver installer + license burden for a lightweight app |
| Dokany | Yes [INFERENCE] | `dokan3.sys` kernel driver, LGPL ([source](https://github.com/dokan-dev/dokany)); the last release of the `dokan` Rust crate is 2022-12-08 ([source](https://docs.rs/dokan/latest/dokan/)) | Not recommended |
| WebDAV loopback | — | Built in | Dead: the WebClient file size limit stops at 4 GB ([source](https://learn.microsoft.com/en-us/archive/blogs/robert_mcmurray/webdav-redirector-registry-settings)) |
| Linux FUSE | Yes; in cached mode every mmap mode is supported ([source](https://docs.kernel.org/filesystems/fuse/fuse-io.html)) | `fusermount3` setuid root, a normal user can mount ([source](https://github.com/libfuse/libfuse)); `fuser` 0.19.0, MIT ([source](https://docs.rs/fuser/latest/fuser/)) | Realistic, read-only, opt-in; not in v1 |
| FUSE passthrough (6.9) | Not usable: one backing fd per opened file, not per range; requires `CAP_SYS_ADMIN` ([source](https://docs.kernel.org/filesystems/fuse/fuse-passthrough.html)) | — | Excluded |
| macFUSE kext | Yes | On Apple Silicon, Recovery → Reduced Security + two reboots ([source](https://github.com/macfuse/macfuse/wiki/Getting-Started)) | Unacceptable installation friction |
| macFUSE FSKit / FUSE-T | Yes | Without a kext; FSKit: "I/O performance … is not on par" ([source](https://github.com/macfuse/macfuse/wiki/FUSE-Backends)); FUSE-T: local NFSv4 server, license contradictory across sources ([source](https://github.com/macos-fuse-t/fuse-t)) | At most if installed by the user |
| macOS FileProvider | Partial download exists (macOS 12.3+, [source](https://developer.apple.com/documentation/fileprovider/nsfileproviderpartialcontentfetching.md)), but the system replicates on disk ([source](https://developer.apple.com/documentation/fileprovider/nsfileproviderreplicatedextension.md)) | Signed app + app extension | Excluded |
| Named pipe / stdout | Sequentially, yes | None | **Recommended** |

### 3.2 Projection does not pay off on the consumer side either

The VS Code model does not sync above 50 MB, `getValue()` throws above 256 M characters ([source](https://raw.githubusercontent.com/microsoft/vscode/main/src/vs/editor/common/model/textModel.ts)), and a loaded file takes roughly its file size in memory ([source](https://code.visualstudio.com/blogs/2018/03/23/text-buffer-reimplementation)) — it does not open 50 GB on any file system [INFERENCE]. Python's `json.load` reads the whole file with `fp.read()` ([source](https://raw.githubusercontent.com/python/cpython/main/Lib/json/__init__.py)); `jq` processes whitespace-separated values one by one, and for large input in `--stream` mode ([source](https://jqlang.org/manual/)). Realistic consumers are therefore sequential, and the pipe serves them just as well [INFERENCE]. A real file object is only needed by third-party mmap readers.

What projection would have provided — the edited content without rewriting the original — is delivered inside the app by the piece table and the sidecar journal (§5.2, §6.1); external programs get a sequential export, and the .json itself is updated only through the write paths of §2 and §4.

## 4. Whitespace borrowing and NDJSON

20–80% of pretty-printed JSON can be stolen, 0 bytes of minified.

### 4.1 How much whitespace there is

**Whitespace outside strings, as % of the file's bytes [OWN MEASUREMENT]**

| Corpus | indent 2 | indent 4 | tab | Python default, single-line | compact |
|---|---|---|---|---|---|
| twitter-like synthetic | 38.0 | 53.0 | 26.2 | 7.4 | 0 |
| GeoJSON-like synthetic | 70.5 | 82.2 | 56.2 | 7.9 | 0 |
| catalog-like synthetic | 50.1 | 65.1 | 36.4 | 9.0 | 0 |
| log records in one array | 21.2 | 31.4 | 14.9 | 6.2 | 0 |
| real: 204 npm JSON files concatenated | 24.8 | 37.4 | 16.4 | 4.5 | 0 |

Per 64 KiB block this is 13,899–46,203 B with indent 2, 20,584–53,849 B with indent 4, 9,750–36,806 B with tabs, 2,962–5,887 B with Python default spacing, and 0 B in compact [OWN MEASUREMENT]. Calculated from published pairs: `mesh.pretty.json` 1,577,353 B versus the 723,597 B `mesh.json` → 54.1% removable; `google_maps_api_response` 26,102 → 11,812 B → 54.7%; `twitter_api_response` 15,253 → 10,075 B → 33.9% (sizes: [source](https://api.github.com/repos/simdjson/simdjson-data/contents/jsonexamples); the pairs' identity is assumed from the file names, not verified byte for byte). The real twitter.json, citm_catalog.json and canada.json were not measured.

### 4.2 What can be stolen safely

**[INFERENCE from the RFC rules; local tests marked]**

| Level | Transformation | Verdict |
|---|---|---|
| W1 | Spaces/tabs between tokens (indentation, space after `:` and `,`, trailing spaces) | Primary mechanism; safe for every RFC parser ([source](https://www.rfc-editor.org/rfc/rfc8259)) |
| W2 | CRLF → LF (−1 byte per line) | Usable; leaves mixed line endings. Yield ≈ 1,705–2,641 B / 64 KiB [OWN MEASUREMENT] |
| W3 | Adding/removing LF | Avoid: rewrites the line numbering of the whole tail; forbidden inside an NDJSON record ([source](https://github.com/ndjson/ndjson-spec)) |
| S1 | `\uXXXX` → raw UTF-8, `\/` → `/` | Second level, opt-in; the only slack that can exist in a minified file (e.g. in Python `ensure_ascii=True` output — [source](https://docs.python.org/3/library/json.html)) |
| N1 | Rewriting numbers (`1` ↔ `1.0` ↔ `1e0`) | **Forbidden**: Python `json.loads('[1.0, 1, 1e0, 10E-1]')` → `[1.0, 1, 1.0, 1.0]` [OWN MEASUREMENT] |
| K1 | Duplicate keys, reordering members | **Not safe**: with duplicate names the behavior is "unpredictable" ([source](https://www.rfc-editor.org/rfc/rfc8259)) |

### 4.3 Cost model and measured rewrite regions

**Cost model: Δ bytes of growth ≈ Δ/ρ bytes rewritten** (ρ = stealable density). Check: twitter-like, indent 2, indentation density 0.319 → 4096 / 0.319 = 12,840 B, measured median 12,846 B [OWN MEASUREMENT]. The rewritten region is a single contiguous, unchanged-length range; nothing outside it moves, and the file length does not change — so the closing brackets cannot be damaged either.

**Forward-searching rewrite region S (bytes), median / p95, at 400 random edit points [OWN MEASUREMENT]**

| Style, stealable layer (corpus) | Δ = 16 | Δ = 256 | Δ = 4,096 | Δ = 10,240 |
|---|---|---|---|---|
| indent 2, indentation only (twitter-like) | 52 / 144 | 843 / 1,399 | 12,846 / 13,636 | 32,025 / 33,293 |
| indent 4, indentation only (twitter-like) | 31 / 86 | 490 / 969 | 8,401 / 9,247 | 21,122 / 22,102 |
| tab, indentation only (twitter-like) | 103 / 248 | 1,374 / 1,829 | 21,578 / 22,797 | 53,967 / 55,546 |
| indent 2, indentation only (real npm) | 84 / 321 | 1,294 / 4,082 | 20,689 / 50,990 | 49,964 / 102,413 |
| Python default single-line (twitter-like) | 219 / 368 | 3,449 / 3,651 | 55,393 / 55,939 | 138,476 / 139,420 |
| Python default NDJSON (305 B/line) | 256 / 316 | 4,341 / 4,513 | 69,352 / 70,352 | 173,203 / 175,128 |
| compact / minified | none | none | none | none |

A typical scalar edit (Δ ≤ 16 B) in any pretty style stays within a single 4 KiB cluster; 10 KiB of growth in 2- and 4-space styles fits in a 64 KiB window, but fully flushes some 1,129 lines to the left [OWN MEASUREMENT / own arithmetic]. The p95 tail of the real corpus (51 KiB at Δ = 4,096 versus the 20.7 KiB median) shows the local density holes: around a long line without whitespace (base64, an embedded minified sub-document) the density is ≈ 0, whatever the file average. The measurement was made on synthetic data and a small real corpus; real 10–50 GB files must be sampled with the same method before thresholds are fixed.

### 4.4 Controlled overflow and the stealing order

**Controlled overflow = a list-labeling policy, without a guarantee.** "Shift to the next block with enough slack" is the packed-memory-array idea; an O(log² n) relabeling bound is only known with m = (1 + Θ(1))·n gaps ([source](https://arxiv.org/abs/2203.02763)). A pretty-printed file is a random PMA, but the app can only replenish gaps by rewriting, with minified input the density is 1.0, and the amortized bound hides rare O(n) rebalances — which is exactly the 50 GB rewrite [INFERENCE]. Therefore: stealing order (1) padding left by an earlier shortening in the edited line, (2) trailing spaces, (3) the `\r` of CRLF, (4) the space after `:`, (5) indentation, whole levels at a time, from the consecutive lines closest to the edit, (6) never LF or a byte inside a token; hard cap of a 1–4 MiB region, beyond that an honest "cannot be saved in place" → class C [engineering judgment from the notes]. Every shortening deposits slack exactly where the user is working; this is the JSON equivalent of the B-tree fill factor ([source](https://www.postgresql.org/docs/current/sql-createtable.html)) and ID3v2 padding ([source](https://mutagen-specs.readthedocs.io/en/latest/id3/id3v2.4.0-structure.html)), whose only neutral filler is whitespace. We found no JSON editor working with whitespace borrowing (no targeted tool search was run).

### 4.5 NDJSON: the favorable case, with three real extras

| Operation | Solution | Risk |
|---|---|---|
| Edit a record, new length ≤ old | Overwrite + 0x20 padding before the LF; legal, because `JSON-text = ws value ws` ([source](https://www.rfc-editor.org/rfc/rfc8259)) | Only consumers that work with lines at the byte level (`}$` regex, line hash). Python `json.loads` and Node `JSON.parse` accept the padded line [OWN MEASUREMENT] |
| Delete | The record **and its newline** overwritten with spaces: `A\n␠…␠C\n` — no empty line, the order is preserved [INFERENCE, own design] | Later records' line numbers drop by one (in-memory renumbering); the surviving line gets longer — DuckDB's `maximum_object_size` defaults to 16,777,216 B ([source](https://duckdb.org/docs/stable/data/json/loading_json)); whether whitespace counts toward it is [UNCONFIRMED] → cap per neighbor |
| Empty / whitespace-only line as a tombstone | **Not** universally safe: per jsonlines.org an empty line is not valid ([source](https://jsonlines.org/)), per the ndjson-spec the parser "MAY" ignore it ([source](https://github.com/ndjson/ndjson-spec)); Python and Node throw an error [OWN MEASUREMENT]; pandas filters it out ([source](https://github.com/pandas-dev/pandas/blob/main/pandas/io/json/_json.py)) | DuckDB, ClickHouse, Spark, BigQuery behavior [UNCONFIRMED] |
| Delete + new version at EOF | One small overwrite + one append | The record moves to the end: for logs, event streams, offset-tracking tailers this is a semantic change → only an explicit per-file opt-in |
| Append | Always cheap | The view does not see it until remap; see §6.3 |
| Preemptive padding | 16–32 B or ≈ 10% spaces at the end of a record the app rewrites or appends | On a 300 B record, 30 B covers most scalar edits [ESTIMATE] |

Chunked NDJSON (64–256 MiB chunk files) is legitimate, but compared to the user's single standard file it is cheating: it can be an explicit "split for editing" feature, not a transparent save strategy [INFERENCE].

### 4.6 A single deeply nested document

By comparison, a single deeply nested document gets comma and bracket bookkeeping: when deleting an element, the value and **exactly one** adjacent comma must be overwritten with spaces (`[a,,c]` and `[a,]` are invalid). In exchange it has two cheap cases: in-place deletion (zero bytes move, the hole becomes local slack), and every operation near EOF — appending to the top-level array is an overwrite of the closing `]` with a few tens of bytes plus the new data. For a top-level object or an array declared order-independent, "blank in place + reinsert before the closing bracket" is the equivalent of tombstone + append; it cannot be applied to more deeply nested values, because JSON has no indirection [INFERENCE].

## 5. Coordinate layers: translation instead of transformation

The index should not be transformed but left unchanged.

### 5.1 Why the Skeleton is not shifted

A natural requirement is to shift the absolute-offset Skeleton by +Δ in < 1 ms after an edit. It is not worth doing at all. The raw "add Δ to every later offset" at 50 GB is 762,939 checkpoints × 16 B = 12.2 MB plus rewriting up to 200,000 container structs, at 5–10 GB/s memory throughput ≈ 3–6 ms on the UI thread — missing the target by 3–6×, and it cannot fix the `line_table` at all, because its key (offset / stride) is implicit in the array index [ESTIMATE; the sizes: ARCHITECTURE.md §3.4, lines 181–184, [PROJ]].

### 5.2 The piece table and the durable sidecar

**The piece table is textbook; the novelty is the durable sidecar.** The original buffer is read-only, the add buffer is append-only and typically backed by a temporary file; Bravo, Word and VS Code use it ([source](https://en.wikipedia.org/wiki/Piece_table)). VS Code's warning is the scaling limit: many thousands of edits produce thousands or tens of thousands of nodes ([source](https://code.visualstudio.com/blogs/2018/03/23/text-buffer-reimplementation)). We found no shipped editor that preserves the piece table across sessions as a sidecar; the closest prior art is Word "fast save" and the Oberon piece chain.

### 5.3 Plan A+C: two coordinate spaces, one sorted delta map

**[INFERENCE; no external source describes the combination for a JSON index]** The Skeleton stays immutable in original space; the piece list doubles as a length-based description of the change from the original to the logical. For every surviving original offset o, `logical(o) = o + cumΔ(o)`. A container after the edit gets +Δ on both its `start` and `end` (it shifts); the container enclosing the edit does not on its `start`, but does on its `end` (it grows) — in neither case is anything written into the Skeleton. The mapping is monotonic, so the existing `partition_point` searches are untouched: one translation per query, not per probe. The patterns are established: immutable buffers in which elements never move ([Crowley](https://www.cs.unm.edu/~crowley/papers/sds/node15.html)); a line index computed once per buffer + a mutable piece tree ([VS Code](https://code.visualstudio.com/blogs/2018/03/23/text-buffer-reimplementation)); lazily resolved (insertion id, offset) anchors ([Zed](https://zed.dev/blog/crdts)); positions valid per version with `mapPos` ([CodeMirror](https://codemirror.net/docs/ref/)); placeholder blocks storing only (offset, length) ([Tatham](https://sources.debian.org/data/main/t/tweak/3.02-4/btree.html)).

### 5.4 Which structure would be invalidated by what, and what becomes of it

| Structure | Raw effect of an [a, b) → new text edit | In plan A+C |
|---|---|---|
| `Checkpoint.offset`, `BigContainer.start` after a | +Δ, global suffix | Not written; translated at query time |
| `BigContainer.end` of large ancestors | +Δ, O(depth) | Not written; `logical(end)` is automatically correct |
| `Checkpoint.ordinal` in the same large container, `child_count` | ±Δchildren | Small per-container (original position, Δchildren) list |
| `line_table` | Values change by Δnewlines **and** the stride grid shifts | The original part from the unchanged table, + `cumΔnewlines` from the piece list; the table must be rewritten into explicit (offset, newlines) pairs (+0.4 MB at 50 GB [ESTIMATE]) |
| Checkpoint / large container falling into [a, b) | Dead | Tombstone test after the search; O(log) re-search |
| Order and `u32` indices of the `containers` Vec | A sorted insert of a new large container would renumber everything | Overlay: index ≥ base length, secondary anchor → index map; no renumbering until save |
| `ParseError.offset`, search results, `NodeRef::Small` | +Δ | Stored as anchors, resolved on use |
| Ordinals in `Exp.kids`, `refs` keys, `view.selected` | Later siblings shift by Δchildren | A new "splice children" operation in `RowModel`; `refs` is a cache, droppable |
| pread page cache, mmap | — | Untouched, because the piece layer sits **above** the physical `Source` |

### 5.5 Alternative data structures

**Verdict on the candidate data structures [INFERENCE]**

| Variant | Why not (now) |
|---|---|
| Fenwick tree over checkpoint gaps | Prefix sum, point update and rank query in O(log n), but it does not handle inserting/deleting elements ([source](https://en.wikipedia.org/wiki/Fenwick_tree)); moreover, checkpoints are per-container Vecs (`skeleton.rs:38` [PROJ]), so every later container would have to be touched |
| Container-relative offsets (Roslyn/rowan style: width stored, position on descent — [source](https://ericlippert.com/2012/06/08/red-green-trees/)) | Elegant, O(depth), but it rewrites `Skeleton`, `SkeletonDelta`, `BigLookup`, `locate`; chains 10⁵–10⁶ deep are tested, and summing along ancestors is a danger there |
| Counted B+ tree / SumTree ([source](https://www.chiark.greenend.org.uk/~sgtatham/algorithms/cbtree.html), [source](https://zed.dev/blog/zed-decoded-rope-sumtree)) | Best asymptotics, free snapshots; +≈ 1.2 MB full, ≈ 17.4 MB at 70% fill [ESTIMATE]; the biggest refactor. Worth it if the number of edits between two saves goes above ~10⁵ — and even then replacing the piece list with a tree is enough |
| Interval tree over the `BigContainer` ranges | Unnecessary: containers are strictly nested, the set of enclosing ones is the `parent` chain |
| Lazy range-add (+Δ to every index ≥ i) | Per-array, the same "every later container" problem; if the label is keyed by file position, that is exactly the delta map above |

### 5.6 Why < 1 ms fits

1000 edits are at most 2001 pieces, ≈ 64 KB; a binary search is ≈ 11 probes, 20–40 ns; a few hundred translations per frame are 10–40 µs, at most ~5% of today's 0.47–0.83 ms (mmap) scroll frame CPU [ESTIMATE; the frame numbers: ARCHITECTURE.md §9, lines 392–397, [PROJ]]. Per edit: validating the new text (≤ ~0.5 ms / MiB, above that a worker), add-buffer append + list splice, if needed an ordinal delta and an overlay checkpoint, `RowModel` splice and `version` bump, undo entry — the steps after validation are microseconds [ESTIMATE]. The next frame reparses the visible window via the existing lazy path (0.4 µs–130 µs for today's equivalents, [PROJ] measurement). Structural memory overhead at 10,000 edits ≈ 2–4 MB [ESTIMATE]. **None of these times are measured.**

### 5.7 Precondition: balanced, value-level commits

If an edit replaces a whole number of complete JSON values or members (with their separators) with a whole number of complete ones, the lexer state, bracket depth and grammar state at the end of the edit are identical to before; the validity of checkpoints depends only on whether their starting byte survived — they have no stored parser state to update [PROJ: `skeleton.rs:15-22`]. A lone `"` or bracket, however, changes the interpretation up to EOF (in NDJSON up to the next `\n`): reindexing is 50 GiB / 2 GiB/s ≈ 25 s warm, minutes cold [ESTIMATE from the project's §11 numbers]. Therefore free typing happens in a draft buffer for a single value/member/line, and the piece list only changes if the new text parses as exactly the expected production. Tree-sitter, by contrast, eagerly shifts the old tree, then reparses ([source](https://tree-sitter.github.io/tree-sitter/using-parsers/3-advanced-parsing.html)) — that is the equivalent of the raw shift, good at save time, not per edit.

### 5.8 Size-class transitions

**[INFERENCE]** The thresholds need not hold exactly after an edit: a longer checkpoint gap is slower but correct; a "large" container shrunk below T is always correct. Two hard rules must be restored locally, with an overlay, by the edit operation: a container growing beyond the window budget (640 KiB, `config.rs:87-92` [PROJ]) must be promoted, and the sibling after a child that can no longer be scanned past within the window needs a checkpoint — otherwise the navigator silently returns no children (`nav.rs:213-219` [PROJ]). A large paste gets its own mini-index in add-buffer coordinates.

### 5.9 Rebasing after a real save

The index can be rebased without rescanning: a single linear merging pass (o → o + cumΔ(o), merging in the overlay, dropping tombstones), ≈ 28 MB read + write, 5–20 ms on a worker thread [ESTIMATE] — a one-time cost, after which the finished Skeleton is swapped in at once. The `line_table` in stride-keyed form does not survive this: for ~47,684 entries, newline counting over half a stride on average would mean ≈ 25 GB of scanning [arithmetic]; that is why it has to switch to explicit pairs. With only Δ = 0 in-place writes, no rebase is needed.

### 5.10 Known limits

Zero-copy subtree moves break monotonicity and anchor uniqueness (not in v1); search must iterate over pieces and emit anchors; a densely edited region scrolls at pread speed (1.09–1.21 ms p95 [PROJ]), because a window spanning a piece boundary must be copied (≤ 704 KiB, 50–100 µs [ESTIMATE]). Unresolved rule: editing behind `indexed_until`, in a still-open (`OPEN_END`) container — the simplest is to forbid it.

## 6. Crash safety and mmap

Unmap or pread is mandatory around the app's own writes, and every write to the .json needs a journal.

### 6.1 Power loss in the sidecar model

**[INFERENCE]** On open, replay up to the first bad or truncated record, truncating there. The durability point is `FlushFileBuffers` — per the documentation, calling it after every small write is inefficient for bulk writes ([source](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-flushfilebuffers)), but at an interactive editing pace it is affordable for a few KB. The real risk is not the journal but the base file changing underneath the journal: the header needs an identifier (size + mtime + `FILE_ID_INFO` volume serial number and 128-bit FileId — [source](https://learn.microsoft.com/en-us/windows/win32/api/winbase/ns-winbase-file_id_info)) and a sampled content hash; on mismatch the journal cannot be applied. While a journal is active, it is worth holding the base file open on Windows without `FILE_SHARE_WRITE`.

### 6.2 In-place writes: always journal

SQLite does not assume atomicity of sector writes, only their linearity, and "powersafe overwrite" says nothing about the state of the written bytes ([source](https://www.sqlite.org/atomiccommit.html), [source](https://www.sqlite.org/psow.html)); PostgreSQL's `full_page_writes` exists for the same reason ([source](https://www.postgresql.org/docs/current/runtime-config-wal.html)). In shifted JSON text, a mix of old and new sectors at the seam is typically invalid, but can also be silently valid and wrong (e.g. duplicated digits) [INFERENCE]. The undo log order [INFERENCE, modeled on SQLite's rollback journal]: sidecar header (target identifier, region offset, length, pre- and post-image checksums) + pre-image + a "complete" marker written last → sidecar flush → overwrite the region in a single write → main file flush → delete the sidecar (commit point). Recovery: missing sidecar = clean; invalid sidecar = the main file was not touched; valid sidecar = if the region checksum is the post-image's, done; otherwise write back the pre-image (idempotent). Undo is preferred over redo: the pre-image is in memory anyway, and "saved" is true when the .json itself is durable. Journaling full blocks aligned to 4 KiB also covers devices without PSOW. An external reader gets no isolation during the write; a third party does not know about the sidecar.

### 6.3 Writes alongside a live mapping on Windows

**Windows 11 25H2, NTFS, read-only whole-file view, opened the way memmap2 does [EXP]**

| Operation on the mapped file | Result |
|---|---|
| Second handle with `GENERIC_WRITE`, same-length `WriteFile` (buffered, and `FILE_FLAG_NO_BUFFERING` + `WRITE_THROUGH`) | Succeeds; the view showed the new byte immediately |
| Append past EOF; `SetEndOfFile` grow | Succeeds; the view's length is unchanged |
| `SetEndOfFile` shrink (even to exactly the originally mapped size); `TRUNCATE_EXISTING`; `CREATE_ALWAYS` | 1224 `ERROR_USER_MAPPED_FILE` |
| `MoveFileExW(tmp → target, REPLACE_EXISTING)` while our own file handle is open | 5 `ERROR_ACCESS_DENIED` |
| `ReplaceFileW`; `FileRenameInfoEx` with POSIX semantics | Succeeds; the view shows the old content, a new open sees the new file |
| `DeleteFileW` | Succeeds; the name disappears immediately, the view stays readable |
| Foreign handle without `FILE_SHARE_DELETE` on the target | POSIX rename swap 32, `ReplaceFileW` 32, `MoveFileExW` 5, rename-aside and delete 32 |

Do not design around the observed leniency: per Microsoft, a mapped file and `ReadFile`/`WriteFile` "are not necessarily coherent" ([source](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-createfilemappingw)), and every view must be torn down before `SetEndOfFile` ([source](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-setendoffile)); per the kernel rule there is no truncation if anyone references the data section and the new size is ≤ the current one ([source](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/nf-ntifs-mmcanfilebetruncated)). None of the rows were tested on ReFS.

### 6.4 The decisive argument is not Windows but Rust

Every file-based constructor of memmap2 is `unsafe` because later modification of the file "in or out of process" is UB ([source](https://docs.rs/memmap2/latest/memmap2/struct.Mmap.html)); redb 2.0.0 even removed its mmap backend because its correctness could not be proven ([source](https://github.com/cberner/redb/blob/master/CHANGELOG.md)). So no slice derived from an `Mmap` may be alive during the app's own write: either unmap → write → remap, or pread mode for the duration of the write [INFERENCE]. On Windows memmap2 holds a duplicated file handle until `Drop` ([source](https://github.com/RazrFalcon/memmap2-rs/blob/master/src/windows.rs)), so for our own atomic swap, Rust ≥ 1.85 `std::fs::rename` (first `FileRenameInfoEx` + POSIX semantics — [source](https://github.com/rust-lang/rust/pull/131072)) or `ReplaceFileW` works; a manual `MoveFileExW(REPLACE_EXISTING)` does not [EXP + INFERENCE]. External writers remain a hole on all three OSes; on Windows there is only one real mitigation: opening the mapped file without `FILE_SHARE_WRITE` (Rust's default is READ + WRITE + DELETE sharing — [source](https://doc.rust-lang.org/std/os/windows/fs/trait.OpenOptionsExt.html)), at the price that no other tool can modify it meanwhile [INFERENCE].

### 6.5 Remap is cheap, unmap is not free

**[EXP]** Mapping ≈ 0.09–0.12 ms regardless of size; `UnmapViewOfFile` with 100 MiB of resident pages 10.5–20 ms on a normal file; re-touching ≈ 1 µs/page, i.e. the cache survives. Outlier: on a 50 GiB sparse file with 100 MiB of resident pages scattered at a 2 MiB stride, unmap takes 291 ms. To do: create the new view on the UI thread, drop the old one on a worker thread [INFERENCE]. No measurements on Linux and macOS.

### 6.6 Unix

**[FACT from the man pages; not tested]** With `MAP_PRIVATE` it is unspecified whether later file changes are visible; accessing a page past the end of the mapped file is `SIGBUS` ([source](https://man7.org/linux/man-pages/man2/mmap.2.html)); `rename(2)` is an atomic swap, open descriptors are unaffected ([source](https://man7.org/linux/man-pages/man2/rename.2.html)) — the mapping stays on the old inode, stale until remap [INFERENCE]. For in-place writes `MAP_SHARED` sees the same page cache, but the UB is the same. macOS mmap–`write` coherence from an Apple source [UNCONFIRMED].

### 6.7 Durability and torn writes

`FlushViewOfFile` alone is not durable; `FlushFileBuffers` is needed after it ([source](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-flushviewoffile)). `ReplaceFileW` combines several steps, with documented half-done states — on error 1176 without a backup name the replaced file no longer exists ([source](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-replacefilew)) —, so by its own documentation it is not crash-atomic; the single-step rename swap is the better primitive, but we found no Microsoft statement on its crash atomicity on NTFS [UNCONFIRMED]. On Linux `fsync(file)` → `rename` → `fsync(directory)` ([source](https://man7.org/linux/man-pages/man2/fsync.2.html)); on macOS `fsync` may leave the data in the drive cache, `F_FULLFSYNC` is needed ([source](https://leancrew.com/all-this/man/man2/fsync.html)). Nothing above a single logical block is guaranteed atomic, and 13 of 15 tested SSDs showed surprising failures under power faults ([source](https://www.usenix.org/conference/fast13/understanding-robustness-ssds-under-power-fault)). Linux `RWF_ATOMIC` is narrow: only `O_DIRECT`, power-of-two size, aligned offset ([source](https://man7.org/linux/man-pages/man2/pwritev2.2.html) — here from 6.11; the other note could only confirm the file-system-level interface for 6.13: [source](https://lwn.net/Articles/1009298/)); we found no Windows or macOS equivalent. An application-level journal is needed for process crashes too: a multi-step edit interrupted halfway is also half-done on disk [INFERENCE].

### 6.8 Detecting external changes

`ReadDirectoryChangesW` reports the last write time only when written to disk, with a "sufficiently flushed" cache ([source](https://learn.microsoft.com/windows/win32/api/winbase/nf-winbase-readdirectorychangesw)); inotify does not report modifications made through mmap ([source](https://man7.org/linux/man-pages/man7/inotify.7.html)); after an external delete or atomic swap the view shows the old content without error [EXP]. These are therefore signals, not proof: before every in-place write, the identifier, size and time of our own handle and of a fresh open by path must be compared, and the checksum of the pre-image of the region to be overwritten must be matched [INFERENCE].

## 7. Open questions and conclusions

### 7.1 Open questions

| Gap | Why it matters for the go/no-go decision | Cheapest experiment |
|---|---|---|
| What share of the real 10–50 GB target files is pretty-printed, and what is the length distribution of edits (same / shrinking / small growth) | This decides whether class B is worth building; anecdotally, large exports are minified or NDJSON (without a source) | Sample the whitespace density of 1000 random 64 KiB blocks on 5–10 representative files with the note's measurement method |
| All `EditMap` times are estimates | The "< 1 ms" claim rests on this | Microbenchmark: logical → anchor translation with 1000 and 10,000 pieces on the scroll path; materializing a 704 KiB window spanning a piece boundary |
| Can `parse_siblings` start directly after the opening bracket (deleted child-0 checkpoint) | If not, the edit operation must write an overlay checkpoint for the new first child | Read the part of `window/mod.rs` after line 330 + one unit test |
| ReFS / Dev Drive: cloning while a mapped view is alive on the target; the trailing partial cluster; 50 GB timing | The fast path's promise (sub-second save) is unmeasured; the test machine had no ReFS volume (a later 1 GiB live test: §2.5) | 50 GB Dev Drive VHD (admin needed) + measuring one splice with `reflink-copy` `ReflinkBlockBuilder` |
| Crash atomicity of the rename swap on NTFS; whether `FlushFileBuffers` flushes the device cache; durability of the sidecar's directory entry | Correctness of the journal protocol | Design the protocol to rely on none of them (pre-created sidecar, checksummed records); forced shutdown during writes in a VM, a few hundred repetitions |
| The WriteFile–view coherence and the sharing tables come from single runs on a single machine | If the app left the view open during writes after all, it would hinge on this — hence unmap/pread is mandatory | Need not be closed out if the unmap rule holds; otherwise repeat on ReFS, SMB, exFAT |
| NDJSON consumers: does whitespace count toward the record size limit (DuckDB, simdjson batch); empty lines under DuckDB/ClickHouse/Spark/BigQuery | Choosing the cap for delete-merging into the neighbor | A five-minute test per consumer with a line containing 20 MiB of spaces |
| Product decision: value-level or free-text editing; editing behind `indexed_until` | Changes the coordinate-layer design of §5 (island editing, or a visible stale state with background reindexing) | A decision, not an experiment |

Left open, but not affecting the proposed hybrid: ProjFS partial hydration on 24H2/25H2 (10-minute test: log `byteOffset` and `length` on a mid-file read on build 26200), availability of `Client-ProjFS` on the Home edition, numeric throughput of WinFsp/Dokany/FUSE, the release of the OpenZFS block-cloning default, and the Linux and macOS cells, which come exclusively from documentation and source reading.

### 7.2 Conclusions

The real innovation here is restraint: we move neither the bytes nor the index until we must, and we use JSON's only neutral filler as a free-space manager — every shortening edit deposits the reserve exactly where the next growth is most likely. The sidecar is the same object in three roles: the unsaved state, the crash journal and the index map. The order follows from this: first the `EditMap` and the journal (correct on every platform, for every format, does not touch the .json), then the write-through of classes A and D, and only with whitespace density measured on real files, class B — and the reflink fast path if a measurable part of the target audience works on Dev Drive or XFS/Btrfs.
