use super::*;
use crate::index::index_slice;
use crate::index::tests::{json_value, small_cfg};
use crate::text::{decode_string, raw_slice};
use proptest::prelude::*;
use serde_json::Value;

fn kind_of(v: &Value) -> Kind {
    match v {
        Value::Null => Kind::Null,
        Value::Bool(true) => Kind::True,
        Value::Bool(false) => Kind::False,
        Value::Number(_) => Kind::Number,
        Value::String(_) => Kind::String,
        Value::Array(_) => Kind::Array,
        Value::Object(_) => Kind::Object,
    }
}

/// Full traversal via the Doc API, compared against the serde value; also `locate` for every
/// leaf.
fn walk(doc: &Doc<'_>, node: NodeRef, v: &Value, path: &mut Vec<ChildInfo>) {
    let items: Vec<(Option<&String>, &Value)> = match v {
        Value::Array(a) => a.iter().map(|x| (None, x)).collect(),
        Value::Object(o) => o.iter().map(|(k, x)| (Some(k), x)).collect(),
        _ => return,
    };
    assert_eq!(doc.child_count(node), items.len() as u64);
    let kids = doc.children(node, 0, items.len() + 5);
    assert_eq!(kids.len(), items.len());
    // Random access from the middle == slice of the full list.
    if items.len() > 2 {
        let mid = items.len() as u64 / 2;
        assert_eq!(
            doc.children(node, mid, 2),
            kids[mid as usize..mid as usize + 2].to_vec()
        );
    }
    for (info, (key, val)) in kids.iter().zip(items) {
        assert_eq!(info.kind, kind_of(val));
        assert_eq!(
            info.key
                .map(|k| decode_string(doc.src, k, usize::MAX).0)
                .as_ref(),
            key
        );
        path.push(*info);
        match val {
            Value::String(s) => {
                assert_eq!(&decode_string(doc.src, info.value, usize::MAX).0, s);
            }
            Value::Number(_) => {
                let parsed: Value =
                    serde_json::from_str(&raw_slice(doc.src, info.value, info.n, 64)).unwrap();
                assert_eq!(parsed.as_f64(), val.as_f64());
            }
            _ => {}
        }
        // locate: an offset pointing inside the value returns exactly this path.
        // For strings we point inside; for containers at the opening bracket (inside would
        // already be a child).
        let probe = info.value + u64::from(matches!(val, Value::String(_)));
        let located = doc.locate(probe);
        let want: Vec<u64> = path.iter().map(|p| p.ordinal).collect();
        let got: Vec<u64> = located.iter().map(|p| p.ordinal).collect();
        assert_eq!(got, want, "locate({probe})");
        if let Some(r) = info.node_ref() {
            walk(doc, r, val, path);
        }
        path.pop();
    }
}

fn check_doc(bytes: &[u8], cfg: &IndexConfig) {
    let skel = index_slice(bytes, cfg).unwrap();
    let doc = Doc::new(bytes, &skel, cfg);
    let v: Value = serde_json::from_slice(bytes).unwrap();
    let wrapper = Value::Array(vec![v]);
    walk(&doc, doc.root(), &wrapper, &mut Vec::new());
}

#[test]
fn json_path_and_locate() {
    let src = br#"{"users":[{"name":"Anna","email":"a@x.hu"},{"name":"Bob","e mail":"b@x.hu"}]}"#;
    let cfg = small_cfg(Format::Json, 16);
    let skel = index_slice(src, &cfg).unwrap();
    let doc = Doc::new(src, &skel, &cfg);
    let at = memchr::memmem::find(src, b"b@x").unwrap() as u64;
    let path = doc.locate(at);
    assert_eq!(doc.json_path(&path), "$.users[1]['e mail']");
    let at = memchr::memmem::find(src, b"a@x").unwrap() as u64;
    assert_eq!(doc.json_path(&doc.locate(at)), "$.users[0].email");
    // Offset pointing at punctuation: the containing container is the hit.
    assert_eq!(doc.json_path(&doc.locate(9)), "$.users");
}

#[test]
fn ndjson_paths_use_line_index() {
    let src = b"{\"a\":1}\n{\"a\":[10,20]}\n{\"a\":3}\n";
    let mut cfg = small_cfg(Format::Ndjson, 8);
    cfg.format = Format::Ndjson;
    let skel = index_slice(src, &cfg).unwrap();
    let doc = Doc::new(src, &skel, &cfg);
    assert_eq!(doc.child_count(doc.root()), 3);
    let at = memchr::memmem::find(src, b"20").unwrap() as u64;
    assert_eq!(doc.json_path(&doc.locate(at)), "$[1].a[1]");
}

#[test]
fn big_array_random_access_via_checkpoints() {
    let mut s = String::from("[");
    for i in 0..5000 {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!(
            r#"{{"i":{i},"v":[{i},"{}"]}}"#,
            "x".repeat(i % 13)
        ));
    }
    s.push(']');
    let mut cfg = small_cfg(Format::Json, 4096);
    cfg.big_threshold = 2048;
    cfg.checkpoint_gap = 512;
    let skel = index_slice(s.as_bytes(), &cfg).unwrap();
    assert!(skel.containers[1].checkpoints.len() > 100);
    let doc = Doc::new(s.as_bytes(), &skel, &cfg);
    let arr = doc.child(doc.root(), 0).unwrap().node_ref().unwrap();
    assert_eq!(arr, NodeRef::Big(1));
    for k in [0u64, 1, 777, 2500, 4999] {
        let obj = doc.child(arr, k).unwrap();
        let first = doc.children(obj.node_ref().unwrap(), 0, 1)[0];
        assert_eq!(
            raw_slice(s.as_bytes(), first.value, first.n, 16),
            k.to_string()
        );
    }
    assert!(doc.children(arr, 5000, 10).is_empty());
    check_doc(s.as_bytes(), &cfg);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(150))]

    #[test]
    fn navigation_matches_serde(v in json_value(), pretty in any::<bool>()) {
        let bytes = if pretty { serde_json::to_vec_pretty(&v).unwrap() } else { serde_json::to_vec(&v).unwrap() };
        check_doc(&bytes, &small_cfg(Format::Json, 32));
    }
}
