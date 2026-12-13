//! The surface of the activity panel (`activity_panel.rs`): real widgets for the cards, so each
//! takes the keyboard and has a name, and under them only the lines that join them, drawn here.
//! Where everything goes is [`agent_core::panel_layout`]'s.
//!
//! A message between two agents runs along their line as a short train of dots ([`Pulse`]), drawn
//! on the frame clock only while one is on its way. With the desktop's animations off nothing
//! moves: the line is lit for a moment, with an arrowhead at the end the message went to.

use std::time::{Duration, Instant};

use agent_core::panel_layout::{along, Layout, Metrics, Point, Tree};
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::subclass::prelude::*;

/// The narrowest an agent's card gets while there is room, and the widest, in characters of the
/// panel's own font, so both follow the text scale.
const CARD_CHARS: (i32, i32) = (32, 44);
const GAP: f64 = 10.0;
const LEVEL: f64 = 24.0;
const LANE: f64 = 18.0;
const INDENT: f64 = 18.0;
const CORNER: f64 = 7.0;

/// How long one dot takes from end to end, and how long after it the next one leaves.
const TRAVEL: Duration = Duration::from_millis(700);
const BEHIND: Duration = Duration::from_millis(90);
const DOTS: u32 = 3;
/// How long a line stays lit when nothing may move.
const STILL: Duration = Duration::from_millis(1200);
/// Messages the same way along the same line this close together are one pulse.
const TOGETHER: Duration = Duration::from_millis(300);
/// A message seen this shortly before the panel shows is shown then: the panel may be opening for
/// the very agent it is about.
const OPENING: Duration = Duration::from_millis(500);
/// The most pulses at once; past it a message is not shown.
const PULSES_MAX: usize = 48;

/// Which way a message went along a card's line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Way {
    /// To the card, from the one that started it.
    Down,
    /// From the card, back to the one that started it.
    Up,
}

/// A message on its way along `card`'s line.
pub struct Pulse {
    card: gtk4::Widget,
    way: Way,
    since: Instant,
}

impl Pulse {
    fn over(&self, moving: bool) -> bool {
        let lasts = if moving {
            TRAVEL + BEHIND * (DOTS - 1)
        } else {
            STILL
        };
        self.since.elapsed() >= lasts
    }
}

mod imp {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    pub struct CardCanvas {
        pub root: RefCell<Option<gtk4::Widget>>,
        pub cards: RefCell<Vec<gtk4::Widget>>,
        /// Who started whom among the cards.
        pub tree: RefCell<Tree>,
        /// As last allocated: what the lines are drawn from.
        pub layout: RefCell<Option<Layout>>,
        pub pulses: RefCell<Vec<Pulse>>,
        /// Asked for while nothing showed: shown if that changes at once, else dropped.
        pub early: RefCell<Vec<Pulse>>,
        /// Runs only while a pulse moves.
        pub tick: RefCell<Option<gtk4::TickCallbackId>>,
        /// The height the canvas asks for when it has room, if more than its cards need: the
        /// panel's chosen height. Only ever the natural height, so it is never a minimum size.
        pub natural_floor: std::cell::Cell<i32>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for CardCanvas {
        const NAME: &'static str = "AtCardCanvas";
        type Type = super::CardCanvas;
        type ParentType = gtk4::Widget;

        fn class_init(klass: &mut Self::Class) {
            klass.set_accessible_role(gtk4::AccessibleRole::Group);
        }
    }

    impl ObjectImpl for CardCanvas {
        fn dispose(&self) {
            for child in self.root.take().into_iter().chain(self.cards.take()) {
                child.unparent();
            }
        }
    }

    impl CardCanvas {
        /// The narrowest any card can be drawn.
        fn narrowest(&self) -> i32 {
            let width = |w: &gtk4::Widget| w.measure(gtk4::Orientation::Horizontal, -1).0;
            let cards = self.cards.borrow();
            let root = self.root.borrow();
            root.iter()
                .chain(cards.iter())
                .map(width)
                .max()
                .unwrap_or(0)
        }

        fn metrics(&self) -> Metrics {
            let height = |w: &gtk4::Widget| w.measure(gtk4::Orientation::Vertical, -1).1;
            let fonts = self.obj().pango_context().metrics(None, None);
            let chars = |n: i32| {
                f64::from(fonts.approximate_char_width() * n) / f64::from(gtk4::pango::SCALE)
            };
            let card_least = f64::from(self.narrowest());
            let card_min = chars(CARD_CHARS.0).max(card_least);
            Metrics {
                root_height: f64::from(self.root.borrow().as_ref().map_or(0, height)),
                card_height: f64::from(self.cards.borrow().iter().map(height).max().unwrap_or(0)),
                card_least,
                card_min,
                card_max: chars(CARD_CHARS.1).max(card_min),
                gap: GAP,
                level: LEVEL,
                lane: LANE,
                indent: INDENT,
            }
        }

        fn lay_out(&self, width: i32) -> Layout {
            let tree = self.tree.borrow();
            agent_core::panel_layout::layout(f64::from(width), &tree, &self.metrics())
        }

        /// Draws what the pulses on their way show now.
        fn draw_pulses(&self, cr: &gtk4::cairo::Context, layout: &Layout) {
            let pulses = self.pulses.borrow();
            let moving = crate::brand::animations_enabled();
            let cards = self.cards.borrow();
            let crate::palette::Rgb(r, g, b) = crate::palette::current().accent;
            cr.set_source_rgb(r, g, b);
            for pulse in pulses.iter().filter(|p| !p.over(moving)) {
                let at = cards.iter().position(|c| *c == pulse.card);
                let Some(line) = at.and_then(|at| layout.lines.get(at)) else {
                    continue;
                };
                if moving {
                    dots(cr, line, pulse);
                } else {
                    lit(cr, line, pulse.way);
                }
            }
        }
    }

    impl WidgetImpl for CardCanvas {
        fn request_mode(&self) -> gtk4::SizeRequestMode {
            gtk4::SizeRequestMode::HeightForWidth
        }

        fn measure(&self, orientation: gtk4::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
            // The lane, and an outline's indents at their least.
            let narrowest = self.narrowest() + (LANE + INDENT).ceil() as i32;
            if orientation == gtk4::Orientation::Horizontal {
                let natural = self.metrics().card_max.ceil() as i32;
                return (narrowest, natural.max(narrowest), -1, -1);
            }
            let width = if for_size < 0 { narrowest } else { for_size };
            let height = self.lay_out(width).height.ceil() as i32;
            (height, height.max(self.natural_floor.get()), -1, -1)
        }

        fn size_allocate(&self, width: i32, _height: i32, _baseline: i32) {
            let layout = self.lay_out(width);
            let place = |child: &gtk4::Widget, r: &agent_core::panel_layout::Rect| {
                let (x, right) = (r.x.ceil() as i32, r.right().floor() as i32);
                let at = gtk4::Allocation::new(x, r.y as i32, (right - x).max(1), r.h as i32);
                child.size_allocate(&at, -1);
            };
            if let Some(root) = self.root.borrow().as_ref() {
                place(root, &layout.root);
            }
            for (card, rect) in self.cards.borrow().iter().zip(&layout.cards) {
                place(card, rect);
            }
            self.layout.replace(Some(layout));
        }

        fn snapshot(&self, snapshot: &gtk4::Snapshot) {
            let obj = self.obj();
            if let Some(layout) = self.layout.borrow().as_ref() {
                let bounds =
                    gtk4::graphene::Rect::new(0.0, 0.0, obj.width() as f32, obj.height() as f32);
                let cr = snapshot.append_cairo(&bounds);
                // The style sheet's colour, so the lines follow every theme and high contrast.
                let colour = obj.color();
                cr.set_source_rgba(
                    f64::from(colour.red()),
                    f64::from(colour.green()),
                    f64::from(colour.blue()),
                    f64::from(colour.alpha()),
                );
                cr.set_line_width(1.5);
                // One path: where lines share a stretch a translucent colour stays even.
                for line in &layout.lines {
                    trace(&cr, line);
                }
                if let Err(e) = cr.stroke() {
                    tracing::debug!("The activity panel's lines were not drawn: {e}");
                }
                self.draw_pulses(&cr, layout);
            }
            self.parent_snapshot(snapshot);
        }

        fn map(&self) {
            self.parent_map();
            for pulse in self.early.take() {
                if pulse.since.elapsed() < OPENING {
                    self.obj().pulse(&pulse.card, pulse.way);
                }
            }
        }

        /// Closed, or its page left: what was on its way is over.
        fn unmap(&self) {
            self.parent_unmap();
            self.pulses.borrow_mut().clear();
            if let Some(tick) = self.tick.take() {
                tick.remove();
            }
        }
    }
}

/// Adds `points` to the path, its corners rounded.
fn trace(cr: &gtk4::cairo::Context, points: &[Point]) {
    let toward = |from: Point, to: Point, by: f64| {
        let length = (to.x - from.x).abs() + (to.y - from.y).abs();
        let part = if length > 0.0 { by / length } else { 0.0 };
        Point {
            x: from.x + (to.x - from.x) * part,
            y: from.y + (to.y - from.y) * part,
        }
    };
    let length = |a: Point, b: Point| (b.x - a.x).abs() + (b.y - a.y).abs();
    let (Some(first), Some(last)) = (points.first(), points.last()) else {
        return;
    };
    cr.move_to(first.x, first.y);
    for corner in points.windows(3) {
        let (a, b, c) = (corner[0], corner[1], corner[2]);
        let radius = CORNER.min(length(a, b) / 2.0).min(length(b, c) / 2.0);
        let (enter, leave) = (toward(b, a, radius), toward(b, c, radius));
        cr.line_to(enter.x, enter.y);
        cr.curve_to(b.x, b.y, b.x, b.y, leave.x, leave.y);
    }
    cr.line_to(last.x, last.y);
}

/// The train of dots of a moving pulse.
fn dots(cr: &gtk4::cairo::Context, line: &[Point], pulse: &Pulse) {
    for dot in 0..DOTS {
        let Some(gone) = pulse.since.elapsed().checked_sub(BEHIND * dot) else {
            continue;
        };
        let part = gone.as_secs_f64() / TRAVEL.as_secs_f64();
        if part > 1.0 {
            continue;
        }
        let part = match pulse.way {
            Way::Down => part,
            Way::Up => 1.0 - part,
        };
        if let Some((at, _)) = along(line, part) {
            cr.new_sub_path();
            cr.arc(
                at.x,
                at.y,
                3.2 - 0.6 * f64::from(dot),
                0.0,
                std::f64::consts::TAU,
            );
        }
    }
    if let Err(e) = cr.fill() {
        tracing::debug!("a pulse was not drawn: {e}");
    }
}

/// The whole line lit, with an arrowhead at the end the message went to.
fn lit(cr: &gtk4::cairo::Context, line: &[Point], way: Way) {
    cr.set_line_width(2.5);
    trace(cr, line);
    let drawn = cr.stroke();
    let (end, turn) = match way {
        Way::Down => (1.0, 1.0),
        Way::Up => (0.0, -1.0),
    };
    if let Some((tip, run)) = along(line, end) {
        let (x, y) = (run.x * turn, run.y * turn);
        let (back, half) = (8.0, 5.0);
        cr.move_to(tip.x, tip.y);
        cr.line_to(tip.x - x * back - y * half, tip.y - y * back + x * half);
        cr.line_to(tip.x - x * back + y * half, tip.y - y * back - x * half);
        cr.close_path();
    }
    if let Err(e) = drawn.and_then(|()| cr.fill()) {
        tracing::debug!("a lit line was not drawn: {e}");
    }
}

glib::wrapper! {
    pub struct CardCanvas(ObjectSubclass<imp::CardCanvas>) @extends gtk4::Widget,
        @implements gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget;
}

impl CardCanvas {
    /// A canvas with `root` as the card every line starts from.
    pub fn new(root: &impl IsA<gtk4::Widget>) -> Self {
        let this: Self = glib::Object::new();
        this.add_css_class("card-canvas");
        root.as_ref().set_parent(&this);
        this.imp().root.replace(Some(root.as_ref().clone()));
        this
    }

    /// Shows exactly `cards`, in this order, joined as `tree` says. One already shown stays the
    /// widget it is, so it keeps the keyboard focus.
    pub fn set_cards(&self, cards: Vec<gtk4::Widget>, tree: Tree) {
        self.imp().tree.replace(tree);
        let old = self.imp().cards.replace(cards.clone());
        for gone in old.iter().filter(|c| !cards.contains(c)) {
            gone.unparent();
        }
        let mut before = self.imp().root.borrow().clone();
        for card in &cards {
            card.insert_after(self, before.as_ref());
            before = Some(card.clone());
        }
        self.queue_resize();
    }

    /// Asks for `floor` pixels of height when there is room for it, without needing them: the
    /// panel's chosen height must never keep a window from getting smaller.
    pub fn set_natural_floor(&self, floor: i32) {
        if self.imp().natural_floor.replace(floor) != floor {
            self.queue_resize();
        }
    }

    /// Shows a message going along `card`'s line. Nothing while the panel is closed or its page
    /// is not the one shown: it is never shown late.
    pub fn pulse(&self, card: &gtk4::Widget, way: Way) {
        let imp = self.imp();
        let shows = self.is_mapped();
        {
            let held = if shows { &imp.pulses } else { &imp.early };
            let mut pulses = held.borrow_mut();
            if !shows {
                pulses.retain(|p| p.since.elapsed() < OPENING);
            }
            let same = |p: &Pulse| p.card == *card && p.way == way && p.since.elapsed() < TOGETHER;
            if pulses.len() >= PULSES_MAX || pulses.iter().any(same) {
                return;
            }
            pulses.push(Pulse {
                card: card.clone(),
                way,
                since: Instant::now(),
            });
        }
        if !shows {
            return;
        }
        self.queue_draw();
        if !crate::brand::animations_enabled() {
            self.settle_later();
        } else if imp.tick.borrow().is_none() {
            let tick = self.add_tick_callback(|this, _| {
                let left = this.settle_pulses();
                let moving = crate::brand::animations_enabled();
                if left && moving {
                    return glib::ControlFlow::Continue;
                }
                this.imp().tick.replace(None);
                if left {
                    // Animations were turned off while it moved: it is lit instead.
                    this.settle_later();
                }
                glib::ControlFlow::Break
            });
            imp.tick.replace(Some(tick));
        }
    }

    /// A line that is lit is drawn once so, and once more without it.
    fn settle_later(&self) {
        let weak = self.downgrade();
        glib::timeout_add_local_once(STILL, move || {
            if let Some(this) = weak.upgrade() {
                this.settle_pulses();
            }
        });
    }

    /// Drops the pulses that are over and draws again. False once none is left.
    fn settle_pulses(&self) -> bool {
        let moving = crate::brand::animations_enabled();
        let mut pulses = self.imp().pulses.borrow_mut();
        pulses.retain(|p| !p.over(moving));
        self.queue_draw();
        !pulses.is_empty()
    }

    /// The pulses shown now, and whether the frame clock runs for them (tests).
    #[cfg(test)]
    pub fn pulses(&self) -> (Vec<(gtk4::Widget, Way)>, bool) {
        let pulses = self.imp().pulses.borrow();
        let shown = pulses.iter().map(|p| (p.card.clone(), p.way)).collect();
        (shown, self.imp().tick.borrow().is_some())
    }

    /// Where the cards and lines last went (tests).
    #[cfg(test)]
    pub fn layout(&self) -> Option<Layout> {
        self.imp().layout.borrow().clone()
    }
}
