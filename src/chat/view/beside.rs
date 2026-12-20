//! A container for two children that sit side by side when there is room and one above the
//! other when there is not, deciding by the width it is given. A question card uses it to put an
//! option's preview beside the options on a wide transcript and below them on a narrow one.
//!
//! It is a widget of its own, and not a box whose orientation is changed from outside, because
//! only the allocation knows the width: nothing else in the tree is told when a row is given
//! more or less room, and switching on a timer or an idle callback would show one frame laid out
//! for the wrong width.

use gtk4::glib;
use gtk4::prelude::*;
use gtk4::subclass::prelude::*;

/// Space between the two children, side by side or stacked.
const GAP: i32 = 12;
/// The narrowest the main child gets beside the other: the options still read as a list.
const MAIN_LEAST: i32 = 320;

/// Whether the side child fits beside the main one at `width`.
fn is_beside(width: i32, main_min: i32, side_min: i32) -> bool {
    width >= main_min.max(MAIN_LEAST) + GAP + side_min
}

/// The side child's width beside the main one: its natural width, no more than two fifths of
/// the row and never under its minimum or leaving the main child less than it needs. Only for a
/// `width` where [`is_beside`] holds.
fn side_width(width: i32, main_min: i32, side_min: i32, side_natural: i32) -> i32 {
    let cap = ((width - GAP) * 2 / 5).max(side_min);
    let room = (width - GAP - main_min.max(MAIN_LEAST)).max(side_min);
    side_natural.clamp(side_min, cap).min(room)
}

mod imp {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    pub struct BesideBox {
        pub main: RefCell<Option<gtk4::Widget>>,
        pub side: RefCell<Option<gtk4::Widget>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for BesideBox {
        const NAME: &'static str = "AtBesideBox";
        type Type = super::BesideBox;
        type ParentType = gtk4::Widget;

        fn class_init(klass: &mut Self::Class) {
            klass.set_accessible_role(gtk4::AccessibleRole::Group);
            klass.set_css_name("beside-box");
        }
    }

    impl ObjectImpl for BesideBox {
        fn dispose(&self) {
            for child in self.main.take().into_iter().chain(self.side.take()) {
                child.unparent();
            }
        }
    }

    /// How a child measures: (minimum, natural) along `orientation` for `for_size`.
    fn size(w: &gtk4::Widget, orientation: gtk4::Orientation, for_size: i32) -> (i32, i32) {
        let (min, nat, _, _) = w.measure(orientation, for_size);
        (min, nat)
    }

    /// The two children as they are laid out in `width`: the main child's width, the side
    /// child's width and whether the side one is beside it.
    struct Plan {
        beside: bool,
        main_w: i32,
        side_w: i32,
    }

    impl BesideBox {
        fn children(&self) -> Option<(gtk4::Widget, Option<gtk4::Widget>)> {
            let main = self.main.borrow().clone()?;
            let side = self.side.borrow().clone().filter(|s| s.should_layout());
            Some((main, side))
        }

        fn plan(&self, width: i32, main: &gtk4::Widget, side: &Option<gtk4::Widget>) -> Plan {
            let h = gtk4::Orientation::Horizontal;
            let Some(side) = side else {
                return Plan {
                    beside: false,
                    main_w: width,
                    side_w: 0,
                };
            };
            let (main_min, _) = size(main, h, -1);
            let (side_min, side_nat) = size(side, h, -1);
            if !is_beside(width, main_min, side_min) {
                return Plan {
                    beside: false,
                    main_w: width,
                    side_w: width,
                };
            }
            let side_w = side_width(width, main_min, side_min, side_nat);
            Plan {
                beside: true,
                main_w: width - GAP - side_w,
                side_w,
            }
        }
    }

    impl WidgetImpl for BesideBox {
        fn request_mode(&self) -> gtk4::SizeRequestMode {
            gtk4::SizeRequestMode::HeightForWidth
        }

        fn measure(&self, orientation: gtk4::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
            let Some((main, side)) = self.children() else {
                return (0, 0, -1, -1);
            };
            let h = gtk4::Orientation::Horizontal;
            if orientation == h {
                let (main_min, main_nat) = size(&main, h, -1);
                return match &side {
                    // Stacked is always possible, so the minimum is the wider of the two.
                    Some(side) => {
                        let (side_min, side_nat) = size(side, h, -1);
                        (main_min.max(side_min), main_nat + GAP + side_nat, -1, -1)
                    }
                    None => (main_min, main_nat, -1, -1),
                };
            }
            let width = if for_size < 0 {
                // No width to measure for: the narrowest, stacked.
                let (main_min, _) = size(&main, h, -1);
                side.as_ref()
                    .map_or(main_min, |s| main_min.max(size(s, h, -1).0))
            } else {
                for_size
            };
            let plan = self.plan(width, &main, &side);
            let v = gtk4::Orientation::Vertical;
            let main_h = size(&main, v, plan.main_w).1;
            let height = match &side {
                None => main_h,
                Some(side) => {
                    let side_h = size(side, v, plan.side_w).1;
                    if plan.beside {
                        main_h.max(side_h)
                    } else {
                        main_h + GAP + side_h
                    }
                }
            };
            (height, height, -1, -1)
        }

        fn size_allocate(&self, width: i32, height: i32, _baseline: i32) {
            let Some((main, side)) = self.children() else {
                return;
            };
            let plan = self.plan(width, &main, &side);
            let v = gtk4::Orientation::Vertical;
            let place = |w: &gtk4::Widget, x: i32, y: i32, w_px: i32, h_px: i32| {
                w.size_allocate(&gtk4::Allocation::new(x, y, w_px.max(1), h_px.max(1)), -1);
            };
            match &side {
                None => place(&main, 0, 0, width, height),
                Some(side) if plan.beside => {
                    // Each at its own height: a tall preview never stretches the options.
                    let main_h = size(&main, v, plan.main_w).1.min(height);
                    place(&main, 0, 0, plan.main_w, main_h);
                    let side_h = size(side, v, plan.side_w).1.min(height);
                    place(side, plan.main_w + GAP, 0, plan.side_w, side_h);
                }
                Some(side) => {
                    let main_h = size(&main, v, width).1;
                    place(&main, 0, 0, width, main_h);
                    let side_h = size(side, v, width).1;
                    place(side, 0, main_h + GAP, width, side_h);
                }
            }
        }
    }
}

glib::wrapper! {
    pub struct BesideBox(ObjectSubclass<imp::BesideBox>) @extends gtk4::Widget,
        @implements gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget;
}

impl BesideBox {
    /// `main` always shows; `side` goes beside it or below it, and takes no room while hidden.
    pub fn new(main: &impl IsA<gtk4::Widget>, side: &impl IsA<gtk4::Widget>) -> Self {
        let this: Self = glib::Object::new();
        main.as_ref().set_parent(&this);
        side.as_ref().set_parent(&this);
        this.imp().main.replace(Some(main.as_ref().clone()));
        this.imp().side.replace(Some(side.as_ref().clone()));
        this
    }

    /// Whether the side child is beside the main one in the current allocation (tests).
    #[cfg(test)]
    pub fn is_beside_now(&self) -> bool {
        let (main, side) = match (
            self.imp().main.borrow().clone(),
            self.imp().side.borrow().clone(),
        ) {
            (Some(m), Some(s)) => (m, s),
            _ => return false,
        };
        match (main.compute_bounds(self), side.compute_bounds(self)) {
            (Some(m), Some(s)) => s.x() >= m.x() + m.width() - 0.5,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_side_goes_beside_only_when_both_have_room() {
        // A side of at least 240 beside a main child that keeps at least 320, with the gap.
        assert!(!is_beside(571, 100, 240));
        assert!(is_beside(572, 100, 240));
        // A main child that needs more than the least keeps what it needs.
        assert!(!is_beside(651, 400, 240));
        assert!(is_beside(652, 400, 240));
    }

    #[test]
    fn the_side_takes_what_it_asks_for_within_two_fifths_and_never_starves_the_main() {
        let (w, main_min, side_min) = (1000, 100, 240);
        // Short text asks little: it keeps the minimum.
        assert_eq!(side_width(w, main_min, side_min, 100), 240);
        // A long line asks a lot: two fifths of the row, less the gap.
        assert_eq!(side_width(w, main_min, side_min, 900), (w - GAP) * 2 / 5);
        // The main child is never left under what it needs.
        let tight = 700;
        let side = side_width(tight, 400, side_min, 900);
        assert!(
            tight - GAP - side >= 400,
            "main left {}",
            tight - GAP - side
        );
        assert!(side >= side_min);
    }

    #[test]
    fn any_width_that_goes_beside_leaves_both_at_least_their_minimum() {
        for (main_min, side_min, side_nat) in [(100, 240, 300), (350, 200, 900), (500, 240, 240)] {
            for width in 300..1600 {
                if !is_beside(width, main_min, side_min) {
                    continue;
                }
                let side = side_width(width, main_min, side_min, side_nat);
                assert!(side >= side_min, "{width}: side {side}");
                assert!(
                    width - GAP - side >= main_min.max(MAIN_LEAST),
                    "{width}: main {}",
                    width - GAP - side
                );
            }
        }
    }
}
