//! Search timing per scope on a real file, with the worker's block geometry.
//!
//! `cargo run --release -p jv-core --example search_bench -- FILE [SCOPE TEXT [VALUE]]...`
//! SCOPE: `all`, `keys`, `values`, `pair`. Each query runs 3× on a warm page cache; the best run
//! is printed. `JV_BLOCK` / `JV_SUB` override the block / sub-slice size (bytes).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use jv_core::search::{Scope, SearchQuery, search_reader_with};
use std::io::Read;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = args.first().expect("FILE");
    let mut queries = Vec::new();
    let mut it = args[1..].iter();
    while let Some(scope) = it.next() {
        let text = it.next().expect("TEXT").clone();
        let scope = match scope.as_str() {
            "all" => Scope::All,
            "keys" => Scope::Keys,
            "values" => Scope::Values,
            "pair" => Scope::Pair {
                value: it.next().expect("VALUE").clone(),
            },
            s => panic!("unknown scope {s}"),
        };
        queries.push(SearchQuery {
            text,
            case_insensitive: false,
            scope,
        });
    }
    // Warm the page cache, so the disk is not measured.
    let mut f = std::fs::File::open(path).unwrap();
    let mut buf = vec![0u8; 16 << 20];
    let mut len = 0u64;
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        len += n as u64;
    }
    println!("{path}: {:.2} GiB", len as f64 / f64::from(1u32 << 30));
    for q in &queries {
        let mut best = f64::MAX;
        let mut total = 0;
        for _ in 0..3 {
            let file = std::fs::File::open(path).unwrap();
            let t = Instant::now();
            total = search_reader_with(
                file,
                q,
                10_000,
                std::env::var("JV_BLOCK").map_or(8 << 20, |v| v.parse().unwrap()),
                std::env::var("JV_SUB").map_or(1 << 20, |v| v.parse().unwrap()),
                &AtomicBool::new(false),
                |_| {},
            )
            .unwrap();
            best = best.min(t.elapsed().as_secs_f64() * 1000.0);
        }
        println!(
            "  {:<44} {:>10} hits {:>8.0} ms {:>6.2} GiB/s",
            format!("{:?} {:?}", q.scope, q.text),
            total,
            best,
            len as f64 / f64::from(1u32 << 30) / (best / 1000.0)
        );
    }
}
