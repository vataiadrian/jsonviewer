//! Search hits on the text view's scrollbar, like an editor's overview ruler: one tick per hit
//! at its line's height, the current hit brighter.
//!
//! The hits are byte offsets in the document; their lines are found (node, then its first
//! line, then the visible line under the folds) a slice at a time, so thousands of hits in a
//! big file never stall a frame. The lines are kept until the hits, the document, its
//! indexing, the layout or the folds change; new hits of a running search are added on.

use eframe::egui::{Color32, CornerRadius, Pos2, Rect, Ui, Vec2};
use std::time::{Duration, Instant};

/// Time spent per frame finding hit lines; the rest comes next frame.
const BUDGET: Duration = Duration::from_millis(2);
/// VS Code's find-match ruler color.
const HIT: Color32 = Color32::from_rgb(0xd1, 0x86, 0x16);
const TICK_H: f32 = 2.0;

/// The search hits the text view shows: offsets in the document, and the current one.
#[derive(Clone, Copy, Default)]
pub struct Hits<'a> {
    pub all: &'a [u64],
    pub current: Option<usize>,
}

/// What the found lines depend on, besides the hits themselves.
pub(crate) type Key = (u64, u64, u64, bool);

#[derive(Default)]
pub(crate) struct HitMarks {
    key: Option<Key>,
    /// The visible line of `hits[i]` (`None`: not shown, e.g. not indexed yet).
    lines: Vec<Option<u64>>,
    /// The first and last hit the lines were found for: another search starts over.
    ends: Option<(u64, u64)>,
}

impl HitMarks {
    /// Finds the lines of hits not done yet, within the time budget. `false`: more to do.
    pub(crate) fn update(
        &mut self,
        hits: &[u64],
        key: Key,
        mut line_of: impl FnMut(u64) -> Option<u64>,
    ) -> bool {
        let same = self.key == Some(key)
            && self.lines.len() <= hits.len()
            && match self.ends {
                Some((a, b)) => {
                    hits.first() == Some(&a)
                        && self.lines.len().checked_sub(1).and_then(|i| hits.get(i)) == Some(&b)
                }
                None => self.lines.is_empty(),
            };
        if !same {
            self.key = Some(key);
            self.lines.clear();
            self.ends = None;
        }
        let t = Instant::now();
        for &off in hits.get(self.lines.len()..).unwrap_or_default() {
            self.lines.push(line_of(off));
            if t.elapsed() > BUDGET {
                break;
            }
        }
        if let (Some(&a), Some(i)) = (hits.first(), self.lines.len().checked_sub(1)) {
            self.ends = hits.get(i).map(|&b| (a, b));
        }
        self.lines.len() >= hits.len()
    }

    /// Ticks in the scrollbar track `rect` of a view `total` lines long.
    pub(crate) fn paint(&self, ui: &Ui, rect: Rect, total: u64, current: Option<usize>) {
        if self.lines.is_empty() {
            return;
        }
        let painter = ui.painter_at(rect);
        let y_of = |v: u64| {
            let t = v as f64 / total.max(1) as f64;
            rect.top() + ((rect.height() - TICK_H) as f64 * t.min(1.0)) as f32
        };
        let tick = |y: f32| {
            Rect::from_min_size(
                Pos2::new(rect.left() + 1.0, y),
                Vec2::new(rect.width() - 2.0, TICK_H),
            )
        };
        let mut last_px = None;
        for v in self.lines.iter().flatten() {
            let y = y_of(*v);
            // One tick per pixel row is enough (thousands of hits can share one).
            let px = y.round() as i64;
            if last_px == Some(px) {
                continue;
            }
            last_px = Some(px);
            painter.rect_filled(tick(y), CornerRadius::ZERO, HIT.gamma_multiply(0.7));
        }
        if let Some(v) = current.and_then(|i| self.lines.get(i).copied().flatten()) {
            let r = tick(y_of(v)).expand2(Vec2::new(0.0, 1.0));
            painter.rect_filled(r, CornerRadius::ZERO, HIT);
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// The hits' visible lines found so far.
    #[cfg(test)]
    pub(crate) fn lines(&self) -> &[Option<u64>] {
        &self.lines
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn lines_are_kept_extended_and_reset() {
        let mut m = HitMarks::default();
        let mut calls = 0;
        let key = (1, 1, 0, false);
        assert!(m.update(&[10, 20], key, |o| {
            calls += 1;
            Some(o / 10)
        }));
        assert_eq!(m.lines(), &[Some(1), Some(2)]);
        // Same hits: nothing found again.
        assert!(m.update(&[10, 20], key, |_| unreachable!()));
        // A running search adds hits: only the new ones.
        assert!(m.update(&[10, 20, 30], key, |o| {
            calls += 1;
            Some(o / 10)
        }));
        assert_eq!(calls, 3);
        assert_eq!(m.lines(), &[Some(1), Some(2), Some(3)]);
        // Another search (other hits), or new folds: starts over.
        assert!(m.update(&[10, 25], key, Some));
        assert_eq!(m.lines(), &[Some(10), Some(25)]);
        assert!(m.update(&[10, 25], (1, 2, 0, false), |_| None));
        assert_eq!(m.lines(), &[None, None]);
        // Cleared hits.
        assert!(m.update(&[], key, |_| unreachable!()));
        assert!(m.lines().is_empty());
    }
}
