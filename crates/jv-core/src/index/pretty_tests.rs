//! Pretty line counts (`PrettyLines`) against an independent recursive oracle and against
//! `serde_json::to_string_pretty`.

use super::tests::{json_value, small_cfg};
use super::*;
use proptest::prelude::*;
use serde_json::Value;

/// Oracle tree of a valid JSON text: spans and children only.
struct ONode {
    start: u64,
    end: u64,
    container: bool,
    children: Vec<ONode>,
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn string(&mut self) {
        assert_eq!(self.b[self.i], b'"');
        self.i += 1;
        loop {
            match self.b[self.i] {
                b'"' => {
                    self.i += 1;
                    return;
                }
                b'\\' => self.i += 2,
                _ => self.i += 1,
            }
        }
    }

    fn value(&mut self) -> ONode {
        self.ws();
        let start = self.i as u64;
        match self.b[self.i] {
            open @ (b'{' | b'[') => {
                let close = if open == b'{' { b'}' } else { b']' };
                self.i += 1;
                let mut children = Vec::new();
                self.ws();
                if self.b[self.i] == close {
                    self.i += 1;
                } else {
                    loop {
                        self.ws();
                        if open == b'{' {
                            self.string();
                            self.ws();
                            assert_eq!(self.b[self.i], b':');
                            self.i += 1;
                        }
                        children.push(self.value());
                        self.ws();
                        let c = self.b[self.i];
                        self.i += 1;
                        if c == close {
                            break;
                        }
                        assert_eq!(c, b',');
                    }
                }
                ONode {
                    start,
                    end: self.i as u64,
                    container: true,
                    children,
                }
            }
            b'"' => {
                self.string();
                ONode {
                    start,
                    end: self.i as u64,
                    container: false,
                    children: Vec::new(),
                }
            }
            _ => {
                while self.i < self.b.len()
                    && !matches!(
                        self.b[self.i],
                        b',' | b']' | b'}' | b' ' | b'\n' | b'\r' | b'\t'
                    )
                {
                    self.i += 1;
                }
                ONode {
                    start,
                    end: self.i as u64,
                    container: false,
                    children: Vec::new(),
                }
            }
        }
    }
}

/// (lines, saved) of a node, by the definition in `PrettyLines`.
fn lines_of(n: &ONode) -> (u64, u64) {
    if n.children.is_empty() {
        return (1, 0);
    }
    let (mut lines, mut saved) = (2, 0);
    for c in &n.children {
        let (l, s) = lines_of(c);
        lines += l;
        saved += s;
    }
    let leaf = n.children.iter().all(|c| c.children.is_empty());
    if leaf && n.end - n.start <= INLINE_MAX_SPAN {
        saved += lines - 1;
    }
    (lines, saved)
}

fn find(n: &ONode, start: u64) -> Option<&ONode> {
    if n.start == start && n.container {
        return Some(n);
    }
    n.children
        .iter()
        .filter(|c| c.start <= start && start < c.end)
        .find_map(|c| find(c, start))
}

/// Checks every container's totals and every checkpoint's marks against the oracle `roots`
/// (the virtual root's children).
fn check(skel: &Skeleton, roots: &[ONode]) {
    assert!(skel.complete);
    for (i, c) in skel.containers.iter().enumerate() {
        let children: &[ONode] = if i == 0 {
            roots
        } else {
            &find_in(roots, c.start)
                .expect("container in oracle")
                .children
        };
        let per: Vec<(u64, u64)> = children.iter().map(lines_of).collect();
        let (lines, saved) = if i == 0 {
            per.iter().fold((0, 0), |a, p| (a.0 + p.0, a.1 + p.1))
        } else {
            lines_of(find_in(roots, c.start).unwrap())
        };
        assert_eq!(c.pretty.lines, lines, "lines of container {i}");
        assert_eq!(c.pretty.saved, saved, "saved of container {i}");
        assert_eq!(
            c.pretty.marks.len(),
            c.checkpoints.len(),
            "marks of container {i}"
        );
        for (ck, m) in c.checkpoints.iter().zip(&c.pretty.marks) {
            let before = per
                .get(..ck.ordinal as usize)
                .unwrap()
                .iter()
                .fold((0, 0), |a, p| (a.0 + p.0, a.1 + p.1));
            assert_eq!(
                (m.lines_before, m.saved_before),
                before,
                "container {i} ordinal {}",
                ck.ordinal
            );
        }
    }
}

fn find_in(roots: &[ONode], start: u64) -> Option<&ONode> {
    roots.iter().find_map(|r| find(r, start))
}

fn parse_all(bytes: &[u8]) -> Vec<ONode> {
    let mut p = Parser { b: bytes, i: 0 };
    let mut out = Vec::new();
    loop {
        p.ws();
        if p.i >= bytes.len() {
            return out;
        }
        out.push(p.value());
    }
}

fn all_drivers(bytes: &[u8], cfg: &IndexConfig) -> [Skeleton; 3] {
    let reference = index_reference(bytes, cfg);
    let staged = index_slice_staged(bytes, cfg).unwrap();
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let mut applied = Skeleton::empty(cfg.format, bytes.len() as u64, cfg.line_stride);
    let stream = index_stream(
        std::io::Cursor::new(bytes.to_vec()),
        bytes.len() as u64,
        cfg,
        &cancel,
        |d| applied.apply(d),
    )
    .unwrap();
    assert_eq!(stream, applied, "deltas reproduce the skeleton");
    [reference, staged, stream]
}

#[test]
fn simple_counts() {
    let doc = br#"{"a": [1, 2, 3], "b": {"c": [], "d": [{"e": 1}]}, "f": {}}"#;
    let skel = index_reference(doc, &small_cfg(Format::Json, 16));
    // { / "a": [ 1 2 3 ] / "b": { "c": [] / "d": [ { "e": 1 } ] } / "f": {} / }
    assert_eq!(skel.containers[0].pretty.lines, 16);
    // [1, 2, 3] -> 4 lines saved, {"e": 1} -> 2 lines saved.
    assert_eq!(skel.containers[0].pretty.saved, 6);
    check(&skel, &parse_all(doc));
}

#[test]
fn deep_and_big_documents() {
    let mut v = Value::Null;
    for i in 0..300 {
        v = Value::Array(vec![v, Value::from(i)]);
    }
    let bytes = serde_json::to_vec_pretty(&v).unwrap();
    for skel in all_drivers(&bytes, &small_cfg(Format::Json, 64)) {
        check(&skel, &parse_all(&bytes));
    }
    // Multi-megabyte record array with default thresholds (real checkpoints, real stitch).
    let recs: Vec<Value> = (0..40_000)
        .map(
            |i| serde_json::json!({"id": i, "xyz": [i, i + 1, i + 2], "tags": [], "o": {"k": "v"}}),
        )
        .collect();
    let bytes = serde_json::to_vec(&Value::Array(recs)).unwrap();
    let cfg = IndexConfig {
        chunk_size: 64 << 10,
        first_chunk_size: 32 << 10,
        in_flight: 4,
        ..IndexConfig::default()
    };
    let [reference, staged, stream] = all_drivers(&bytes, &cfg);
    assert_eq!(staged, reference);
    assert_eq!(stream, reference);
    check(&reference, &parse_all(&bytes));
    assert!(reference.containers[1].checkpoints.len() > 10);
}

#[test]
fn malformed_input_counts_are_consistent() {
    // Truncated: containers close as truncated, keep a closing line, never inline.
    let doc = br#"{"a": [1, 2"#;
    let skel = index_reference(doc, &small_cfg(Format::Json, 8));
    assert_eq!(skel.containers[0].pretty.lines, 6);
    assert_eq!(skel.containers[0].pretty.saved, 0);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(200))]

    #[test]
    fn counts_match_oracle_and_serde_pretty(v in json_value(), pretty in any::<bool>(), chunk in 1usize..200) {
        let bytes = if pretty { serde_json::to_vec_pretty(&v).unwrap() } else { serde_json::to_vec(&v).unwrap() };
        let want = serde_json::to_string_pretty(&v).unwrap().lines().count() as u64;
        let cfg = small_cfg(Format::Json, chunk);
        for skel in all_drivers(&bytes, &cfg) {
            prop_assert_eq!(skel.containers[0].pretty.lines, want);
            check(&skel, &parse_all(&bytes));
        }
    }

    #[test]
    fn ndjson_counts_match_oracle(vs in prop::collection::vec(json_value(), 0..20), chunk in 1usize..120) {
        let mut bytes = Vec::new();
        let mut want = 0u64;
        for v in &vs {
            bytes.extend(serde_json::to_vec(v).unwrap());
            bytes.push(b'\n');
            want += serde_json::to_string_pretty(v).unwrap().lines().count() as u64;
        }
        let cfg = small_cfg(Format::Ndjson, chunk);
        for skel in all_drivers(&bytes, &cfg) {
            prop_assert_eq!(skel.containers[0].pretty.lines, want);
            check(&skel, &parse_all(&bytes));
        }
    }
}
