#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group};
use jv_core::index::{Builder, LineCounts, index_slice, index_stream, local_stage2};
use jv_core::nav::Doc;
use jv_core::scan::{ChunkTokens, ScanState, pass_a, tokenize};
use jv_core::window::{NoBig, parse_value};
use jv_core::{Format, IndexConfig};
use std::hint::black_box;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

const MIB: usize = 1024 * 1024;

/// ~`target`-byte JSON: `{"users":[{...}, ...]}` with mixed types and escapes.
fn gen_json(target: usize) -> Vec<u8> {
    let mut s = String::with_capacity(target + 1024);
    s.push_str("{\"meta\":{\"v\":1},\"users\":[");
    let mut i = 0u64;
    while s.len() < target {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!(
            "{{\"id\":{i},\"name\":\"Felhasználó \\\"{i}\\\"\",\"email\":\"u{i}@pelda.hu\",\"active\":{},\"score\":{}.25,\"tags\":[\"a\",\"b\",null],\"addr\":{{\"city\":\"Győr\",\"zip\":\"{:04}\"}}}}",
            i.is_multiple_of(2),
            i % 1000,
            i % 10000
        ));
        i += 1;
    }
    s.push_str("]}");
    s.into_bytes()
}

fn gen_ndjson(target: usize) -> Vec<u8> {
    let mut s = String::with_capacity(target + 1024);
    let mut i = 0u64;
    while s.len() < target {
        s.push_str(&format!(
            "{{\"ts\":\"2026-11-27T10:{:02}:{:02}Z\",\"level\":\"info\",\"msg\":\"kérés \\\"{i}\\\" kész\",\"ms\":{},\"tags\":[\"api\",\"v2\"]}}\n",
            (i / 60) % 60,
            i % 60,
            i % 997
        ));
        i += 1;
    }
    s.into_bytes()
}

fn tokens_of(data: &[u8], ndjson: bool) -> Vec<(usize, ChunkTokens, LineCounts)> {
    let mut out = Vec::new();
    let mut state = ScanState::default();
    for (k, chunk) in data.chunks(4 * MIB).enumerate() {
        let mut t = ChunkTokens::default();
        state = tokenize(chunk, state, ndjson, &mut t);
        let mut l = LineCounts::default();
        LineCounts::compute(chunk, (k * 4 * MIB) as u64, MIB as u64, &mut l);
        out.push((k * 4 * MIB, t, l));
    }
    out
}

fn stage_benches(c: &mut Criterion) {
    for (name, data, format) in [
        ("json", gen_json(64 * MIB), Format::Json),
        ("ndjson", gen_ndjson(64 * MIB), Format::Ndjson),
    ] {
        let ndjson = format == Format::Ndjson;
        let cfg = IndexConfig::new(format);
        let mut g = c.benchmark_group(format!("stage/{name}"));
        g.throughput(Throughput::Bytes(data.len() as u64));
        g.sample_size(10).measurement_time(Duration::from_secs(8));

        g.bench_function("pass_a_1thread", |b| {
            b.iter(|| {
                for chunk in data.chunks(4 * MIB) {
                    black_box(pass_a(chunk, ndjson));
                }
            })
        });
        g.bench_function("pass_b_tokenize_1thread", |b| {
            let mut t = ChunkTokens::default();
            b.iter(|| {
                let mut s = ScanState::default();
                for chunk in data.chunks(4 * MIB) {
                    t.clear();
                    s = tokenize(chunk, s, ndjson, &mut t);
                }
                black_box(s)
            })
        });
        let toks = tokens_of(&data, ndjson);
        g.bench_function("stage2_builder_1thread", |b| {
            b.iter(|| {
                let mut builder = Builder::new(&cfg, data.len() as u64);
                for (base, t, l) in &toks {
                    let end = (*base + 4 * MIB).min(data.len());
                    builder.feed_chunk(&data[*base..end], *base as u64, t, l);
                }
                builder.finish(ScanState::default());
                black_box(builder.into_skeleton().containers.len())
            })
        });
        // Phase 4: chunk-local Stage 2 (the parallelizable part) and the stitcher (sequential).
        g.bench_function("stage2_local_1thread", |b| {
            b.iter(|| {
                let mut n = 0usize;
                for (base, t, _) in &toks {
                    let end = (*base + 4 * MIB).min(data.len());
                    n += local_stage2(&data[*base..end], *base as u64, t, &cfg)
                        .replayed_tokens(t.positions.len());
                }
                black_box(n)
            })
        });
        let locals: Vec<_> = toks
            .iter()
            .map(|(base, t, _)| {
                let end = (*base + 4 * MIB).min(data.len());
                local_stage2(&data[*base..end], *base as u64, t, &cfg)
            })
            .collect();
        let replayed: usize = locals
            .iter()
            .zip(&toks)
            .map(|(l, (_, t, _))| l.replayed_tokens(t.positions.len()))
            .sum();
        let total: usize = toks.iter().map(|(_, t, _)| t.positions.len()).sum();
        eprintln!(
            "[{name}] visszajátszott tokenek: {replayed} / {total} ({:.2} %)",
            replayed as f64 * 100.0 / total as f64
        );
        g.bench_function("stage2_stitch_1thread", |b| {
            b.iter(|| {
                let mut builder = Builder::new(&cfg, data.len() as u64);
                for ((base, t, l), st) in toks.iter().zip(&locals) {
                    let end = (*base + 4 * MIB).min(data.len());
                    builder.apply_stage2(&data[*base..end], *base as u64, t, st, l);
                }
                builder.finish(ScanState::default());
                black_box(builder.into_skeleton().containers.len())
            })
        });
        g.bench_function("index_slice_sequential", |b| {
            b.iter(|| black_box(index_slice(&data, &cfg).unwrap().containers.len()))
        });
        g.bench_function("index_stream_parallel", |b| {
            let cancel = AtomicBool::new(false);
            b.iter(|| {
                let s = index_stream(
                    std::io::Cursor::new(&data[..]),
                    data.len() as u64,
                    &cfg,
                    &cancel,
                    |_| {},
                )
                .unwrap();
                black_box(s.containers.len())
            })
        });
        g.finish();

        let skel = index_slice(&data, &cfg).unwrap();
        let cks: usize = skel.containers.iter().map(|c| c.checkpoints.len()).sum();
        let mem = skel.containers.len() * std::mem::size_of::<jv_core::index::BigContainer>()
            + cks * std::mem::size_of::<jv_core::index::Checkpoint>()
            + skel.line_table.len() * std::mem::size_of::<jv_core::index::LineMark>();
        eprintln!(
            "[{name}] fájl: {:.1} MiB, nagy konténer: {}, checkpoint: {cks}, skeleton ≈ {:.1} KiB ({:.4} %)",
            data.len() as f64 / MIB as f64,
            skel.containers.len(),
            mem as f64 / 1024.0,
            mem as f64 * 100.0 / data.len() as f64
        );
    }
}

fn nav_benches(c: &mut Criterion) {
    let data = gen_json(64 * MIB);
    let cfg = IndexConfig::new(Format::Json);
    let skel = index_slice(&data, &cfg).unwrap();
    let doc = Doc::new(&data, &skel, &cfg);
    let users = doc
        .child(doc.root(), 0)
        .and_then(|r| doc.children(r.node_ref().unwrap(), 1, 1).pop())
        .unwrap();
    let users_ref = users.node_ref().unwrap();
    let n = doc.child_count(users_ref);
    let mut g = c.benchmark_group("nav");
    g.sample_size(30);
    // One screenful (50 rows) from a random point of the array: checkpoint + < C bytes of scan
    // + 50 parses.
    for at in [0u64, n / 2, n - 60] {
        g.bench_with_input(BenchmarkId::new("children_50_at", at), &at, |b, &at| {
            b.iter(|| black_box(doc.children(users_ref, at, 50).len()))
        });
    }
    let hit = memchr::memmem::find(&data[data.len() / 2..], b"@pelda.hu").unwrap() + data.len() / 2;
    g.bench_function("locate_mid_file", |b| {
        b.iter(|| black_box(doc.locate(hit as u64).len()))
    });
    let obj = doc.child(users_ref, n / 2).unwrap();
    g.bench_function("parse_value_small_object", |b| {
        b.iter(|| {
            black_box(
                parse_value(&data, obj.value, cfg.window_budget(), &NoBig)
                    .nodes
                    .len(),
            )
        })
    });
    g.finish();
}

criterion_group!(benches, stage_benches, nav_benches);

fn main() {
    benches();
    criterion::Criterion::default()
        .configure_from_args()
        .final_summary();
}
