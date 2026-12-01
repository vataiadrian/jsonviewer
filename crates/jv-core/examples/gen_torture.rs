//! Writes out the torture test files (for manual / measurement-mode inspection in the UI).
//!
//! ```text
//! cargo run --release -p jv-core --example gen_torture -- testdata/torture
//! ```
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

#[path = "../tests/common/torture.rs"]
mod torture;

fn main() {
    let dir = std::path::PathBuf::from(
        std::env::args()
            .nth(1)
            .unwrap_or_else(|| "testdata/torture".into()),
    );
    std::fs::create_dir_all(&dir).unwrap();
    let mut index = String::new();
    for c in torture::cases(true) {
        let path = dir.join(format!("{}.{}", c.name, c.ext));
        std::fs::write(&path, &c.bytes).unwrap();
        println!(
            "{:<40} {:>12} B  {}",
            path.display(),
            c.bytes.len(),
            c.about
        );
        index.push_str(&format!(
            "{}\t{}.{}\t{}\n",
            c.name,
            c.name,
            c.ext,
            c.needle.unwrap_or_default()
        ));
    }
    std::fs::write(dir.join("cases.tsv"), index).unwrap();
}
