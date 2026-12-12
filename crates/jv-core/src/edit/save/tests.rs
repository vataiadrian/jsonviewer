#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

use super::disk::sim::{Crash, Sim};
use super::disk::{Disk, Real};
use super::*;
use crate::edit::pieces::{Buf, Piece, PieceTable};
use proptest::prelude::*;
use std::path::Path;

/// A document: base bytes, a piece table over them, the add buffer.
#[derive(Clone, Debug)]
struct Doc {
    base: Vec<u8>,
    t: PieceTable,
    add: Vec<u8>,
    /// The spill file (Format Document's output); empty: none.
    spill: Vec<u8>,
}

#[derive(Clone, Debug)]
enum Edit {
    /// Insert `n` new bytes at `at` (fraction of the length, ‰).
    Insert(u64, u64),
    /// Delete `n` bytes at `at`.
    Delete(u64, u64),
    /// Replace `n` bytes at `at` with `m` new bytes.
    Replace(u64, u64, u64),
    /// Copy the logical range `[from, from + n)` to `at` (old-file pieces appear twice / out
    /// of order).
    Copy(u64, u64, u64),
    /// Replace `n` bytes at `at` with `m` bytes from the spill file.
    Spill(u64, u64, u64),
}

fn edit_strategy(max: u64) -> impl Strategy<Value = Edit> {
    prop_oneof![
        3 => (0u64..1000, 1..max).prop_map(|(a, n)| Edit::Insert(a, n)),
        3 => (0u64..1000, 1..max).prop_map(|(a, n)| Edit::Delete(a, n)),
        3 => (0u64..1000, 1..max, 1..max).prop_map(|(a, n, m)| Edit::Replace(a, n, m)),
        1 => (0u64..1000, 0u64..1000, 1..max).prop_map(|(a, f, n)| Edit::Copy(a, f, n)),
        1 => (0u64..1000, 0..max, 1..2 * max).prop_map(|(a, n, m)| Edit::Spill(a, n, m)),
    ]
}

impl Doc {
    fn new(base: Vec<u8>) -> Self {
        let t = PieceTable::identity(base.len() as u64);
        Self {
            base,
            t,
            add: Vec::new(),
            spill: Vec::new(),
        }
    }

    fn spill_bytes(&mut self, n: u64) -> Piece {
        // Some unused bytes first: spans do not start at 0.
        self.spill.extend_from_slice(b"~~~");
        let start = self.spill.len() as u64;
        for i in 0..n {
            self.spill.push(b'A' + ((start + i) % 26) as u8);
        }
        Piece {
            buf: Buf::Spill,
            start,
            len: n,
        }
    }

    /// A simulated disk holding the base file and the spill file. The spill's bytes are not
    /// synced yet (the save has to).
    fn sim(&self) -> Sim {
        let d = Sim::with(&[(doc_path(), &self.base)]);
        if !self.spill.is_empty() {
            d.add_unsynced(&spill_path(doc_path()), &self.spill);
        }
        d
    }

    fn new_bytes(&mut self, n: u64) -> Piece {
        let start = self.add.len() as u64;
        for i in 0..n {
            self.add.push(b'a' + ((start + i) % 26) as u8);
        }
        Piece {
            buf: Buf::Add,
            start,
            len: n,
        }
    }

    fn apply(&mut self, e: &Edit) {
        let len = self.t.len();
        let at = |p: u64| p * len / 1000;
        match *e {
            Edit::Insert(a, n) => {
                let p = self.new_bytes(n);
                self.t.splice(at(a), 0, &[p]);
            }
            Edit::Delete(a, n) => {
                self.t.splice(at(a), n, &[]);
            }
            Edit::Replace(a, n, m) => {
                let p = self.new_bytes(m);
                self.t.splice(at(a), n, &[p]);
            }
            Edit::Spill(a, n, m) => {
                let p = self.spill_bytes(m);
                self.t.splice(at(a), n, &[p]);
            }
            Edit::Copy(a, f, n) => {
                let from = at(f);
                let n = n.min(len - from);
                let mut copied = Vec::new();
                let mut pos = 0;
                for p in self.t.pieces() {
                    let (s, e) = (pos.max(from), (pos + p.len).min(from + n));
                    if s < e {
                        copied.push(Piece {
                            buf: p.buf,
                            start: p.start + (s - pos),
                            len: e - s,
                        });
                    }
                    pos += p.len;
                }
                self.t.splice(at(a), 0, &copied);
            }
        }
    }

    fn bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for p in self.t.pieces() {
            let (s, e) = (p.start as usize, (p.start + p.len) as usize);
            match p.buf {
                Buf::Orig => out.extend_from_slice(&self.base[s..e]),
                Buf::Add => out.extend_from_slice(&self.add[s..e]),
                Buf::Spill => out.extend_from_slice(&self.spill[s..e]),
            }
        }
        out
    }

    fn input(&self, path: &Path) -> SaveInput {
        SaveInput {
            path: path.to_path_buf(),
            base_len: self.base.len() as u64,
            pieces: self.t.pieces().to_vec(),
            add: Arc::from(self.add.as_slice()),
            preserve: Vec::new(),
            spill: (!self.spill.is_empty()).then(|| spill_path(path)),
            base_id: None,
        }
    }
}

fn base_bytes(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            b'0' + (x % 40) as u8
        })
        .collect()
}

fn forced(input: &SaveInput, route: SaveRoute, chunk: u64) -> SavePlan {
    let mut p = plan_with(input, false, u64::MAX, None, chunk).unwrap();
    p.route = route;
    if matches!(route, SaveRoute::CloneRewrite { .. }) {
        p.cluster = Some(64);
    }
    p
}

const ROUTES: [SaveRoute; 3] = [
    SaveRoute::TailRewrite { from: 0 },
    SaveRoute::CloneRewrite { from: 0 },
    SaveRoute::FullCopy,
];

fn doc_path() -> &'static Path {
    Path::new("/disk/doc.json")
}

fn run_sim(d: &Sim, input: &SaveInput, plan: &SavePlan) -> Result<SaveOutcome, SaveError> {
    execute_on(d, input, plan, &|_| {}, &AtomicBool::new(false), &|| {})
}

/// Only the document is left (journal, scratch and stash files gone; the spill file is not the
/// engine's to delete).
fn only_doc(d: &Sim) {
    let files: Vec<_> = d
        .files()
        .into_iter()
        .filter(|p| !p.to_string_lossy().contains("jsonviewer-undo"))
        .filter(|p| *p != spill_path(doc_path()))
        .collect();
    assert_eq!(files, vec![doc_path().to_path_buf()], "leftover files");
}

fn route_for(input: &SaveInput, r: SaveRoute) -> Option<SaveRoute> {
    let lay = layout(input);
    if !lay.monotone && matches!(r, SaveRoute::TailRewrite { .. }) {
        return None;
    }
    Some(r)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(300))]

    /// Every route leaves exactly the logical bytes, with any chunk size (many steps, staging).
    #[test]
    fn every_route_writes_the_logical_bytes(
        n in 0usize..600,
        seed in any::<u64>(),
        edits in prop::collection::vec(edit_strategy(80), 0..12),
        chunk in 1u64..200,
    ) {
        let mut doc = Doc::new(base_bytes(n, seed));
        for e in &edits {
            doc.apply(e);
        }
        let want = doc.bytes();
        let input = doc.input(doc_path());
        for r in ROUTES {
            let Some(r) = route_for(&input, r) else { continue };
            let d = doc.sim();
            let out = run_sim(&d, &input, &forced(&input, r, chunk)).unwrap();
            prop_assert_eq!(out.new_len, want.len() as u64);
            prop_assert_eq!(d.read(doc_path()).unwrap(), want.clone(), "route {:?}", r);
            only_doc(&d);
        }
    }
}

/// Crash at every operation of a save (killed process and power loss with several seeds);
/// after recovery the file is exactly the old or exactly the new document, matching what
/// `recover` reports, and no helper file is left behind.
fn crash_everywhere(doc: &Doc, route: SaveRoute, chunk: u64, seeds: u64) {
    let want = doc.bytes();
    let input = doc.input(doc_path());
    let plan = forced(&input, route, chunk);
    let total = {
        let d = doc.sim();
        run_sim(&d, &input, &plan).unwrap();
        d.ops()
    };
    for k in 0..total {
        let d = doc.sim();
        d.fail_at(k);
        assert!(run_sim(&d, &input, &plan).is_err(), "no crash at op {k}");
        let crashes =
            std::iter::once(Crash::Kill).chain((0..seeds).map(|s| Crash::PowerLoss(s * 7919 + k)));
        for c in crashes {
            let after = d.after(c);
            let r = recover_on(&after, doc_path())
                .unwrap_or_else(|e| panic!("{route:?} op {k} {c:?}: {e}"));
            let got = after
                .read(doc_path())
                .unwrap_or_else(|| panic!("{route:?} op {k} {c:?}: file gone"));
            match r {
                Recovered::RolledForward => {
                    assert_eq!(got, want, "{route:?} op {k} {c:?}: rolled forward")
                }
                Recovered::Nothing | Recovered::Discarded => {
                    assert!(
                        got == doc.base || got == want,
                        "{route:?} op {k} {c:?}: neither old nor new"
                    )
                }
            }
            only_doc(&after);
            // Recovery is idempotent.
            assert_eq!(recover_on(&after, doc_path()).unwrap(), Recovered::Nothing);
        }
    }
}

fn sample_doc(seed: u64) -> Doc {
    let mut doc = Doc::new(base_bytes(700, seed));
    // Grow near the start, shrink in the middle, replace near the end: left and right movers.
    doc.apply(&Edit::Insert(100, 37));
    doc.apply(&Edit::Delete(450, 90));
    doc.apply(&Edit::Replace(800, 5, 60));
    doc.apply(&Edit::Insert(990, 3));
    doc
}

#[test]
fn crash_anywhere_tail_rewrite() {
    for seed in 1..4 {
        crash_everywhere(&sample_doc(seed), SaveRoute::TailRewrite { from: 0 }, 64, 6);
    }
}

#[test]
fn crash_anywhere_tail_rewrite_shrink_only() {
    let mut doc = Doc::new(base_bytes(500, 9));
    doc.apply(&Edit::Delete(200, 150));
    crash_everywhere(&doc, SaveRoute::TailRewrite { from: 0 }, 40, 8);
}

#[test]
fn crash_anywhere_same_length() {
    let mut doc = Doc::new(base_bytes(500, 5));
    doc.apply(&Edit::Replace(100, 20, 20));
    doc.apply(&Edit::Replace(700, 50, 50));
    let input = doc.input(doc_path());
    assert_eq!(
        plan_with(&input, false, u64::MAX, None, 64).unwrap().route,
        SaveRoute::InPlace
    );
    crash_everywhere(&doc, SaveRoute::InPlace, 32, 8);
}

/// Format Document's shape: most of the file replaced by spilled bytes, plus a typed edit.
fn spill_doc(seed: u64) -> Doc {
    let mut doc = Doc::new(base_bytes(500, seed));
    doc.apply(&Edit::Spill(50, 400, 700));
    doc.apply(&Edit::Insert(20, 9));
    doc.apply(&Edit::Spill(900, 5, 30));
    doc
}

#[test]
fn crash_anywhere_with_spilled_pieces() {
    for seed in 1..3 {
        let doc = spill_doc(seed);
        for r in ROUTES {
            crash_everywhere(&doc, r, 96, 4);
        }
    }
}

/// The journal references the spill instead of copying it.
#[test]
fn the_journal_does_not_copy_spilled_bytes() {
    let mut doc = Doc::new(base_bytes(30_000, 7));
    doc.apply(&Edit::Spill(50, 20_000, 25_000));
    doc.apply(&Edit::Insert(20, 9));
    let input = doc.input(doc_path());
    let chunk = 4096;
    let plan = forced(&input, SaveRoute::TailRewrite { from: 0 }, chunk);
    let d = doc.sim();
    let biggest = std::sync::Mutex::new(0u64);
    let jp = journal_path(doc_path());
    execute_on(
        &d,
        &input,
        &plan,
        &|_| {
            if let Some(j) = d.read(&jp) {
                let mut b = biggest.lock().unwrap();
                *b = (*b).max(j.len() as u64);
            }
        },
        &AtomicBool::new(false),
        &|| {},
    )
    .unwrap();
    let spilled: u64 = input
        .pieces
        .iter()
        .filter(|p| p.buf == Buf::Spill)
        .map(|p| p.len)
        .sum();
    let added: u64 = input
        .pieces
        .iter()
        .filter(|p| p.buf == Buf::Add)
        .map(|p| p.len)
        .sum();
    assert!(spilled == 25_000 && added == 9);
    let biggest = biggest.into_inner().unwrap();
    assert!(biggest > 0, "the journal was seen");
    let (seq, steps) = sequence(&layout(&input), chunk);
    let staged = steps.iter().any(|s| s.stage);
    let without_spill = journal::size_estimate(seq.len(), steps.len(), added, staged, chunk);
    assert!(
        biggest <= without_spill,
        "journal {biggest} > {without_spill} bytes"
    );
    assert_eq!(d.read(doc_path()).unwrap(), doc.bytes());
}

/// An interrupted in-place save whose spill is gone or changed is not finished with wrong bytes:
/// recovery refuses and leaves the journal; once the spill is back, it finishes.
#[test]
fn recovery_refuses_a_missing_or_changed_spill() {
    let doc = spill_doc(3);
    let want = doc.bytes();
    let input = doc.input(doc_path());
    let plan = forced(&input, SaveRoute::TailRewrite { from: 0 }, 96);
    let total = {
        let d = doc.sim();
        run_sim(&d, &input, &plan).unwrap();
        d.ops()
    };
    let sp = spill_path(doc_path());
    let mut refused = 0;
    for k in 0..total {
        let d = doc.sim();
        d.fail_at(k);
        let _ = run_sim(&d, &input, &plan);
        let after = d.after(Crash::Kill);
        // Only between BEGIN and DONE does recovery still read the spill.
        let jp = journal_path(doc_path());
        let mid_save = after.read(&jp).is_some_and(|_| {
            let h = after.open(&jp, disk::Mode::Read).unwrap();
            journal::load(&after, &jp, &h)
                .unwrap()
                .is_some_and(|l| l.has(journal::Rec::Begin) && !l.has(journal::Rec::Done))
        });
        if !mid_save {
            continue;
        }
        let mut changed = doc.spill.clone();
        let last = changed.len() - 1;
        changed[last] ^= 1;
        for spill in [None, Some(changed)] {
            let t = after.after(Crash::Kill);
            match &spill {
                None => t.remove(&sp).unwrap(),
                Some(b) => {
                    let h = t.open(&sp, disk::Mode::Update).unwrap();
                    t.write_at(&h, b, 0).unwrap();
                }
            }
            let e = recover_on(&t, doc_path()).unwrap_err();
            assert!(matches!(e, SaveError::Spill(_)), "op {k}: {e}");
            assert!(t.read(&journal_path(doc_path())).is_some(), "journal kept");
            refused += 1;
            // The spill comes back: the save finishes.
            let h = t.open(&sp, disk::Mode::Create).unwrap();
            t.write_at(&h, &doc.spill, 0).unwrap();
            assert_eq!(
                recover_on(&t, doc_path()).unwrap(),
                Recovered::RolledForward
            );
            assert_eq!(t.read(doc_path()).unwrap(), want, "op {k}");
        }
    }
    assert!(refused > 0, "no crash point after the file was touched");
}

/// The in-place routes need the spill at its standard place (recovery looks there); elsewhere
/// the plan takes a copy route.
#[test]
fn a_spill_elsewhere_takes_a_copy_route() {
    let doc = spill_doc(5);
    let mut input = doc.input(doc_path());
    input.spill = Some(PathBuf::from("/elsewhere/doc.json.jvspill"));
    let p = plan_with(&input, false, u64::MAX, None, 64).unwrap();
    assert_eq!(p.route, SaveRoute::FullCopy);
}

#[test]
fn crash_anywhere_copy_routes() {
    let mut doc = sample_doc(11);
    doc.apply(&Edit::Copy(50, 600, 40));
    for r in [SaveRoute::FullCopy, SaveRoute::CloneRewrite { from: 0 }] {
        crash_everywhere(&doc, r, 64, 6);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(40))]

    /// Random documents, random crash points, random power-loss outcomes.
    #[test]
    fn crash_random(
        n in 1usize..400,
        seed in any::<u64>(),
        edits in prop::collection::vec(edit_strategy(60), 1..8),
        chunk in 8u64..120,
        frac in 0u64..1000,
        pseed in any::<u64>(),
    ) {
        let mut doc = Doc::new(base_bytes(n, seed));
        for e in &edits {
            doc.apply(e);
        }
        let input = doc.input(doc_path());
        let want = doc.bytes();
        for r in ROUTES {
            let Some(r) = route_for(&input, r) else { continue };
            let plan = forced(&input, r, chunk);
            let total = {
                let d = doc.sim();
                run_sim(&d, &input, &plan).unwrap();
                d.ops()
            };
            let d = doc.sim();
            d.fail_at(frac * total / 1000);
            let _ = run_sim(&d, &input, &plan);
            for c in [Crash::Kill, Crash::PowerLoss(pseed)] {
                let after = d.after(c);
                let rec = recover_on(&after, doc_path()).unwrap();
                let got = after.read(doc_path()).unwrap();
                if rec == Recovered::RolledForward {
                    prop_assert_eq!(&got, &want);
                } else {
                    prop_assert!(got == doc.base || got == want);
                }
            }
        }
    }
}

/// A crash during recovery itself is recovered too.
#[test]
fn crash_during_recovery() {
    let doc = sample_doc(21);
    let want = doc.bytes();
    let input = doc.input(doc_path());
    let plan = forced(&input, SaveRoute::TailRewrite { from: 0 }, 48);
    let total = {
        let d = doc.sim();
        run_sim(&d, &input, &plan).unwrap();
        d.ops()
    };
    for k in (0..total).step_by(3) {
        let d = doc.sim();
        d.fail_at(k);
        let _ = run_sim(&d, &input, &plan);
        let mid = d.after(Crash::PowerLoss(k));
        let rec_ops = {
            let probe = mid.after(Crash::Kill);
            let _ = recover_on(&probe, doc_path());
            probe.ops()
        };
        for j in 0..rec_ops {
            let again = mid.after(Crash::Kill);
            again.fail_at(j);
            let _ = recover_on(&again, doc_path());
            let fin = again.after(Crash::PowerLoss(j + 1000 * k));
            let r = recover_on(&fin, doc_path()).unwrap();
            let got = fin.read(doc_path()).unwrap();
            assert!(got == doc.base || got == want, "op {k}/{j}");
            if r == Recovered::RolledForward {
                assert_eq!(got, want);
            }
        }
    }
}

#[test]
fn cancel_before_the_file_is_touched() {
    let doc = sample_doc(3);
    let input = doc.input(doc_path());
    for r in ROUTES {
        let d = doc.sim();
        let cancel = AtomicBool::new(true);
        let e =
            execute_on(&d, &input, &forced(&input, r, 64), &|_| {}, &cancel, &|| {}).unwrap_err();
        assert!(matches!(e, SaveError::Cancelled), "{r:?}: {e}");
        assert_eq!(d.read(doc_path()).unwrap(), doc.base);
        only_doc(&d);
    }
}

#[test]
fn progress_reports_cancellable_then_not() {
    let doc = sample_doc(4);
    let input = doc.input(doc_path());
    let d = doc.sim();
    let seen = std::sync::Mutex::new(Vec::new());
    let plan = forced(&input, SaveRoute::TailRewrite { from: 0 }, 64);
    execute_on(
        &d,
        &input,
        &plan,
        &|p| seen.lock().unwrap().push(p),
        &AtomicBool::new(false),
        &|| {},
    )
    .unwrap();
    let seen = seen.into_inner().unwrap();
    assert!(seen.first().unwrap().cancellable);
    assert!(!seen.last().unwrap().cancellable);
    let last = seen.last().unwrap();
    assert_eq!(last.done, last.total);
    // Once not cancellable, never cancellable again.
    let first_off = seen.iter().position(|p| !p.cancellable).unwrap();
    assert!(seen[first_off..].iter().all(|p| !p.cancellable));
}

/// `release` comes once, while the file still holds its old bytes and nobody holds it open
/// for writing, and after the cancellable part (for the copy routes: after the replacement
/// is complete).
#[test]
fn release_comes_once_before_the_file_is_touched() {
    let doc = sample_doc(8);
    let input = doc.input(doc_path());
    for r in ROUTES {
        let d = doc.sim();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let cancellable_then = std::sync::Mutex::new(Vec::new());
        let release = || {
            calls.fetch_add(1, Ordering::Relaxed);
            assert_eq!(d.read(doc_path()).unwrap(), doc.base, "{r:?}");
        };
        execute_on(
            &d,
            &input,
            &forced(&input, r, 64),
            &|p| {
                cancellable_then
                    .lock()
                    .unwrap()
                    .push((p.cancellable, calls.load(Ordering::Relaxed)))
            },
            &AtomicBool::new(false),
            &release,
        )
        .unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 1, "{r:?}");
        assert_eq!(d.read(doc_path()).unwrap(), doc.bytes());
    }
    // Cancelled before: never called.
    let d = doc.sim();
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let _ = execute_on(
        &d,
        &input,
        &forced(&input, SaveRoute::TailRewrite { from: 0 }, 64),
        &|_| {},
        &AtomicBool::new(true),
        &|| {
            calls.fetch_add(1, Ordering::Relaxed);
        },
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);
}

#[test]
fn file_changed_since_open_is_refused() {
    let doc = sample_doc(5);
    let input = doc.input(doc_path());
    let mut other = doc.base.clone();
    other.push(b'x');
    let d = Sim::with(&[(doc_path(), &other)]);
    let e = run_sim(
        &d,
        &input,
        &forced(&input, SaveRoute::TailRewrite { from: 0 }, 64),
    )
    .unwrap_err();
    assert!(matches!(e, SaveError::Changed { .. }));
    assert_eq!(d.read(doc_path()).unwrap(), other);
}

#[test]
fn undo_stash_keeps_the_preserved_old_bytes() {
    let mut doc = sample_doc(6);
    doc.apply(&Edit::Delete(300, 100));
    let mut input = doc.input(doc_path());
    input.preserve = vec![(10, 20), (25, 10), (400, 50)];
    for r in ROUTES {
        let d = doc.sim();
        let out = run_sim(&d, &input, &forced(&input, r, 64)).unwrap();
        let s = out.undo_stash.unwrap();
        assert_eq!(
            s.ranges,
            vec![
                StashRange {
                    old: 10,
                    len: 25,
                    at: 0
                },
                StashRange {
                    old: 400,
                    len: 50,
                    at: 25
                }
            ]
        );
        let stash = d.read(&s.path).unwrap();
        assert_eq!(&stash[..25], &doc.base[10..35]);
        assert_eq!(&stash[25..75], &doc.base[400..450]);
    }
}

#[test]
fn undo_over_the_limit_is_dropped_with_a_warning() {
    let doc = sample_doc(7);
    let mut input = doc.input(doc_path());
    input.preserve = vec![(0, UNDO_LIMIT + 1)];
    let p = plan_with(&input, false, u64::MAX, None, CHUNK).unwrap();
    assert!(p.undo_dropped);
    let d = doc.sim();
    let out = run_sim(&d, &input, &p).unwrap();
    assert!(out.undo_stash.is_none());
}

#[test]
fn routes_are_chosen_as_agreed() {
    let big = 200_000u64;
    let mut doc = Doc::new(base_bytes(big as usize, 1));
    // Change near the end: tail rewrite.
    doc.apply(&Edit::Insert(900, 5));
    let input = doc.input(doc_path());
    let p = plan_with(&input, false, u64::MAX, None, 64).unwrap();
    assert!(matches!(p.route, SaveRoute::TailRewrite { .. }), "{p:?}");
    // With block cloning: clone rewrite.
    let p = plan_with(&input, false, u64::MAX, Some(4096), 64).unwrap();
    assert!(matches!(p.route, SaveRoute::CloneRewrite { .. }));
    // Prefer atomic without cloning: full copy.
    let p = plan_with(&input, true, u64::MAX, None, 64).unwrap();
    assert_eq!(p.route, SaveRoute::FullCopy);
    // Change near the start: full copy if there is room, tail rewrite if not.
    let mut doc = Doc::new(base_bytes(big as usize, 1));
    doc.apply(&Edit::Insert(10, 5));
    let input = doc.input(doc_path());
    let p = plan_with(&input, false, u64::MAX, None, 64).unwrap();
    assert_eq!(p.route, SaveRoute::FullCopy);
    let p = plan_with(&input, false, MARGIN + 175_000, None, 64).unwrap();
    assert!(matches!(p.route, SaveRoute::TailRewrite { .. }), "{p:?}");
    // No room at all.
    assert!(matches!(
        plan_with(&input, false, 0, None, 64),
        Err(SaveError::NoSpace { .. })
    ));
    // Out-of-order pieces need a copy.
    doc.apply(&Edit::Copy(500, 100, 50));
    let input = doc.input(doc_path());
    let p = plan_with(&input, false, u64::MAX, None, 64).unwrap();
    assert_eq!(p.route, SaveRoute::FullCopy);
    // Nothing changed.
    let doc = Doc::new(base_bytes(100, 2));
    let p = plan_with(&doc.input(doc_path()), false, 0, None, 64).unwrap();
    assert_eq!((p.route, p.bytes_written), (SaveRoute::InPlace, 0));
}

#[test]
fn stale_scratch_without_journal_is_removed() {
    let tmp = scratch_path(doc_path());
    let d = Sim::with(&[(doc_path(), b"old"), (&tmp, b"half")]);
    assert_eq!(recover_on(&d, doc_path()).unwrap(), Recovered::Discarded);
    only_doc(&d);
}

// ---------------------------------------------------------------------------------------------
// The real file system.

fn tmp_dir(tag: &str) -> PathBuf {
    let base = std::env::var_os("JV_SAVE_TEST_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    let d = base.join(format!("jv-save-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn real_fs_every_route() {
    let dir = tmp_dir("routes");
    let path = dir.join("doc.json");
    let cluster = crate::edit::reflink::probe(&dir);
    for seed in 0..6u64 {
        let mut doc = Doc::new(base_bytes(5000 + seed as usize * 977, seed + 1));
        for (i, e) in [
            Edit::Insert(120, 300),
            Edit::Delete(400, 700),
            Edit::Replace(700, 10, 2000),
            Edit::Insert(999, 10),
        ]
        .iter()
        .enumerate()
        {
            if i as u64 <= seed {
                doc.apply(e);
            }
        }
        let want = doc.bytes();
        let input = doc.input(&path);
        for r in ROUTES {
            std::fs::write(&path, &doc.base).unwrap();
            let mut plan = forced(&input, r, 1024);
            if matches!(r, SaveRoute::CloneRewrite { .. }) {
                // Real cloning where the volume has it, a plain copy otherwise.
                plan.cluster = cluster;
            }
            execute(&input, &plan, &|_| {}, &AtomicBool::new(false)).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), want, "seed {seed} {r:?}");
            assert!(!journal_path(&path).exists() && !scratch_path(&path).exists());
        }
        // And whatever `plan` picks by itself.
        std::fs::write(&path, &doc.base).unwrap();
        let p = plan(&input, false).unwrap();
        execute(&input, &p, &|_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), want);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Windows: the full copy keeps the original's creation time (ReplaceFileW).
#[cfg(windows)]
#[test]
fn full_copy_keeps_creation_time() {
    let dir = tmp_dir("ctime");
    let path = dir.join("doc.json");
    std::fs::write(&path, base_bytes(3000, 3)).unwrap();
    let created = std::fs::metadata(&path).unwrap().created().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));
    let mut doc = Doc::new(std::fs::read(&path).unwrap());
    doc.apply(&Edit::Insert(10, 100));
    let input = doc.input(&path);
    execute(
        &input,
        &forced(&input, SaveRoute::FullCopy, CHUNK),
        &|_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), doc.bytes());
    assert_eq!(
        std::fs::metadata(&path).unwrap().created().unwrap(),
        created
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Unix: the mode bits survive a full copy.
#[cfg(unix)]
#[test]
fn full_copy_keeps_mode_bits() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tmp_dir("mode");
    let path = dir.join("doc.json");
    std::fs::write(&path, base_bytes(3000, 3)).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    let mut doc = Doc::new(std::fs::read(&path).unwrap());
    doc.apply(&Edit::Insert(10, 100));
    let input = doc.input(&path);
    execute(
        &input,
        &forced(&input, SaveRoute::FullCopy, CHUNK),
        &|_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------------------------
// Killing a real process mid-save (`cargo test -- --ignored kill_`).

/// The child: runs one big save of the file in `JV_SAVE_CHILD` (killed by the parent).
#[test]
#[ignore = "helper process of kill_real_process_mid_save"]
fn kill_child() {
    let Some(path) = std::env::var_os("JV_SAVE_CHILD") else {
        return;
    };
    let path = PathBuf::from(path);
    let route = std::env::var("JV_SAVE_ROUTE").unwrap();
    let doc = kill_doc(&path);
    let input = doc.input(&path);
    let r = match route.as_str() {
        "tail" => SaveRoute::TailRewrite { from: 0 },
        "copy" => SaveRoute::FullCopy,
        _ => SaveRoute::InPlace,
    };
    let plan = forced(&input, r, 1 << 20);
    println!("READY");
    execute(&input, &plan, &|_| {}, &AtomicBool::new(false)).unwrap();
    println!("SAVED");
}

/// Deterministic edits over the file's current bytes (parent and child agree).
fn kill_doc(path: &Path) -> Doc {
    let mut doc = Doc::new(std::fs::read(path).unwrap());
    doc.apply(&Edit::Insert(50, 3000));
    doc.apply(&Edit::Delete(300, 1 << 20));
    doc.apply(&Edit::Replace(600, 10, 700_000));
    doc.apply(&Edit::Delete(900, 5000));
    doc
}

#[test]
#[ignore = "slow: kills real save processes (~1 min)"]
fn kill_real_process_mid_save() {
    use std::io::BufRead;
    let dir = tmp_dir("kill");
    let path = dir.join("doc.json");
    let size = std::env::var("JV_KILL_MB")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(48usize)
        << 20;
    let base = base_bytes(size, 77);
    let want = {
        std::fs::write(&path, &base).unwrap();
        kill_doc(&path).bytes()
    };
    let exe = std::env::current_exe().unwrap();
    let mut outcomes = [0usize; 3];
    for i in 0..24u64 {
        let route = ["tail", "copy"][(i % 2) as usize];
        std::fs::write(&path, &base).unwrap();
        let mut child = std::process::Command::new(&exe)
            .args([
                "--exact",
                "edit::save::tests::kill_child",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("JV_SAVE_CHILD", &path)
            .env("JV_SAVE_ROUTE", route)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        while out.read_line(&mut line).unwrap() > 0 && !line.contains("READY") {
            line.clear();
        }
        std::thread::sleep(std::time::Duration::from_millis(5 + (i * 37) % 900));
        let _ = child.kill();
        let _ = child.wait();
        let r = recover(&path).unwrap();
        let got = std::fs::read(&path).unwrap();
        match r {
            Recovered::RolledForward => {
                assert!(
                    got == want,
                    "run {i} {route}: rolled forward to wrong bytes"
                );
                outcomes[0] += 1;
            }
            _ if got == want => outcomes[1] += 1,
            _ => {
                assert!(got == base, "run {i} {route}: neither old nor new ({r:?})");
                outcomes[2] += 1;
            }
        }
        assert!(!journal_path(&path).exists() && !scratch_path(&path).exists());
    }
    println!(
        "rolled forward {}, finished before kill {}, untouched {}",
        outcomes[0], outcomes[1], outcomes[2]
    );
    assert!(outcomes[0] > 0, "no kill landed mid-save: {outcomes:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Multi-GB file: every route on a real file of `JV_BIG_GB` GiB (default 3).
#[test]
#[ignore = "slow: writes several GiB"]
fn big_file_every_route() {
    use std::io::Write;
    let dir = tmp_dir("big");
    let path = dir.join("big.json");
    let gb: u64 = std::env::var("JV_BIG_GB")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3);
    let size = gb << 30;
    let write_base = || {
        let mut f = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
        let block = base_bytes(1 << 20, 5);
        let mut n = 0;
        while n < size {
            f.write_all(&block).unwrap();
            n += block.len() as u64;
        }
        // Flushed before timing: the first fsync of the save must not pay for the base.
        f.into_inner().unwrap().sync_all().unwrap();
    };
    // Edits: near the end (tail rewrite), and both shift directions.
    let pieces = |base_len: u64| {
        let mut t = PieceTable::identity(base_len);
        let add: Vec<u8> = (0..300_000u32).map(|i| b'A' + (i % 26) as u8).collect();
        t.splice(
            base_len - (200 << 20),
            1000,
            &[Piece {
                buf: Buf::Add,
                start: 0,
                len: 100_000,
            }],
        );
        t.splice(
            base_len - (100 << 20),
            0,
            &[Piece {
                buf: Buf::Add,
                start: 100_000,
                len: 200_000,
            }],
        );
        t.splice(base_len - (50 << 20), 5 << 20, &[]);
        (t, add)
    };
    let (t, add) = pieces(size);
    let input = SaveInput {
        path: path.clone(),
        base_len: size,
        pieces: t.pieces().to_vec(),
        add: Arc::from(add.as_slice()),
        preserve: vec![(size - (50 << 20), 5 << 20)],
        spill: None,
        base_id: None,
    };
    for r in ROUTES {
        write_base();
        let plan = forced(&input, r, CHUNK);
        let t0 = std::time::Instant::now();
        let out = execute(&input, &plan, &|_| {}, &AtomicBool::new(false)).unwrap();
        let secs = t0.elapsed().as_secs_f64();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), out.new_len);
        verify_big(&path, &t, &add);
        println!("{r:?}: {gb} GiB in {secs:.1} s");
        if let Some(s) = out.undo_stash {
            let _ = std::fs::remove_file(s.path);
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Compares the file with the logical document built over a regenerated base.
fn verify_big(path: &Path, t: &PieceTable, add: &[u8]) {
    use std::io::Read;
    let block = base_bytes(1 << 20, 5);
    let base_at = |off: u64, out: &mut [u8]| {
        for (i, b) in out.iter_mut().enumerate() {
            *b = block[((off + i as u64) % block.len() as u64) as usize];
        }
    };
    let mut f = std::io::BufReader::with_capacity(8 << 20, std::fs::File::open(path).unwrap());
    let mut want = vec![0u8; 1 << 20];
    let mut got = vec![0u8; 1 << 20];
    for p in t.pieces() {
        let mut k = 0;
        while k < p.len {
            let n = (p.len - k).min(1 << 20) as usize;
            match p.buf {
                Buf::Orig => base_at(p.start + k, &mut want[..n]),
                Buf::Add => want[..n]
                    .copy_from_slice(&add[(p.start + k) as usize..(p.start + k) as usize + n]),
                Buf::Spill => unreachable!("the big test has no spill"),
            }
            f.read_exact(&mut got[..n]).unwrap();
            assert!(got[..n] == want[..n], "mismatch in piece {p:?} at +{k}");
            k += n as u64;
        }
    }
    assert_eq!(
        f.read(&mut got).unwrap(),
        0,
        "file longer than the document"
    );
}

#[test]
fn sim_disk_sanity() {
    let d = Sim::new();
    let p = Path::new("/x");
    let h = d.open(p, disk::Mode::Create).unwrap();
    d.write_at(&h, b"hello", 0).unwrap();
    // Not synced, no directory sync: power loss may lose the whole file.
    let lost = d.after(Crash::PowerLoss(1));
    assert!(lost.read(p).is_none_or(|b| b.len() <= 5));
    d.sync(&h).unwrap();
    d.sync_dir(p).unwrap();
    assert_eq!(d.after(Crash::PowerLoss(3)).read(p).unwrap(), b"hello");
    let _ = Real;
}

/// Independent retest: another program's same-length rewrite (in place, or a replacement by
/// rename) must not be mixed with the document's pieces, whether it lands before the save
/// starts or while the save waits for the document to let go of the file.
#[test]
fn a_same_length_external_change_is_refused() {
    let dir = tmp_dir("external");
    let path = dir.join("doc.json");
    let input_for = |base_id| SaveInput {
        path: path.clone(),
        base_len: 10,
        pieces: vec![
            Piece {
                buf: Buf::Orig,
                start: 0,
                len: 4,
            },
            Piece {
                buf: Buf::Add,
                start: 0,
                len: 1,
            },
            Piece {
                buf: Buf::Orig,
                start: 5,
                len: 5,
            },
        ],
        add: Arc::from(&b"X"[..]),
        preserve: Vec::new(),
        spill: None,
        base_id,
    };
    let routes = [
        SaveRoute::InPlace,
        SaveRoute::TailRewrite { from: 0 },
        SaveRoute::CloneRewrite { from: 0 },
        SaveRoute::FullCopy,
    ];
    let other = dir.join("other.tmp");
    for r in routes {
        for when_released in [false, true] {
            std::fs::write(&path, b"0123456789").unwrap();
            let id = BaseId::of_path(&path).unwrap();
            let input = input_for(Some(id));
            let plan = forced(&input, r, CHUNK);
            let replace = || {
                std::fs::write(&other, b"abcdefghij").unwrap();
                std::fs::rename(&other, &path).unwrap();
            };
            if !when_released {
                // In place, same length: only the time tells.
                std::thread::sleep(std::time::Duration::from_millis(20));
                std::fs::write(&path, b"abcdefghij").unwrap();
            }
            let release = || {
                if when_released {
                    replace();
                }
            };
            let res =
                execute_with_release(&input, &plan, &|_| {}, &AtomicBool::new(false), &release);
            assert!(
                matches!(res, Err(SaveError::Replaced)),
                "{r:?} released={when_released}: {res:?}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), b"abcdefghij", "{r:?}");
            assert!(!journal_path(&path).exists());
            assert!(!scratch_path(&path).exists());
        }
    }
    // Unchanged: saved.
    std::fs::write(&path, b"0123456789").unwrap();
    let input = input_for(Some(BaseId::of_path(&path).unwrap()));
    for r in routes {
        std::fs::write(&path, b"0123456789").unwrap();
        let input = SaveInput {
            base_id: Some(BaseId::of_path(&path).unwrap()),
            ..input.clone()
        };
        execute(
            &input,
            &forced(&input, r, CHUNK),
            &|_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"0123X56789", "{r:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
