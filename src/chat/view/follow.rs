use std::cell::Cell;
use std::rc::Rc;

use gtk4::glib;
use gtk4::prelude::*;

const SLOP: f64 = 4.0;

struct Follow {
    stick: Cell<bool>,
    own_move: Cell<bool>,
    queued: Cell<bool>,
}

fn at_end(adj: &gtk4::Adjustment) -> bool {
    adj.value() + adj.page_size() >= adj.upper() - SLOP
}

/// Makes `scroller` follow its end (see the module). Holds only weak references to it.
pub fn follow_end(scroller: &gtk4::ScrolledWindow) {
    let state = Rc::new(Follow {
        stick: Cell::new(true),
        own_move: Cell::new(false),
        queued: Cell::new(false),
    });
    let adj = scroller.vadjustment();
    let watch = Rc::clone(&state);
    adj.connect_value_changed(move |adj| {
        if watch.own_move.get() {
            return;
        }
        watch.stick.set(at_end(adj));
    });
    let on_size = move |adj: &gtk4::Adjustment| {
        if !state.stick.get() || state.queued.replace(true) {
            return;
        }
        let state = Rc::clone(&state);
        let adj = adj.downgrade();
        glib::idle_add_local_once(move || {
            state.queued.set(false);
            let Some(adj) = adj.upgrade() else { return };
            if state.stick.get() && !at_end(&adj) {
                state.own_move.set(true);
                adj.set_value(adj.upper() - adj.page_size());
                state.own_move.set(false);
            }
        });
    };
    adj.connect_upper_notify(on_size.clone());
    adj.connect_page_size_notify(on_size);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn pump() {
        let context = glib::MainContext::default();
        while context.iteration(false) {}
    }

    /// Opens at the end, follows growth, lets go when the user scrolls up and picks up again at
    /// the end. Called on the display tests' private display.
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
}
