//! Accessibility (AccessKit) for the custom-painted views.
//!
//! The tree and the text view paint their rows themselves, so egui knows nothing about them:
//! without the nodes made here a screen reader sees an empty rectangle. Only the rows on screen
//! get nodes (the views are virtualized), as in code editors. Nothing here runs unless an
//! assistive technology has asked for the accessibility tree.

use eframe::egui::{
    Context, EventFilter, Id, Rect, Response, Sense, Ui, UiBuilder,
    accesskit::{self, Role},
};

pub(crate) fn rect(r: Rect) -> accesskit::Rect {
    accesskit::Rect {
        x0: r.min.x.into(),
        y0: r.min.y.into(),
        x1: r.max.x.into(),
        y1: r.max.y.into(),
    }
}

/// Keyboard focus for a view that handles its keys itself: it takes the focus whenever nothing
/// else has it (so a screen reader follows it), and arrows stay with it instead of moving egui's
/// focus to the next widget.
pub(crate) fn hold_focus(ui: &Ui, id: Id, keyboard: bool) {
    if keyboard && ui.memory(|m| m.focused().is_none()) {
        ui.memory_mut(|m| m.request_focus(id));
    }
    ui.memory_mut(|m| {
        m.set_focus_lock_filter(
            id,
            EventFilter {
                horizontal_arrows: true,
                vertical_arrows: true,
                tab: false,
                escape: false,
            },
        );
    });
}

/// Makes `resp` a node with `role` and `label`. `false`: no assistive technology is listening
/// (skip the rest of the work).
pub(crate) fn node(ctx: &Context, resp: &Response, role: Role, label: &str) -> bool {
    ctx.accesskit_node_builder(resp.id, |n| {
        n.set_role(role);
        n.set_label(label);
        n.set_bounds(rect(resp.rect));
        n.add_action(accesskit::Action::Focus);
    })
    .is_some()
}

/// A child `Ui` whose widgets become children of `parent`'s node (the child itself is a
/// transparent container).
pub(crate) fn children(ui: &mut Ui, parent: &Response) -> Ui {
    ui.new_child(
        UiBuilder::new()
            .max_rect(parent.rect)
            .accessibility_parent(parent.id),
    )
}

/// A node for a painted item: registered as a hover-only widget (it never takes clicks from
/// the view under it), then described by `f`.
pub(crate) fn item(ui: &Ui, id: Id, r: Rect, f: impl FnOnce(&mut accesskit::Node)) {
    ui.interact(r, id, Sense::hover());
    ui.ctx().accesskit_node_builder(id, |n| {
        n.set_bounds(rect(r));
        f(n);
    });
}

/// Marks the node of `id` as the active item of `container` (the one a screen reader announces
/// while the container has the focus).
pub(crate) fn set_active(ctx: &Context, container: Id, id: Option<Id>) {
    ctx.accesskit_node_builder(container, |n| match id {
        Some(id) => n.set_active_descendant(id.accesskit_id()),
        None => n.clear_active_descendant(),
    });
}

/// Gives a widget an explicit accessible name (an icon button, a text field with only a hint).
pub(crate) fn name(resp: &Response, label: &str) {
    resp.ctx
        .accesskit_node_builder(resp.id, |n| n.set_label(label));
}

/// A polite live region holding the current status message: screen readers read it when it
/// changes ("Copied to clipboard", "Reloaded"), without moving the focus.
pub(crate) fn announce(ctx: &Context, msg: &str) {
    ctx.accesskit_node_builder(Id::unique("jv-a11y-status"), |n| {
        n.set_role(Role::Status);
        n.set_live(accesskit::Live::Polite);
        n.set_label(msg);
    });
}
