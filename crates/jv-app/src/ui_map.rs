//! `JV_UI_MAP=<file>`: what is on screen, as JSON, for scripted GUI tests. A test driver reads
//! where a button, a tree row or a text line is and clicks it by name, without screenshots.
//!
//! Off unless the variable is set (no cost then: one flag read per frame, none per row). When
//! on, the file is rewritten (atomically, via a temp file) at most every 100 ms and only when
//! something changed. Rects are in points, relative to the window's client area; `window.size`
//! is the client area in points, so a driver scales by (client width in its own pixels) /
//! `window.size[0]` and needs no DPI knowledge.
//!
//! Sources: egui's AccessKit nodes of this frame (every widget with a name: buttons, checkboxes,
//! text fields, labels) and the rows / lines the tree and the text view paint themselves (see
//! [`note`]). A widget clipped away by its scroll area or covered by a higher layer (a popup, a
//! dialog) is left out.

use eframe::egui::{self, Id, Rect, accesskit::Role};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const MIN_GAP: Duration = Duration::from_millis(100);

fn on_id() -> Id {
    Id::unique("jv.ui_map.on")
}
fn content_id() -> Id {
    Id::unique("jv.ui_map.content")
}

/// Something the app paints itself (no AccessKit node): a tree row, a text line.
#[derive(Clone)]
struct Content {
    kind: &'static str,
    name: String,
    rect: Rect,
}

/// Records a painted element for the map. `name` is only built when the map is on.
pub fn note(ctx: &egui::Context, kind: &'static str, rect: Rect, name: impl FnOnce() -> String) {
    if !ctx.data(|d| d.get_temp::<bool>(on_id()).unwrap_or(false)) {
        return;
    }
    let c = Content {
        kind,
        name: name(),
        rect,
    };
    ctx.data_mut(|d| {
        d.get_temp_mut_or_default::<Vec<Content>>(content_id())
            .push(c)
    });
}

pub struct UiMap {
    path: PathBuf,
    last: String,
    written: Option<Instant>,
    seq: u64,
    /// A mouse button is down (from the input seen so far).
    pressed: bool,
    /// After a wheel notch, pointer-gone is held back until this input time (s): egui scrolls
    /// smoothly over the next frames, only while the pointer is over the scroll area.
    wheel_until: f64,
    /// A pointer-gone held back, delivered once the wheel time is over.
    gone_held: bool,
}

impl UiMap {
    /// The map if `JV_UI_MAP` names a file; turns on AccessKit node building.
    pub fn from_env(ctx: &egui::Context) -> Option<Self> {
        Some(Self::to_file(
            ctx,
            PathBuf::from(std::env::var_os("JV_UI_MAP")?),
        ))
    }

    /// The map written to `path`.
    pub fn to_file(ctx: &egui::Context, path: PathBuf) -> Self {
        ctx.enable_accesskit();
        Self {
            path,
            last: String::new(),
            written: None,
            seq: 0,
            pressed: false,
            wheel_until: 0.0,
            gone_held: false,
        }
    }

    /// Posted test input arrives while the real cursor is elsewhere, so Windows follows every
    /// posted move with a mouse-leave and egui would see the pointer gone in the same frame.
    /// That is harmless for a click (press and release are already in), but a drag would lose
    /// its pointer while the button is down, and a wheel notch would scroll nothing (egui
    /// scrolls over the next frames, only under the pointer). So the pointer-gone is held back
    /// while a button is down and for half a second after a wheel notch.
    pub fn filter_input(&mut self, raw: &mut egui::RawInput) {
        let now = raw.time.unwrap_or(0.0);
        for e in &raw.events {
            match e {
                egui::Event::PointerButton { pressed, .. } => self.pressed = *pressed,
                egui::Event::MouseWheel { .. } => self.wheel_until = now + 0.5,
                _ => {}
            }
        }
        if self.pressed || now < self.wheel_until {
            let before = raw.events.len();
            raw.events
                .retain(|e| !matches!(e, egui::Event::PointerGone));
            self.gone_held |= raw.events.len() < before;
        } else if std::mem::take(&mut self.gone_held) {
            raw.events.insert(0, egui::Event::PointerGone);
        }
    }

    /// Start of a frame: painted elements are collected from here on.
    pub fn begin(ctx: &egui::Context) {
        ctx.data_mut(|d| {
            d.insert_temp(on_id(), true);
            d.insert_temp(content_id(), Vec::<Content>::new());
        });
    }

    /// End of a frame: write the map if it changed (at most every [`MIN_GAP`]).
    pub fn end(&mut self, ctx: &egui::Context) {
        let body = snapshot(ctx);
        if body == self.last {
            return;
        }
        if let Some(t) = self.written
            && t.elapsed() < MIN_GAP
        {
            ctx.request_repaint_after(MIN_GAP - t.elapsed());
            return;
        }
        self.seq += 1;
        let json = format!(
            "{{\"seq\":{},\"pid\":{},{body}}}",
            self.seq,
            std::process::id()
        );
        let mut tmp = self.path.clone().into_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        // A driver reads whole files only: write aside, then replace.
        if std::fs::write(&tmp, json).is_ok() && std::fs::rename(&tmp, &self.path).is_ok() {
            self.last = body;
            self.written = Some(Instant::now());
        }
    }
}

/// The map's body (without `seq` / `pid`), deterministic for an unchanged screen.
pub fn snapshot(ctx: &egui::Context) -> String {
    let (size, focused_window) = ctx.input(|i| (i.content_rect().size(), i.focused));
    let focus = ctx.memory(|m| m.focused());
    // What each widget shows of itself after clipping, and on which layer it is.
    let shown: egui::IdMap<(Rect, egui::LayerId)> = ctx.viewport(|v| {
        v.this_pass
            .widgets
            .layers()
            .flat_map(|(_, ws)| ws.iter().map(|w| (w.id, (w.interact_rect, w.layer_id))))
            .collect()
    });
    let visible = |id: &Id, rect: Rect| -> Option<Rect> {
        let Some((vis, layer)) = shown.get(id) else {
            return Some(rect);
        };
        if !vis.is_positive() {
            return None;
        }
        // Under a popup / window of a higher layer: not clickable.
        let top = ctx.layer_id_at(vis.center());
        (top.is_none_or(|t| t == *layer || t.order <= layer.order)).then_some(*vis)
    };
    // Read the nodes under the context lock; layer lookups take it again, so they come after.
    struct Node {
        id: Id,
        role: Role,
        label: String,
        value: String,
        on: Option<bool>,
        disabled: bool,
        rect: Rect,
    }
    let nodes: Vec<Node> = ctx.viewport(|v| {
        let Some(state) = &v.this_pass.accesskit_state else {
            return Vec::new();
        };
        state
            .nodes
            .iter()
            .filter_map(|(id, n)| {
                let b = n.bounds()?;
                Some(Node {
                    id: *id,
                    role: n.role(),
                    label: n.label().unwrap_or_default().trim().to_owned(),
                    value: n.value().unwrap_or_default().trim().to_owned(),
                    on: n.toggled().map(|t| t == egui::accesskit::Toggled::True),
                    disabled: n.is_disabled(),
                    rect: Rect::from_min_max(
                        egui::pos2(b.x0 as f32, b.y0 as f32),
                        egui::pos2(b.x1 as f32, b.y1 as f32),
                    ),
                })
            })
            .collect()
    });
    let mut items: Vec<String> = Vec::new();
    for n in nodes {
        if matches!(
            n.role,
            Role::TextRun | Role::GenericContainer | Role::Window
        ) {
            continue;
        }
        let text_field = matches!(n.role, Role::TextInput | Role::MultilineTextInput);
        if n.label.is_empty() && n.value.is_empty() && !text_field {
            continue;
        }
        let Some(rect) = visible(&n.id, n.rect) else {
            continue;
        };
        // A label's text is its value; a button's or a field's caption its label.
        let (name, value) = if n.label.is_empty() && !text_field {
            (n.value, String::new())
        } else {
            (n.label, n.value)
        };
        let mut s = format!("{{\"role\":\"{:?}\",\"name\":{}", n.role, quote(&name));
        if !value.is_empty() {
            let _ = write!(s, ",\"value\":{}", quote(&value));
        }
        if let Some(on) = n.on {
            let _ = write!(s, ",\"on\":{on}");
        }
        if n.disabled {
            s.push_str(",\"disabled\":true");
        }
        if focus == Some(n.id) {
            s.push_str(",\"focused\":true");
        }
        let _ = write!(s, ",\"rect\":{}}}", rect_json(rect));
        items.push(s);
    }
    // Reading order (rows, then left to right): stable output, and what a person scans.
    items.sort_by_key(|s| reading_key(s));
    let content: Vec<Content> = ctx.data(|d| d.get_temp(content_id())).unwrap_or_default();
    let mut out = format!(
        "\"window\":{{\"size\":[{:.1},{:.1}],\"focused\":{focused_window}}},\"widgets\":[",
        size.x, size.y
    );
    out.push_str(&items.join(","));
    out.push_str("],\"content\":[");
    for (i, c) in content.iter().filter(|c| c.rect.is_positive()).enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"kind\":\"{}\",\"name\":{},\"rect\":{}}}",
            c.kind,
            quote(&c.name),
            rect_json(c.rect)
        );
    }
    out.push(']');
    out
}

fn rect_json(r: Rect) -> String {
    format!(
        "[{:.1},{:.1},{:.1},{:.1}]",
        r.min.x,
        r.min.y,
        r.width(),
        r.height()
    )
}

/// (row band, x) from an item's `"rect":[x,y,..]`, so the sort needs no second structure.
fn reading_key(item: &str) -> (i64, i64) {
    let nums: Vec<f64> = item
        .rsplit_once("\"rect\":[")
        .map(|(_, r)| {
            r.trim_end_matches([']', '}'])
                .split(',')
                .filter_map(|v| v.parse().ok())
                .collect()
        })
        .unwrap_or_default();
    let x = nums.first().copied().unwrap_or(0.0);
    let y = nums.get(1).copied().unwrap_or(0.0);
    ((y / 6.0).floor() as i64, x as i64)
}

/// A JSON string literal.
fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_escapes_what_json_needs() {
        assert_eq!(quote("a\"b\\c\nd\u{1}é"), "\"a\\\"b\\\\c\\nd\\u0001é\"");
    }

    fn raw(t: f64, events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput {
            time: Some(t),
            events,
            ..Default::default()
        }
    }

    fn gone(r: &egui::RawInput) -> bool {
        r.events
            .iter()
            .any(|e| matches!(e, egui::Event::PointerGone))
    }

    #[test]
    fn pointer_gone_waits_for_the_button_and_the_wheel() {
        let mut m = UiMap::to_file(&egui::Context::default(), PathBuf::from("unused"));
        let press = |pressed| egui::Event::PointerButton {
            pos: egui::pos2(1.0, 1.0),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        // A click: press, release and the leave in one frame, the leave stays.
        let mut r = raw(
            0.0,
            vec![press(true), press(false), egui::Event::PointerGone],
        );
        m.filter_input(&mut r);
        assert!(gone(&r));
        // A drag: no leave while the button is down, the held one after the release.
        let mut r = raw(1.0, vec![press(true), egui::Event::PointerGone]);
        m.filter_input(&mut r);
        assert!(!gone(&r));
        let mut r = raw(1.1, vec![press(false)]);
        m.filter_input(&mut r);
        assert!(gone(&r));
        // A wheel notch: the leave comes half a second later.
        let wheel = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, -1.0),
            phase: egui::TouchPhase::Move,
            modifiers: egui::Modifiers::NONE,
            source: egui::MouseWheelSource::Wheel,
        };
        let mut r = raw(2.0, vec![wheel, egui::Event::PointerGone]);
        m.filter_input(&mut r);
        assert!(!gone(&r));
        let mut r = raw(2.2, vec![]);
        m.filter_input(&mut r);
        assert!(!gone(&r));
        let mut r = raw(2.6, vec![]);
        m.filter_input(&mut r);
        assert!(gone(&r));
    }

    #[test]
    fn reading_key_reads_the_rect() {
        assert_eq!(
            reading_key("{\"name\":\"x\",\"rect\":[12.5,40.0,3.0,4.0]}"),
            (6, 12)
        );
    }
}
