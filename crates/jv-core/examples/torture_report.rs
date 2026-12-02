//! Diagnostics on the torture files: the engine's full path (index, navigation, search, locate).
//!
//! ```text
//! cargo run --release -p jv-core --example torture_report -- testdata/torture
//! ```
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use jv_core::index::{index_reference, index_slice_staged, index_stream, open_sequential};
use jv_core::nav::{Doc, NodeRef};
use jv_core::search::{SearchEvent, SearchQuery, search_reader_with};
use jv_core::source::{Mode, Source, detect_format};
use jv_core::text::{decode_string, raw_slice};
use jv_core::window::Kind;
use jv_core::{Format, IndexConfig};
use std::collections::VecDeque;
use std::io::Read;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn main() {
    let dir = std::path::PathBuf::from(
        std::env::args()
            .nth(1)
            .unwrap_or_else(|| "testdata/torture".into()),
    );
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e != "tsv" && e != "png"))
        .filter(|p| {
            !p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("m_"))
        })
        .collect();
    files.sort();
    let needles: std::collections::HashMap<String, String> =
        std::fs::read_to_string(dir.join("cases.tsv"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let mut it = l.split('\t');
                let (_, f, n) = (it.next()?, it.next()?, it.next()?);
                Some((f.to_owned(), n.to_owned()))
            })
            .collect();
    for path in files {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        println!("\n=== {name}");
        let src = Source::open(&path, Mode::Mmap).unwrap();
        let bytes = src.mapped_bytes().unwrap();
        let ext = path.extension().and_then(|e| e.to_str());
        let format = detect_format(&bytes[..bytes.len().min(1 << 20)], ext);
        let cfg = IndexConfig::new(format);
        println!("  size {} B, format {:?}", bytes.len(), format);

        let t = Instant::now();
        let par = index_stream(
            open_sequential(&path).unwrap().take(src.len()),
            src.len(),
            &cfg,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        let t_par = ms(t);
        let t = Instant::now();
        let staged = index_slice_staged(bytes, &cfg).unwrap();
        let t_staged = ms(t);
        let reference = index_reference(bytes, &cfg);
        println!(
            "  index: parallel {t_par:.1} ms, staged {t_staged:.1} ms | ≡ reference: parallel {}, staged {}",
            par == reference,
            staged == reference
        );
        println!(
            "  errors: {} (stored {}), first: {:?}; large containers: {}",
            par.error_count,
            par.errors.len(),
            par.errors.first(),
            par.containers.len()
        );

        let doc = Doc::new(bytes, &par, &cfg);
        // Root: skeleton child count vs. what can actually be traversed.
        let root_n = doc.child_count(doc.root());
        let t = Instant::now();
        let root_kids = doc.children(doc.root(), 0, root_n.min(200_000) as usize);
        println!(
            "  root: skeleton {root_n} children, traversable {} ({:.1} ms)",
            root_kids.len(),
            ms(t)
        );

        // BFS over at most 3000 containers: count match, truncated/broken nodes, slowest call.
        let mut queue: VecDeque<(NodeRef, usize)> = root_kids
            .iter()
            .filter_map(|c| c.node_ref())
            .map(|r| (r, 1))
            .collect();
        let (mut visited, mut mismatch, mut partial, mut invalid, mut max_depth) =
            (0usize, 0usize, 0usize, 0usize, 0usize);
        let mut slowest = (0.0f64, String::new());
        partial += root_kids.iter().filter(|c| c.partial).count();
        invalid += root_kids.iter().filter(|c| c.kind == Kind::Invalid).count();
        while let Some((node, depth)) = queue.pop_front() {
            if visited >= 3000 {
                break;
            }
            visited += 1;
            max_depth = max_depth.max(depth);
            let n = doc.child_count(node);
            let t = Instant::now();
            let kids = doc.children(node, 0, n.min(5000) as usize);
            let took = ms(t);
            if took > slowest.0 {
                slowest = (took, format!("{node:?} ({n} children)"));
            }
            if kids.len() as u64 != n.min(5000) {
                mismatch += 1;
                if mismatch <= 3 {
                    println!(
                        "    ! count mismatch {node:?}: skeleton/tape {n}, traversable {}",
                        kids.len()
                    );
                }
            }
            for k in &kids {
                partial += usize::from(k.partial);
                invalid += usize::from(k.kind == Kind::Invalid);
                if let Some(r) = k.node_ref() {
                    queue.push_back((r, depth + 1));
                }
            }
        }
        println!(
            "  traversal: {visited} containers, max depth {max_depth}, count mismatches {mismatch}, partial {partial}, invalid {invalid}, slowest children(): {:.2} ms {}",
            slowest.0, slowest.1
        );

        // Text of the first few root-level / top-object children (for the special keys).
        if (name.starts_with("special") || name.starts_with("utf") || name.starts_with("longkey"))
            && let Some(top) = root_kids.first().and_then(|c| c.node_ref())
        {
            for k in doc.children(top, 0, 20) {
                let key = k
                    .key
                    .map(|p| decode_string(bytes, p, 120).0)
                    .unwrap_or_default();
                let path = doc.json_path(&doc.locate(k.value));
                let val = match k.kind {
                    Kind::String => format!("\"{}\"", decode_string(bytes, k.value, 60).0),
                    _ => raw_slice(bytes, k.value, k.n.min(40), 40),
                };
                println!(
                    "    key {:?} → {:?} (partial {}) | path {:?}",
                    key.chars().take(60).collect::<String>(),
                    val.chars().take(70).collect::<String>(),
                    k.partial,
                    path.chars().take(90).collect::<String>()
                );
            }
        }

        // Search + locate.
        if let Some(needle) = needles.get(&name).filter(|n| !n.is_empty()) {
            let q = SearchQuery {
                text: needle.clone(),
                case_insensitive: false,
                ..Default::default()
            };
            let mut hits = Vec::new();
            let t = Instant::now();
            let total = search_reader_with(
                bytes,
                &q,
                10,
                16 << 20,
                1 << 20,
                &AtomicBool::new(false),
                |e| {
                    if let SearchEvent::Hits(h) = e {
                        hits.extend(h);
                    }
                },
            )
            .unwrap();
            let t_search = ms(t);
            match hits.first() {
                Some(&h) => {
                    let t = Instant::now();
                    let path = doc.locate(h);
                    let t_loc = ms(t);
                    let jp = doc.json_path(&path);
                    let ok = path.last().is_some_and(|c| c.start <= h);
                    println!(
                        "  search {needle:?}: {total} hits, {t_search:.1} ms | locate({h}) {t_loc:.2} ms → {:?} (depth {}, contains: {ok})",
                        jp.chars().take(100).collect::<String>(),
                        path.len()
                    );
                }
                None => println!("  search {needle:?}: 0 hits ({t_search:.1} ms)"),
            }
        }
        let _ = Format::Json;
    }
}
