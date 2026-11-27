//! Egy fájl teljes indexelése a párhuzamos pipeline-nal, adott chunk-mérettel és in_flight-tal.
//!
//! ```text
//! cargo run --release -p jv-core --example index_file -- testdata/users_1g.json [chunk_KiB] [in_flight]
//! ```
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use jv_core::index::{index_stream, open_sequential};
use jv_core::source::detect_format;
use jv_core::{Format, IndexConfig};
use std::io::Read;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = std::path::Path::new(&args[1]);
    let mut prefix = vec![0u8; 1 << 20];
    let n = std::fs::File::open(path)
        .unwrap()
        .read(&mut prefix)
        .unwrap();
    let format = detect_format(&prefix[..n], path.extension().and_then(|e| e.to_str()));
    let mut cfg = IndexConfig::new(format);
    if let Some(c) = args.get(2) {
        cfg.chunk_size = c.parse::<usize>().unwrap() * 1024;
    }
    if let Some(f) = args.get(3) {
        cfg.in_flight = f.parse().unwrap();
    }
    let len = std::fs::metadata(path).unwrap().len();
    // Csúcs working set / RSS mintavételezése 2 ms-onként.
    let peak = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let (p2, s2) = (peak.clone(), stop.clone());
    let sampler = std::thread::spawn(move || {
        while !s2.load(std::sync::atomic::Ordering::Relaxed) {
            if let Some(m) = memory_stats::memory_stats() {
                p2.fetch_max(m.physical_mem, std::sync::atomic::Ordering::Relaxed);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    });
    let base_ws = memory_stats::memory_stats().map_or(0, |m| m.physical_mem);
    let t = Instant::now();
    let mut first: Option<f64> = None;
    let skel = index_stream(
        open_sequential(path).unwrap().take(len),
        len,
        &cfg,
        &AtomicBool::new(false),
        |_| {
            first.get_or_insert(t.elapsed().as_secs_f64() * 1000.0);
        },
    )
    .unwrap();
    let s = t.elapsed().as_secs_f64();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    sampler.join().unwrap();
    let peak_mib = peak.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1048576.0;
    println!(
        "{} {:?} chunk={} KiB in_flight={} → {:.2} s, {:.0} MiB/s, első delta {:.1} ms, {} hiba, {} konténer, WS indulás {:.0} MiB, csúcs {:.0} MiB",
        path.display(),
        format == Format::Ndjson,
        cfg.chunk_size / 1024,
        cfg.in_flight,
        s,
        len as f64 / 1048576.0 / s,
        first.unwrap_or(0.0),
        skel.error_count,
        skel.containers.len(),
        base_ws as f64 / 1048576.0,
        peak_mib
    );
}
