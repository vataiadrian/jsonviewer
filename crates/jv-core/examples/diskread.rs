//! Nyers szekvenciális olvasási sebesség adott kérésmérettel (a pipeline nélkül), ugyanazokkal a
//! megnyitási flagekkel, mint az indexelő. HDD-n a kérésméret hatásának mérésére.
//!
//! ```text
//! cargo run --release -p jv-core --example diskread -- FÁJL OFFSET_MiB HOSSZ_MiB KÉRÉS_KiB
//! ```
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::io::{Read, Seek, SeekFrom};
use std::time::Instant;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let mib = 1024 * 1024u64;
    let off = a[2].parse::<u64>().unwrap() * mib;
    let len = a[3].parse::<u64>().unwrap() * mib;
    let req = a[4].parse::<usize>().unwrap() * 1024;
    let plain = a.get(5).is_some_and(|m| m == "plain");
    let p = std::path::Path::new(&a[1]);
    let mut f = if plain {
        std::fs::File::open(p).unwrap()
    } else {
        jv_core::index::open_sequential(p).unwrap()
    };
    f.seek(SeekFrom::Start(off)).unwrap();
    let mut buf = vec![0u8; req];
    let mut done = 0u64;
    let t = Instant::now();
    while done < len {
        let n = f.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        done += n as u64;
    }
    let s = t.elapsed().as_secs_f64();
    println!(
        "{} kérés {:>5} KiB: {:.0} MiB / {:.2} s = {:.0} MiB/s",
        if plain {
            "flag nélkül:  "
        } else {
            "SEQUENTIAL:   "
        },
        req / 1024,
        done as f64 / mib as f64,
        s,
        done as f64 / mib as f64 / s
    );
}
