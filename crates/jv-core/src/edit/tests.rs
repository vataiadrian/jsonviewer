//! Fő orákulum (EDITING-PLAN §6/3): véletlen érték-szintű szerkesztések után a navigáció az
//! `EditedSource + IndexView` fölött ≡ ugyanez a materializált bájtokon frissen indexelve, és
//! a materializált bájtok érvényes JSON-t adnak. Plusz undo/redo és sidecar-újrajátszás.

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
    let p = std::env::temp_dir().join(format!(
        "jv-edit-{}-{}-{name}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&p, bytes).unwrap();
    p
}

/// A teljes logikai fa serde-értékként a navigáción át (a nagy/overlay konténerek is).
fn tree<S: ByteSource + ?Sized>(doc: &Doc<'_, S>, node: NodeRef, kind: Kind) -> Value {
    let n = doc.child_count(node);
    let kids = doc.children(node, 0, n as usize);
    assert_eq!(kids.len() as u64, n, "gyerekszám ≠ bejárt gyerekek");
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
            Kind::Invalid => panic!("Invalid csomópont"),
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

/// Minden csomópont útvonala (kulcsos-e a szülő) — a műveletek célpontjai.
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
        // nagy (≥ T=48) konténerek: előléptetés / mini-index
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

    /// Az orákulum: szerkesztett nézet ≡ friss index a materializált bájtokon.
    fn check(&self) -> Value {
        let bytes = self.bytes();
        let fresh = index_slice(&bytes, &self.cfg).unwrap();
        assert_eq!(
            fresh.error_count,
            0,
            "a materializált dokumentum hibás: {}",
            String::from_utf8_lossy(&bytes)
        );
        let want = root_tree(&Doc::new(&bytes[..], &fresh, &self.cfg));
        let doc = Doc::with_index(&self.src, self.src.index(&self.skel), &self.cfg);
        let got = root_tree(&doc);
        assert_eq!(got, want, "dokumentum: {}", String::from_utf8_lossy(&bytes));
        // locate: minden érték-kezdet a megfelelő útvonalra mutat.
        let fdoc = Doc::new(&bytes[..], &fresh, &self.cfg);
        // Záró zárójelre / elválasztóra a nagy és a kis konténer `locate`-je eltérően (de
        // mindkettő elfogadhatóan) felel — ezért csak érték-bájtokon hasonlítunk.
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
                "locate({off}) a dokumentumban: {}",
                String::from_utf8_lossy(&bytes)
            );
        }
        got
    }

    fn apply(&mut self, op: &Op) -> Result<ops::Outcome, String> {
        let before = self.bytes();
        let r = self.src.edit(&self.skel, &self.cfg, op);
        if r.is_err() {
            assert_eq!(self.bytes(), before, "hibás művelet nem változtathat");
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
    match kind % 5 {
        0 => Op::Replace { path, value },
        1 if in_obj => Op::Rename {
            path,
            key: format!("r{snip}\"é"),
        },
        2 if is_container || (ndjson && path.len() == 1) => {
            // a konténer gyerekei közé (NDJSON-gyökérnél a gyökérbe)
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
            Op::Insert {
                parent,
                at: (snip as u64) % (n + 1),
                key: is_obj.then(|| format!("n{snip}")),
                value,
            }
        }
        3 | 4 => Op::Delete { path },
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
    // Sidecar-újrajátszás egy friss forráson ≡ ugyanaz az állapot.
    let loaded = sidecar::read(&side).unwrap().unwrap();
    assert!(!loaded.torn);
    let mut fresh = open(bytes, format, mode);
    let (n, err) = sidecar::replay(&mut fresh.src.map, &loaded.records);
    assert_eq!((n, err), (loaded.records.len(), None));
    assert_eq!(fresh.bytes(), c.bytes());
    assert_eq!(fresh.check(), last);
    // Undo végig: minden közbülső állapot visszajön, a végén identitás.
    let mut k = states.len() - 1;
    while c.src.undo().is_some() {
        k -= 1;
        assert_eq!(c.bytes(), states[k]);
        c.check();
    }
    assert!(c.src.map.is_identity());
    assert_eq!(c.check(), original);
    // Redo végig.
    while c.src.redo().is_some() {
        k += 1;
        assert_eq!(c.bytes(), states[k]);
    }
    assert_eq!(c.check(), last);
    let _ = std::fs::remove_file(&side);
    let _ = std::fs::remove_file(&c.path);
    let _ = std::fs::remove_file(&fresh.path);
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
    // Nagy tömb (T=48): a 0. checkpoint törlése után a `start + 1` fallback viszi a parse-t.
    let doc = format!(
        "[{}]",
        (0..60)
            .map(|i| format!("\"{i:03}\""))
            .collect::<Vec<_>>()
            .join(",")
    );
    let mut c = open(doc.as_bytes(), Format::Json, Mode::Mmap);
    assert!(c.skel.containers.len() > 1, "legyen nagy konténer");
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

#[test]
fn torn_sidecar_tail_is_cut_at_last_good_record() {
    let mut c = open(b"[1,2,3]", Format::Json, Mode::Pread);
    let header = Header {
        seq: 1,
        flags: 0,
        format: Format::Json,
        base: Fingerprint::of(&std::fs::File::open(&c.path).unwrap()).unwrap(),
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
    // Minden csonkolási pont és minden egybájtos rontás: az utolsó ép rekordig áll helyre.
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
/// Regresszió (proptest): két törlés ugyanott egy nagy objektumban — a halott checkpointok
/// kulcsa nem lehet kisebb az előző élőénél (`d_strict`).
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
