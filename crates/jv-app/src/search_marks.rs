//! Search hits on the text view's scrollbar, like an editor's overview ruler: one tick per hit
//! at its line's height, the current hit brighter.
//!
//! The hits are byte offsets in the document, in order. Finding a hit's line (its node, then
//! the node's first line, then the visible line under the folds) costs milliseconds in a big
//! document, and a scrollbar has only a few hundred pixel rows, so not every hit is looked up:
//! lines grow with offsets, and when two found hits land on the same pixel row, every hit
//! between them does too. The first and the last hit are found, then the middle of each pair
//! that is still pixel rows apart, a slice per frame. Each lookup gets what the found hit below
//! it left behind (`H`, a hint), so it continues from there instead of starting over. Found lines are kept until the hits (a new
//! search), the edits, the layout or the folds change; a hit not indexed yet is tried again as
//! indexing goes on.

use eframe::egui::{Color32, CornerRadius, Pos2, Rect, Ui, Vec2};
use std::time::{Duration, Instant};

/// Time spent per frame finding hit lines; the rest comes next frame.
const BUDGET: Duration = Duration::from_millis(2);
/// VS Code's find-match ruler color.
const HIT: Color32 = Color32::from_rgb(0xd1, 0x86, 0x16);
const TICK_H: f32 = 2.0;

/// The search hits the text view shows: offsets in the document (ascending), the current one,
/// and what tells one search from the next (its start).
#[derive(Clone, Copy, Default)]
pub struct Hits<'a> {
    pub all: &'a [u64],
    pub current: Option<usize>,
    pub search: Option<Instant>,
    /// The search bar is closed: no ticks, but the found lines are kept, so reopening it shows
    /// them at once.
    pub hidden: bool,
}

/// What the found lines depend on besides the hits: the search, the edits, the folds and the
/// layout.
pub(crate) type Key = (Option<Instant>, u64, usize, u64, bool);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Unknown,
    /// Not shown (e.g. not indexed yet).
    Missing,
    Line(u64),
}

pub(crate) struct HitMarks<H = ()> {
    key: Option<Key>,
    /// Indexing progress the missing hits were looked up at.
    indexed: u64,
    slots: Vec<Slot>,
    /// What each found hit's lookup left for the next one up the document.
    hints: Vec<Option<H>>,
}

impl<H> Default for HitMarks<H> {
    fn default() -> Self {
        Self {
            key: None,
            indexed: 0,
            slots: Vec::new(),
            hints: Vec::new(),
        }
    }
}

/// The scrollbar's geometry: `total` lines on a track `height` points tall.
#[derive(Clone, Copy)]
pub(crate) struct Track {
    pub total: u64,
    pub height: f32,
}

impl Track {
    fn y(self, line: u64) -> f32 {
        let t = line as f64 / self.total.max(1) as f64;
        (f64::from((self.height - TICK_H).max(0.0)) * t.min(1.0)) as f32
    }

    /// The tick row of a line: ticks are `TICK_H` tall, so finer rows would not show.
    fn px(self, line: u64) -> i64 {
        (self.y(line) / TICK_H).round() as i64
    }
}

impl<H: Clone> HitMarks<H> {
    /// Finds the lines still needed for the ticks, within the time budget. `false`: more to do.
    /// `line_of(offset, hint)`: the line of a hit and the hint for the next, `hint` coming from
    /// a hit below it.
    pub(crate) fn update(
        &mut self,
        hits: Hits<'_>,
        key: Key,
        indexed: u64,
        track: Track,
        mut line_of: impl FnMut(u64, Option<&H>) -> Option<(u64, H)>,
    ) -> bool {
        if self.key != Some(key) || self.slots.len() > hits.all.len() {
            self.key = Some(key);
            self.slots.clear();
            self.hints.clear();
        }
        if self.indexed != indexed {
            self.indexed = indexed;
            for s in &mut self.slots {
                if *s == Slot::Missing {
                    *s = Slot::Unknown;
                }
            }
        }
        self.slots.resize(hits.all.len(), Slot::Unknown);
        self.hints.resize(hits.all.len(), None);
        let n = self.slots.len();
        if n == 0 {
            return true;
        }
        let t = Instant::now();
        // The slowest lookup this frame: one more is not started if it would overrun the budget.
        let mut slowest = Duration::ZERO;
        // Hit `i`, continuing from hit `below`'s hint.
        let mut find = |slots: &mut [Slot], hints: &mut [Option<H>], i: usize, below: usize| {
            let t = Instant::now();
            if let (Some(&Slot::Unknown), Some(&off)) = (slots.get(i), hits.all.get(i)) {
                let found = line_of(off, hints.get(below).and_then(Option::as_ref));
                if let (Some(s), Some(h)) = (slots.get_mut(i), hints.get_mut(i)) {
                    *s = found.as_ref().map_or(Slot::Missing, |f| Slot::Line(f.0));
                    *h = found.map(|f| f.1);
                }
            }
            t.elapsed()
        };
        for i in [0, n - 1].into_iter().chain(hits.current) {
            slowest = slowest.max(find(&mut self.slots, &mut self.hints, i, usize::MAX));
        }
        // Pairs of found hits with unknown ones between them on different pixel rows, the top
        // of the document first (the stack pops the last one pushed).
        let apart = |a: Slot, b: Slot| match (a, b) {
            (Slot::Line(x), Slot::Line(y)) => track.px(x) != track.px(y),
            _ => true,
        };
        let mut gaps = Vec::new();
        let mut prev: Option<(usize, Slot)> = None;
        for (i, &s) in self.slots.iter().enumerate() {
            if s == Slot::Unknown {
                continue;
            }
            if let Some((p, a)) = prev
                && i - p > 1
                && apart(a, s)
            {
                gaps.push((p, i));
            }
            prev = Some((i, s));
        }
        gaps.reverse();
        while let Some((a, b)) = gaps.pop() {
            if t.elapsed() + slowest > BUDGET {
                return false;
            }
            let m = a + (b - a) / 2;
            slowest = slowest.max(find(&mut self.slots, &mut self.hints, m, a));
            let (Some(&sa), Some(&sm), Some(&sb)) =
                (self.slots.get(a), self.slots.get(m), self.slots.get(b))
            else {
                continue;
            };
            if b - m > 1 && apart(sm, sb) {
                gaps.push((m, b));
            }
            if m - a > 1 && apart(sa, sm) {
                gaps.push((a, m));
            }
        }
        true
    }

    /// Ticks in the scrollbar track `rect` (`total` lines long).
    pub(crate) fn paint(&self, ui: &Ui, rect: Rect, total: u64, current: Option<usize>) {
        if self.slots.is_empty() {
            return;
        }
        let track = Track {
            total,
            height: rect.height(),
        };
        let painter = ui.painter_at(rect);
        let tick = |line: u64| {
            Rect::from_min_size(
                Pos2::new(rect.left() + 1.0, rect.top() + track.y(line)),
                Vec2::new(rect.width() - 2.0, TICK_H),
            )
        };
        let mut last_px = None;
        for s in &self.slots {
            let Slot::Line(v) = *s else { continue };
            // One tick per pixel row is enough (thousands of hits can share one).
            let px = track.px(v);
            if last_px == Some(px) {
                continue;
            }
            last_px = Some(px);
            painter.rect_filled(tick(v), CornerRadius::ZERO, HIT.gamma_multiply(0.7));
        }
        if let Some(Slot::Line(v)) = current.and_then(|i| self.slots.get(i).copied()) {
            let r = tick(v).expand2(Vec2::new(0.0, 1.0));
            painter.rect_filled(r, CornerRadius::ZERO, HIT);
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// The hits' lines found so far (`None`: not looked up, or not shown).
    #[cfg(test)]
    pub(crate) fn lines(&self) -> Vec<Option<u64>> {
        self.slots
            .iter()
            .map(|s| match s {
                Slot::Line(v) => Some(*v),
                _ => None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    fn hits(all: &[u64], search: Option<Instant>) -> Hits<'_> {
        Hits {
            all,
            current: None,
            search,
            hidden: false,
        }
    }

    #[allow(clippy::unnecessary_wraps)]
    fn found(o: u64, _: Option<&()>) -> Option<(u64, ())> {
        Some((o, ()))
    }

    /// One tick row per line: every hit on its own row is looked up.
    const TALL: Track = Track {
        total: 100,
        height: 100.0 * TICK_H + TICK_H,
    };

    #[test]
    fn lines_are_kept_extended_and_reset() {
        let s1 = Some(Instant::now());
        let key = (s1, 1, 0, 0, false);
        let mut m = HitMarks::<()>::default();
        let mut calls = 0;
        assert!(m.update(hits(&[10, 20], s1), key, 0, TALL, |o, _| {
            calls += 1;
            Some((o / 10, ()))
        }));
        assert_eq!(m.lines(), [Some(1), Some(2)]);
        // Same hits: nothing looked up again.
        assert!(m.update(hits(&[10, 20], s1), key, 0, TALL, |_, _| unreachable!()));
        // A running search adds hits: only the new ones.
        assert!(m.update(hits(&[10, 20, 30, 40], s1), key, 0, TALL, |o, _| {
            calls += 1;
            Some((o / 10, ()))
        }));
        assert_eq!(calls, 4);
        assert_eq!(m.lines(), [Some(1), Some(2), Some(3), Some(4)]);
        // Another search (same first hit, as many hits): starts over.
        let s2 = Some(Instant::now() + Duration::from_secs(1));
        let key2 = (s2, 1, 0, 0, false);
        assert!(m.update(hits(&[10, 25, 30, 41], s2), key2, 0, TALL, found));
        assert_eq!(m.lines(), [Some(10), Some(25), Some(30), Some(41)]);
        // New folds: starts over.
        assert!(m.update(
            hits(&[10, 25], s2),
            (s2, 1, 0, 1, false),
            0,
            TALL,
            |_, _| None
        ));
        assert_eq!(m.lines(), [None, None]);
        // Cleared hits.
        assert!(m.update(hits(&[], s2), key2, 0, TALL, |_, _| unreachable!()));
        assert!(m.is_empty());
    }

    #[test]
    fn hits_on_one_pixel_row_are_not_all_looked_up() {
        let s = Some(Instant::now());
        let key = (s, 0, 0, 0, false);
        // 10,000 hits: 9,000 within lines 0..9 (one pixel row), 1,000 spread over the rest.
        let all: Vec<u64> = (0..9_000u64)
            .map(|i| i / 1_000)
            .chain((0..1_000u64).map(|i| 10 + i * 990))
            .collect();
        let track = Track {
            total: 1_000_000,
            height: 500.0,
        };
        let mut m = HitMarks::<()>::default();
        let mut calls = 0;
        while !m.update(hits(&all, s), key, 0, track, |line, _| {
            calls += 1;
            Some((line, ()))
        }) {}
        assert!(calls < 3_000, "{calls} lookups");
        // Every pixel row with a hit has a tick.
        let want: std::collections::BTreeSet<i64> = all.iter().map(|&l| track.px(l)).collect();
        let got: std::collections::BTreeSet<i64> =
            m.lines().iter().flatten().map(|&l| track.px(l)).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn the_top_of_the_document_is_filled_in_first() {
        let s = Some(Instant::now());
        let key = (s, 0, 0, 0, false);
        let all: Vec<u64> = (0..1_000).collect();
        let track = Track {
            total: 1_000,
            height: 1_000.0 * TICK_H,
        };
        let mut m = HitMarks::<()>::default();
        let mut order = Vec::new();
        while !m.update(hits(&all, s), key, 0, track, |line, _| {
            order.push(line);
            Some((line, ()))
        }) {}
        assert_eq!(order.len(), 1_000);
        // After the two ends and the middle: the whole top half, then the bottom half.
        let rest = &order[3..];
        let last_top = rest.iter().rposition(|&l| l < 500).unwrap();
        let first_bottom = rest.iter().position(|&l| l > 500).unwrap();
        assert!(last_top < first_bottom, "{:?}", &order[..20]);
    }

    #[test]
    fn missing_hits_are_tried_again_as_indexing_goes_on() {
        let s = Some(Instant::now());
        let key = (s, 0, 0, 0, false);
        let mut m = HitMarks::<()>::default();
        assert!(m.update(hits(&[5, 50], s), key, 10, TALL, |o, _| {
            (o < 10).then_some((o, ()))
        }));
        assert_eq!(m.lines(), [Some(5), None]);
        assert!(m.update(hits(&[5, 50], s), key, 10, TALL, |_, _| unreachable!()));
        assert!(m.update(hits(&[5, 50], s), key, 60, TALL, found));
        assert_eq!(m.lines(), [Some(5), Some(50)]);
    }
}
