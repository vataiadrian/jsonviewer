//! Text view timing: indexes a file, then renders a screenful (60 lines) at random line
//! positions, in both layouts and both source modes.
//!
//! ```text
//! cargo run --release -p jv-core --example text_seek -- testdata/users_1g.json [screens]
//! ```
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use jv_core::IndexConfig;
use jv_core::index::{index_stream, open_sequential};
use jv_core::nav::Doc;
use jv_core::nav::lines::{Layout, TOKEN_CAP};
use jv_core::source::{Mode, Source, detect_format};
use std::io::Read;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = std::path::Path::new(&args[1]);
    let screens: usize = args.get(2).map_or(200, |s| s.parse().unwrap());
    let mut prefix = vec![0u8; 1 << 20];
    let n = std::fs::File::open(path)
        .unwrap()
        .read(&mut prefix)
        .unwrap();
    let format = detect_format(&prefix[..n], path.extension().and_then(|e| e.to_str()));
    let cfg = IndexConfig::new(format);
    let len = std::fs::metadata(path).unwrap().len();
    let t = Instant::now();
    let skel = index_stream(
        open_sequential(path).unwrap().take(len),
        len,
        &cfg,
        &AtomicBool::new(false),
        |_| {},
    )
    .unwrap();
    println!("index {:.2} s", t.elapsed().as_secs_f64());
    // Deterministic pseudo-random positions (xorshift).
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let mut rnd = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    for mode in [Mode::Mmap, Mode::Pread] {
        let src = Source::open(path, mode).unwrap();
        let doc = Doc::new(&src, &skel, &cfg);
        for inline in [false, true] {
            let l = Layout { inline };
            let total = doc.text_line_count(l).unwrap();
            let mut times: Vec<f64> = Vec::with_capacity(screens);
            let mut chars = 0usize;
            for _ in 0..screens {
                let first = rnd() % total;
                let t = Instant::now();
                for line in doc.text_lines(first, l).take(60) {
                    chars += doc.render_line(&line, TOKEN_CAP).text().len();
                }
                times.push(t.elapsed().as_secs_f64() * 1000.0);
            }
            // Scrolling: consecutive screens from one position.
            let t = Instant::now();
            let start = rnd() % total;
            for s in 0..screens {
                for line in doc.text_lines(start + s as u64 * 3, l).take(60) {
                    chars += doc.render_line(&line, TOKEN_CAP).text().len();
                }
            }
            let scroll = t.elapsed().as_secs_f64() * 1000.0 / screens as f64;
            times.sort_by(f64::total_cmp);
            let p = |q: f64| times[((times.len() - 1) as f64 * q) as usize];
            let last = doc.text_lines(total - 1, l).next().unwrap();
            let t = Instant::now();
            let back = doc.text_line_of(&last.path, true, l);
            let line_of = t.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(back, Some(total - 1));
            println!(
                "{mode:?} inline={inline}: {total} lines; random screen p50 {:.2} ms, p95 {:.2} ms, max {:.2} ms; scroll step {:.2} ms; line_of(last) {:.2} ms ({chars} chars)",
                p(0.5),
                p(0.95),
                p(1.0),
                scroll,
                line_of
            );
        }
    }
}
