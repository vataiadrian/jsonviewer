//! Text edits (`EditMap::splice_text`): bytes, typing runs folded into one undo step, undo /
//! redo, dirty state and structure staleness, against a plain `Vec<u8>` model.

use super::map::{EditMap, Group, Rebased, SavedStash, Structure};
use super::pieces::Buf;
use proptest::prelude::*;

/// The logical bytes of `map` over the original `base`.
fn bytes(map: &EditMap, base: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for p in map.pieces.pieces() {
        let (a, b) = (p.start as usize, p.end() as usize);
        match p.buf {
            Buf::Orig => out.extend_from_slice(base.get(a..b).expect("piece in bounds")),
            buf => out.extend_from_slice(&map.buf_bytes(buf, p.start, p.end())),
        }
    }
    out
}

#[derive(Clone, Debug)]
enum Act {
    /// (position fraction, remove, text, typing run id or None)
    Splice(u16, u8, Vec<u8>, Option<u8>),
    /// The same through the spill file (as Format Document inserts its output).
    Spill(u16, u8, Vec<u8>),
    Undo,
    Redo,
    Save,
    /// A save to disk: the file becomes the document; the history keeps working through an
    /// undo stash (or is dropped, without one).
    Write(bool),
}

fn act() -> impl Strategy<Value = Act> {
    prop_oneof![
        6 => (any::<u16>(), 0u8..4, proptest::collection::vec(b'a'..b'e', 0..3), proptest::option::of(0u8..2))
            .prop_map(|(p, r, t, g)| Act::Splice(p, r, t, g)),
        2 => (any::<u16>(), 0u8..4, proptest::collection::vec(b'a'..b'e', 0..5))
            .prop_map(|(p, r, t)| Act::Spill(p, r, t)),
        2 => Just(Act::Undo),
        1 => Just(Act::Redo),
        1 => Just(Act::Save),
        1 => Just(Act::Write(true)),
        1 => any::<bool>().prop_map(Act::Write),
    ]
}

static STASH_N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What a save does to the disk and the map: the stash gets the preserved old ranges.
fn write(
    map: &mut EditMap,
    disk: &mut Vec<u8>,
    cur: &[u8],
    keep: bool,
) -> (Rebased, Option<std::path::PathBuf>) {
    let stash = keep.then(|| {
        let path = crate::scratch::root().join(format!(
            "jv-stash-test-{}-{}.bin",
            std::process::id(),
            STASH_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let mut bytes = Vec::new();
        let mut ranges = Vec::new();
        for (old, len) in map.preserve_ranges() {
            ranges.push((old, len, bytes.len() as u64));
            bytes.extend_from_slice(&disk[old as usize..(old + len) as usize]);
        }
        std::fs::write(&path, bytes).unwrap();
        SavedStash { path, ranges }
    });
    let path = stash.as_ref().map(|s| s.path.clone());
    *disk = cur.to_vec();
    (map.rebase_after_save(cur.len() as u64, stash), path)
}

fn run(base: &[u8], acts: &[Act]) {
    let mut map = EditMap::new(base.len() as u64);
    let mut cur = base.to_vec();
    // The file on disk, the oldest state undo can reach, the stash files written.
    let mut disk = base.to_vec();
    let mut floor = base.to_vec();
    let mut stashes = Vec::new();
    let mut wrote = false;
    // The state before each undo step, and the states undone (for redo).
    let mut undo: Vec<Vec<u8>> = Vec::new();
    let mut redo: Vec<Vec<u8>> = Vec::new();
    let mut saved = base.to_vec();
    for a in acts {
        match a {
            Act::Splice(frac, rem, text, g) => {
                let at = (u64::from(*frac) * cur.len() as u64 / 65536) as usize;
                let rem = usize::from(*rem).min(cur.len() - at);
                let group = g.map_or(Group::New, |g| Group::Typing(u64::from(g)));
                let before = cur.clone();
                let ch = map.splice_text(at as u64, rem as u64, text, group).unwrap();
                cur.splice(at..at + rem, text.iter().copied());
                if rem == 0 && text.is_empty() {
                    assert!(!ch.merged);
                } else if !ch.merged {
                    undo.push(before);
                    redo.clear();
                } else if ch.seq == 0 {
                    // The run cancelled out: the step is gone.
                    assert_eq!(undo.pop().as_ref(), Some(&cur));
                    redo.clear();
                } else {
                    redo.clear();
                }
                assert_eq!(
                    (ch.at, ch.removed, ch.inserted),
                    (at as u64, rem as u64, text.len() as u64)
                );
            }
            Act::Spill(frac, rem, text) => {
                let at = (u64::from(*frac) * cur.len() as u64 / 65536) as usize;
                let rem = usize::from(*rem).min(cur.len() - at);
                if map.spill.is_none() {
                    let path = crate::scratch::root().join(format!(
                        "jv-spill-test-{}-{}.bin",
                        std::process::id(),
                        STASH_N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    ));
                    map.attach_spill(&path).unwrap();
                    stashes.push(path);
                }
                let mut w = map.spill_appender().unwrap();
                w.write(text).unwrap();
                let span = w.finish();
                let before = cur.clone();
                let ch = map.splice_spill(at as u64, rem as u64, &span).unwrap();
                cur.splice(at..at + rem, text.iter().copied());
                assert!(!ch.merged);
                if rem > 0 || !text.is_empty() {
                    undo.push(before);
                    redo.clear();
                }
            }
            Act::Undo => {
                let t = map.undo().is_some();
                assert_eq!(t, !undo.is_empty());
                if let Some(s) = undo.pop() {
                    redo.push(std::mem::replace(&mut cur, s));
                }
            }
            Act::Redo => {
                let t = map.redo().is_some();
                assert_eq!(t, !redo.is_empty());
                if let Some(s) = redo.pop() {
                    undo.push(std::mem::replace(&mut cur, s));
                }
            }
            Act::Save => {
                map.mark_saved();
                saved = cur.clone();
            }
            Act::Write(keep) => {
                let (r, path) = write(&mut map, &mut disk, &cur, *keep);
                stashes.extend(path);
                saved = cur.clone();
                if *keep {
                    assert_eq!(r, Rebased::Kept);
                }
                wrote = true;
                if r == Rebased::Dropped {
                    undo.clear();
                    redo.clear();
                    floor = cur.clone();
                }
                assert!(!map.is_dirty());
            }
        }
        assert_eq!(bytes(&map, &disk), cur);
        assert_eq!(map.len(), cur.len() as u64);
        if !map.is_dirty() {
            assert_eq!(cur, saved);
        }
        match map.structure() {
            Structure::Clean => assert_eq!(cur, disk),
            Structure::Stale { from } => {
                let f = from as usize;
                assert_eq!(cur.get(..f), disk.get(..f));
            }
        }
    }
    while map.undo().is_some() {}
    assert_eq!(bytes(&map, &disk), floor);
    if !wrote {
        assert!(map.pieces.is_identity());
        assert_eq!(map.structure(), Structure::Clean);
    }
    // The stash files go with the history.
    drop(map);
    for p in stashes {
        assert!(!p.exists(), "{} left behind", p.display());
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]
    #[test]
    fn text_edits_match_a_byte_model(
        base in proptest::collection::vec(b'0'..=b'9', 0..24),
        acts in proptest::collection::vec(act(), 0..40),
    ) {
        run(&base, &acts);
    }
}

/// Undo back past a save and redo forward again: the step from before the save comes back from
/// the undo stash as a copy of its bytes, and the next redo (made after the save) still applies.
#[test]
fn redo_after_undoing_past_a_save() {
    run(
        b"",
        &[
            Act::Splice(0, 0, b"a".to_vec(), None),
            Act::Write(true),
            Act::Splice(0, 1, Vec::new(), None),
            Act::Undo,
            Act::Undo,
            Act::Redo,
            Act::Redo,
        ],
    );
}

#[test]
fn a_typing_run_is_one_undo_step() {
    let base = b"[1,2]";
    let mut map = EditMap::new(base.len() as u64);
    for (i, c) in b"abc".iter().enumerate() {
        let ch = map
            .splice_text(1 + i as u64, 0, &[*c], Group::Typing(7))
            .unwrap();
        assert_eq!(ch.merged, i > 0);
    }
    // Backspace inside the run, then a forward delete past its end into the original bytes.
    map.splice_text(3, 1, b"", Group::Typing(7)).unwrap();
    map.splice_text(3, 1, b"", Group::Typing(7)).unwrap();
    assert_eq!(bytes(&map, base), b"[ab,2]");
    // Another run id starts a new step.
    map.splice_text(0, 0, b" ", Group::Typing(8)).unwrap();
    assert_eq!(map.applied().len(), 2);
    map.undo();
    assert_eq!(bytes(&map, base), b"[ab,2]");
    map.undo();
    assert_eq!(bytes(&map, base), base);
    assert!(!map.is_dirty());
}

#[test]
fn dirty_follows_the_undo_position() {
    let base = b"{}";
    let mut map = EditMap::new(2);
    assert!(!map.is_dirty());
    map.splice_text(1, 0, b"x", Group::Typing(1)).unwrap();
    assert!(map.is_dirty());
    map.mark_saved();
    assert!(!map.is_dirty());
    // Typing on after a save starts a new step, so undo comes back to the saved state.
    let ch = map.splice_text(2, 0, b"y", Group::Typing(1)).unwrap();
    assert!(!ch.merged);
    assert!(map.is_dirty());
    map.undo();
    assert!(!map.is_dirty());
    map.undo();
    assert!(map.is_dirty());
    map.redo();
    assert!(!map.is_dirty());
    // A new edit below the saved state drops it from the redo stack: unreachable.
    map.undo();
    map.splice_text(0, 0, b" ", Group::New).unwrap();
    assert!(map.is_dirty());
    map.undo();
    assert!(map.is_dirty());
    assert_eq!(bytes(&map, base), base);
}

#[test]
fn out_of_range_is_refused() {
    let mut map = EditMap::new(3);
    assert!(map.splice_text(4, 0, b"x", Group::New).is_err());
    assert!(map.splice_text(2, 2, b"", Group::New).is_err());
    assert!(map.splice_text(3, 0, b"x", Group::New).is_ok());
}
