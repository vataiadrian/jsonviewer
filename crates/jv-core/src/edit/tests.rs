//! Main oracle (ARCHITECTURE.md §14): after random value-level edits, navigation over
//! `EditedSource + IndexView` ≡ the same on the materialized bytes freshly indexed, and the
//! materialized bytes are valid JSON. Plus undo/redo and sidecar replay.

use super::ops::Op;
use super::sidecar::{self, Fingerprint, Header, SidecarWriter};
use super::*;
use crate::bytes::ByteSource;
use crate::config::{Format, IndexConfig};
use crate::index::index_slice;
use crate::index::tests::{json_value, small_cfg};
use crate::nav::{Doc, NodeRef};
use crate::source::{Mode, Source};
use crate::text::{decode_string, raw_slice};
use crate::window::Kind;
use proptest::prelude::*;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

fn tmp(name: &str, bytes: &[u8]) -> PathBuf {
    let p = crate::scratch::root().join(format!(
        "jv-edit-{}-{}-{name}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&p, bytes).unwrap();
    p
}

/// The whole logical tree as a serde value, via navigation (large/overlay containers included).
fn tree<S: ByteSource + ?Sized>(doc: &Doc<'_, S>, node: NodeRef, kind: Kind) -> Value {
    let n = doc.child_count(node);
    let kids = doc.children(node, 0, n as usize);
    assert_eq!(kids.len() as u64, n, "child count ≠ traversed children");
    let val = |c: &crate::nav::ChildInfo| -> Value {
        let w = doc.src.window(c.value, 1 << 20);
        match c.kind {
            Kind::Object | Kind::Array => tree(doc, c.node_ref().unwrap(), c.kind),
            Kind::String => Value::String(decode_string(w.bytes(), c.value, usize::MAX).0),
            Kind::Number => {
                serde_json::from_str(&raw_slice(w.bytes(), c.value, c.n, 1 << 20)).unwrap()
            }
            Kind::True => Value::Bool(true),
            Kind::False => Value::Bool(false),
            Kind::Null => Value::Null,
            Kind::Invalid => panic!("Invalid node"),
        }
    };
    for (i, c) in kids.iter().enumerate() {
        assert_eq!(c.ordinal, i as u64);
    }
    match kind {
        Kind::Object => Value::Object(
            kids.iter()
                .map(|c| {
                    let k = c.key.unwrap();
                    let w = doc.src.window(k, 1 << 20);
                    (decode_string(w.bytes(), k, usize::MAX).0, val(c))
                })
                .collect(),
        ),
        _ => Value::Array(kids.iter().map(val).collect()),
    }
}

fn root_tree<S: ByteSource + ?Sized>(doc: &Doc<'_, S>) -> Value {
    tree(doc, NodeRef::Big(0), Kind::Array)
}

/// Path of every node (and whether its parent is keyed) — the targets of the operations.
fn paths(v: &Value, prefix: &mut Vec<u64>, out: &mut Vec<(Vec<u64>, bool, bool)>, in_obj: bool) {
    out.push((prefix.clone(), in_obj, v.is_object() || v.is_array()));
    let kids: Vec<&Value> = match v {
        Value::Array(a) => a.iter().collect(),
        Value::Object(o) => o.values().collect(),
        _ => return,
    };
    for (i, k) in kids.into_iter().enumerate() {
        prefix.push(i as u64);
        paths(k, prefix, out, v.is_object());
        prefix.pop();
    }
}

fn snippet(i: usize) -> String {
    match i % 9 {
        0 => "1".into(),
        1 => "\"s\\n\"".into(),
        2 => "null".into(),
        3 => "[1, [2, 3]]".into(),
        4 => "{\"x\": [true, {}]}".into(),
        5 => "[]".into(),
        // large (≥ T=48) containers: promotion / mini-index
        6 => format!(
            "[{}]",
            (0..40).map(|j| j.to_string()).collect::<Vec<_>>().join(",")
        ),
        7 => format!(
            "{{{}}}",
            (0..12)
                .map(|j| format!("\"k{j}\": [{j}, {j}]"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        _ => "-0.5e+3".into(),
    }
}

struct Case {
    src: EditedSource,
    skel: crate::index::Skeleton,
    cfg: IndexConfig,
    path: PathBuf,
}

fn open(bytes: &[u8], format: Format, mode: Mode) -> Case {
    let cfg = small_cfg(format, 64);
    let path = tmp("doc.json", bytes);
    let skel = index_slice(bytes, &cfg).unwrap();
    Case {
        src: EditedSource::new(Source::open(&path, mode).unwrap()),
        skel,
        cfg,
        path,
    }
}

impl Case {
    fn bytes(&self) -> Vec<u8> {
        self.src.read_range(0, self.src.len()).into_owned()
    }

    /// The oracle: edited view ≡ fresh index on the materialized bytes.
    fn check(&self) -> Value {
        let bytes = self.bytes();
        let fresh = index_slice(&bytes, &self.cfg).unwrap();
        assert_eq!(
            fresh.error_count,
            0,
            "the materialized document is invalid: {}",
            String::from_utf8_lossy(&bytes)
        );
        let want = root_tree(&Doc::new(&bytes[..], &fresh, &self.cfg));
        let doc = Doc::with_index(&self.src, self.src.index(&self.skel), &self.cfg);
        let got = root_tree(&doc);
        assert_eq!(got, want, "document: {}", String::from_utf8_lossy(&bytes));
        // The flattened logical index (the jq worker's snapshot) navigates the same.
        let flat = self.src.index(&self.skel).flatten(self.src.len());
        let fdoc = Doc::new(&self.src, &flat, &self.cfg);
        assert_eq!(
            root_tree(&fdoc),
            want,
            "flattened index, document: {}",
            String::from_utf8_lossy(&bytes)
        );
        self.check_text(&bytes, &fresh);
        // locate: every value start points to the matching path.
        let flat_doc = fdoc;
        let fdoc = Doc::new(&bytes[..], &fresh, &self.cfg);
        // On a closing bracket / separator, `locate` of a large and a small container answers
        // differently (both acceptably) — so only value bytes are compared.
        for off in (0..bytes.len() as u64).step_by(3) {
            if matches!(
                bytes[off as usize],
                b' ' | b'\t' | b'\r' | b'\n' | b',' | b']' | b'}' | b':'
            ) {
                continue;
            }
            let a: Vec<u64> = doc.locate(off).iter().map(|c| c.ordinal).collect();
            let b: Vec<u64> = fdoc.locate(off).iter().map(|c| c.ordinal).collect();
            assert_eq!(
                a,
                b,
                "locate({off}) in document: {}",
                String::from_utf8_lossy(&bytes)
            );
            let c: Vec<u64> = flat_doc.locate(off).iter().map(|c| c.ordinal).collect();
            assert_eq!(c, b, "flattened locate({off})");
        }
        got
    }

    /// The text view of the edited document (its line counts brought up to date) shows the
    /// same lines as a fresh index of the materialized bytes, in both layouts, and seeking to a
    /// line or a path agrees with the walk.
    fn check_text(&self, bytes: &[u8], fresh: &crate::index::Skeleton) {
        use crate::nav::lines::{Layout, Part, TOKEN_CAP, edited_index};
        let Some(tix) = edited_index(&self.src, &self.skel, &self.cfg) else {
            // Only an unedited document, or one with edits written in place, has none.
            let m = &self.src.map;
            assert!(
                m.is_identity()
                    || !m.patch.epochs.is_empty()
                    || !m.patch.frozen.is_empty()
                    || !m.patch.committed_deltas.is_empty()
                    || !m.patch.committed_extras.is_empty()
            );
            return;
        };
        // Reusing the indexer's counts gives the same as counting everything again.
        let again =
            crate::nav::lines::edited_index_with(&self.src, &self.skel, &self.cfg, false).unwrap();
        for (i, (a, b)) in tix.containers.iter().zip(&again.containers).enumerate() {
            assert_eq!(
                (a.pretty.lines, a.pretty.saved, &a.pretty.marks),
                (b.pretty.lines, b.pretty.saved, &b.pretty.marks),
                "container {i} at {} of: {}",
                a.start,
                String::from_utf8_lossy(bytes)
            );
        }
        let want_doc = Doc::new(bytes, fresh, &self.cfg);
        let doc = Doc::new(&self.src, &tix, &self.cfg);
        for l in [Layout { inline: false }, Layout { inline: true }] {
            let lines = |d: &dyn Fn(u64) -> Vec<(Vec<u64>, Part, String)>| d(0);
            let want = lines(&|from| {
                want_doc
                    .text_lines(from, l)
                    .map(|x| {
                        (
                            x.path.clone(),
                            x.part,
                            want_doc.render_line(&x, TOKEN_CAP).text(),
                        )
                    })
                    .collect()
            });
            let walk = |from: u64| -> Vec<(Vec<u64>, Part, String)> {
                doc.text_lines(from, l)
                    .map(|x| {
                        (
                            x.path.clone(),
                            x.part,
                            doc.render_line(&x, TOKEN_CAP).text(),
                        )
                    })
                    .collect()
            };
            let got = walk(0);
            assert_eq!(
                got.iter().map(|x| &x.2).collect::<Vec<_>>(),
                want.iter().map(|x| &x.2).collect::<Vec<_>>(),
                "text view ({l:?}) of: {}",
                String::from_utf8_lossy(bytes)
            );
            assert_eq!(got, want, "paths ({l:?})");
            assert_eq!(doc.text_line_count(l), Some(want.len() as u64), "{l:?}");
            for (i, (path, part, _)) in want.iter().enumerate().step_by(3) {
                let seek = doc.text_lines(i as u64, l).next().map(|x| x.path);
                assert_eq!(seek.as_ref(), Some(path), "seek to line {i} ({l:?})");
                let back = doc.text_line_of(path, *part == Part::Close, l);
                assert_eq!(back, Some(i as u64), "line of {path:?} ({l:?})");
            }
        }
    }

    fn apply(&mut self, op: &Op) -> Result<ops::Outcome, String> {
        let before = self.bytes();
        let r = self.src.edit(&self.skel, &self.cfg, op);
        if r.is_err() {
            assert_eq!(
                self.bytes(),
                before,
                "a failed operation must not change anything"
            );
        }
        r
    }
}

fn random_op(v: &Value, ndjson: bool, pick: usize, kind: usize, snip: usize) -> Op {
    let mut all = Vec::new();
    let mut prefix = Vec::new();
    match v {
        Value::Array(a) => {
            for (i, x) in a.iter().enumerate() {
                prefix.push(i as u64);
                paths(x, &mut prefix, &mut all, false);
                prefix.pop();
            }
        }
        _ => unreachable!(),
    }
    let (path, in_obj, is_container) =
        all.get(pick % all.len().max(1))
            .cloned()
            .unwrap_or((vec![0], false, false));
    let value = snippet(snip);
    match kind % 6 {
        0 => Op::Replace { path, value },
        1 if in_obj => Op::Rename {
            path,
            key: format!("r{snip}\"é"),
        },
        2 if is_container || (ndjson && path.len() == 1) => {
            // among the container's children (into the root for an NDJSON root)
            let (parent, is_obj) = if is_container {
                let node = path.iter().fold(v, |acc, &i| match acc {
                    Value::Array(a) => &a[i as usize],
                    Value::Object(o) => o.values().nth(i as usize).unwrap(),
                    _ => acc,
                });
                (path.clone(), node.is_object())
            } else {
                (Vec::new(), false)
            };
            let node = parent.iter().fold(v, |acc, &i| match acc {
                Value::Array(a) => &a[i as usize],
                Value::Object(o) => o.values().nth(i as usize).unwrap(),
                _ => acc,
            });
            let n = match node {
                Value::Array(a) => a.len(),
                Value::Object(o) => o.len(),
                _ => 0,
            } as u64;
            let at = (snip as u64) % (n + 1);
            if snip % 4 == 1 {
                Op::InsertMany {
                    parent,
                    at,
                    items: (0..2 + snip % 3)
                        .map(|j| {
                            (
                                is_obj.then(|| format!("n{snip}_{j}")),
                                snippet(snip / 4 + j),
                            )
                        })
                        .collect(),
                }
            } else {
                Op::Insert {
                    parent,
                    at,
                    key: is_obj.then(|| format!("n{snip}")),
                    value,
                }
            }
        }
        3 | 4 => Op::Delete { path },
        5 if !in_obj => Op::ReplaceMany {
            path,
            values: (0..2 + snip % 3).map(|j| snippet(snip / 3 + j)).collect(),
        },
        _ => Op::Replace { path, value },
    }
}

fn run_case(bytes: &[u8], format: Format, mode: Mode, ops: &[(usize, usize, usize)]) {
    let mut c = open(bytes, format, mode);
    let original = c.check();
    let ndjson = format == Format::Ndjson;
    let header = Header {
        seq: 1,
        flags: 0,
        format,
        base: Fingerprint::of(&std::fs::File::open(&c.path).unwrap()).unwrap(),
        content: None,
        records: None,
    };
    let side = tmp("doc.jvedit", b"");
    let mut log = SidecarWriter::create(&side, &header).unwrap();
    let mut states = vec![c.bytes()];
    for &(pick, kind, snip) in ops {
        let v = c.check();
        let op = random_op(&v, ndjson, pick, kind, snip);
        if c.apply(&op).is_ok() {
            let t = c.src.map.applied().last().unwrap().clone();
            log.log_txn(&c.src.map.add, &t).unwrap();
            states.push(c.bytes());
        }
    }
    let last = c.check();
    // Sidecar replay on a fresh source ≡ the same state.
    let loaded = sidecar::read(&side).unwrap().unwrap();
    assert!(!loaded.torn);
    let mut fresh = open(bytes, format, mode);
    let (n, err) = sidecar::replay(&mut fresh.src.map, &loaded.records);
    assert_eq!((n, err), (loaded.records.len(), None));
    assert_eq!(fresh.bytes(), c.bytes());
    assert_eq!(fresh.check(), last);
    // Undo all the way: every intermediate state comes back, identity at the end.
    let mut k = states.len() - 1;
    while c.src.undo().is_some() {
        k -= 1;
        assert_eq!(c.bytes(), states[k]);
        c.check();
    }
    assert!(c.src.map.is_identity());
    assert_eq!(c.check(), original);
    // Redo all the way.
    while c.src.redo().is_some() {
        k += 1;
        assert_eq!(c.bytes(), states[k]);
    }
    assert_eq!(c.check(), last);
    let _ = std::fs::remove_file(&side);
    let _ = std::fs::remove_file(&c.path);
    let _ = std::fs::remove_file(&fresh.path);
}

/// QA round 4: a journal cut exactly at a record boundary used to read as a shorter, valid
/// history. The record count in the header exposes the cut; without it (older sidecars) a
/// journal with no transaction left still never passes for "everything undone".
#[test]
fn a_cut_at_a_record_boundary_is_detected() {
    let bytes = br#"[1, 2, 3, 4]"#;
    let mut c = open(bytes, Format::Json, Mode::Pread);
    let header = Header {
        seq: 1,
        flags: 0,
        format: Format::Json,
        base: Fingerprint::of(&std::fs::File::open(&c.path).unwrap()).unwrap(),
        content: None,
        records: None,
    };
    let side = tmp("cut.jvedit", b"");
    let mut log = SidecarWriter::create(&side, &header).unwrap();
    for (i, v) in ["70", "71", "72"].iter().enumerate() {
        c.apply(&Op::Replace {
            path: vec![0, i as _],
            value: (*v).into(),
        })
        .unwrap();
        let t = c.src.map.applied().last().unwrap().clone();
        log.log_txn(&c.src.map.add, &t).unwrap();
    }
    let seq = c.src.map.applied().last().unwrap().seq;
    c.src.undo().unwrap();
    log.log_undo(seq).unwrap();
    drop(log);
    let full = std::fs::read(&side).unwrap();
    let all = sidecar::read(&side).unwrap().unwrap();
    let n = all.records.len() as u64;
    assert_eq!(
        (all.header.records, all.missing, all.torn),
        (Some(n), 0, false)
    );
    assert!(sidecar::has_history(&all.records));
    // Every record boundary short of the end: the header knows records are gone.
    for (k, &end) in all.ends.iter().enumerate().take(all.ends.len() - 1) {
        std::fs::write(&side, &full[..end as usize]).unwrap();
        let l = sidecar::read(&side).unwrap().unwrap();
        assert!(!l.torn);
        assert_eq!(l.missing, n - (k as u64 + 1), "cut after record {k}");
    }
    // The same cuts in a sidecar whose header has no count (an older build): the first record
    // is an Add — no transaction, so it is not mistaken for an undone history.
    let mut old = full.clone();
    let legacy = Header {
        seq: all.header.seq + 1,
        records: None,
        ..all.header.clone()
    };
    old[..sidecar::SLOT].copy_from_slice(&legacy.encode(all.version));
    let first = all.ends[0] as usize;
    std::fs::write(&side, &old[..first]).unwrap();
    let l = sidecar::read(&side).unwrap().unwrap();
    assert_eq!((l.header.records, l.missing), (None, 0));
    assert!(matches!(l.records[..], [sidecar::Record::Add { .. }]));
    assert!(!sidecar::has_history(&l.records));
    // Resuming a counted journal keeps the count exact (here: after dropping the undo).
    std::fs::write(&side, &full).unwrap();
    let end = all.ends[all.ends.len() - 2];
    drop(SidecarWriter::resume(&side, end, c.src.map.add.len() as u64).unwrap());
    let l = sidecar::read(&side).unwrap().unwrap();
    assert_eq!((l.header.records, l.missing), (Some(n - 1), 0));
    let _ = std::fs::remove_file(&side);
    let _ = std::fs::remove_file(&c.path);
}

fn ops() -> impl Strategy<Value = Vec<(usize, usize, usize)>> {
    prop::collection::vec((any::<usize>(), any::<usize>(), any::<usize>()), 1..10)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn json_edits_match_fresh_index(v in json_value(), pretty in any::<bool>(), mmap in any::<bool>(), ops in ops()) {
        let v = match v { Value::Object(_) | Value::Array(_) => v, other => Value::Array(vec![other]) };
        let bytes = if pretty { serde_json::to_vec_pretty(&v) } else { serde_json::to_vec(&v) }.unwrap();
        run_case(&bytes, Format::Json, if mmap { Mode::Mmap } else { Mode::Pread }, &ops);
    }

    #[test]
    fn ndjson_edits_match_fresh_index(recs in prop::collection::vec(json_value(), 1..8), mmap in any::<bool>(), ops in ops()) {
        let mut bytes = Vec::new();
        for r in &recs {
            bytes.extend(serde_json::to_vec(r).unwrap());
            bytes.push(b'\n');
        }
        run_case(&bytes, Format::Ndjson, if mmap { Mode::Mmap } else { Mode::Pread }, &ops);
    }
}

#[test]
fn deleting_first_child_of_big_container_keeps_navigation() {
    // Large array (T=48): after deleting checkpoint 0 the `start + 1` fallback carries the parse.
    let doc = format!(
        "[{}]",
        (0..60)
            .map(|i| format!("\"{i:03}\""))
            .collect::<Vec<_>>()
            .join(",")
    );
    let mut c = open(doc.as_bytes(), Format::Json, Mode::Mmap);
    assert!(
        c.skel.containers.len() > 1,
        "there should be a large container"
    );
    c.apply(&Op::Delete { path: vec![0, 0] }).unwrap();
    c.apply(&Op::Delete { path: vec![0, 0] }).unwrap();
    c.apply(&Op::Insert {
        parent: vec![0],
        at: 0,
        key: None,
        value: "\"új\"".into(),
    })
    .unwrap();
    let v = c.check();
    assert_eq!(v[0][0], Value::String("új".into()));
    assert_eq!(v[0][1], Value::String("002".into()));
    assert_eq!(v[0].as_array().unwrap().len(), 59);
}

/// A snapshot of any logical range (sent to the jq worker) reads back exactly that range of the
/// edited view, including add-buffer bytes larger than a protocol frame.
#[test]
fn snapshot_of_a_range_reads_the_edited_bytes() {
    use crate::edit::reader::PieceReader;
    use std::io::Read;
    let mut doc = String::from("[\n");
    for i in 0..60 {
        doc.push_str(&format!("  {{\"id\": {i}, \"v\": \"x{i}\"}},\n"));
    }
    doc.push_str("  {\"id\": 60, \"v\": \"x60\"}\n]\n");
    let big = format!("\"{}\"", "b".repeat(1_300_000));
    let mut c = open(doc.as_bytes(), Format::Json, Mode::Pread);
    c.apply(&Op::Replace {
        path: vec![0, 3, 1],
        value: big,
    })
    .unwrap();
    c.apply(&Op::Delete { path: vec![0, 20] }).unwrap();
    c.apply(&Op::Insert {
        parent: vec![0, 30],
        at: 1,
        key: Some("new".into()),
        value: "[1, 2, 3]".into(),
    })
    .unwrap();
    let bytes = c.bytes();
    let n = bytes.len() as u64;
    let mut ranges = vec![(0, n), (0, 0), (n, n), (5, 1_300_100), (40, 41)];
    for k in 1..40u64 {
        let a = (k * 7919 * 131) % n;
        let b = (a + k * k * 1013).min(n);
        ranges.push((a, b));
    }
    for (a, b) in ranges {
        let (pieces, add) = c.src.snapshot(a, b);
        assert!(
            add.len() as u64 <= b - a,
            "only add bytes inside the range travel"
        );
        let mut r = PieceReader::from_parts(std::fs::File::open(&c.path).unwrap(), pieces, add);
        assert_eq!(r.total(), b - a);
        let mut got = Vec::new();
        r.read_to_end(&mut got).unwrap();
        assert!(got == bytes[a as usize..b as usize], "range {a}..{b}");
    }
}

#[test]
fn scoped_search_over_the_edited_view() {
    use crate::search::{Scope, SearchEvent, SearchQuery, search_impl};
    let mut doc = String::from("[\n");
    for i in 0..80 {
        doc.push_str(&format!("  {{\"status\": \"ok\", \"id\": {i}}},\n"));
    }
    doc.push_str("  {\"status\": \"ok\", \"id\": 80}\n]\n");
    for mode in [Mode::Mmap, Mode::Pread] {
        let mut c = open(doc.as_bytes(), Format::Json, mode);
        c.apply(&Op::Replace {
            path: vec![0, 5, 0],
            value: "\"fatal error \\\"x\\\"\"".into(),
        })
        .unwrap();
        c.apply(&Op::Insert {
            parent: vec![0, 40],
            at: 2,
            key: Some("név".into()),
            value: "\"\\u00e9rt\\u00e9k\"".into(),
        })
        .unwrap();
        c.apply(&Op::Replace {
            path: vec![0, 70, 0],
            value: "\"error\"".into(),
        })
        .unwrap();
        c.apply(&Op::Rename {
            path: vec![0, 70, 1],
            key: "status code".into(),
        })
        .unwrap();
        c.apply(&Op::Delete { path: vec![0, 10] }).unwrap();
        let bytes = c.bytes();
        let pair = |k: &str, v: &str| SearchQuery {
            text: k.into(),
            case_insensitive: false,
            scope: Scope::Pair { value: v.into() },
        };
        let plain = |t: &str, scope: Scope| SearchQuery {
            text: t.into(),
            case_insensitive: false,
            scope,
        };
        let cases = [
            (pair("status", "error"), 2),
            (pair("status", "\"x\""), 1),
            (pair("név", "érték"), 1),
            (pair("status code", ""), 1),
            (pair("status", ""), 80),
            (plain("status", Scope::Keys), 81),
            (plain("error", Scope::Values), 2),
            (plain("érték", Scope::Values), 1),
            (plain("név", Scope::Keys), 1),
        ];
        let doc = Doc::with_index(&c.src, c.src.index(&c.skel), &c.cfg);
        for (q, n) in &cases {
            let mut hits = Vec::new();
            let total = search_impl(
                c.src.reader(&c.path).unwrap(),
                q,
                usize::MAX,
                97,
                13,
                40,
                &std::sync::atomic::AtomicBool::new(false),
                |e| {
                    if let SearchEvent::Hits(h) = e {
                        hits.extend(h);
                    }
                },
            )
            .unwrap();
            assert_eq!(total, *n, "{q:?}");
            assert_eq!(hits, crate::search::tests::expected(&bytes, q), "{q:?}");
            // Every pair hit locates into the member with that key.
            if let Scope::Pair { .. } = q.scope {
                for &h in &hits {
                    let path = doc.locate(h);
                    let jp = doc.json_path(&path);
                    assert!(
                        jp.ends_with(&format!(".{}", q.text))
                            || jp.ends_with(&format!("['{}']", q.text)),
                        "{jp} for {q:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn torn_sidecar_tail_is_cut_at_last_good_record() {
    let mut c = open(b"[1,2,3]", Format::Json, Mode::Pread);
    let header = Header {
        seq: 1,
        flags: 0,
        format: Format::Json,
        base: Fingerprint::of(&std::fs::File::open(&c.path).unwrap()).unwrap(),
        content: None,
        records: None,
    };
    let side = tmp("t.jvedit", b"");
    let mut log = SidecarWriter::create(&side, &header).unwrap();
    for (i, v) in ["10", "20", "30"].iter().enumerate() {
        c.apply(&Op::Replace {
            path: vec![0, i as u64],
            value: (*v).into(),
        })
        .unwrap();
        let t = c.src.map.applied().last().unwrap().clone();
        log.log_txn(&c.src.map.add, &t).unwrap();
    }
    drop(log);
    let full = std::fs::read(&side).unwrap();
    let good = sidecar::read(&side).unwrap().unwrap();
    assert_eq!(good.records.len(), 6); // 3 × (Add + Txn)
    // Every truncation point and every single-byte corruption: recovers up to the last intact
    // record.
    for cut in (8192..full.len()).step_by(3) {
        for corrupt in [false, true] {
            let mut b = full.clone();
            if corrupt {
                b[cut] ^= 0x5A;
            } else {
                b.truncate(cut);
            }
            std::fs::write(&side, &b).unwrap();
            let l = sidecar::read(&side).unwrap().unwrap();
            assert!(l.records.len() < 6 || corrupt);
            assert!(l.valid_end <= b.len() as u64);
            let mut f = open(b"[1,2,3]", Format::Json, Mode::Pread);
            let (n, err) = sidecar::replay(&mut f.src.map, &l.records);
            assert_eq!(err, None);
            assert_eq!(n, l.records.len());
            let v = f.check();
            assert!(v[0].as_array().unwrap().len() == 3);
            let _ = std::fs::remove_file(&f.path);
        }
    }
    let _ = std::fs::remove_file(&side);
}

#[test]
fn fingerprint_detects_same_size_rewrite() {
    let p = tmp("fp.json", b"{\"a\":1}");
    let a = Fingerprint::of(&std::fs::File::open(&p).unwrap()).unwrap();
    std::fs::write(&p, b"{\"a\":2}").unwrap();
    let b = Fingerprint::of(&std::fs::File::open(&p).unwrap()).unwrap();
    assert_eq!(a.len, b.len);
    assert_ne!(a.samples, b.samples);
    let _ = std::fs::remove_file(&p);
}

#[test]
/// Regression (proptest): two deletions at the same spot in a large object — a dead checkpoint's
/// key must not be smaller than the previous live one's (`d_strict`).
fn two_deletes_at_the_same_point_keep_checkpoint_order() {
    let recs = vec![
        serde_json::json!([null, {"": null, "\\": null, "a": null, "b": null}]),
        serde_json::json!({"": [null], "a": null}),
        serde_json::json!({"": {"": null, "\"": null, "a": null}, "\\\\": {"": -10000000000i64, "\"aa\"\"": null, "a": 10000000000i64, "b": null}}),
    ];
    let mut bytes = Vec::new();
    for r in &recs {
        bytes.extend(serde_json::to_vec(r).unwrap());
        bytes.push(b'\n');
    }
    let ops = [
        (6643491718315211222usize, 2396730281949168133usize, 0usize),
        (9268468985976524304, 1704263843302394373, 0),
        (12755888595374699051, 8158146740022553253, 0),
    ];
    let mut c = open(&bytes, Format::Ndjson, Mode::Pread);
    for &(pick, kind, snip) in &ops {
        let v = c.check();
        let op = random_op(&v, true, pick, kind, snip);
        c.apply(&op).unwrap();
    }
    c.check();
}

// ---------------- E2: in-place write ----------------

use super::inplace::{self, CommitError, Lock};

struct NoLock;
impl Lock for NoLock {
    fn release(&mut self) {}
    fn acquire(&mut self) {}
}

fn header_for(path: &std::path::Path, format: Format) -> Header {
    Header {
        seq: 1,
        flags: 0,
        format,
        base: Fingerprint::of(&std::fs::File::open(path).unwrap()).unwrap(),
        content: None,
        records: None,
    }
}

fn serde_values(bytes: &[u8], ndjson: bool) -> Vec<Value> {
    if ndjson {
        serde_json::Deserializer::from_slice(bytes)
            .into_iter::<Value>()
            .map(|v| v.unwrap())
            .collect()
    } else {
        vec![serde_json::from_slice(bytes).unwrap()]
    }
}

/// Reopen: fresh index on the file on disk + replay of the sidecar (if any).
fn reopen(c: &Case, side: &std::path::Path, mode: Mode) -> Case {
    let disk = std::fs::read(&c.path).unwrap();
    let skel = index_slice(&disk, &c.cfg).unwrap();
    let mut src = EditedSource::new(Source::open(&c.path, mode).unwrap());
    if side.exists() {
        let l = sidecar::read(side).unwrap().unwrap();
        assert_eq!(
            l.header.base,
            Fingerprint::of(&std::fs::File::open(&c.path).unwrap()).unwrap(),
            "the sidecar points to the new base file"
        );
        let (n, err) = sidecar::replay(&mut src.map, &l.records);
        assert_eq!((n, err), (l.records.len(), None));
    }
    Case {
        src,
        skel,
        cfg: c.cfg.clone(),
        path: c.path.clone(),
    }
}

fn run_commit_case(bytes: &[u8], format: Format, mode: Mode, ops: &[(usize, usize, usize, bool)]) {
    let ndjson = format == Format::Ndjson;
    let mut c = open(bytes, format, mode);
    let side = tmp("e2.jvedit", b"");
    let _ = std::fs::remove_file(&side);
    let mut writer: Option<SidecarWriter> = None;
    let mut header = header_for(&c.path, format);
    for &(pick, kind, snip, commit) in ops {
        let v = c.check();
        let op = random_op(&v, ndjson, pick, kind, snip);
        if c.apply(&op).is_ok() {
            if writer.is_none() {
                header = header_for(&c.path, format);
                writer = Some(SidecarWriter::create(&side, &header).unwrap());
            }
            let t = c.src.map.applied().last().unwrap().clone();
            writer
                .as_mut()
                .unwrap()
                .log_txn(&c.src.map.add, &t)
                .unwrap();
        }
        if !commit || writer.is_none() {
            continue;
        }
        let logical = c.bytes();
        let rep = inplace::commit(&mut c.src, &c.path, &mut writer, &header, &mut NoLock, None)
            .unwrap_or_else(|e| panic!("{e}"));
        // The logical content must not change (only whitespace padding may be added).
        let after = c.bytes();
        assert_eq!(serde_values(&after, ndjson), serde_values(&logical, ndjson));
        let disk = std::fs::read(&c.path).unwrap();
        // The disk is always valid JSON / NDJSON.
        let _ = serde_values(&disk, ndjson);
        if !rep.pending_left {
            assert_eq!(disk, after, "everything written: disk = logical view");
            assert!(!side.exists() && writer.is_none());
        } else {
            assert!(side.exists() && writer.is_some());
        }
        assert_eq!(rep.remaining.is_empty(), !rep.pending_left);
        // Navigation is correct within the session (old Skeleton + committed facts)…
        c.check();
        // …and the same after reopening (fresh index + the sidecar snapshot).
        let r = reopen(&c, &side, mode);
        assert_eq!(r.bytes(), after);
        assert_eq!(r.check(), c.check());
        if writer.is_some() {
            header = sidecar::read(&side).unwrap().unwrap().header;
        }
    }
    let _ = std::fs::remove_file(&side);
    let _ = std::fs::remove_file(&c.path);
}

fn commit_ops() -> impl Strategy<Value = Vec<(usize, usize, usize, bool)>> {
    prop::collection::vec(
        (
            any::<usize>(),
            any::<usize>(),
            any::<usize>(),
            prop::bool::weighted(0.35),
        ),
        1..12,
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn json_commit_in_place_matches_logical_and_reopen(v in json_value(), pretty in any::<bool>(), mmap in any::<bool>(), ops in commit_ops()) {
        let v = match v { Value::Object(_) | Value::Array(_) => v, other => Value::Array(vec![other]) };
        let bytes = if pretty { serde_json::to_vec_pretty(&v) } else { serde_json::to_vec(&v) }.unwrap();
        run_commit_case(&bytes, Format::Json, if mmap { Mode::Mmap } else { Mode::Pread }, &ops);
    }

    #[test]
    fn ndjson_commit_in_place_matches_logical_and_reopen(recs in prop::collection::vec(json_value(), 1..8), mmap in any::<bool>(), ops in commit_ops()) {
        let mut bytes = Vec::new();
        for r in &recs {
            bytes.extend(serde_json::to_vec(r).unwrap());
            bytes.push(b'\n');
        }
        run_commit_case(&bytes, Format::Ndjson, if mmap { Mode::Mmap } else { Mode::Pread }, &ops);
    }
}

/// In pretty JSON the padding for a shrunk value goes AFTER the comma, before the LF.
#[test]
fn padding_goes_after_the_comma_before_lf() {
    let doc = b"{\n  \"a\": \"hosszu ertek\",\n  \"b\": 2\n}";
    let mut c = open(doc, Format::Json, Mode::Mmap);
    let side = tmp("pad.jvedit", b"");
    let header = header_for(&c.path, Format::Json);
    let mut writer = Some(SidecarWriter::create(&side, &header).unwrap());
    c.apply(&Op::Replace {
        path: vec![0, 0],
        value: "\"x\"".into(),
    })
    .unwrap();
    let rep =
        inplace::commit(&mut c.src, &c.path, &mut writer, &header, &mut NoLock, None).unwrap();
    assert_eq!((rep.written, rep.pending_left), (1, false));
    let disk = std::fs::read_to_string(&c.path).unwrap();
    assert_eq!(disk, "{\n  \"a\": \"x\",           \n  \"b\": 2\n}");
    assert_eq!(
        disk.len(),
        <[u8]>::len(doc),
        "the file length does not change"
    );
    c.check();
}

/// NDJSON: deleting in the middle → the line and its LF become spaces (no empty line); deleting
/// the last line and appending at the end of the file → truncate / extend.
#[test]
fn ndjson_delete_blanks_record_and_tail_ops_resize() {
    let doc = b"{\"n\":0}\n{\"n\":1}\n{\"n\":2}\n";
    let mut c = open(doc, Format::Ndjson, Mode::Mmap);
    let side = tmp("nd.jvedit", b"");
    let header = header_for(&c.path, Format::Ndjson);
    let mut writer = Some(SidecarWriter::create(&side, &header).unwrap());
    c.apply(&Op::Delete { path: vec![1] }).unwrap();
    inplace::commit(&mut c.src, &c.path, &mut writer, &header, &mut NoLock, None).unwrap();
    assert_eq!(
        std::fs::read(&c.path).unwrap(),
        b"{\"n\":0}\n        {\"n\":2}\n"
    );
    c.check();
    // Deleting the last line: truncation (no spaces-only line left behind).
    let header = header_for(&c.path, Format::Ndjson);
    let mut writer = Some(SidecarWriter::create(&side, &header).unwrap());
    c.apply(&Op::Delete { path: vec![1] }).unwrap();
    c.apply(&Op::Insert {
        parent: vec![],
        at: 1,
        key: None,
        value: "{\"n\":\"új\"}".into(),
    })
    .unwrap();
    let rep =
        inplace::commit(&mut c.src, &c.path, &mut writer, &header, &mut NoLock, None).unwrap();
    assert!(!rep.pending_left);
    assert_eq!(
        std::fs::read_to_string(&c.path).unwrap(),
        "{\"n\":0}\n{\"n\":\"új\"}\n"
    );
    c.check();
    let _ = std::fs::remove_file(&side);
}

/// Longer value in the middle: cannot be written in place, stays in the sidecar (marked), the
/// rest is written.
#[test]
fn growth_stays_in_sidecar_while_others_are_written() {
    let doc = b"[\"aaaa\", 1, \"bbbb\", 2]";
    let mut c = open(doc, Format::Json, Mode::Pread);
    let side = tmp("grow.jvedit", b"");
    let header = header_for(&c.path, Format::Json);
    let mut writer = Some(SidecarWriter::create(&side, &header).unwrap());
    c.apply(&Op::Replace {
        path: vec![0, 0],
        value: "\"x\"".into(),
    })
    .unwrap();
    c.apply(&Op::Replace {
        path: vec![0, 2],
        value: "\"hosszabb lett\"".into(),
    })
    .unwrap();
    let rep =
        inplace::commit(&mut c.src, &c.path, &mut writer, &header, &mut NoLock, None).unwrap();
    assert_eq!(rep.written, 1);
    assert_eq!(rep.remaining.len(), 1);
    assert!(rep.remaining[0].1.contains("grew by"));
    assert!(rep.pending_left && c.src.map.pending() == 1);
    assert_eq!(
        std::fs::read_to_string(&c.path).unwrap(),
        "[\"x\"   , 1, \"bbbb\", 2]"
    );
    let v = c.check();
    assert_eq!(v[0][2], Value::String("hosszabb lett".into()));
    let r = reopen(&c, &side, Mode::Pread);
    assert_eq!(r.check(), v);
    let _ = std::fs::remove_file(&side);
}

/// Crash while writing the .json (half a block): on open the pre-images are written back, the
/// .json is the old one, the edits are in the sidecar — nothing is lost.
#[test]
fn crash_during_write_is_rolled_back_on_open() {
    let mut doc = String::from("[");
    for i in 0..3000 {
        if i > 0 {
            doc.push(',');
        }
        doc.push_str(&format!("\"elem-{i:05}\""));
    }
    doc.push(']');
    for fail_at in [0usize, 1, 2] {
        let mut c = open(doc.as_bytes(), Format::Json, Mode::Mmap);
        let side = tmp("crash.jvedit", b"");
        let header = header_for(&c.path, Format::Json);
        let mut writer = Some(SidecarWriter::create(&side, &header).unwrap());
        // Three shortenings far apart (in separate blocks).
        for i in [10u64, 1500, 2900] {
            c.apply(&Op::Replace {
                path: vec![0, i],
                value: "0".into(),
            })
            .unwrap();
            let t = c.src.map.applied().last().unwrap().clone();
            writer
                .as_mut()
                .unwrap()
                .log_txn(&c.src.map.add, &t)
                .unwrap();
        }
        let logical = c.bytes();
        let r = inplace::commit(
            &mut c.src,
            &c.path,
            &mut writer,
            &header,
            &mut NoLock,
            Some(fail_at),
        );
        assert!(matches!(r, Err(CommitError::Interrupted(_))));
        drop(c.src); // "process death"
        drop(writer);
        assert_ne!(
            std::fs::read(&c.path).unwrap(),
            doc.as_bytes(),
            "half-written state"
        );
        let msg = inplace::recover_interrupted(&c.path, &side).unwrap();
        assert!(msg.is_some());
        assert_eq!(
            std::fs::read(&c.path).unwrap(),
            doc.as_bytes(),
            "rolled back"
        );
        // The sidecar holds the old edits and applies under the new fingerprint.
        let skel = index_slice(doc.as_bytes(), &c.cfg).unwrap();
        let mut f = Case {
            src: EditedSource::new(Source::open(&c.path, Mode::Mmap).unwrap()),
            skel,
            cfg: c.cfg.clone(),
            path: c.path.clone(),
        };
        let l = sidecar::read(&side).unwrap().unwrap();
        assert_eq!(
            l.header.base,
            Fingerprint::of(&std::fs::File::open(&c.path).unwrap()).unwrap()
        );
        assert_eq!(sidecar::replay(&mut f.src.map, &l.records).1, None);
        assert_eq!(f.bytes(), logical);
        f.check();
        let _ = std::fs::remove_file(&side);
    }
}

/// Foreign writer on the .json: commit does not write (nor start to), everything stays in the
/// sidecar.
#[test]
#[cfg(windows)]
fn foreign_writer_blocks_commit_without_writing() {
    let mut c = open(b"[\"hosszu\", 2]", Format::Json, Mode::Pread);
    let side = tmp("busy.jvedit", b"");
    let header = header_for(&c.path, Format::Json);
    let mut writer = Some(SidecarWriter::create(&side, &header).unwrap());
    c.apply(&Op::Replace {
        path: vec![0, 0],
        value: "1".into(),
    })
    .unwrap();
    let t = c.src.map.applied().last().unwrap().clone();
    writer
        .as_mut()
        .unwrap()
        .log_txn(&c.src.map.add, &t)
        .unwrap();
    let foreign = std::fs::OpenOptions::new()
        .write(true)
        .open(&c.path)
        .unwrap();
    let r = inplace::commit(&mut c.src, &c.path, &mut writer, &header, &mut NoLock, None);
    assert!(matches!(r, Err(CommitError::NotWritten(ref e)) if e.contains("another program")));
    drop(foreign);
    assert_eq!(std::fs::read(&c.path).unwrap(), b"[\"hosszu\", 2]");
    // The intent was removed from the journal: the sidecar replays unchanged.
    let l = sidecar::read(&side).unwrap().unwrap();
    assert!(
        !l.records
            .iter()
            .any(|r| matches!(r, sidecar::Record::Intent(_)))
    );
    assert_eq!(c.check()[0][0], serde_json::json!(1));
    let _ = std::fs::remove_file(&side);
}

/// Regression: a pending edit left over after commit is still there after reopening.
#[test]
fn pending_edit_survives_commit_and_reopen() {
    let doc = format!(
        "[{}]
",
        (0..40).map(|i| i.to_string()).collect::<Vec<_>>().join(",")
    );
    let mut c = open(doc.as_bytes(), Format::Ndjson, Mode::Pread);
    let side = tmp("pend.jvedit", b"");
    let header = header_for(&c.path, Format::Ndjson);
    let mut writer = Some(SidecarWriter::create(&side, &header).unwrap());
    c.apply(&Op::Replace {
        path: vec![0, 1],
        value: "[]".into(),
    })
    .unwrap();
    c.apply(&Op::Delete { path: vec![0, 20] }).unwrap();
    let rep =
        inplace::commit(&mut c.src, &c.path, &mut writer, &header, &mut NoLock, None).unwrap();
    assert_eq!((rep.written, rep.remaining.len()), (1, 1));
    let r = reopen(&c, &side, Mode::Pread);
    assert_eq!(r.bytes(), c.bytes());
    assert_eq!(r.check(), c.check());
    let _ = std::fs::remove_file(&side);
}

/// Regression: a dead checkpoint of a promoted (overlay) container must not come back to life
/// at the start of the overwritten region after commit.
#[test]
fn dead_overlay_checkpoint_is_not_revived_by_commit() {
    let bytes = b"{\"\":null}
[10000000000000000,null,[null,null,null]]
null
"
    .to_vec();
    let mut c = open(&bytes, Format::Ndjson, Mode::Pread);
    let side = tmp("ovl.jvedit", b"");
    let header = header_for(&c.path, Format::Ndjson);
    let mut writer = Some(SidecarWriter::create(&side, &header).unwrap());
    c.apply(&Op::Replace {
        path: vec![1, 2, 2],
        value: "[1, [2, 3]]".into(),
    })
    .unwrap();
    c.apply(&Op::Delete { path: vec![1, 1] }).unwrap();
    inplace::commit(&mut c.src, &c.path, &mut writer, &header, &mut NoLock, None).unwrap();
    let v = c.check();
    assert_eq!(v[1].as_array().map(Vec::len), Some(2));
    let _ = std::fs::remove_file(&side);
}

// ---------------- E3: class B (whitespace borrowing) ----------------

fn pretty_users(n: usize) -> String {
    let v = Value::Array(
        (0..n)
            .map(|i| serde_json::json!({"id": i, "email": format!("u{i}@x.hu"), "tags": [i, {"k": i}]}))
            .collect(),
    );
    serde_json::to_string_pretty(&serde_json::json!({ "users": v })).unwrap()
}

/// Longer value in pretty JSON: written in place by stealing nearby indentation / spaces (the
/// file length does not change); the old Skeleton's large containers / checkpoints stay correct
/// within the session via relocation, and after reopening too.
#[test]
fn growth_borrows_whitespace_and_relocates_skeleton() {
    let doc = pretty_users(40);
    for mode in [Mode::Mmap, Mode::Pread] {
        let mut c = open(doc.as_bytes(), Format::Json, mode);
        assert!(
            c.skel.containers.len() > 3,
            "there should be large containers"
        );
        let side = tmp("slack.jvedit", b"");
        let header = header_for(&c.path, Format::Json);
        let mut writer = Some(SidecarWriter::create(&side, &header).unwrap());
        c.apply(&Op::Replace {
            path: vec![0, 0, 3, 0], // keys in alphabetical order: email, id, tags
            value: "\"sokkal-hosszabb-email@pelda.hu\"".into(),
        })
        .unwrap();
        c.apply(&Op::Insert {
            parent: vec![0, 0, 10],
            at: 1,
            key: Some("uj".into()),
            value: "[1, 2]".into(),
        })
        .unwrap();
        let logical = c.bytes();
        let rep =
            inplace::commit(&mut c.src, &c.path, &mut writer, &header, &mut NoLock, None).unwrap();
        assert_eq!((rep.written, rep.remaining.len()), (2, 0), "{rep:?}");
        let disk = std::fs::read(&c.path).unwrap();
        assert_eq!(disk.len(), doc.len(), "the file length does not change");
        assert_eq!(disk, c.bytes(), "logical view = disk");
        assert_eq!(serde_values(&disk, false), serde_values(&logical, false));
        assert!(!c.src.map.patch.epochs.is_empty());
        let v = c.check();
        assert_eq!(v[0]["users"][3]["email"], "sokkal-hosszabb-email@pelda.hu");
        assert_eq!(v[0]["users"][10]["uj"], serde_json::json!([1, 2]));
        let r = reopen(&c, &side, mode);
        assert_eq!(r.check(), v);
        let _ = std::fs::remove_file(&side);
    }
}

/// Crash while writing a class B (multi-block) region: rollback, nothing is lost.
#[test]
fn crash_during_slack_write_is_rolled_back() {
    let doc = pretty_users(400);
    for fail_at in [0usize, 1] {
        let mut c = open(doc.as_bytes(), Format::Json, Mode::Pread);
        let side = tmp("slackcrash.jvedit", b"");
        let header = header_for(&c.path, Format::Json);
        let mut writer = Some(SidecarWriter::create(&side, &header).unwrap());
        for i in [5u64, 200, 390] {
            c.apply(&Op::Replace {
                path: vec![0, 0, i, 0],
                value: format!("\"egy-jóval-hosszabb-cím-{i}@pelda.hu\""),
            })
            .unwrap();
            let t = c.src.map.applied().last().unwrap().clone();
            writer
                .as_mut()
                .unwrap()
                .log_txn(&c.src.map.add, &t)
                .unwrap();
        }
        let logical = c.bytes();
        let r = inplace::commit(
            &mut c.src,
            &c.path,
            &mut writer,
            &header,
            &mut NoLock,
            Some(fail_at),
        );
        assert!(matches!(r, Err(CommitError::Interrupted(_))));
        drop(c.src);
        drop(writer);
        assert!(
            inplace::recover_interrupted(&c.path, &side)
                .unwrap()
                .is_some()
        );
        assert_eq!(std::fs::read(&c.path).unwrap(), doc.as_bytes());
        let skel = index_slice(doc.as_bytes(), &c.cfg).unwrap();
        let mut f = Case {
            src: EditedSource::new(Source::open(&c.path, Mode::Pread).unwrap()),
            skel,
            cfg: c.cfg.clone(),
            path: c.path.clone(),
        };
        let l = sidecar::read(&side).unwrap().unwrap();
        assert_eq!(sidecar::replay(&mut f.src.map, &l.records).1, None);
        assert_eq!(f.bytes(), logical);
        f.check();
        let _ = std::fs::remove_file(&side);
    }
}

// ---------------- E3: class C (tail shift) ----------------

use super::shift::{self, ShiftPlan};

/// Growing edits → E2 commit (A/D/B) → tail shift for the rest, optionally with a "crash" at
/// step n and resumption. At the end the disk is byte-for-byte the logical document, there is
/// no sidecar, and navigation on a fresh index gives the same result.
fn run_shift_case(
    bytes: &[u8],
    format: Format,
    mode: Mode,
    ops: &[(usize, usize, usize)],
    chunk: u64,
    crash: Option<usize>,
) {
    let ndjson = format == Format::Ndjson;
    let mut c = open(bytes, format, mode);
    let side = tmp("shift.jvedit", b"");
    let _ = std::fs::remove_file(&side);
    let header = header_for(&c.path, format);
    let mut writer = Some(SidecarWriter::create(&side, &header).unwrap());
    for &(pick, kind, snip) in ops {
        let v = c.check();
        // Bias towards growth: replace with a larger value / insert.
        let op = random_op(&v, ndjson, pick, if kind % 2 == 0 { 0 } else { 2 }, snip);
        if c.apply(&op).is_ok() {
            let t = c.src.map.applied().last().unwrap().clone();
            writer
                .as_mut()
                .unwrap()
                .log_txn(&c.src.map.add, &t)
                .unwrap();
        }
    }
    if c.src.map.pending() == 0 {
        return;
    }
    let want = c.bytes();
    let want_v = c.check();
    let rep =
        inplace::commit(&mut c.src, &c.path, &mut writer, &header, &mut NoLock, None).unwrap();
    if !rep.pending_left {
        assert_eq!(std::fs::read(&c.path).unwrap(), c.bytes());
        return;
    }
    let plan = ShiftPlan::new(&c.src, chunk).unwrap();
    let logical = c.bytes();
    assert_eq!(serde_values(&logical, ndjson), serde_values(&want, ndjson));
    assert_eq!(
        shift::logical_bytes(&plan, &c.path, &c.src.map.add).unwrap(),
        logical
    );
    let add = c.src.map.add.clone();
    drop(writer);
    drop(c.src); // drop the mapping and every handle (the shift opens exclusively)
    let done = std::sync::atomic::AtomicU64::new(0);
    match shift::run(&c.path, &side, &plan, &add, None, &done, crash) {
        Ok(()) => assert!(crash.is_none_or(|k| k >= plan.steps().len())),
        Err(_) => {
            // "Crash": the next start resumes from the journal.
            let r = shift::pending_at(&side).expect("the sidecar reports the interrupted shift");
            assert_eq!(r.plan, plan);
            shift::run(
                &c.path,
                &r.sidecar,
                &r.plan,
                &r.add,
                Some(r.last),
                &done,
                None,
            )
            .unwrap();
        }
    }
    shift::finish(&c.path, &side).unwrap();
    assert!(shift::pending_at(&side).is_none());
    let disk = std::fs::read(&c.path).unwrap();
    assert_eq!(
        disk, logical,
        "the disk is byte-for-byte the logical document"
    );
    // Reopen (fresh index, no sidecar): the same tree.
    let skel = index_slice(&disk, &c.cfg).unwrap();
    let r = Case {
        src: EditedSource::new(Source::open(&c.path, mode).unwrap()),
        skel,
        cfg: c.cfg.clone(),
        path: c.path.clone(),
    };
    assert_eq!(r.check(), want_v);
    let _ = std::fs::remove_file(&c.path);
}

fn shift_ops() -> impl Strategy<Value = Vec<(usize, usize, usize)>> {
    prop::collection::vec((any::<usize>(), any::<usize>(), any::<usize>()), 1..6)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn json_tail_shift_writes_the_logical_document(
        v in json_value(),
        pretty in any::<bool>(),
        mmap in any::<bool>(),
        ops in shift_ops(),
        chunk in prop::sample::select(vec![3u64, 7, 64, 4096]),
        crash in prop::option::of(0usize..6),
    ) {
        let v = match v { Value::Object(_) | Value::Array(_) => v, other => Value::Array(vec![other]) };
        let bytes = if pretty { serde_json::to_vec_pretty(&v) } else { serde_json::to_vec(&v) }.unwrap();
        run_shift_case(&bytes, Format::Json, if mmap { Mode::Mmap } else { Mode::Pread }, &ops, chunk, crash);
    }

    #[test]
    fn ndjson_tail_shift_writes_the_logical_document(
        recs in prop::collection::vec(json_value(), 1..8),
        ops in shift_ops(),
        chunk in prop::sample::select(vec![3u64, 7, 64, 4096]),
        crash in prop::option::of(0usize..6),
    ) {
        let mut bytes = Vec::new();
        for r in &recs {
            bytes.extend(serde_json::to_vec(r).unwrap());
            bytes.push(b'\n');
        }
        run_shift_case(&bytes, Format::Ndjson, Mode::Pread, &ops, chunk, crash);
    }
}

/// Small shift (Δ < chunk): steps are journaled (≈ 2× writes); large shift (Δ ≥ chunk): not.
#[test]
fn journal_only_when_source_overlaps_target() {
    let doc = format!(
        "[{}]",
        (0..200)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",")
    );
    let mut c = open(doc.as_bytes(), Format::Json, Mode::Pread);
    c.apply(&Op::Replace {
        path: vec![0, 1],
        value: "\"tizenhat-bajtos!\"".into(),
    })
    .unwrap();
    let small = ShiftPlan::new(&c.src, 64).unwrap().volume();
    assert!(small.journal > 0 && small.journal <= small.data);
    let big = ShiftPlan::new(&c.src, 8).unwrap().volume();
    assert_eq!(big.journal, 0, "Δ ≥ chunk: no overlap, no journal");
    let (lo, hi) = shift::estimate_secs(&small, shift::Drive::Hdd);
    assert!(lo > 0.0 && hi > lo);
    // Drive detection does not panic (the result depends on the machine).
    let _ = shift::drive_of(&c.path);
}

/// Resume after a write interrupted in the middle of a journaled step (Δ < chunk), from several
/// points.
#[test]
fn interrupted_journaled_step_resumes_from_the_ring() {
    let doc = format!(
        "[{}]",
        (0..3000)
            .map(|i| format!("\"e{i}\""))
            .collect::<Vec<_>>()
            .join(",")
    );
    for crash in [0usize, 1, 5] {
        run_shift_case(
            doc.as_bytes(),
            Format::Json,
            Mode::Mmap,
            &[(7, 0, 4), (2900, 0, 7), (1500, 1, 6)],
            4096,
            Some(crash),
        );
    }
}

// ---------------- E3: class C fast path (reflink splice, simulated clone) ----------------

use super::reflink::{self, CopyCloner};

/// Growing edits → (optional E2 commit) → splice with a simulated clone (checks cluster
/// alignment) → commit, optionally crashing after the commit point → recovery. At the end there
/// is no sidecar, no `.jvnew`, the file is value-equal to the logical document, and navigation
/// on a fresh index gives the same result.
fn run_reflink_case(
    bytes: &[u8],
    format: Format,
    mode: Mode,
    ops: &[(usize, usize, usize)],
    cluster: u64,
    commit_first: bool,
    crash: bool,
) {
    let cloner = CopyCloner { cluster };
    run_reflink_case_in(
        None,
        &cloner,
        bytes,
        format,
        mode,
        ops,
        cluster,
        commit_first,
        crash,
    );
}

/// Like [`open`], but in a given directory (live reflink test on a block-cloning volume).
fn open_in(dir: Option<&std::path::Path>, bytes: &[u8], format: Format, mode: Mode) -> Case {
    let Some(d) = dir else {
        return open(bytes, format, mode);
    };
    let cfg = small_cfg(format, 64);
    let path = d.join(format!(
        "doc-{}-{}.json",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, bytes).unwrap();
    let skel = index_slice(bytes, &cfg).unwrap();
    Case {
        src: EditedSource::new(Source::open(&path, mode).unwrap()),
        skel,
        cfg,
        path,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_reflink_case_in(
    dir: Option<&std::path::Path>,
    cloner: &dyn reflink::Cloner,
    bytes: &[u8],
    format: Format,
    mode: Mode,
    ops: &[(usize, usize, usize)],
    cluster: u64,
    commit_first: bool,
    crash: bool,
) {
    let ndjson = format == Format::Ndjson;
    let mut c = open_in(dir, bytes, format, mode);
    let side = tmp("reflink.jvedit", b"");
    let _ = std::fs::remove_file(&side);
    let header = header_for(&c.path, format);
    let mut writer = Some(SidecarWriter::create(&side, &header).unwrap());
    for &(pick, kind, snip) in ops {
        let v = c.check();
        let op = random_op(&v, ndjson, pick, kind % 5, snip);
        if c.apply(&op).is_ok() {
            let t = c.src.map.applied().last().unwrap().clone();
            writer
                .as_mut()
                .unwrap()
                .log_txn(&c.src.map.add, &t)
                .unwrap();
        }
    }
    if c.src.map.pending() == 0 {
        return;
    }
    let want = c.bytes();
    let want_v = c.check();
    if commit_first {
        let rep =
            inplace::commit(&mut c.src, &c.path, &mut writer, &header, &mut NoLock, None).unwrap();
        if !rep.pending_left {
            return;
        }
    }
    let st = reflink::splice(
        &c.src,
        &c.path,
        &reflink::new_path(&c.path),
        cluster,
        cloner,
    )
    .unwrap();
    assert!(st.padding < cluster.max(1) * (c.src.map.pieces.pieces().len() as u64 + 1));
    drop(writer);
    drop(c.src);
    let r = reflink::install(&c.path, &side, st.new_len, crash);
    assert_eq!(r.is_err(), crash);
    if crash {
        assert!(
            side.is_file(),
            "the sidecar still exists after the commit point"
        );
        assert!(reflink::recover(&c.path, &side).unwrap(), "roll-forward");
    }
    assert!(!side.is_file() && !reflink::new_path(&c.path).exists());
    assert!(!reflink::recover(&c.path, &side).unwrap());
    let disk = std::fs::read(&c.path).unwrap();
    assert_eq!(disk.len() as u64, st.new_len);
    assert_eq!(serde_values(&disk, ndjson), serde_values(&want, ndjson));
    let skel = index_slice(&disk, &c.cfg).unwrap();
    let r = Case {
        src: EditedSource::new(Source::open(&c.path, mode).unwrap()),
        skel,
        cfg: c.cfg.clone(),
        path: c.path.clone(),
    };
    assert_eq!(r.check(), want_v);
    let _ = std::fs::remove_file(&c.path);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn json_reflink_splice_writes_the_document(
        v in json_value(),
        pretty in any::<bool>(),
        mmap in any::<bool>(),
        ops in shift_ops(),
        cluster in prop::sample::select(vec![1u64, 4, 16, 64, 4096]),
        commit_first in any::<bool>(),
        crash in any::<bool>(),
    ) {
        let v = match v { Value::Object(_) | Value::Array(_) => v, other => Value::Array(vec![other]) };
        let bytes = if pretty { serde_json::to_vec_pretty(&v) } else { serde_json::to_vec(&v) }.unwrap();
        run_reflink_case(&bytes, Format::Json, if mmap { Mode::Mmap } else { Mode::Pread }, &ops, cluster, commit_first, crash);
    }

    #[test]
    fn ndjson_reflink_splice_writes_the_document(
        recs in prop::collection::vec(json_value(), 1..8),
        ops in shift_ops(),
        cluster in prop::sample::select(vec![1u64, 4, 16, 64, 4096]),
        commit_first in any::<bool>(),
        crash in any::<bool>(),
    ) {
        let mut bytes = Vec::new();
        for r in &recs {
            bytes.extend(serde_json::to_vec(r).unwrap());
            bytes.push(b'\n');
        }
        run_reflink_case(&bytes, Format::Ndjson, Mode::Pread, &ops, cluster, commit_first, crash);
    }
}

/// Large file, few edits: almost everything is cloned (metadata), only the bridges are written.
#[test]
fn reflink_clones_almost_everything() {
    let doc = format!(
        "[{}]",
        (0..20000)
            .map(|i| format!("\"e{i}\""))
            .collect::<Vec<_>>()
            .join(",")
    );
    let mut c = open(doc.as_bytes(), Format::Json, Mode::Mmap);
    for (i, v) in [
        (10u64, "\"egy-hosszabb-érték\""),
        (15000, "{\"a\": [1, 2, 3]}"),
    ] {
        c.apply(&Op::Replace {
            path: vec![0, i],
            value: v.into(),
        })
        .unwrap();
    }
    let out = reflink::new_path(&c.path);
    let st = reflink::splice(&c.src, &c.path, &out, 4096, &CopyCloner { cluster: 4096 }).unwrap();
    // Per bridge ≤ 2 clusters + padding (< 1 cluster), plus the tail's partial cluster.
    assert!(st.written <= 7 * 4096, "{st:?}");
    assert!(st.padding < 2 * 4096, "{st:?}");
    assert!(st.cloned >= doc.len() as u64 - 5 * 4096, "{st:?}");
    let disk = std::fs::read(&out).unwrap();
    assert_eq!(serde_values(&disk, false), serde_values(&c.bytes(), false));
    // Real capability probe: on the test machine's volume the result varies, but must not panic.
    let _ = reflink::probe(c.path.parent().unwrap());
    let _ = std::fs::remove_file(out);
}

/// One of our own threads that is shutting down (e.g. the background unmap) still holds the
/// file: the tail shift's exclusive open waits it out instead of treating it as a "crash"
/// (found by a 3000-case proptest run).
#[cfg(windows)]
#[test]
fn exclusive_open_waits_for_a_closing_handle() {
    use std::os::windows::fs::OpenOptionsExt;
    let p = tmp("busy.json", b"[1,2,3]");
    let held = std::fs::File::open(&p).unwrap();
    let t = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        drop(held);
    });
    let mut o = std::fs::OpenOptions::new();
    o.read(true).write(true).share_mode(0);
    assert_eq!(o.open(&p).err().and_then(|e| e.raw_os_error()), Some(32));
    let f = shift::retry_busy(|| o.open(&p));
    assert!(f.is_ok(), "{f:?}");
    t.join().unwrap();
    drop(f);
    let _ = std::fs::remove_file(&p);
}

// ---------------- E3: live reflink with a real block clone (JV_REFLINK_DIR) ----------------

/// A directory on a volume with block cloning (Windows: ReFS / Dev Drive; Linux: XFS with
/// reflink, Btrfs …); when unset, the live tests are skipped.
#[cfg(any(windows, target_os = "linux"))]
fn live_dir() -> Option<PathBuf> {
    let d = PathBuf::from(std::env::var_os("JV_REFLINK_DIR")?);
    std::fs::create_dir_all(&d).ok()?;
    Some(d)
}

/// The real `FSCTL_DUPLICATE_EXTENTS_TO_FILE` / `FICLONERANGE` with the full oracle: random edits, with / without
/// E2 first, crash after the commit point, mmap and pread — cluster size comes from the probe.
#[cfg(any(windows, target_os = "linux"))]
#[test]
fn live_reflink_with_real_block_clone() {
    let Some(dir) = live_dir() else { return };
    let cluster = reflink::probe(&dir).expect("the JV_REFLINK_DIR volume supports block cloning");
    let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig::with_cases(64));
    let strat = (
        json_value(),
        any::<bool>(),
        any::<bool>(),
        shift_ops(),
        any::<bool>(),
        any::<bool>(),
    );
    runner
        .run(&strat, |(v, pretty, mmap, ops, commit_first, crash)| {
            let v = match v {
                Value::Object(_) | Value::Array(_) => v,
                other => Value::Array(vec![other]),
            };
            let bytes = if pretty {
                serde_json::to_vec_pretty(&v)
            } else {
                serde_json::to_vec(&v)
            }
            .unwrap();
            let mode = if mmap { Mode::Mmap } else { Mode::Pread };
            run_reflink_case_in(
                Some(&dir),
                &reflink::BlockClone,
                &bytes,
                Format::Json,
                mode,
                &ops,
                cluster,
                commit_first,
                crash,
            );
            Ok(())
        })
        .unwrap();
}

/// Larger file (several MiB, length not a cluster multiple) with a real clone: the cloned part
/// is almost the whole file, the tail's partial cluster is written physically, clone targets
/// are aligned.
#[cfg(any(windows, target_os = "linux"))]
#[test]
fn live_reflink_large_file_clones_almost_everything() {
    let Some(dir) = live_dir() else { return };
    let cluster = reflink::probe(&dir).expect("the JV_REFLINK_DIR volume supports block cloning");
    let doc = format!(
        "[{}]",
        (0..400_000)
            .map(|i| format!("\"e{i}\""))
            .collect::<Vec<_>>()
            .join(",")
    );
    assert!(
        !(doc.len() as u64).is_multiple_of(cluster),
        "the tail should be a partial cluster"
    );
    for mode in [Mode::Mmap, Mode::Pread] {
        let mut c = open_in(Some(&dir), doc.as_bytes(), Format::Json, mode);
        c.apply(&Op::Replace {
            path: vec![0, 3],
            value: format!("\"{}\"", "h".repeat(400)),
        })
        .unwrap();
        let want = serde_values(&c.bytes(), false);
        let out = reflink::new_path(&c.path);
        let st = reflink::splice(&c.src, &c.path, &out, cluster, &reflink::BlockClone).unwrap();
        assert!(st.cloned >= doc.len() as u64 - 3 * cluster, "{st:?}");
        assert!(st.written <= 4 * cluster, "{st:?}");
        let side = c.path.with_extension("jvedit");
        let header = header_for(&c.path, Format::Json);
        drop(SidecarWriter::create(&side, &header).unwrap());
        drop(c.src);
        reflink::install(&c.path, &side, st.new_len, false).unwrap();
        let disk = std::fs::read(&c.path).unwrap();
        assert_eq!(disk.len() as u64, st.new_len);
        assert_eq!(serde_values(&disk, false), want);
        let r = Source::open(&c.path, mode).unwrap();
        assert_eq!(r.len(), st.new_len);
        drop(r);
        let _ = std::fs::remove_file(&c.path);
    }
}

/// Fallback contract on Linux: the probe says `None` exactly when `FICLONERANGE` does not work
/// in that directory (ext4 / tmpfs here → tail shift); with `JV_REFLINK_DIR` set it must say
/// `Some` and a real clone must be byte-exact.
#[cfg(target_os = "linux")]
#[test]
fn linux_probe_matches_ficlonerange() {
    use reflink::Cloner;
    let dir = live_dir().unwrap_or_else(std::env::temp_dir);
    let probe = reflink::probe(&dir);
    if std::env::var_os("JV_REFLINK_DIR").is_some() {
        assert!(probe.is_some(), "JV_REFLINK_DIR must support block cloning");
    }
    let b = probe.unwrap_or(4096);
    let (ps, pd) = (
        dir.join(format!("jv-ficlone-{}.a", std::process::id())),
        dir.join(format!("jv-ficlone-{}.b", std::process::id())),
    );
    let data: Vec<u8> = (0..2 * b).map(|i| (i % 253) as u8).collect();
    std::fs::write(&ps, &data).unwrap();
    let src = std::fs::File::open(&ps).unwrap();
    let dst = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&pd)
        .unwrap();
    dst.set_len(3 * b).unwrap();
    let r = reflink::BlockClone.clone_range(&src, &dst, b, 2 * b, b);
    match probe {
        Some(_) => {
            r.unwrap();
            let got = std::fs::read(&pd).unwrap();
            assert_eq!(got.get(2 * b as usize..), data.get(b as usize..));
            // Unaligned offsets are refused by the kernel, never silently copied.
            assert!(
                reflink::BlockClone
                    .clone_range(&src, &dst, 1, 0, b)
                    .is_err()
            );
        }
        None => assert!(r.is_err(), "probe said None but FICLONERANGE worked"),
    }
    drop((src, dst));
    let _ = std::fs::remove_file(&ps);
    let _ = std::fs::remove_file(&pd);
}

/// The reflink commit replaces the file: on Unix the original's mode bits survive.
#[cfg(unix)]
#[test]
fn reflink_splice_keeps_unix_mode() {
    use std::os::unix::fs::PermissionsExt;
    let doc = br#"[1, "a", {"k": true}]"#;
    let mut c = open_in(None, doc, Format::Json, Mode::Pread);
    std::fs::set_permissions(&c.path, std::fs::Permissions::from_mode(0o640)).unwrap();
    c.apply(&Op::Replace {
        path: vec![0, 1],
        value: format!("\"{}\"", "x".repeat(300)),
    })
    .unwrap();
    let out = reflink::new_path(&c.path);
    let cl = reflink::CopyCloner { cluster: 16 };
    reflink::splice(&c.src, &c.path, &out, 16, &cl).unwrap();
    let mode = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o640);
    drop(c.src);
    let _ = std::fs::remove_file(&out);
    let _ = std::fs::remove_file(&c.path);
}

// ---- Batches (F4-1): one transaction of many edits ≡ the same edits one by one, back to front ----

/// Where an op sits in document order: its path (an Insert: the insertion point) and a rank among
/// ops at one path (a member's key comes before its value).
fn op_key(op: &Op) -> (Vec<u64>, u8) {
    match op {
        Op::Insert { parent, at, .. } | Op::InsertMany { parent, at, .. } => {
            let mut p = parent.clone();
            p.push(*at);
            (p, 0)
        }
        Op::Rename { path, .. } => (path.clone(), 1),
        Op::Delete { path } => (path.clone(), 2),
        Op::Replace { path, .. } | Op::ReplaceMany { path, .. } => (path.clone(), 3),
    }
}

/// Two ops a batch refuses by design (a value-covering op and anything inside it, two ops at
/// one start); the generators keep only the first.
fn clash(a: &Op, b: &Op) -> bool {
    let (ka, kb) = (op_key(a).0, op_key(b).0);
    if ka == kb {
        return !matches!(
            (a, b),
            (Op::Rename { .. }, Op::Replace { .. }) | (Op::Replace { .. }, Op::Rename { .. })
        );
    }
    let under = |x: &Op, k: &[u64]| match x {
        Op::Replace { path, .. } | Op::Delete { path } | Op::ReplaceMany { path, .. } => {
            k.len() > path.len() && k.starts_with(path)
        }
        _ => false,
    };
    under(a, &kb) || under(b, &ka)
}

fn node_at<'a>(v: &'a Value, path: &[u64]) -> &'a Value {
    path.iter().fold(v, |acc, &i| match acc {
        Value::Array(a) => &a[i as usize],
        Value::Object(o) => o.values().nth(i as usize).unwrap(),
        _ => acc,
    })
}

fn child_count(v: &Value) -> u64 {
    match v {
        Value::Array(a) => a.len() as u64,
        Value::Object(o) => o.len() as u64,
        _ => 0,
    }
}

/// Deletes of a run of siblings — up to the last child for every third pick, so the batch has to
/// take the comma before each (the adjacent-comma case).
fn run_deletes(v: &Value, ndjson: bool, (pick, from, len): (usize, usize, usize)) -> Vec<Op> {
    let mut all = Vec::new();
    let mut prefix = Vec::new();
    if let Value::Array(a) = v {
        for (i, x) in a.iter().enumerate() {
            prefix.push(i as u64);
            paths(x, &mut prefix, &mut all, false);
            prefix.pop();
        }
    }
    let mut conts: Vec<(Vec<u64>, u64)> = all
        .into_iter()
        .filter(|(_, _, c)| *c)
        .map(|(p, _, _)| {
            let n = child_count(node_at(v, &p));
            (p, n)
        })
        .filter(|(_, n)| *n > 0)
        .collect();
    if ndjson {
        conts.push((Vec::new(), child_count(v)));
    }
    let Some((parent, n)) = conts.get(pick % conts.len().max(1)).cloned() else {
        return Vec::new();
    };
    let from = from as u64 % n;
    let to = if len % 3 == 0 {
        n
    } else {
        (from + 1 + len as u64 % (n - from)).min(n)
    };
    (from..to)
        .map(|k| {
            let mut path = parent.clone();
            path.push(k);
            Op::Delete { path }
        })
        .collect()
}

/// Applies `ops` (generated on `v`) as one batch to `a` and one by one, back to front, to `b`
/// (ops that fail alone are left out of the batch); compares, then checks the sidecar replay,
/// one undo and redo.
fn check_batch(a: &mut Case, b: &mut Case, ops: Vec<Op>) {
    let original = a.bytes();
    let mut order: Vec<usize> = (0..ops.len()).collect();
    order.sort_by(|&i, &j| op_key(&ops[j]).cmp(&op_key(&ops[i])));
    let mut kept = Vec::new();
    for i in order {
        if b.apply(&ops[i]).is_ok() {
            kept.push(ops[i].clone());
        }
    }
    if kept.is_empty() {
        return;
    }
    // The batch gets them in another order: it sorts them itself.
    kept.reverse();
    let out = a
        .src
        .edit_many(&a.skel, &a.cfg, &kept, "batch")
        .unwrap_or_else(|e| {
            panic!(
                "batch refused: {e}\nops: {kept:?}\ndocument: {}",
                String::from_utf8_lossy(&original)
            )
        });
    assert_eq!(
        String::from_utf8_lossy(&a.bytes()),
        String::from_utf8_lossy(&b.bytes()),
        "batch ≠ one by one; ops: {kept:?}\ndocument: {}",
        String::from_utf8_lossy(&original)
    );
    let want = b.check();
    assert_eq!(a.check(), want);
    assert_eq!(a.src.map.applied().len(), 1, "one transaction");
    assert_eq!(out.rows.len(), kept.len());
    let t = a.src.map.applied()[0].clone();
    assert_eq!(t.splices.len(), kept.len());
    // Sidecar: K_TXN (version 2) for a single splice, K_BATCH (version 3) otherwise.
    let side = tmp("batch.jvedit", b"");
    let mut log = SidecarWriter::create(&side, &header_for(&a.path, a.cfg.format)).unwrap();
    log.log_txn(&a.src.map.add, &t).unwrap();
    drop(log);
    let loaded = sidecar::read(&side).unwrap().unwrap();
    assert!(!loaded.torn);
    assert_eq!(loaded.version, if t.is_batch() { 3 } else { 2 });
    let mut fresh = open(&original, a.cfg.format, Mode::Pread);
    let (n, err) = sidecar::replay(&mut fresh.src.map, &loaded.records);
    assert_eq!((n, err), (loaded.records.len(), None));
    assert_eq!(fresh.bytes(), a.bytes());
    assert_eq!(fresh.check(), want);
    // One undo restores everything; redo re-applies.
    let rows = a.src.undo().unwrap();
    assert_eq!(rows.len(), kept.len());
    assert_eq!(a.bytes(), original);
    assert!(a.src.map.is_identity());
    a.check();
    a.src.redo().unwrap();
    assert_eq!(a.bytes(), b.bytes());
    assert_eq!(a.check(), want);
    let _ = std::fs::remove_file(&side);
    let _ = std::fs::remove_file(&fresh.path);
}

fn run_batch_case(
    bytes: &[u8],
    format: Format,
    mode: Mode,
    picks: &[(usize, usize, usize)],
    run: Option<(usize, usize, usize)>,
) {
    let ndjson = format == Format::Ndjson;
    let mut a = open(bytes, format, mode);
    let mut b = open(bytes, format, mode);
    let v = a.check();
    let mut ops: Vec<Op> = Vec::new();
    let candidates = run
        .map(|r| run_deletes(&v, ndjson, r))
        .unwrap_or_default()
        .into_iter()
        .chain(
            picks
                .iter()
                .map(|&(pick, kind, snip)| random_op(&v, ndjson, pick, kind, snip)),
        );
    for op in candidates {
        if !ops.iter().any(|o| clash(o, &op)) {
            ops.push(op);
        }
    }
    check_batch(&mut a, &mut b, ops);
    let _ = std::fs::remove_file(&a.path);
    let _ = std::fs::remove_file(&b.path);
}

fn batch_picks() -> impl Strategy<Value = Vec<(usize, usize, usize)>> {
    prop::collection::vec((any::<usize>(), any::<usize>(), any::<usize>()), 1..24)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn json_batch_matches_one_by_one(
        v in json_value(),
        pretty in any::<bool>(),
        picks in batch_picks(),
        run in prop::option::of((any::<usize>(), any::<usize>(), any::<usize>())),
    ) {
        let v = match v { Value::Object(_) | Value::Array(_) => v, other => Value::Array(vec![other]) };
        let bytes = if pretty { serde_json::to_vec_pretty(&v) } else { serde_json::to_vec(&v) }.unwrap();
        run_batch_case(&bytes, Format::Json, Mode::Mmap, &picks, run);
    }

    #[test]
    fn ndjson_batch_matches_one_by_one(
        recs in prop::collection::vec(json_value(), 1..8),
        picks in batch_picks(),
        run in prop::option::of((any::<usize>(), any::<usize>(), any::<usize>())),
    ) {
        let mut bytes = Vec::new();
        for r in &recs {
            bytes.extend(serde_json::to_vec(r).unwrap());
            bytes.push(b'\n');
        }
        run_batch_case(&bytes, Format::Ndjson, Mode::Pread, &picks, run);
    }
}

#[test]
fn batch_deletes_of_adjacent_children_take_the_comma_before() {
    for (doc, paths, want) in [
        ("[1,2,3]", vec![vec![0, 1], vec![0, 2]], "[1]"),
        ("[1,2,3]", vec![vec![0, 0], vec![0, 1], vec![0, 2]], "[]"),
        ("[1,2,3]", vec![vec![0, 0], vec![0, 1]], "[3]"),
        (
            "{\"a\": 1, \"b\": 2, \"c\": 3}",
            vec![vec![0, 1], vec![0, 2]],
            "{\"a\": 1}",
        ),
        (
            "[\n  1,\n  2,\n  3\n]",
            vec![vec![0, 1], vec![0, 2]],
            "[\n  1\n]",
        ),
    ] {
        let mut c = open(doc.as_bytes(), Format::Json, Mode::Pread);
        let ops: Vec<Op> = paths.into_iter().map(|path| Op::Delete { path }).collect();
        c.src.edit_many(&c.skel, &c.cfg, &ops, "del").unwrap();
        assert_eq!(String::from_utf8(c.bytes()).unwrap(), want, "{doc}");
        c.check();
        c.src.undo().unwrap();
        assert_eq!(c.bytes(), doc.as_bytes());
        let _ = std::fs::remove_file(&c.path);
    }
}

#[test]
fn batch_refusals_change_nothing() {
    let doc = br#"{"a": [1, 2, {"x": 3}], "b": "s"}"#;
    let mut c = open(doc, Format::Json, Mode::Pread);
    let replace = |path: Vec<u64>| Op::Replace {
        path,
        value: "7".into(),
    };
    for (ops, msg) in [
        (
            vec![replace(vec![0, 0]), replace(vec![0, 0, 2, 0])],
            "overlap",
        ),
        (
            vec![replace(vec![0, 0, 1]), replace(vec![0, 0, 1])],
            "overlap",
        ),
        (
            vec![
                Op::Insert {
                    parent: vec![0],
                    at: 0,
                    key: Some("k".into()),
                    value: "1".into(),
                },
                Op::Insert {
                    parent: vec![0],
                    at: 2,
                    key: Some("k".into()),
                    value: "2".into(),
                },
            ],
            "same object",
        ),
        (vec![replace(vec![0, 9])], "edit 1:"),
        (Vec::new(), "no edits"),
        (
            (0..=ops::MAX_BATCH).map(|_| replace(vec![0, 1])).collect(),
            "too many",
        ),
    ] {
        let e = c.src.edit_many(&c.skel, &c.cfg, &ops, "x").unwrap_err();
        assert!(e.contains(msg), "{e}");
        assert_eq!(c.bytes(), doc);
        assert!(c.src.map.is_identity());
    }
    let _ = std::fs::remove_file(&c.path);
}

/// Many edits in one big (overlay-free, Skeleton) array: replacements, single and adjacent
/// deletes, a deleted tail, inserts, renames — as one batch ≡ one by one.
#[test]
fn batch_in_a_big_array_matches_one_by_one() {
    let n = 240u64;
    let doc = format!(
        "[\n{}\n]",
        (0..n)
            .map(|i| format!("  {{\"id\": {i}, \"v\": \"x{i}\", \"t\": [{i}, {i}]}}"))
            .collect::<Vec<_>>()
            .join(",\n")
    );
    let mut ops = Vec::new();
    for i in (0..n).step_by(5) {
        ops.push(Op::Replace {
            path: vec![0, i, 1],
            value: format!("\"y{i}-{}\"", "z".repeat((i % 7) as usize)),
        });
    }
    for i in (3..n - 10).step_by(11) {
        ops.push(Op::Delete { path: vec![0, i] });
        ops.push(Op::Delete {
            path: vec![0, i + 1],
        });
    }
    for i in n - 6..n {
        ops.push(Op::Delete { path: vec![0, i] });
    }
    for i in (2..n - 10).step_by(13) {
        ops.push(Op::Insert {
            parent: vec![0],
            at: i,
            key: None,
            value: format!("{{\"new\": {i}}}"),
        });
    }
    for i in (1..n).step_by(9) {
        ops.push(Op::Rename {
            path: vec![0, i, 0],
            key: format!("id{i}"),
        });
    }
    let mut kept: Vec<Op> = Vec::new();
    for op in ops {
        if !kept.iter().any(|o| clash(o, &op)) {
            kept.push(op);
        }
    }
    let mut a = open(doc.as_bytes(), Format::Json, Mode::Mmap);
    let mut b = open(doc.as_bytes(), Format::Json, Mode::Mmap);
    let count = kept.len();
    assert!(count > 80, "{count}");
    check_batch(&mut a, &mut b, kept);
    assert_eq!(a.src.map.applied()[0].splices.len(), count);
    let _ = std::fs::remove_file(&a.path);
    let _ = std::fs::remove_file(&b.path);
}

/// The header goes into the slot NOT holding the current one (`create` writes slot A with seq 1;
/// writing seq 2 over it would leave no valid header if torn).
#[test]
fn header_update_writes_the_other_slot() {
    let doc = b"[1, 2, 3]";
    let mut c = open(doc, Format::Json, Mode::Pread);
    let side = tmp("slots.jvedit", b"");
    let mut log = SidecarWriter::create(&side, &header_for(&c.path, Format::Json)).unwrap();
    let ops = vec![
        Op::Replace {
            path: vec![0, 0],
            value: "7".into(),
        },
        Op::Delete { path: vec![0, 2] },
    ];
    c.src.edit_many(&c.skel, &c.cfg, &ops, "two").unwrap();
    let t = c.src.map.applied()[0].clone();
    log.log_txn(&c.src.map.add, &t).unwrap();
    drop(log);
    let raw = std::fs::read(&side).unwrap();
    // Slot B: the version 3 header (seq 2), flushed before the batch record; slot A: the
    // record count after it (seq 3, still version 3) — each write goes to the slot not holding
    // the current header.
    let seq = |at: usize| u64::from_le_bytes(raw[at + 16..at + 24].try_into().unwrap());
    assert_eq!(&raw[4096 + 8..4096 + 10], &3u16.to_le_bytes());
    assert_eq!(seq(4096), 2);
    assert_eq!(&raw[8..10], &3u16.to_le_bytes());
    assert_eq!(seq(0), 3);
    let loaded = sidecar::read(&side).unwrap().unwrap();
    assert_eq!((loaded.version, loaded.header.seq), (3, 3));
    assert_eq!(loaded.header.records, Some(loaded.records.len() as u64));
    let _ = std::fs::remove_file(&side);
    let _ = std::fs::remove_file(&c.path);
}

/// An insertion right before a small container (at its start) is outside it: the container does
/// not grow, nothing is promoted (it used to build a bogus overlay over the following bytes).
#[test]
fn batch_insert_before_an_edited_small_sibling() {
    let doc = "[[650649.7069673795,-1132053223095343552],-3,{\"a\":6718007770264641447,\"b\":true,\"c\":-26277596568,\"d\":19785343962},null]";
    let ops = vec![
        Op::Replace {
            path: vec![0, 0, 1],
            value: "[1, [2, 3]]".into(),
        },
        Op::Insert {
            parent: vec![0],
            at: 0,
            key: None,
            value: snippet(6),
        },
    ];
    let mut a = open(doc.as_bytes(), Format::Json, Mode::Mmap);
    let mut b = open(doc.as_bytes(), Format::Json, Mode::Mmap);
    check_batch(&mut a, &mut b, ops);
    let _ = std::fs::remove_file(&a.path);
    let _ = std::fs::remove_file(&b.path);
}

/// `ReplaceMany(k, [a, b, c])` ≡ `Replace(k, a)`, then `Insert(k + 1, b)`, `Insert(k + 2, c)`:
/// same bytes and structure, in compact and pretty arrays, NDJSON, first / middle / last
/// elements, and with values big enough to be promoted (T = 48 here).
#[test]
fn replace_many_equals_replace_then_inserts() {
    let big = format!(
        "[{}]",
        (0..30).map(|i| i.to_string()).collect::<Vec<_>>().join(",")
    );
    let cases: Vec<(&str, Format, Vec<u64>)> = vec![
        ("[1,2,3]", Format::Json, vec![0, 0]),
        ("[1,2,3]", Format::Json, vec![0, 1]),
        ("[1,2,3]", Format::Json, vec![0, 2]),
        (
            "[
  1,
  2,
  3
]",
            Format::Json,
            vec![0, 1],
        ),
        (
            "[
  1,
  2,
  3
]",
            Format::Json,
            vec![0, 2],
        ),
        (
            "{\"a\": [10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120]}",
            Format::Json,
            vec![0, 0, 5],
        ),
        (
            "{\"a\":1}
{\"b\":2}
{\"c\":3}
",
            Format::Ndjson,
            vec![1],
        ),
        (
            "{\"a\":1}
{\"b\":2}
{\"c\":3}",
            Format::Ndjson,
            vec![2],
        ),
    ];
    for (doc, format, path) in cases {
        for values in [
            vec!["7".to_owned(), "{\"x\": 1}".to_owned()],
            vec!["\"s\"".to_owned(), big.clone(), "null".to_owned()],
        ] {
            let mut a = open(doc.as_bytes(), format, Mode::Mmap);
            let mut b = open(doc.as_bytes(), format, Mode::Mmap);
            a.apply(&Op::ReplaceMany {
                path: path.clone(),
                values: values.clone(),
            })
            .unwrap();
            let (parent, k) = path.split_at(path.len() - 1);
            b.apply(&Op::Replace {
                path: path.clone(),
                value: values[0].clone(),
            })
            .unwrap();
            for (j, v) in values.iter().enumerate().skip(1) {
                b.apply(&Op::Insert {
                    parent: parent.to_vec(),
                    at: k[0] + j as u64,
                    key: None,
                    value: v.clone(),
                })
                .unwrap();
            }
            // Appending a line to an NDJSON file without a final line break adds one; the
            // replacement leaves the end of the file as it was.
            let mut got = a.bytes();
            if format == Format::Ndjson && !doc.ends_with('\n') && b.bytes().ends_with(b"\n") {
                got.push(b'\n');
            }
            assert_eq!(
                String::from_utf8_lossy(&got),
                String::from_utf8_lossy(&b.bytes()),
                "{doc} {path:?} {values:?}"
            );
            assert_eq!(a.check(), b.check());
            a.src.undo().unwrap();
            assert_eq!(a.bytes(), doc.as_bytes());
            a.check();
            let _ = std::fs::remove_file(&a.path);
            let _ = std::fs::remove_file(&b.path);
        }
    }
    // Refused: an object member, the JSON root, fewer than two values.
    let mut c = open(b"{\"a\": [1], \"b\": 2}", Format::Json, Mode::Mmap);
    for (path, n) in [(vec![0, 1], 2), (vec![0], 2), (vec![0, 0, 0], 1)] {
        let values = vec!["1".to_owned(); n];
        assert!(c.apply(&Op::ReplaceMany { path, values }).is_err());
    }
    let _ = std::fs::remove_file(&c.path);
}

/// `InsertMany(k, [a, b, c])` ≡ `Insert(k, a)`, `Insert(k + 1, b)`, `Insert(k + 2, c)`: same
/// bytes and structure in empty / compact / pretty arrays and objects, NDJSON, at the start,
/// middle and end, with values big enough to be promoted (T = 48 here).
#[test]
fn insert_many_equals_inserts() {
    let big = format!(
        "[{}]",
        (0..30).map(|i| i.to_string()).collect::<Vec<_>>().join(",")
    );
    let cases: Vec<(&str, Format, Vec<u64>, u64, bool)> = vec![
        ("[[]]", Format::Json, vec![0, 0], 0, false),
        ("[1,2,3]", Format::Json, vec![0], 0, false),
        ("[1,2,3]", Format::Json, vec![0], 1, false),
        ("[1,2,3]", Format::Json, vec![0], 3, false),
        ("[\n  1,\n  2\n]", Format::Json, vec![0], 0, false),
        ("[\n  1,\n  2\n]", Format::Json, vec![0], 2, false),
        ("{}", Format::Json, vec![0], 0, true),
        ("{\"a\": 1, \"b\": 2}", Format::Json, vec![0], 1, true),
        (
            "{\n  \"a\": 1,\n  \"b\": 2\n}",
            Format::Json,
            vec![0],
            2,
            true,
        ),
        ("{\"a\":1}\n{\"b\":2}\n", Format::Ndjson, vec![], 1, false),
        ("{\"a\":1}\n{\"b\":2}\n", Format::Ndjson, vec![], 2, false),
        ("{\"a\":1}\n{\"b\":2}", Format::Ndjson, vec![], 2, false),
    ];
    for (doc, format, parent, at, is_obj) in cases {
        for values in [
            vec!["7".to_owned(), "{\"x\": 1}".to_owned()],
            vec!["{\"s\":1}".to_owned(), big.clone(), "{}".to_owned()],
        ] {
            let items: Vec<(Option<String>, String)> = values
                .iter()
                .enumerate()
                .map(|(j, v)| (is_obj.then(|| format!("k{j}")), v.clone()))
                .collect();
            let mut a = open(doc.as_bytes(), format, Mode::Mmap);
            let mut b = open(doc.as_bytes(), format, Mode::Mmap);
            a.apply(&Op::InsertMany {
                parent: parent.clone(),
                at,
                items: items.clone(),
            })
            .unwrap();
            for (j, (key, value)) in items.iter().enumerate() {
                b.apply(&Op::Insert {
                    parent: parent.clone(),
                    at: at + j as u64,
                    key: key.clone(),
                    value: value.clone(),
                })
                .unwrap();
            }
            assert_eq!(
                String::from_utf8_lossy(&a.bytes()),
                String::from_utf8_lossy(&b.bytes()),
                "{doc:?} {parent:?} {at} {values:?}"
            );
            assert_eq!(a.check(), b.check());
            a.src.undo().unwrap();
            assert_eq!(a.bytes(), doc.as_bytes());
            a.check();
            let _ = std::fs::remove_file(&a.path);
            let _ = std::fs::remove_file(&b.path);
        }
    }
    // Refused: a key twice, a missing key, nothing to insert.
    let mut c = open(b"{\"a\": [1], \"b\": 2}", Format::Json, Mode::Mmap);
    let k = |s: &str| (Some(s.to_owned()), "1".to_owned());
    for items in [
        vec![k("x"), k("x")],
        vec![k("x"), (None, "1".to_owned())],
        vec![],
    ] {
        assert!(
            c.apply(&Op::InsertMany {
                parent: vec![0],
                at: 0,
                items
            })
            .is_err()
        );
    }
    let _ = std::fs::remove_file(&c.path);
}

#[test]
fn text_edits_replay_from_the_sidecar() {
    text_edits_replay(false);
}

/// The same with the journal written on its own thread: same records, same replay.
#[test]
fn text_edits_replay_from_a_background_sidecar() {
    text_edits_replay(true);
}

fn text_edits_replay(background: bool) {
    let base = br#"{"a": [1, 2, 3]}"#;
    let path = tmp(
        if background {
            "text-bg.json"
        } else {
            "text.json"
        },
        base,
    );
    let side = path.with_extension("jvedit");
    let mut w = SidecarWriter::create(&side, &header_for(&path, Format::Json)).unwrap();
    if background {
        w.background().unwrap();
    }
    let mut map = EditMap::new(base.len());
    // A tree-free mix: a typing run (folded), an unrelated insert, a delete, undo and redo.
    let edit = |map: &mut EditMap, w: &mut SidecarWriter, at, rem, b: &[u8], g| {
        let ch = map.splice_text(at, rem, b, g).unwrap();
        w.log_text(&map.add, at, rem, ch.inserted, g).unwrap();
    };
    for (i, c) in b"xyz".iter().enumerate() {
        edit(&mut map, &mut w, 7 + i as u64, 0, &[*c], Group::Typing(1));
    }
    edit(&mut map, &mut w, 0, 0, b" ", Group::New);
    edit(&mut map, &mut w, 3, 2, b"", Group::Typing(2));
    let seq = map.undo().unwrap().seq;
    w.log_undo(seq).unwrap();
    let seq = map.redo().unwrap().seq;
    w.log_redo(seq).unwrap();
    let seq = map.undo().unwrap().seq;
    w.log_undo(seq).unwrap();
    drop(w);
    let l = sidecar::read(&side).unwrap().unwrap();
    assert!(sidecar::has_history(&l.records));
    let mut fresh = EditMap::new(base.len());
    let (n, err) = sidecar::replay(&mut fresh, &l.records);
    assert_eq!((n, err), (l.records.len(), None));
    assert_eq!(fresh.pieces.pieces(), map.pieces.pieces());
    assert_eq!(fresh.add, map.add);
    assert_eq!(fresh.applied(), map.applied());
    assert_eq!(fresh.structure(), map.structure());
    // The redo stack came back too.
    assert_eq!(fresh.redo().map(|t| t.seq), map.redo().map(|t| t.seq));
    assert_eq!(fresh.pieces.pieces(), map.pieces.pieces());
}

/// A text insert bigger than one record (a huge paste) is split over several and replays whole;
/// a journal cut inside the split drops the whole insert, never half of it.
#[test]
fn a_huge_text_insert_survives_the_sidecar() {
    let base = br#"{"a": [1, 2, 3]}"#;
    let path = tmp("text-huge.json", base);
    let side = path.with_extension("jvedit");
    let mut w = SidecarWriter::create(&side, &header_for(&path, Format::Json)).unwrap();
    let mut map = EditMap::new(base.len());
    let small = map.splice_text(1, 0, b" ", Group::New).unwrap();
    w.log_text(&map.add, 1, 0, small.inserted, Group::New)
        .unwrap();
    let big: Vec<u8> = (0..70u32 << 20).map(|i| b'a' + (i % 26) as u8).collect();
    let ch = map.splice_text(7, 0, &big, Group::New).unwrap();
    w.log_text(&map.add, 7, 0, ch.inserted, Group::New).unwrap();
    drop(w);
    let l = sidecar::read(&side).unwrap().unwrap();
    assert_eq!(l.records.len(), 4, "one small, two parts and the rest");
    let mut fresh = EditMap::new(base.len());
    assert_eq!(sidecar::replay(&mut fresh, &l.records), (4, None));
    assert_eq!(fresh.pieces.pieces(), map.pieces.pieces());
    assert_eq!(fresh.add, map.add);
    // Cut after the first part: only the small edit replays.
    let mut cut = EditMap::new(base.len());
    let (n, err) = sidecar::replay(&mut cut, &l.records[..2]);
    assert_eq!(n, 1);
    assert!(err.is_some());
    let _ = std::fs::remove_file(&side);
    let _ = std::fs::remove_file(&path);
}

fn spilled_bytes(map: &EditMap, base: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for p in map.pieces.pieces() {
        match p.buf {
            Buf::Orig => out.extend_from_slice(&base[p.start as usize..p.end() as usize]),
            b => out.extend_from_slice(&map.buf_bytes(b, p.start, p.end())),
        }
    }
    out
}

/// A spilled insert (Format Document's output) is journaled by reference and replays from the
/// spill file; a spill file that lost its bytes makes the record torn, never wrong text.
#[test]
fn a_spilled_edit_replays_from_the_sidecar() {
    let base = br#"{"a": [1, 2, 3]}"#;
    let path = tmp("spill.json", base);
    let side = path.with_extension("jvedit");
    let spill = path.with_extension("jvspill");
    let mut w = SidecarWriter::create(&side, &header_for(&path, Format::Json)).unwrap();
    let mut map = EditMap::new(base.len());
    map.keep_spill(true);
    map.attach_spill(&spill).unwrap();
    let pretty: Vec<u8> = (0..200_000u32)
        .flat_map(|i| format!("  {i},\n").into_bytes())
        .collect();
    let mut a = map.spill_appender().unwrap();
    a.write(&pretty).unwrap();
    let span = a.finish();
    map.splice_spill(0, base.len(), &span).unwrap();
    w.log_spill(&spill, 0, base.len(), &span).unwrap();
    // Typing inside the spilled text, then an undo of it.
    let ch = map.splice_text(5, 2, b"xy", Group::Typing(1)).unwrap();
    w.log_text(&map.add, 5, 2, ch.inserted, Group::Typing(1))
        .unwrap();
    let ch = map.splice_text(9, 0, b"z", Group::New).unwrap();
    w.log_text(&map.add, 9, 0, ch.inserted, Group::New).unwrap();
    let seq = map.undo().unwrap().seq;
    w.log_undo(seq).unwrap();
    drop(w);
    let want = spilled_bytes(&map, base);
    drop(map);
    assert!(spill.exists(), "kept for crash recovery");
    let l = sidecar::read(&side).unwrap().unwrap();
    let mut fresh = EditMap::new(base.len());
    fresh.keep_spill(true);
    assert_eq!(
        sidecar::replay(&mut fresh, &l.records),
        (l.records.len(), None)
    );
    assert_eq!(spilled_bytes(&fresh, base), want);
    drop(fresh);
    // The spill file lost its tail: replay stops before the spilled edit.
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(&spill)
        .unwrap();
    f.set_len(span.start + span.len / 2).unwrap();
    drop(f);
    let mut torn = EditMap::new(base.len());
    let (n, err) = sidecar::replay(&mut torn, &l.records);
    assert_eq!(n, 0);
    assert!(err.is_some());
    torn.keep_spill(false);
    drop(torn);
    assert!(
        !spill.exists(),
        "deleted with the last map that does not keep it"
    );
    let _ = std::fs::remove_file(&side);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn same_as_base_compares_only_the_edited_bytes() {
    use super::map::Group;
    let path = tmp("same.json", b"[1, 2, 3]");
    let mut src = EditedSource::new(Source::open(&path, Mode::Pread).unwrap());
    assert_eq!(src.same_as_base(0), Some(true));
    src.splice_text(1, 1, b"7", Group::New).unwrap();
    assert_eq!(src.same_as_base(16), Some(false));
    src.splice_text(1, 1, b"1", Group::New).unwrap();
    assert_eq!(src.same_as_base(16), Some(true), "written back");
    assert_eq!(src.same_as_base(0), None, "over the limit: not checked");
    src.splice_text(4, 0, b"2, ", Group::New).unwrap();
    assert_eq!(src.same_as_base(16), Some(false), "longer");
    src.splice_text(1, 3, b"", Group::New).unwrap();
    // `[2, 2, 3]`: the file's length, other bytes.
    assert_eq!(src.read_range(0, src.len()).as_ref(), b"[2, 2, 3]");
    assert_eq!(src.same_as_base(16), Some(false));
}

#[test]
fn same_as_base_gives_up_on_many_pieces() {
    use super::map::Group;
    let body: Vec<u8> = (0..20_000u32).map(|i| b'a' + (i % 26) as u8).collect();
    let path = tmp("many.json", &body);
    let mut src = EditedSource::new(Source::open(&path, Mode::Pread).unwrap());
    // Every other byte rewritten with itself: the same text, 5,000 edited pieces.
    for at in (0..10_000u64).step_by(2) {
        let b = [body[at as usize]];
        src.splice_text(at, 1, &b, Group::New).unwrap();
    }
    assert_eq!(
        src.same_as_base(u64::MAX),
        None,
        "too many reads: not checked"
    );
}
