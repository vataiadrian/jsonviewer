// No console window on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic
    )
)]

mod a11y;
mod actions;
mod app;
mod doc;
mod edit_ui;
mod editing;
mod finalize;
mod measure;
mod minimap;
mod mutate;
mod query;
mod rawview;
mod restore;
mod save_ui;
mod search_marks;
mod textview;
mod tree;
mod ui_map;
mod util;
mod watch;

use app::{App, Args};
use eframe::egui;
use std::path::PathBuf;
use std::time::Instant;

const USAGE: &str = "Usage: jsonviewer [FILE] [--mmap | --no-mmap] [--measure OUT.json] [--search TEXT] [--mutate FILTER] [--screenshot IMAGE.png]
       jsonviewer FILE --export OUT|-   (including the .jvedit sidecar's modifications; '-' = stdout)";

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        file: None,
        measure_out: None,
        measure_search: None,
        measure_mutate: None,
        screenshot: None,
        no_mmap: false,
        mmap: false,
        export: None,
    };
    let mut it = std::env::args_os().skip(1);
    while let Some(a) = it.next() {
        match a.to_str() {
            Some("--measure") => {
                args.measure_out = Some(it.next().map(PathBuf::from).ok_or(USAGE)?)
            }
            Some("--search") => {
                args.measure_search =
                    Some(it.next().and_then(|s| s.into_string().ok()).ok_or(USAGE)?)
            }
            Some("--mutate") => {
                args.measure_mutate =
                    Some(it.next().and_then(|s| s.into_string().ok()).ok_or(USAGE)?)
            }
            Some("--screenshot") => {
                args.screenshot = Some(it.next().map(PathBuf::from).ok_or(USAGE)?)
            }
            Some("--no-mmap") => args.no_mmap = true,
            Some("--mmap") => args.mmap = true,
            Some("--export") => args.export = Some(it.next().ok_or(USAGE)?),
            Some("-h" | "--help") => return Err(USAGE.into()),
            _ if args.file.is_none() => args.file = Some(PathBuf::from(a)),
            _ => return Err(USAGE.into()),
        }
    }
    if args.mmap && args.no_mmap {
        return Err(format!(
            "--mmap and --no-mmap are mutually exclusive\n{USAGE}"
        ));
    }
    Ok(args)
}

fn main() -> eframe::Result {
    let t0 = Instant::now();
    // jq worker process (ARCHITECTURE.md §16): no GUI, one job over stdin / stdout.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|a| a == "--jq-worker")
    {
        std::process::exit(jv_core::jq::worker::main());
    }
    let mut args = match parse_args() {
        Ok(a) => a,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(2);
        }
    };
    if let Some(out) = args.export.take() {
        let Some(file) = args.file.as_ref() else {
            eprintln!("{USAGE}");
            std::process::exit(2);
        };
        match editing::export_cli(file, &out) {
            Ok(n) => {
                if out != "-" {
                    eprintln!("Exported: {} bytes", n);
                }
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("Export failed: {e}");
                std::process::exit(1);
            }
        }
    }
    let measuring = args.measure_out.is_some();
    let title = args.file.as_ref().and_then(|p| p.file_name()).map_or_else(
        || "jsonviewer".to_owned(),
        |n| format!("{} — jsonviewer", n.to_string_lossy()),
    );
    // A scripted GUI test (JV_UI_MAP) must not take the focus from what the person is doing.
    let scripted = std::env::var_os("JV_UI_MAP").is_some();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(title)
            .with_inner_size([1100.0, 760.0])
            .with_min_inner_size([480.0, 320.0])
            .with_drag_and_drop(true)
            .with_active(!scripted),
        persist_window: !measuring,
        ..Default::default()
    };
    eframe::run_native(
        "jsonviewer",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, args, t0)))),
    )
}
