//! Synthetic test data for large files.
//!
//! ```text
//! cargo run --release -p jv-core --example gen_testdata -- json 1024 testdata/users_1g.json
//! cargo run --release -p jv-core --example gen_testdata -- ndjson 1024 testdata/log_1g.jsonl
//! ```
//! JSON: `{"meta":{...},"users":[{...}, ...]}` — one huge array of mixed, nested elements.
//! NDJSON: one log event per line. The `u{i}@pelda.hu` e-mail is unique → an exact search target.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::io::{BufWriter, Write};

const CITIES: [&str; 7] = [
    "Budapest", "Győr", "Szeged", "Pécs", "Debrecen", "Miskolc", "Eger",
];

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 {
        eprintln!("usage: gen_testdata <json|ndjson> <MiB> <output>");
        std::process::exit(2);
    }
    let target = args[2].parse::<u64>().expect("MiB must be a number") * 1024 * 1024;
    let path = std::path::Path::new(&args[3]);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut w = BufWriter::with_capacity(8 << 20, std::fs::File::create(path)?);
    let mut written = 0u64;
    let mut i = 0u64;
    let mut line = String::with_capacity(1024);
    match args[1].as_str() {
        "json" => {
            let head = "{\"meta\":{\"generator\":\"jv gen_testdata\",\"version\":1},\"users\":[\n";
            w.write_all(head.as_bytes())?;
            written += head.len() as u64;
            while written < target {
                line.clear();
                if i > 0 {
                    line.push_str(",\n");
                }
                let city = CITIES[(i % 7) as usize];
                let bio = if i.is_multiple_of(101) {
                    "Hosszabb bemutatkozás \\\"idézőjelekkel\\\", sortöréssel\\n és unicode-dal: ✓ 🦀 — ".repeat(8)
                } else {
                    String::new()
                };
                line.push_str(&format!(
                    "  {{\"id\":{i},\"name\":\"Felhasználó {i}\",\"email\":\"u{i}@pelda.hu\",\"active\":{},\"score\":{}.{},\"tags\":[\"t{}\",\"t{}\",null],\"address\":{{\"city\":\"{city}\",\"zip\":\"{:04}\",\"geo\":[{}.{:04},{}.{:04}]}},\"bio\":\"{bio}\"}}",
                    !i.is_multiple_of(3),
                    i % 1000,
                    i % 97,
                    i % 13,
                    i % 29,
                    1000 + i % 9000,
                    46 + i % 3,
                    i % 10_000,
                    17 + i % 6,
                    (i * 7) % 10_000
                ));
                w.write_all(line.as_bytes())?;
                written += line.len() as u64;
                i += 1;
            }
            w.write_all(b"\n]}\n")?;
        }
        "ndjson" => {
            while written < target {
                line.clear();
                let level = ["info", "warn", "error", "debug"][(i % 4) as usize];
                line.push_str(&format!(
                    "{{\"ts\":\"2026-11-27T{:02}:{:02}:{:02}.{:03}Z\",\"level\":\"{level}\",\"user\":\"u{i}@pelda.hu\",\"msg\":\"kérés \\\"/api/v2/items/{}\\\" kész\",\"ms\":{},\"city\":\"{}\",\"tags\":[\"api\",\"v2\"],\"ctx\":{{\"trace\":\"{:016x}\",\"retry\":{}}}}}\n",
                    (i / 3_600_000) % 24,
                    (i / 60_000) % 60,
                    (i / 1000) % 60,
                    i % 1000,
                    i % 100_000,
                    i % 997,
                    CITIES[(i % 7) as usize],
                    i.wrapping_mul(0x9E37_79B9_7F4A_7C15),
                    i % 3
                ));
                w.write_all(line.as_bytes())?;
                written += line.len() as u64;
                i += 1;
            }
        }
        other => {
            eprintln!("unknown kind: {other}");
            std::process::exit(2);
        }
    }
    w.flush()?;
    println!(
        "{}: {} records, {:.1} MiB",
        path.display(),
        i,
        written as f64 / 1048576.0
    );
    Ok(())
}
