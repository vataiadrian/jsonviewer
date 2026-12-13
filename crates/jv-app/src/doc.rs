//! Full state of an open file: mmap, skeleton (built from deltas), row model, view.

use jv_core::bytes::ByteSource;
use jv_core::edit::{EditedSource, IndexView};
use jv_core::index::{ContainerKind, IndexEvent, IndexHandle, Skeleton, spawn_index_file};
use jv_core::nav::{ChildInfo, Doc, NodeRef};
use jv_core::rows::RowModel;
use jv_core::source::{Content, Mode, Source, detect_format, sniff_content};
use jv_core::window::Kind;
use jv_core::{CoreError, Format, IndexConfig};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::restore::Restore;
use crate::watch::FileStamp;

/// Parent kind, for a row's label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParentKind {
    Root,
    Object,
    Array,
}

/// Data of one visible row (computed only for the ~50 rows on screen).
#[derive(Clone, Debug)]
pub struct RowData {
    pub path: Vec<u64>,
    pub info: ChildInfo,
    pub parent: ParentKind,
    pub expanded: bool,
    /// A big container still growing during indexing.
    pub growing: bool,
}

#[derive(Default)]
pub struct View {
    pub top_row: u64,
    /// Sub-row pixel offset (0..row_h).
    pub frac: f32,
    pub selected: Option<Vec<u64>>,
    pub visible_rows: u64,
}

pub struct OpenDoc {
    pub path: PathBuf,
    /// The physical source plus the edits (logical byte source; identity when there are no edits).
    pub src: EditedSource,
    pub cfg: IndexConfig,
    pub skel: Skeleton,
    index: Option<IndexHandle>,
    pub index_error: Option<String>,
    pub rows: RowModel,
    pub(crate) refs: HashMap<Vec<u64>, NodeRef>,
    pub(crate) growing: Vec<(Vec<u64>, u32)>,
    pub view: View,
    pub opened_at: Instant,
    pub first_rows_after: Option<Duration>,
    pub indexed_after: Option<Duration>,
    auto_expanded: bool,
    /// Incremented on every change that can affect the visible rows.
    pub version: u64,
    cache: Option<(u64, u64, u64, Vec<RowData>)>,
    /// File content kind, from the first 8 KiB. For non-text the indexer does not start on its
    /// own.
    pub content: Content,
    pub(crate) notify: Arc<dyn Fn() + Send + Sync>,
    /// Size + mtime taken BEFORE opening — the change watcher compares against this.
    /// Taken beforehand so a concurrent write can cause at most a spurious alert, never a missed
    /// one.
    pub stamp: FileStamp,
    /// The file's id, length and time as this document read it: a save refuses a file another
    /// program changed or replaced since (same length included).
    pub base_id: Option<jv_core::edit::save::BaseId>,
    /// View restore in progress after a reload (F5).
    pub(crate) restore: Option<Restore>,
    /// Editing session (sidecar journal + the lock on the base file), see `editing.rs`.
    pub(crate) edit: crate::editing::EditState,
    /// Text view state (position, folds, cursor).
    pub text: crate::textview::TextState,
    /// Raw (editable) text view state: caret, selection, line index cache.
    pub raw: crate::rawview::RawState,
}

/// On open, wait at most this long for the first index delta.
const FIRST_DELTA_WAIT_MS: u64 = 25;

/// Copies to the clipboard (Copy value, Copy subtree, a text view selection) larger than this
/// many source bytes are refused whole, with a message: one rule for every path. A cut JSON
/// fragment on the clipboard is a trap, and rendering a selection runs on the UI thread.
pub const CLIPBOARD_LIMIT: u64 = 16 * 1024 * 1024;

/// Whether a plain Win32 path names what its `\\?\` form does: no part ends in a dot or a
/// space (a plain path drops them) and none is a reserved device name.
#[cfg(windows)]
fn plain_means_the_same(p: &str) -> bool {
    const DEVICES: [&str; 30] = [
        "CON",
        "PRN",
        "AUX",
        "NUL",
        "COM0",
        "COM1",
        "COM2",
        "COM3",
        "COM4",
        "COM5",
        "COM6",
        "COM7",
        "COM8",
        "COM9",
        "COM\u{b9}",
        "COM\u{b2}",
        "COM\u{b3}",
        "LPT0",
        "LPT1",
        "LPT2",
        "LPT3",
        "LPT4",
        "LPT5",
        "LPT6",
        "LPT7",
        "LPT8",
        "LPT9",
        "LPT\u{b9}",
        "LPT\u{b2}",
        "LPT\u{b3}",
    ];
    p.split('\\').skip(1).all(|part| {
        let stem = part.split('.').next().unwrap_or("").trim_end();
        !part.ends_with('.')
            && !part.ends_with(' ')
            && !DEVICES.iter().any(|d| d.eq_ignore_ascii_case(stem))
    })
}

/// `path` resolved to its one full spelling (long names, real case, no `..`), without the
/// `\\?\` prefix where a plain path says the same; `path` itself when it cannot be resolved.
pub fn long_path(path: &Path) -> PathBuf {
    let Ok(p) = std::fs::canonicalize(path) else {
        return path.to_path_buf();
    };
    #[cfg(windows)]
    {
        let s = p.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\")
            && rest.len() < 258
            && plain_means_the_same(rest)
        {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\")
            && rest.as_bytes().get(1) == Some(&b':')
            && rest.len() < 260
            && plain_means_the_same(rest)
        {
            return PathBuf::from(rest);
        }
    }
    p
}

impl OpenDoc {
    /// `mode`: mmap or pread (platform default: ARCHITECTURE.md §4). `notify`: called by the background indexer after
    /// every
    /// delta (wakes the UI, no polling).
    pub fn open(
        path: &Path,
        mode: Mode,
        notify: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, CoreError> {
        let opened_at = Instant::now();
        // One spelling per file (an 8.3 short name, `..`, case): its sidecar and spill file
        // are found whichever spelling opened it.
        let long = long_path(path);
        let path = long.as_path();
        // E2: roll back an interrupted in-place write BEFORE mapping the file.
        let recovered = crate::editing::recover_before_open(path);
        let stamp = FileStamp::of(path)?;
        // Before opening, like the stamp: a replacement in between makes a save refuse (safe),
        // never pass.
        let base_id = jv_core::edit::save::BaseId::of_path(path).ok();
        let src = Source::open(path, mode)?;
        // Look only at the first 8 KiB (UTF-16 BOM, NUL bytes) — open time does not grow.
        let head = src.window(0, 8192);
        let content = sniff_content(head.bytes().slice(0..8192));
        let prefix_win = src.window(0, 1 << 20);
        let ext = path.extension().and_then(|e| e.to_str());
        let format = detect_format(prefix_win.bytes().slice(0..1 << 20), ext);
        drop(prefix_win);
        drop(head);
        let cfg = IndexConfig::new(format);
        let skel = Skeleton::empty(format, src.len(), cfg.line_stride);
        let mut refs = HashMap::new();
        refs.insert(Vec::new(), NodeRef::Big(0));
        let mut doc = Self {
            path: path.to_path_buf(),
            src: EditedSource::new(src),
            cfg,
            skel,
            index: None,
            index_error: None,
            rows: RowModel::new(0),
            refs,
            growing: Vec::new(),
            view: View::default(),
            opened_at,
            first_rows_after: None,
            indexed_after: None,
            auto_expanded: false,
            version: 0,
            cache: None,
            content,
            notify,
            stamp,
            base_id,
            restore: None,
            edit: crate::editing::EditState::default(),
            text: crate::textview::TextState::default(),
            raw: crate::rawview::RawState::default(),
        };
        doc.edit.recovered = recovered;
        doc.edit.read_only = crate::editing::read_only(path);
        // Existing sidecar: replay it before indexing (it needs no finished index).
        doc.load_sidecar();
        if content == Content::Text {
            doc.start_index()?;
        }
        Ok(doc)
    }

    /// Starts indexing (for a non-text file, on user request: "Open anyway").
    pub fn start_index(&mut self) -> Result<(), CoreError> {
        if self.index.is_some() || self.indexed_after.is_some() {
            return Ok(());
        }
        let n = Arc::clone(&self.notify);
        // The index covers the file on disk: its length, not the logical one (a replayed
        // sidecar may have shrunk or grown the document).
        self.index = Some(spawn_index_file(
            &self.path,
            self.src.base.len(),
            self.cfg.clone(),
            move || n(),
        )?);
        // The delta of the first (1 MiB) block is typically ready in ~5 ms: wait at most this long
        // so that
        // the very first rendered frame already shows content. A one-off, bounded wait at open;
        // after that
        // nothing blocks the UI (deltas wake it via `notify`).
        self.pump_wait(Duration::from_millis(FIRST_DELTA_WAIT_MS));
        Ok(())
    }

    pub fn doc(&self) -> Doc<'_, EditedSource> {
        Doc::with_index(&self.src, self.ix(), &self.cfg)
    }

    /// Logical index view (without edits, the Skeleton itself).
    pub fn ix(&self) -> IndexView<'_> {
        self.src.index(&self.skel)
    }
    pub fn indexing(&self) -> bool {
        self.index.is_some()
    }

    /// Takes index deltas (non-blocking), then runs one view-restore step if one is in progress.
    /// `true` if anything in the index changed.
    pub fn pump(&mut self) -> bool {
        let changed = self.pump_wait(Duration::ZERO);
        self.step_restore();
        changed
    }

    /// Like [`Self::pump`], but waits up to `wait` for the first event.
    fn pump_wait(&mut self, wait: Duration) -> bool {
        let Some(h) = &self.index else { return false };
        let mut changed = false;
        let mut done = false;
        let first = if wait.is_zero() {
            None
        } else {
            h.events.recv_timeout(wait).ok()
        };
        let events: Vec<IndexEvent> = first.into_iter().chain(h.events.try_iter()).collect();
        for ev in events {
            match ev {
                IndexEvent::Delta(d) => {
                    done |= d.complete;
                    self.skel.apply(d);
                    changed = true;
                }
                IndexEvent::Failed(e) => {
                    self.index_error = Some(e);
                    done = true;
                }
            }
        }
        if done {
            self.index = None;
            self.indexed_after = Some(self.opened_at.elapsed());
        }
        if changed {
            self.after_skeleton_change();
        }
        changed || done
    }

    fn after_skeleton_change(&mut self) {
        let root_n = self.ix().root_children();
        self.rows.set_count(&[], root_n);
        // Refresh nodes cached as small containers that have since been promoted to big.
        let upgrades: Vec<(Vec<u64>, u32)> = self
            .refs
            .iter()
            .filter_map(|(p, r)| match r {
                NodeRef::Small(s) => self.ix().big_at(*s).map(|i| (p.clone(), i)),
                NodeRef::Big(_) => None,
            })
            .collect();
        for (p, i) in upgrades {
            self.refs.insert(p.clone(), NodeRef::Big(i));
            if self.rows.is_expanded(&p) {
                self.growing.push((p, i));
            }
        }
        let mut still = Vec::new();
        for (p, i) in std::mem::take(&mut self.growing) {
            if let Some(c) = self.ix().container(i) {
                self.rows.set_count(&p, c.child_count);
                if c.is_open() {
                    still.push((p, i));
                }
            }
        }
        self.growing = still;
        if !self.auto_expanded {
            self.try_auto_expand();
        }
        self.version += 1;
    }

    /// JSON with a single top-level container: expand it right away so content is visible
    /// immediately.
    fn try_auto_expand(&mut self) {
        if self.skel.format != Format::Json || self.rows.row_count() == 0 {
            return;
        }
        let Some(info) = self.doc().child(NodeRef::Big(0), 0) else {
            return;
        };
        self.auto_expanded = true;
        if let Some(r) = info.node_ref() {
            self.refs.insert(vec![0], r);
            self.expand_with(&[0], r);
        }
    }

    pub fn node_ref(&mut self, path: &[u64]) -> Option<NodeRef> {
        if let Some(r) = self.refs.get(path) {
            return Some(match r {
                NodeRef::Small(s) => self.ix().big_at(*s).map_or(*r, NodeRef::Big),
                big => *big,
            });
        }
        let infos = self.doc().resolve(path)?;
        let r = infos.last()?.node_ref()?;
        self.refs.insert(path.to_vec(), r);
        Some(r)
    }

    fn expand_with(&mut self, path: &[u64], r: NodeRef) {
        let n = self.doc().child_count(r);
        if self.rows.expand(path, n) {
            if let NodeRef::Big(i) = r
                && self.ix().container(i).is_some_and(|c| c.is_open())
            {
                self.growing.push((path.to_vec(), i));
            }
            self.version += 1;
        }
    }

    pub fn toggle(&mut self, path: &[u64]) {
        if self.rows.is_expanded(path) {
            self.rows.collapse(path);
            self.version += 1;
        } else if let Some(r) = self.node_ref(path) {
            self.expand_with(path, r);
        }
    }

    pub fn expand(&mut self, path: &[u64]) {
        if !self.rows.is_expanded(path) {
            self.toggle(path);
        }
    }

    pub fn collapse(&mut self, path: &[u64]) {
        if self.rows.is_expanded(path) {
            self.toggle(path);
        }
    }

    /// Expands everything under the node: at most `max_new` new containers, `max_depth` levels.
    pub fn expand_all(&mut self, path: &[u64], max_new: usize, max_depth: usize) -> usize {
        let Some(r) = self.node_ref(path) else {
            return 0;
        };
        let mut added = 0;
        let mut queue = VecDeque::from([(path.to_vec(), r, 0usize)]);
        while let Some((p, r, depth)) = queue.pop_front() {
            if !self.rows.is_expanded(&p) {
                self.expand_with(&p, r);
                added += 1;
            }
            if depth >= max_depth || added >= max_new {
                continue;
            }
            // For a huge container look only at the first 2000 children — this is the "smart
            // limit".
            let kids = self.doc().children(r, 0, 2000);
            for k in kids {
                if added >= max_new {
                    break;
                }
                if let Some(cr) = k.node_ref() {
                    let mut cp = p.clone();
                    cp.push(k.ordinal);
                    self.refs.insert(cp.clone(), cr);
                    queue.push_back((cp, cr, depth + 1));
                }
            }
        }
        self.version += 1;
        added
    }

    pub fn collapse_all(&mut self) {
        let root_n = self.ix().root_children();
        self.rows = RowModel::new(root_n);
        self.growing.clear();
        self.auto_expanded = false;
        self.try_auto_expand();
        self.view.top_row = 0;
        self.view.frac = 0.0;
        self.version += 1;
    }

    /// Jumps to a byte offset (search hit / error): ONLY the ancestors of this one target get
    /// expanded.
    pub fn jump_to_offset(&mut self, offset: u64) -> Result<(), String> {
        let located = self.doc().locate(offset);
        if located.is_empty() {
            return Err(if offset >= self.skel.indexed_until {
                "the hit is in a part not indexed yet".into()
            } else {
                "the position does not belong to a value".into()
            });
        }
        let path: Vec<u64> = located.iter().map(|c| c.ordinal).collect();
        for (i, c) in located.iter().enumerate() {
            if let Some(r) = c.node_ref() {
                self.refs
                    .insert(path.get(..=i).unwrap_or(&path).to_vec(), r);
            }
        }
        let row = self
            .reveal_path(&path)
            .ok_or_else(|| "the target cannot be shown".to_string())?;
        self.view.selected = Some(path);
        self.view.top_row = row.saturating_sub(self.view.visible_rows / 2);
        self.view.frac = 0.0;
        Ok(())
    }

    /// Expands ONLY the target's ancestors (not the target itself) and returns the target's row.
    pub(crate) fn reveal_path(&mut self, path: &[u64]) -> Option<u64> {
        for i in 1..path.len() {
            self.node_ref(path.get(..i)?)?;
        }
        let doc = Doc::with_index(&self.src, self.src.index(&self.skel), &self.cfg);
        let refs = &self.refs;
        let row = self
            .rows
            .reveal(path, |p| refs.get(p).map_or(0, |r| doc.child_count(*r)))?;
        // Newly expanded big ancestors that are still growing must have their counts tracked.
        for i in 1..path.len() {
            let p = path.get(..i).unwrap_or(&[]).to_vec();
            if let Some(NodeRef::Big(b)) = self.refs.get(&p).copied()
                && self.ix().container(b).is_some_and(|c| c.is_open())
                && !self.growing.iter().any(|(gp, _)| *gp == p)
            {
                self.growing.push((p, b));
            }
        }
        self.version += 1;
        Some(row)
    }

    fn parent_kind(&self, parent: NodeRef) -> ParentKind {
        match parent {
            NodeRef::Big(i) => match self.ix().container(i).map(|c| c.kind) {
                Some(ContainerKind::Object) => ParentKind::Object,
                Some(ContainerKind::Array) => ParentKind::Array,
                _ => ParentKind::Root,
            },
            NodeRef::Small(s) => match usize::try_from(s)
                .ok()
                .and_then(|i| self.src.window(s, 1).bytes().get(i).copied())
            {
                Some(b'{') => ParentKind::Object,
                _ => ParentKind::Array,
            },
        }
    }

    /// Data for rows `[top, top + n)`; consecutive siblings are fetched with a single `children`
    /// call.
    pub fn visible(&mut self, top: u64, n: u64) -> Vec<RowData> {
        if let Some((t, c, v, rows)) = &self.cache
            && *t == top
            && *c == n
            && *v == self.version
        {
            return rows.clone();
        }
        let total = self.rows.row_count();
        let end = top.saturating_add(n).min(total);
        let mut out: Vec<RowData> = Vec::with_capacity(usize::try_from(end - top).unwrap_or(0));
        let mut r = top;
        while r < end {
            let Some(path) = self.rows.resolve(r) else {
                break;
            };
            let Some((&ord, parent)) = path.split_last() else {
                break;
            };
            let parent = parent.to_vec();
            let Some(pref) = self.node_ref(&parent) else {
                break;
            };
            // How many consecutive rows belong to this same parent (up to an expanded sibling)?
            let mut run = 1u64;
            while r + run < end
                && !self
                    .rows
                    .is_expanded(&[parent.as_slice(), &[ord + run - 1]].concat())
            {
                run += 1;
            }
            let kids = self
                .doc()
                .children(pref, ord, usize::try_from(run).unwrap_or(1));
            if kids.is_empty() {
                break;
            }
            let pk = self.parent_kind(pref);
            for info in kids {
                let mut p = parent.clone();
                p.push(info.ordinal);
                let expanded = self.rows.is_expanded(&p);
                let growing = info
                    .big
                    .and_then(|b| self.ix().container(b))
                    .is_some_and(|c| c.is_open());
                if let Some(nr) = info.node_ref() {
                    self.refs.entry(p.clone()).or_insert(nr);
                }
                out.push(RowData {
                    path: p,
                    info,
                    parent: pk,
                    expanded,
                    growing,
                });
                r += 1;
                if expanded {
                    break; // a new parent run starts after an expanded sibling
                }
            }
        }
        if !out.is_empty() && self.first_rows_after.is_none() {
            self.first_rows_after = Some(self.opened_at.elapsed());
        }
        self.cache = Some((top, n, self.version, out.clone()));
        out
    }

    /// Byte range of the subtree's raw JSON text.
    pub fn subtree_range(&self, info: &ChildInfo) -> (u64, u64) {
        (info.value, self.doc().value_end(info))
    }

    /// What Copy value / Copy subtree puts on the clipboard; `Err(source bytes)` when the value
    /// is over [`CLIPBOARD_LIMIT`]. The size is checked first, from the index, before anything
    /// is read.
    pub fn clipboard_text(&self, info: &ChildInfo) -> Result<String, u64> {
        let (a, b) = self.subtree_range(info);
        let n = b.saturating_sub(a);
        if n > CLIPBOARD_LIMIT {
            return Err(n);
        }
        self.value_text(info, CLIPBOARD_LIMIT).ok_or(n)
    }

    /// Value as text: decoded for strings, raw JSON otherwise. `None` if larger than the limit.
    pub fn value_text(&self, info: &ChildInfo, limit: u64) -> Option<String> {
        let lim = usize::try_from(limit).unwrap_or(usize::MAX);
        if info.kind == Kind::String {
            let w = self
                .src
                .window(info.value, lim.saturating_mul(2).saturating_add(16));
            let (s, cut) = jv_core::text::decode_string(w.bytes(), info.value, lim);
            return (!cut).then_some(s);
        }
        let (a, b) = self.subtree_range(info);
        if b - a > limit {
            return None;
        }
        Some(String::from_utf8_lossy(&self.src.read_range(a, b)).into_owned())
    }

    /// Text snippet around a byte offset (search hit context): (before, hit, after).
    pub fn context_at(&self, offset: u64, len: u64, around: u64) -> (String, String, String) {
        let a = offset.saturating_sub(around);
        let b = (offset + len + around).min(self.src.len());
        let raw = self.src.read_range(a, b);
        let cut = |s: &[u8]| -> String {
            String::from_utf8_lossy(s)
                .chars()
                .map(|c| if c.is_control() { '·' } else { c })
                .collect()
        };
        // `a` / `b` are byte offsets and may split a multi-byte character: trim to whole ones.
        let (s0, s1) = crate::util::utf8_bounds(&raw, a > 0, b < self.src.len());
        let raw = raw.get(s0..s1).unwrap_or(&[]);
        let m0 = usize::try_from(offset - a)
            .unwrap_or(0)
            .saturating_sub(s0)
            .min(raw.len());
        let m1 = usize::try_from(offset + len - a)
            .unwrap_or(0)
            .saturating_sub(s0)
            .min(raw.len())
            .max(m0);
        (
            cut(raw.get(..m0).unwrap_or(&[])),
            cut(raw.get(m0..m1).unwrap_or(&[])),
            cut(raw.get(m1..).unwrap_or(&[])),
        )
    }
    pub fn json_path(&self, path: &[u64]) -> Option<String> {
        let doc = self.doc();
        doc.resolve(path).map(|infos| doc.json_path(&infos))
    }

    pub fn info_at(&self, path: &[u64]) -> Option<ChildInfo> {
        self.doc().resolve(path).and_then(|v| v.last().copied())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_and_index(content: &str, name: &str) -> OpenDoc {
        open_mode(content, name, Mode::Mmap)
    }

    fn open_mode(content: &str, name: &str, mode: Mode) -> OpenDoc {
        let dir =
            jv_core::scratch::root().join(format!("jv-app-doc-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, content).unwrap();
        // A process id can come back: an earlier run's sidecar would be restored.
        let _ = std::fs::remove_file(jv_core::edit::sidecar::beside(&p));
        let mut d = OpenDoc::open(&p, mode, Arc::new(|| {})).unwrap();
        let t = Instant::now();
        while d.indexing() && t.elapsed() < Duration::from_secs(10) {
            d.pump();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!d.indexing(), "indexing did not finish");
        d
    }

    /// The ± context window is cut at byte offsets; with multi-byte text on both sides every
    /// cut position must still yield whole characters (no U+FFFD from a split sequence).
    #[test]
    fn hit_context_never_splits_utf8() {
        let text = "日本語のテキスト😀éé日本語";
        let content = format!("{{\"a\":\"{text}NEEDLE{text}\"}}");
        let d = open_mode(&content, "utf8ctx.json", Mode::Pread);
        let hit = content.find("NEEDLE").unwrap() as u64;
        for around in 0..40u64 {
            let (before, m, after) = d.context_at(hit, 6, around);
            assert_eq!(m, "NEEDLE");
            for part in [&before, &after] {
                assert!(!part.contains('\u{FFFD}'), "around={around}: {part:?}");
            }
            assert!(content.contains(&before) && content.contains(&after));
        }
    }

    #[test]
    fn auto_expand_visible_rows_and_jump() {
        let mut s = String::from("{\"meta\":{\"v\":1},\"users\":[");
        for i in 0..2000 {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&format!("{{\"id\":{i},\"email\":\"u{i}@x.hu\"}}"));
        }
        s.push_str("]}");
        let mut d = open_and_index(&s, "a.json");
        // root ($) auto-expanded: $, meta, users
        let rows = d.visible(0, 10);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2].info.n, 2000);
        // jump to a hit: only the ancestors expand, the selection is the target
        let off = s.find("u1234@").unwrap() as u64;
        d.view.visible_rows = 20;
        d.jump_to_offset(off).unwrap();
        let sel = d.view.selected.clone().unwrap();
        assert_eq!(d.json_path(&sel).unwrap(), "$.users[1234].email");
        assert_eq!(d.rows.expanded_count(), 3);
        let row = d.rows.row_of(&sel).unwrap();
        let vis = d.visible(row, 1);
        assert_eq!(vis[0].path, sel);
        // subtree range and value text
        let info = d.info_at(&sel[..sel.len() - 1]).unwrap();
        assert_eq!(
            d.value_text(&info, 1 << 20).unwrap(),
            "{\"id\":1234,\"email\":\"u1234@x.hu\"}"
        );
    }

    #[test]
    fn pread_mode_shows_same_rows_and_jumps() {
        let mut s = String::from("{\"meta\":{\"v\":1},\"users\":[");
        for i in 0..30_000 {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&format!("{{\"id\":{i},\"email\":\"u{i}@x.hu\"}}"));
        }
        s.push_str("]}");
        let mut m = open_mode(&s, "pm.json", Mode::Mmap);
        let mut p = open_mode(&s, "pp.json", Mode::Pread);
        assert_eq!(p.src.mode(), Mode::Pread);
        let off = s.find("u29123@").unwrap() as u64;
        m.view.visible_rows = 20;
        p.view.visible_rows = 20;
        m.jump_to_offset(off).unwrap();
        p.jump_to_offset(off).unwrap();
        assert_eq!(m.view.selected, p.view.selected);
        let row = m.rows.row_of(m.view.selected.as_ref().unwrap()).unwrap();
        let (a, b) = (
            m.visible(row.saturating_sub(5), 12),
            p.visible(row.saturating_sub(5), 12),
        );
        assert_eq!(
            a.iter()
                .map(|r| (r.path.clone(), r.info))
                .collect::<Vec<_>>(),
            b.iter()
                .map(|r| (r.path.clone(), r.info))
                .collect::<Vec<_>>()
        );
        let info = p.info_at(&p.view.selected.clone().unwrap()).unwrap();
        assert_eq!(p.value_text(&info, 1 << 20).unwrap(), "u29123@x.hu");
        assert_eq!(p.context_at(off, 7, 3).1, "u29123@");
    }

    #[test]
    fn binary_file_does_not_start_indexing() {
        let dir = jv_core::scratch::root().join(format!("jv-app-doc-{}-bin", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("x.bin");
        let bytes: Vec<u8> = (0..20_000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 11) as u8)
            .collect();
        std::fs::write(&path, &bytes).unwrap();
        let mut d = OpenDoc::open(&path, Mode::Mmap, Arc::new(|| {})).unwrap();
        assert_eq!(d.content, Content::Binary);
        assert!(!d.indexing());
        d.start_index().unwrap();
        assert!(d.indexing() || d.indexed_after.is_some());
    }

    // ---- F5: reload and view restore ----

    use crate::restore::MAX_RESTORE_BRANCHES;
    use crate::watch::{FileState, compare};

    fn users_json(n: usize, extra_first_key: bool) -> String {
        let mut s = String::from("{");
        if extra_first_key {
            s.push_str("\"aaa\":\"új kulcs elöl\",");
        }
        s.push_str("\"meta\":{\"v\":1,\"w\":[1,2,3]},\"users\":[");
        for i in 0..n {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&format!(
                "{{\"id\":{i},\"email\":\"u{i}@x.hu\",\"tags\":[\"a\",\"b\"]}}"
            ));
        }
        s.push_str("]}");
        s
    }

    fn tmp_path(name: &str) -> PathBuf {
        let dir = jv_core::scratch::root().join(format!("jv-app-reload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    fn settle(d: &mut OpenDoc) {
        let t = Instant::now();
        while (d.indexing() || d.restoring()) && t.elapsed() < Duration::from_secs(20) {
            d.pump();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(!d.indexing() && !d.restoring(), "did not settle");
    }

    /// Same as what the App does on F5: snapshot → drop the old doc (Source, indexer) →
    /// reopen in the same mode → restore.
    fn reload(mut d: OpenDoc) -> OpenDoc {
        let snap = d.snapshot();
        let (path, mode) = (d.path.clone(), d.src.mode());
        drop(d);
        let mut n = OpenDoc::open(&path, mode, Arc::new(|| {})).unwrap();
        n.set_restore(snap);
        settle(&mut n);
        n
    }

    fn path_of(d: &mut OpenDoc, json_path: &str) -> Vec<u64> {
        // Small helper: assert via the JSON Path of the selected path, not via ordinals.
        let sel = d.view.selected.clone().unwrap_or_default();
        assert_eq!(d.json_path(&sel).as_deref(), Some(json_path));
        sel
    }

    #[test]
    fn reload_in_pread_mode_restores_branches_selection_and_top_after_rewrite() {
        let p = tmp_path("rewrite.json");
        // ~1.6 MiB: `users` is a big (Big) container, so it keeps growing during indexing.
        std::fs::write(&p, users_json(30_000, false)).unwrap();
        let mut d = OpenDoc::open(&p, Mode::Pread, Arc::new(|| {})).unwrap();
        settle(&mut d);
        assert_eq!(d.src.mode(), Mode::Pread);
        d.view.visible_rows = 20;
        // meta, users, users[5], users[5].tags expanded; selection: users[5].email
        d.expand(&[0, 0]);
        d.expand(&[0, 1]);
        d.expand(&[0, 1, 5]);
        d.expand(&[0, 1, 5, 2]);
        d.view.selected = Some(vec![0, 1, 5, 1]);
        let sel_row = d.rows.row_of(&[0, 1, 5, 1]).unwrap();
        d.view.top_row = sel_row - 3;
        let top_before = d
            .json_path(&d.rows.resolve(d.view.top_row).unwrap())
            .unwrap();
        let base = d.stamp;

        // External rewrite while the file is open in pread mode: a new key at the start of the root
        // →
        // every ordinal shifts by one.
        std::fs::write(&p, users_json(30_000, true)).unwrap();
        assert!(matches!(compare(&p, &base), FileState::Modified(_)));

        let mut n = reload(d);
        assert_eq!(n.src.mode(), Mode::Pread, "the mode is kept");
        let sel = path_of(&mut n, "$.users[5].email");
        assert_eq!(sel, vec![0, 2, 5, 1]);
        for (jp, path) in [
            ("$.meta", vec![0, 1]),
            ("$.users", vec![0, 2]),
            ("$.users[5]", vec![0, 2, 5]),
            ("$.users[5].tags", vec![0, 2, 5, 2]),
        ] {
            assert!(n.rows.is_expanded(&path), "{jp} is not expanded");
            assert_eq!(n.json_path(&path).as_deref(), Some(jp));
        }
        assert_eq!(
            n.rows.expanded_count(),
            5,
            "root + 4 branches, nothing else"
        );
        let top_after = n
            .json_path(&n.rows.resolve(n.view.top_row).unwrap())
            .unwrap();
        assert_eq!(
            top_after, top_before,
            "the top of the screen is the same item"
        );
        // The new content is visible.
        let rows = n.visible(0, 3);
        assert_eq!(n.json_path(&rows[1].path).as_deref(), Some("$.aaa"));
    }

    #[test]
    fn reload_in_pread_mode_after_append_keeps_position_and_shows_new_lines() {
        let p = tmp_path("append.jsonl");
        let line = |i: usize| format!("{{\"n\":{i},\"o\":{{\"k\":[{i}]}}}}\n");
        let mut s = String::new();
        for i in 0..1000 {
            s.push_str(&line(i));
        }
        std::fs::write(&p, &s).unwrap();
        let mut d = OpenDoc::open(&p, Mode::Pread, Arc::new(|| {})).unwrap();
        settle(&mut d);
        assert_eq!(d.rows.row_count(), 1000);
        d.view.visible_rows = 20;
        d.expand(&[700]);
        d.expand(&[700, 1]);
        d.view.selected = Some(vec![700, 1, 0]);
        d.view.top_row = d.rows.row_of(&[700]).unwrap();
        let base = d.stamp;

        // External append (active log) while the file is open.
        let mut more = String::new();
        for i in 1000..1500 {
            more.push_str(&line(i));
        }
        std::io::Write::write_all(
            &mut std::fs::OpenOptions::new().append(true).open(&p).unwrap(),
            more.as_bytes(),
        )
        .unwrap();
        match compare(&p, &base) {
            FileState::Modified(st) => assert_eq!(st.len, (s.len() + more.len()) as u64),
            other => panic!("{other:?}"),
        }

        let n = reload(d);
        assert_eq!(
            n.rows.row_count(),
            1500 + 2 + 1,
            "500 new rows + the rows of the expanded branches"
        );
        assert_eq!(n.view.selected, Some(vec![700, 1, 0]));
        assert_eq!(n.view.top_row, n.rows.row_of(&[700]).unwrap());
        assert_eq!(n.json_path(&[1499]).as_deref(), Some("$[1499]"));
    }

    #[test]
    fn restore_waits_for_unindexed_part_instead_of_falling_back_to_parent() {
        let p = tmp_path("progressive.json");
        // ~25 MiB: in a debug build indexing takes much longer than the first delta.
        let s = users_json(400_000, true);
        std::fs::write(&p, &s).unwrap();
        let mut d = OpenDoc::open(&p, Mode::Pread, Arc::new(|| {})).unwrap();
        settle(&mut d);
        d.view.visible_rows = 20;
        d.jump_to_offset(s.find("u399000@").unwrap() as u64)
            .unwrap();
        let snap = d.snapshot();
        drop(d);

        let mut n = OpenDoc::open(&p, Mode::Pread, Arc::new(|| {})).unwrap();
        n.set_restore(snap);
        // In a debug build indexing 25 MiB surely takes longer; in release on a fast machine it may
        // finish — there we only check the end result.
        if cfg!(debug_assertions) {
            assert!(
                n.indexing(),
                "test precondition: the index is not ready yet"
            );
        }
        if n.indexing() {
            assert!(n.restoring(), "the unindexed target stays pending");
            assert_ne!(
                n.view
                    .selected
                    .as_ref()
                    .and_then(|p| n.json_path(p))
                    .as_deref(),
                Some("$.users"),
                "does not fall back to the parent prematurely"
            );
        }
        settle(&mut n);
        path_of(&mut n, "$.users[399000].email");
    }

    #[test]
    fn deleted_target_stops_at_nearest_existing_parent() {
        let p = tmp_path("shrink.json");
        std::fs::write(&p, users_json(2000, false)).unwrap();
        let mut d = OpenDoc::open(&p, Mode::Mmap, Arc::new(|| {})).unwrap();
        settle(&mut d);
        d.view.visible_rows = 20;
        d.jump_to_offset(users_json(2000, false).find("u1999@").unwrap() as u64)
            .unwrap();
        assert_eq!(
            d.json_path(&d.view.selected.clone().unwrap()).as_deref(),
            Some("$.users[1999].email")
        );
        let snap = d.snapshot();
        // mmap: the file can be truncated only after the Source is dropped (on Windows, not
        // before).
        drop(d);
        // users[1999] disappears, and so does meta.
        std::fs::write(
            &p,
            users_json(100, false).replace("\"meta\":{\"v\":1,\"w\":[1,2,3]},", ""),
        )
        .unwrap();
        let mut n = OpenDoc::open(&p, Mode::Mmap, Arc::new(|| {})).unwrap();
        n.set_restore(snap);
        settle(&mut n);
        path_of(&mut n, "$.users");
        let row = n.rows.row_of(n.view.selected.as_ref().unwrap()).unwrap();
        assert!(
            row >= n.view.top_row && row < n.view.top_row + 20,
            "the parent is visible"
        );
    }

    #[test]
    fn dropping_the_doc_releases_the_mapping() {
        let p = tmp_path("mapped.json");
        std::fs::write(&p, users_json(100, false)).unwrap();
        let d = OpenDoc::open(&p, Mode::Mmap, Arc::new(|| {})).unwrap();
        assert_eq!(d.src.mode(), Mode::Mmap);
        // Windows does not allow truncating a mapped file (ERROR_USER_MAPPED_FILE).
        #[cfg(windows)]
        assert!(
            std::fs::write(&p, "{}").is_err(),
            "cannot be truncated while mapped"
        );
        drop(d);
        std::fs::write(&p, "{}").unwrap();
        let n = OpenDoc::open(&p, Mode::Mmap, Arc::new(|| {})).unwrap();
        assert_eq!(n.src.len(), 2);
    }

    #[test]
    fn user_scroll_cancels_restore_and_snapshot_is_capped() {
        let p = tmp_path("cap.json");
        std::fs::write(&p, users_json(2000, false)).unwrap();
        let mut d = OpenDoc::open(&p, Mode::Mmap, Arc::new(|| {})).unwrap();
        settle(&mut d);
        d.view.visible_rows = 20;
        d.expand(&[0, 1]);
        for i in 0..1000 {
            d.expand(&[0, 1, i]);
        }
        let snap = d.snapshot();
        assert_eq!(snap.expanded.len(), MAX_RESTORE_BRANCHES);

        // Restore from a half-done state: the user scrolls → it stops.
        let mut n = OpenDoc::open(&p, Mode::Mmap, Arc::new(|| {})).unwrap();
        settle(&mut n);
        // Zero time budget: one branch per step → it surely stays half-done.
        n.set_restore_budget(snap.clone(), Duration::ZERO);
        assert!(n.restoring());
        let before = n.rows.expanded_count();
        n.pump();
        assert!(n.restoring());
        assert_eq!(n.rows.expanded_count(), before + 1, "advances step by step");
        n.view.top_row += 7; // the user scrolls
        n.pump();
        assert!(
            !n.restoring(),
            "after scrolling the view is not yanked around"
        );
        let frozen = n.rows.expanded_count();
        n.pump();
        assert_eq!(n.rows.expanded_count(), frozen);

        // Same without interference: it finishes, all 300 saved branches expand (the root object
        // among them).
        let mut m = OpenDoc::open(&p, Mode::Mmap, Arc::new(|| {})).unwrap();
        settle(&mut m);
        m.set_restore_budget(snap, Duration::ZERO);
        settle(&mut m);
        assert_eq!(m.rows.expanded_count(), MAX_RESTORE_BRANCHES);
    }

    #[test]
    fn ndjson_rows_are_lines() {
        let s = "{\"a\":1}\n{\"a\":2}\n{\"a\":3}\n";
        let mut d = open_and_index(s, "b.jsonl");
        assert_eq!(d.skel.format, Format::Ndjson);
        assert_eq!(d.rows.row_count(), 3);
        let rows = d.visible(0, 10);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].parent, ParentKind::Root);
        d.expand_all(&[1], 100, 5);
        assert_eq!(d.rows.row_count(), 4);
    }
}
