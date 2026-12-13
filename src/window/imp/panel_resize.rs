//! Sizing a side panel (the Threads sidebar, a page's Changes panel) by dragging its inner edge,
//! and keeping it hidden through a resize once the user hid it.
//!
//! Both panels are `adw::OverlaySplitView` sidebars, which have no handle of their own. A drag
//! gesture on the split view, in the capture phase, claims a press only in a thin band at the
//! panel's inner edge (everything else goes on to the widget under the pointer).
//!
//! A panel keeps one width whatever the window's: the one it was dragged to, or its default
//! (only a view narrower than that squeezes it, down to its minimum). A width that followed the
//! window re-wrapped every row in the panel at each resize (every thread in the sidebar, the whole
//! Changes panel), which made a maximize or restore stall; now a resize changes only the page.

use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;
use gtk4::gdk;

/// How far the grab band reaches into the side the panel's edge faces from, and past it. The
/// band leans to the end side, away from where a scroll bar sits in the widget before the edge.
const BAND_BEFORE: f64 = 2.0;
const BAND_AFTER: f64 = 6.0;

/// A panel's width: the narrowest it gets, its default, the widest a drag makes it, and the
/// width the user dragged it to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct PanelWidth {
    pub(super) min: f64,
    pub(super) default: f64,
    pub(super) cap: f64,
    pub(super) dragged: Option<f64>,
}

impl PanelWidth {
    pub(super) const fn new(min: f64, default: f64, cap: f64) -> Self {
        Self {
            min,
            default,
            cap,
            dragged: None,
        }
    }

    /// With a stored dragged width, held to the panel's range (a hand-edited value included).
    pub(super) fn with_dragged(self, width: Option<u32>) -> Self {
        Self {
            dragged: width.map(|w| f64::from(w).clamp(self.min, self.cap)),
            ..self
        }
    }

    /// The width the panel keeps: dragged, or its default.
    pub(super) fn wanted(&self) -> f64 {
        self.dragged.unwrap_or(self.default)
    }

    /// The panel's width in a view `total` pixels wide, as libadwaita lays it out: its own,
    /// unless the view is narrower, never below its minimum.
    pub(super) fn width_in(&self, total: f64) -> f64 {
        total.min(self.wanted()).max(self.min)
    }

    /// The whole view's share with its own width as the top: libadwaita gives the sidebar
    /// `clamp(total × fraction, min, max)`, which is [`Self::width_in`] with a fraction of 1.
    pub(super) fn apply(&self, split: &adw::OverlaySplitView) {
        split.set_min_sidebar_width(self.min);
        split.set_max_sidebar_width(self.wanted().max(self.min));
        split.set_sidebar_width_fraction(1.0);
    }

    /// A drag's wanted width held to the panel's range, leaving `page_min` pixels of a view
    /// `total` wide for the page (never below the range's bottom).
    pub(super) fn clamp_drag(&self, wanted: f64, total: f64, page_min: f64) -> f64 {
        let top = self.cap.min(total - page_min).max(self.min);
        wanted.clamp(self.min, top).round()
    }
}

/// What the panel shows when its split view stops laying it over the page: what it showed
/// there last (`docked`), or the overlay the user opened since (`shown_now`).
pub(super) fn shown_on_uncollapse(docked: bool, shown_now: bool) -> bool {
    docked || shown_now
}

/// Keeps `split`'s panel as the user left it through a resize. By itself libadwaita hides the
/// sidebar when the view collapses and shows it again when it uncollapses, so a panel the user
/// hid came back after a narrow spell. Pinned, it changes only here: hidden on collapse (an
/// overlay never opens by itself), and on uncollapse shown only if it was shown beside the page
/// before ([`shown_on_uncollapse`]). `shown` is whether it starts shown beside the page.
pub(super) fn keep_shown_through_collapse(split: &adw::OverlaySplitView, shown: bool) {
    split.set_pin_sidebar(true);
    let docked = Rc::new(Cell::new(shown));
    split.connect_show_sidebar_notify({
        let docked = docked.clone();
        move |split| {
            if !split.is_collapsed() {
                docked.set(split.shows_sidebar());
            }
        }
    });
    split.connect_collapsed_notify(move |split| {
        let show = if split.is_collapsed() {
            false
        } else {
            shown_on_uncollapse(docked.get(), split.shows_sidebar())
        };
        if split.shows_sidebar() != show {
            split.set_show_sidebar(show);
        }
    });
}

/// Whether `x` is in the grab band of an edge at `edge`, the band leaning to the end side
/// (`end_is_right`: left to right text).
pub(super) fn in_band(x: f64, edge: f64, end_is_right: bool) -> bool {
    if end_is_right {
        (edge - BAND_BEFORE..=edge + BAND_AFTER).contains(&x)
    } else {
        (edge - BAND_AFTER..=edge + BAND_BEFORE).contains(&x)
    }
}

/// The shown panel's inner edge in the split's coordinates, its width, and whether the panel is
/// on the split's left.
fn inner_edge(split: &adw::OverlaySplitView) -> Option<(f64, f64, bool)> {
    if !split.shows_sidebar() {
        return None;
    }
    let sidebar = split.sidebar()?;
    let bounds = sidebar.compute_bounds(split)?;
    let (x, width) = (f64::from(bounds.x()), f64::from(bounds.width()));
    if width <= 0.0 {
        return None;
    }
    let on_left = x + width / 2.0 < f64::from(split.width()) / 2.0;
    Some((if on_left { x + width } else { x }, width, on_left))
}

/// Where a press at `x` would start a drag: the panel's width and side, or `None`.
fn grab_at(split: &adw::OverlaySplitView, x: f64) -> Option<(f64, bool)> {
    let (edge, width, on_left) = inner_edge(split)?;
    let end_is_right = split.direction() != gtk4::TextDirection::Rtl;
    in_band(x, edge, end_is_right).then_some((width, on_left))
}

/// Lets the user size `split`'s panel by dragging its inner edge. `width` gives the panel's
/// current range (read at each drag, so a change elsewhere is seen), `page_min` is what a drag
/// leaves for the page, and `done` gets the final width when the drag ends.
pub(super) fn make_resizable(
    split: &adw::OverlaySplitView,
    width: impl Fn() -> PanelWidth + 'static,
    page_min: f64,
    done: impl Fn(u32) + 'static,
) {
    // The panel's width and side when the drag began, and the width last applied.
    let start: Rc<Cell<Option<(f64, bool)>>> = Rc::default();
    let last: Rc<Cell<Option<f64>>> = Rc::default();

    let drag = gtk4::GestureDrag::new();
    drag.set_button(gdk::BUTTON_PRIMARY);
    drag.set_propagation_phase(gtk4::PropagationPhase::Capture);
    drag.connect_drag_begin({
        let (start, last) = (start.clone(), last.clone());
        move |gesture, x, _| {
            last.set(None);
            let grab = gesture
                .widget()
                .and_downcast::<adw::OverlaySplitView>()
                .and_then(|split| grab_at(&split, x));
            start.set(grab);
            gesture.set_state(if grab.is_some() {
                gtk4::EventSequenceState::Claimed
            } else {
                gtk4::EventSequenceState::Denied
            });
        }
    });
    let width = Rc::new(width);
    drag.connect_drag_update({
        let (start, last, width) = (start.clone(), last.clone(), width.clone());
        move |gesture, dx, _| {
            let Some((from, on_left)) = start.get() else {
                return;
            };
            let Some(split) = gesture.widget().and_downcast::<adw::OverlaySplitView>() else {
                return;
            };
            let spec = width();
            let wanted = if on_left { from + dx } else { from - dx };
            let new = spec.clamp_drag(wanted, f64::from(split.width()), page_min);
            if last.get() != Some(new) {
                last.set(Some(new));
                PanelWidth {
                    dragged: Some(new),
                    ..spec
                }
                .apply(&split);
            }
        }
    });
    drag.connect_drag_end(move |_, _, _| {
        start.set(None);
        if let Some(new) = last.take() {
            done(new as u32);
        }
    });
    split.add_controller(drag);

    // The resize cursor over the band. A widget under it with a cursor of its own (a terminal's
    // text cursor) keeps that one; the drag works the same.
    let motion = gtk4::EventControllerMotion::new();
    motion.set_propagation_phase(gtk4::PropagationPhase::Capture);
    let over = Rc::new(Cell::new(false));
    motion.connect_motion({
        let over = over.clone();
        move |controller, x, _| {
            let Some(split) = controller.widget().and_downcast::<adw::OverlaySplitView>() else {
                return;
            };
            let now = grab_at(&split, x).is_some();
            if now != over.get() {
                over.set(now);
                split.set_cursor_from_name(now.then_some("col-resize"));
            }
        }
    });
    motion.connect_leave(move |controller| {
        if over.replace(false) {
            if let Some(widget) = controller.widget() {
                widget.set_cursor(None);
            }
        }
    });
    split.add_controller(motion);
}

#[cfg(test)]
mod tests {
    use super::*;

    const THREADS: PanelWidth = PanelWidth::new(240.0, 300.0, 480.0);

    #[test]
    fn a_panel_keeps_its_width_whatever_the_view() {
        for total in [800.0, 1200.0, 2560.0] {
            assert_eq!(THREADS.width_in(total), 300.0, "at {total}");
        }
        assert_eq!(
            THREADS.width_in(280.0),
            280.0,
            "a narrower view squeezes it"
        );
        assert_eq!(THREADS.width_in(100.0), 240.0, "never below its minimum");
        assert_eq!(THREADS.wanted(), 300.0);
    }

    #[test]
    fn dragged_is_held_to_its_range() {
        let wide = THREADS.with_dragged(Some(450));
        assert_eq!(wide.width_in(2000.0), 450.0);
        assert_eq!(wide.width_in(1000.0), 450.0);
        assert_eq!(wide.wanted(), 450.0);
        assert_eq!(THREADS.with_dragged(Some(5000)).dragged, Some(480.0));
        assert_eq!(THREADS.with_dragged(Some(10)).dragged, Some(240.0));
        assert_eq!(THREADS.with_dragged(None), THREADS);
    }

    #[test]
    fn a_drag_leaves_the_page_its_room() {
        assert_eq!(THREADS.clamp_drag(400.4, 2000.0, 360.0), 400.0);
        assert_eq!(THREADS.clamp_drag(900.0, 2000.0, 360.0), 480.0, "the cap");
        assert_eq!(
            THREADS.clamp_drag(900.0, 700.0, 360.0),
            340.0,
            "the page's room"
        );
        assert_eq!(
            THREADS.clamp_drag(900.0, 500.0, 360.0),
            240.0,
            "never below the bottom"
        );
        assert_eq!(THREADS.clamp_drag(0.0, 2000.0, 360.0), 240.0);
    }

    #[test]
    fn a_hidden_panel_stays_hidden_when_the_view_widens() {
        assert!(
            !shown_on_uncollapse(false, false),
            "hidden beside the page stays hidden"
        );
        assert!(
            shown_on_uncollapse(true, false),
            "shown beside the page comes back"
        );
        assert!(
            shown_on_uncollapse(false, true),
            "an overlay the user opened stays open"
        );
    }

    #[test]
    fn the_band_leans_to_the_end_side() {
        assert!(in_band(300.0, 300.0, true));
        assert!(in_band(298.0, 300.0, true));
        assert!(in_band(306.0, 300.0, true));
        assert!(!in_band(297.0, 300.0, true));
        assert!(!in_band(307.0, 300.0, true));
        assert!(in_band(294.0, 300.0, false));
        assert!(!in_band(293.0, 300.0, false));
        assert!(!in_band(303.0, 300.0, false));
    }
}
