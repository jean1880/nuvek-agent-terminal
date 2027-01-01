use std::cell::Cell;
use std::rc::Rc;

use gtk4::glib;
use gtk4::prelude::*;

const SLOP: f64 = 4.0;

/// Whether a scroller follows its end.
pub struct Follow {
    stick: Cell<bool>,
    own_move: Cell<bool>,
    queued: Cell<bool>,
    held: Cell<bool>,
}

impl Follow {
    /// Keeps `adj` where it is, or lets it follow its end again.
    pub fn hold(&self, adj: &gtk4::Adjustment, held: bool) {
        if self.held.replace(held) && !held {
            self.reach_end(adj);
        }
    }

    /// Moves `adj` to its end while it is followed.
    fn reach_end(&self, adj: &gtk4::Adjustment) {
        if self.stick.get() && !self.held.get() && !at_end(adj) {
            self.own_move.set(true);
            adj.set_value(adj.upper() - adj.page_size());
            self.own_move.set(false);
        }
    }
}

fn at_end(adj: &gtk4::Adjustment) -> bool {
    adj.value() + adj.page_size() >= adj.upper() - SLOP
}

/// Makes a scroller follow its end.
pub fn follow_end(scroller: &gtk4::ScrolledWindow) -> Rc<Follow> {
    let state = Rc::new(Follow {
        stick: Cell::new(true),
        own_move: Cell::new(false),
        queued: Cell::new(false),
        held: Cell::new(false),
    });
    let adj = scroller.vadjustment();
    let watch = Rc::clone(&state);
    adj.connect_value_changed(move |adj| {
        if watch.own_move.get() {
            return;
        }
        watch.stick.set(at_end(adj));
    });
    let follow = Rc::clone(&state);
    let on_size = move |adj: &gtk4::Adjustment| {
        if !state.stick.get() || state.queued.replace(true) {
            return;
        }
        let state = Rc::clone(&state);
        let adj = adj.downgrade();
        glib::idle_add_local_full(glib::Priority::HIGH_IDLE, move || {
            state.queued.set(false);
            if let Some(adj) = adj.upgrade() {
                state.reach_end(&adj);
            }
            glib::ControlFlow::Break
        });
    };
    adj.connect_upper_notify(on_size.clone());
    adj.connect_page_size_notify(on_size);
    follow
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn pump() {
        let context = glib::MainContext::default();
        while context.iteration(false) {}
    }

    /// Checks that a followed scroller tracks its end until the user scrolls up.
    pub(crate) fn a_followed_scroller_tracks_its_end_until_the_user_scrolls_up() {
        let scroller = gtk4::ScrolledWindow::new();
        follow_end(&scroller);
        let adj = scroller.vadjustment();
        adj.configure(0.0, 0.0, 100.0, 1.0, 10.0, 100.0);
        adj.set_upper(400.0);
        pump();
        assert_eq!(adj.value(), 300.0, "opens at the end");
        adj.set_upper(600.0);
        pump();
        assert_eq!(adj.value(), 500.0, "follows new content");
        adj.set_value(120.0);
        adj.set_upper(800.0);
        pump();
        assert_eq!(adj.value(), 120.0, "scrolled up: stays put");
        adj.set_value(700.0);
        adj.set_upper(900.0);
        pump();
        assert_eq!(adj.value(), 800.0, "back at the end: follows again");
    }

    /// Checks that a followed scroller reaches its end while the main loop is never idle.
    #[test]
    #[ignore = "native GTK; run alone in an isolated display"]
    fn native_the_end_is_followed_while_the_main_loop_is_busy() {
        let context = crate::testutil::native_init();
        let scroller = gtk4::ScrolledWindow::new();
        follow_end(&scroller);
        let adj = scroller.vadjustment();
        adj.configure(0.0, 0.0, 100.0, 1.0, 10.0, 100.0);
        let busy =
            glib::idle_add_local_full(glib::Priority::from(150), || glib::ControlFlow::Continue);
        adj.set_upper(400.0);
        for _ in 0..10 {
            context.iteration(false);
        }
        assert_eq!(adj.value(), 300.0, "it waited for an idle loop");
        busy.remove();
    }
}
