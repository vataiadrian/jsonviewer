//! EditMap microbenchmark (results: ARCHITECTURE.md §12):
//! - logical ↔ anchor translation with 1,000 to 30,000 pieces;
//! - the core of one scroll frame (`children(…, 50)` in a large edited array), mmap and pread;
//! - materializing a 704 KiB window that spans a piece boundary;
//! - one 10,000-op batch (`edit_many`) and its undo.
//!
//! Run: `cargo bench -p jv-core --bench editmap`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use criterion::{BenchmarkId, Criterion, criterion_group};
use jv_core::bytes::ByteSource;
use jv_core::edit::ops::Op;
use jv_core::edit::{Anchor, EditedSource};
use jv_core::index::{Skeleton, index_slice};
use jv_core::nav::{Doc, NodeRef};
use jv_core::source::{Mode, Source};
use jv_core::{Format, IndexConfig};
use std::hint::black_box;
use std::path::PathBuf;
use std::time::Duration;

const MIB: usize = 1024 * 1024;
const WINDOW: usize = 704 * 1024;

/// ~`target`-byte `{"meta":…,"users":[{…}, …]}` — users is the large container.
fn gen_json(target: usize) -> (Vec<u8>, u64) {
    let mut s = String::with_capacity(target + 1024);
    s.push_str("{\"meta\":{\"v\":1},\"users\":[");
    let mut i = 0u64;
    while s.len() < target {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!(
            "{{\"id\":{i},\"email\":\"u{i}@pelda.hu\",\"score\":{}.25,\"tags\":[\"a\",\"b\"]}}",
            i % 1000
        ));
        i += 1;
    }
    s.push_str("]}");
    (s.into_bytes(), i)
}

/// `edits` email replacements spread evenly over `users`.
fn spread_replaces(users: u64, edits: u64, tag: &str) -> Vec<Op> {
    (0..edits)
        .map(|k| Op::Replace {
            path: vec![0, 1, (k * users) / edits.max(1), 1],
            value: format!("\"{tag}-{k}@pelda.hu\""),
        })
        .collect()
}

struct Fixture {
    src: EditedSource,
    skel: Skeleton,
    cfg: IndexConfig,
    users: u64,
    users_ref: NodeRef,
}

fn fixture(path: &PathBuf, users: u64, mode: Mode, edits: u64) -> Fixture {
    let bytes = std::fs::read(path).unwrap();
    let cfg = IndexConfig::new(Format::Json);
    let skel = index_slice(&bytes, &cfg).unwrap();
    let mut src = EditedSource::new(Source::open(path, mode).unwrap());
    // Evenly spread value replacements: each adds 2 pieces (the old piece splits + the new one).
    // Applied as batches of at most MAX_BATCH (the pieces are the same as one by one).
    let ops = spread_replaces(users, edits, "szerkesztett");
    for chunk in ops.chunks(jv_core::edit::ops::MAX_BATCH) {
        src.edit_many(&skel, &cfg, chunk, "bench").unwrap();
    }
    let users_ref = {
        let doc = Doc::with_index(&src, src.index(&skel), &cfg);
        doc.resolve(&[0, 1]).unwrap()[1].node_ref().unwrap()
    };
    Fixture {
        src,
        skel,
        cfg,
        users,
        users_ref,
    }
}

fn editmap_benches(c: &mut Criterion) {
    let (bytes, users) = gen_json(64 * MIB);
    let path =
        jv_core::scratch::root().join(format!("jv-bench-editmap-{}.json", std::process::id()));
    std::fs::write(&path, &bytes).unwrap();
    drop(bytes);

    // 1) Translation.
    {
        let mut g = c.benchmark_group("editmap/translate");
        for edits in [500u64, 5000, 10_000, 15_000] {
            let f = fixture(&path, users, Mode::Mmap, edits);
            let pieces = f.src.map.pieces.pieces().len();
            let len = f.src.len();
            eprintln!("[translate] {edits} edits → {pieces} pieces");
            let probes: Vec<u64> = (0..1024u64).map(|i| (i * 7919 * 104_729) % len).collect();
            g.bench_with_input(BenchmarkId::new("anchor", pieces), &probes, |b, p| {
                b.iter(|| {
                    for &l in p {
                        black_box(f.src.map.pieces.anchor(l));
                    }
                })
            });
            let anchors: Vec<Anchor> = probes.iter().map(|&l| f.src.map.pieces.anchor(l)).collect();
            g.bench_with_input(BenchmarkId::new("logical", pieces), &anchors, |b, a| {
                b.iter(|| {
                    for &x in a {
                        black_box(f.src.map.pieces.logical(x));
                    }
                })
            });
        }
        g.finish();
    }

    // 2) Scroll-frame core: 50 visible rows in a large (edited) array.
    {
        let mut g = c.benchmark_group("editmap/children50");
        g.measurement_time(Duration::from_secs(4));
        for mode in [Mode::Mmap, Mode::Pread] {
            for edits in [0u64, 500, 5000, 10_000, 15_000] {
                let f = fixture(&path, users, mode, edits);
                let pieces = f.src.map.pieces.pieces().len();
                let id = format!("{mode:?}/{pieces}pieces");
                let starts: Vec<u64> = (0..64u64).map(|i| (i * 104_729) % (f.users - 60)).collect();
                g.bench_function(id, |b| {
                    let mut k = 0usize;
                    b.iter(|| {
                        let doc = Doc::with_index(&f.src, f.src.index(&f.skel), &f.cfg);
                        let from = starts[k % starts.len()];
                        k += 1;
                        black_box(doc.children(f.users_ref, from, 50))
                    })
                });
            }
        }
        g.finish();
    }

    // 3) A 704 KiB window spanning a piece boundary.
    {
        let mut g = c.benchmark_group("editmap/window704k");
        for mode in [Mode::Mmap, Mode::Pread] {
            let f = fixture(&path, users, mode, 5000);
            let p = f.src.map.pieces.pieces();
            // a piece boundary in the middle of the file
            let mut acc = 0u64;
            let mut boundary = 0u64;
            for piece in p.iter().take(p.len() / 2) {
                acc += piece.len;
                boundary = acc;
            }
            let start = boundary.saturating_sub(1000);
            g.bench_function(format!("{mode:?}/crossing"), |b| {
                b.iter(|| black_box(f.src.window(start, WINDOW).bytes().end()))
            });
            let ident = fixture(&path, users, mode, 0);
            g.bench_function(format!("{mode:?}/identity"), |b| {
                b.iter(|| black_box(ident.src.window(start, WINDOW).bytes().end()))
            });
        }
        g.finish();
    }
    // 4) One 10,000-op batch (the jq whole-file mutation's worst case) and its undo.
    {
        let mut g = c.benchmark_group("editmap/batch10k");
        g.sample_size(10);
        g.measurement_time(Duration::from_secs(10));
        let mut f = fixture(&path, users, Mode::Mmap, 0);
        let ops = spread_replaces(f.users, jv_core::edit::ops::MAX_BATCH as u64, "kotegelt");
        g.bench_function("edit_many", |b| {
            b.iter_custom(|n| {
                let mut t = Duration::ZERO;
                for _ in 0..n {
                    let s = std::time::Instant::now();
                    black_box(f.src.edit_many(&f.skel, &f.cfg, &ops, "bench").unwrap());
                    t += s.elapsed();
                    f.src.undo().unwrap();
                }
                t
            })
        });
        g.bench_function("undo", |b| {
            b.iter_custom(|n| {
                let mut t = Duration::ZERO;
                for _ in 0..n {
                    f.src.edit_many(&f.skel, &f.cfg, &ops, "bench").unwrap();
                    let s = std::time::Instant::now();
                    black_box(f.src.undo().unwrap());
                    t += s.elapsed();
                }
                t
            })
        });
        g.finish();
    }
    let _ = std::fs::remove_file(&path);

    // 5) Draft validation: synchronous time of the largest allowed (16 MiB) draft.
    {
        let (draft, _) = gen_json(16 * MIB);
        let mut g = c.benchmark_group("editmap/validate");
        g.throughput(criterion::Throughput::Bytes(draft.len() as u64));
        g.bench_function("16MiB", |b| {
            b.iter(|| black_box(jv_core::edit::validate::validate_value(&draft).is_ok()))
        });
        g.finish();
    }
}

criterion_group!(benches, editmap_benches);

fn main() {
    benches();
    criterion::Criterion::default()
        .configure_from_args()
        .final_summary();
}
