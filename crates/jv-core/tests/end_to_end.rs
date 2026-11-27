//! Végponttól végpontig: fájl → háttérindexelés (deltákkal) → mmap → navigáció → keresési ugrás.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use jv_core::index::{IndexEvent, Skeleton, index_slice, spawn_index_file};
use jv_core::nav::Doc;
use jv_core::rows::RowModel;
use jv_core::source::{Mode, Source, detect_format};
use jv_core::{Format, IndexConfig};

fn temp_file(name: &str, bytes: &[u8]) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("jv-core-e2e-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    std::fs::write(&p, bytes).unwrap();
    p
}

fn collect(path: &std::path::Path, len: u64, cfg: &IndexConfig) -> Skeleton {
    let h = spawn_index_file(path, len, cfg.clone(), || {}).unwrap();
    let mut skel = Skeleton::empty(cfg.format, len, cfg.line_stride);
    let mut deltas = 0;
    for ev in h.events.iter() {
        match ev {
            IndexEvent::Delta(d) => {
                deltas += 1;
                let done = d.complete;
                skel.apply(d);
                if done {
                    break;
                }
            }
            IndexEvent::Failed(e) => panic!("{e}"),
        }
    }
    assert!(deltas >= 2, "progresszív deltáknak kell érkezniük");
    skel
}

#[test]
fn json_file_end_to_end() {
    let mut s = String::from("{\"meta\":{\"v\":1},\"users\":[");
    for i in 0..60_000 {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!(
            "{{\"id\":{i},\"name\":\"Felhasználó {i}\",\"email\":\"user{i}@pelda.hu\",\"tags\":[\"a\",\"b\\\"c\"]}}"
        ));
    }
    s.push_str("]}");
    let path = temp_file("users.json", s.as_bytes());
    let src = Source::open(&path, Mode::Mmap).unwrap();
    let bytes = src.mapped_bytes().unwrap();
    let format = detect_format(&bytes[..bytes.len().min(1 << 20)], Some("json"));
    assert_eq!(format, Format::Json);

    let mut cfg = IndexConfig::new(format);
    cfg.first_chunk_size = 64 * 1024;
    cfg.chunk_size = 256 * 1024;
    cfg.delta_bytes = 512 * 1024;
    let skel = collect(&path, src.len(), &cfg);
    assert_eq!(skel, index_slice(bytes, &cfg).unwrap());
    assert_eq!(skel.error_count, 0);

    let doc = Doc::new(bytes, &skel, &cfg);
    // Keresési találat → útvonal → csak az ősök nyílnak ki → sor → vissza ugyanaz az útvonal.
    let hit = memchr::memmem::find(bytes, b"user42424@").unwrap() as u64;
    let located = doc.locate(hit);
    assert_eq!(doc.json_path(&located), "$.users[42424].email");
    let path_ords: Vec<u64> = located.iter().map(|c| c.ordinal).collect();
    let mut rows = RowModel::new(doc.child_count(doc.root()));
    let row = rows
        .reveal(&path_ords, |p| {
            let infos = doc.resolve(p).unwrap();
            doc.child_count(infos.last().unwrap().node_ref().unwrap())
        })
        .unwrap();
    assert_eq!(rows.expanded_count(), 3); // gyökér-objektum, users, users[42424]
    assert_eq!(rows.resolve(row).unwrap(), path_ords);
    // A sor tartalma visszaolvasható a mmap-ből.
    let info = *doc.resolve(&path_ords).unwrap().last().unwrap();
    let (text, _) = jv_core::text::decode_string(bytes, info.value, 100);
    assert_eq!(text, "user42424@pelda.hu");
}

#[test]
fn ndjson_file_end_to_end() {
    let mut s = String::new();
    for i in 0..40_000 {
        if i == 777 {
            s.push_str("{\"broken\": [1,2\n");
            continue;
        }
        s.push_str(&format!("{{\"line\":{i},\"msg\":\"esemény #{i}\"}}\n"));
    }
    let path = temp_file("log.jsonl", s.as_bytes());
    let src = Source::open(&path, Mode::Mmap).unwrap();
    let bytes = src.mapped_bytes().unwrap();
    assert_eq!(detect_format(bytes, None), Format::Ndjson);
    let mut cfg = IndexConfig::new(Format::Ndjson);
    cfg.first_chunk_size = 32 * 1024;
    cfg.chunk_size = 128 * 1024;
    cfg.delta_bytes = 256 * 1024;
    let skel = collect(&path, src.len(), &cfg);
    assert_eq!(skel.containers[0].child_count, 40_000);
    assert_eq!(skel.error_count, 1);
    let err = skel.errors[0];
    assert_eq!(skel.line_of(bytes, err.offset), Some(777));

    let doc = Doc::new(bytes, &skel, &cfg);
    let line = doc.child(doc.root(), 39_999).unwrap();
    let first = doc.children(line.node_ref().unwrap(), 0, 1)[0];
    assert_eq!(
        jv_core::text::raw_slice(bytes, first.value, first.n, 16),
        "39999"
    );
    let broken = doc.child(doc.root(), 777).unwrap();
    assert!(broken.partial);
}
