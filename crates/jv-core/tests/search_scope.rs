//! Scoped search end to end: the worker's hits on multi-block documents, and `locate` of every
//! hit (what the search bar jumps to).
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use jv_core::index::index_slice_staged;
use jv_core::nav::Doc;
use jv_core::search::{Scope, SearchEvent, SearchQuery, search_reader_with};
use jv_core::{Format, IndexConfig};
use std::sync::atomic::AtomicBool;

fn search(bytes: &[u8], q: &SearchQuery, max_hits: usize) -> (Vec<u64>, u64) {
    let mut hits = Vec::new();
    // Small blocks: many block boundaries even in a few MB.
    let total = search_reader_with(
        bytes,
        q,
        max_hits,
        64 << 10,
        4 << 10,
        &AtomicBool::new(false),
        |e| {
            if let SearchEvent::Hits(h) = e {
                hits.extend(h);
            }
        },
    )
    .unwrap();
    (hits, total)
}

fn q(text: &str, scope: Scope) -> SearchQuery {
    SearchQuery {
        text: text.into(),
        case_insensitive: false,
        scope,
    }
}

fn pair(key: &str, value: &str) -> SearchQuery {
    q(
        key,
        Scope::Pair {
            value: value.into(),
        },
    )
}

/// Pretty JSON: 30,000 records; every 1000th has `"status": "error"`, every record has an `id`
/// key, and the word "id" occurs as a value only at the very end.
fn records() -> String {
    let mut s = String::from("{\n  \"records\": [\n");
    for i in 0..30_000 {
        let status = if i % 1000 == 999 { "error" } else { "ok" };
        s.push_str(&format!(
            "    {{\n      \"id\": {i},\n      \"status\": \"{status}\",\n      \"tags\": [\"error-free\", \"x\"],\n      \"meta\": {{\"status\": \"{status} (inner)\"}}\n    }},\n"
        ));
    }
    s.push_str("    {\"note\": \"id\"}\n  ]\n}\n");
    s
}

#[test]
fn json_pair_hits_locate_into_their_member() {
    let s = records();
    let bytes = s.as_bytes();
    let cfg = IndexConfig::new(Format::Json);
    let skel = index_slice_staged(bytes, &cfg).unwrap();
    let doc = Doc::new(bytes, &skel, &cfg);

    let (hits, total) = search(bytes, &pair("status", "error"), 10_000);
    // 30 records + their 30 inner `meta.status`; never the `tags` array element "error-free".
    assert_eq!(total, 60);
    for &h in &hits {
        assert_eq!(&bytes[h as usize..h as usize + 5], b"error");
        let jp = doc.json_path(&doc.locate(h));
        assert!(jp.ends_with(".status"), "{jp}");
    }
    assert!(
        doc.json_path(&doc.locate(hits[0]))
            .starts_with("$.records[999]")
    );

    // Only the value "id" at the end, although "id" is a key 30,000 times before it (stored
    // hits are capped at 10,000).
    let (hits, total) = search(bytes, &q("id", Scope::Values), 10_000);
    assert_eq!(total, 1);
    assert_eq!(doc.json_path(&doc.locate(hits[0])), "$.records[30000].note");
    let (hits, total) = search(bytes, &q("id", Scope::Keys), 10_000);
    assert_eq!((hits.len(), total), (10_000, 30_000));

    // Empty value: every member keyed exactly "status" (the hit is the key).
    let (_, total) = search(bytes, &pair("status", ""), 10_000);
    assert_eq!(total, 60_000);
}

#[test]
fn ndjson_pair_and_scopes() {
    let mut s = String::new();
    for i in 0..20_000 {
        let level = ["info", "warn", "error"][i % 3];
        s.push_str(&format!(
            "{{\"level\":\"{level}\",\"msg\":\"request {i} level={level}\",\"ms\":{}}}\n",
            i % 50
        ));
    }
    let bytes = s.as_bytes();
    let cfg = IndexConfig::new(Format::Ndjson);
    let skel = index_slice_staged(bytes, &cfg).unwrap();
    let doc = Doc::new(bytes, &skel, &cfg);

    let (hits, total) = search(bytes, &pair("level", "error"), 100);
    assert_eq!(total, 6_666);
    assert_eq!(doc.json_path(&doc.locate(hits[0])), "$[2].level");
    // "error" also occurs in the messages: as a value 2 × 6,666 times, never as a key.
    assert_eq!(search(bytes, &q("error", Scope::Values), 100).1, 13_332);
    assert_eq!(search(bytes, &q("error", Scope::Keys), 100).1, 0);
    // Numbers are values too; `ms` = 7 exactly once per 50 records, but "7" also inside others.
    let (hits, total) = search(bytes, &pair("ms", "7"), 100);
    assert_eq!(total, 2_000); // 7, 17, 27, 37, 47
    assert_eq!(doc.json_path(&doc.locate(hits[0])), "$[7].ms");
}
