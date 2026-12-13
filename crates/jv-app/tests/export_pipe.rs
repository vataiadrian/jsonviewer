//! `jsonviewer FILE --export -` into a pipe whose reader stops early (`| head -3`): the exporter
//! must exit 0 without printing an error.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::io::Read;
use std::process::{Command, Stdio};

#[test]
fn export_to_stdout_tolerates_an_early_closed_pipe() {
    let dir = jv_core::scratch::root().join(format!("jv-export-pipe-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("big.jsonl");
    // ~8 MiB: far more than any pipe buffer, so the writer is still busy when we hang up.
    let line = format!("{{\"msg\":\"{}\"}}\n", "x".repeat(200));
    std::fs::write(&file, line.repeat(40_000)).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_jsonviewer"))
        .arg(&file)
        .args(["--export", "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut head = [0u8; 64];
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut head)
        .unwrap();
    drop(child.stdout.take()); // the reader goes away, like `head -3`
    let out = child.wait_with_output().unwrap();

    assert!(head.starts_with(b"{\"msg\""));
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}
