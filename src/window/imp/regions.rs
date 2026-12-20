use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk4::glib;

use super::AgentTerminalWindow;

/// One region: the widgets that hold it, and how it takes focus.
pub(super) struct Region {
    pub(super) name: &'static str,
    roots: Vec<gtk4::Widget>,
    take: Take,
}

enum Take {
    Sidebar(gtk4::ListBox),
    Last,
    First,
    Widget(gtk4::Widget),
}

/// The region after `current` (forward) or before it, of `count`, wrapping round. With none
/// focused, the first (forward) or the last.
pub(super) fn step(count: usize, current: Option<usize>, forward: bool) -> Option<usize> {
    if count == 0 {
        return None;
    }
    Some(match (current, forward) {
        (None, true) => 0,
        (None, false) => count - 1,
        (Some(i), true) => (i + 1) % count,
        (Some(i), false) => (i + count - 1) % count,
    })
}

/// What a bare F6 press asks for: `Some(forward)` for F6 and Shift+F6, `None` for any other key
/// or with another modifier held (Ctrl+F6 is the accelerator's).
pub(super) fn region_key(key: gtk4::gdk::Key, state: gtk4::gdk::ModifierType) -> Option<bool> {
    use gtk4::gdk::ModifierType as M;
    if key != gtk4::gdk::Key::F6 {
        return None;
    }
    let others = M::CONTROL_MASK | M::ALT_MASK | M::SUPER_MASK | M::META_MASK | M::HYPER_MASK;
    if state.intersects(others) {
        return None;
    }
    Some(!state.contains(M::SHIFT_MASK))
}

impl Region {
    fn holds(&self, widget: &gtk4::Widget) -> bool {
        self.roots
            .iter()
            .any(|root| widget == root || widget.is_ancestor(root))
    }

    fn focus(&self) -> bool {
        let root = &self.roots[0];
        match &self.take {
            Take::Sidebar(list) => {
                if let Some(row) = list.selected_row().filter(|r| r.is_mapped()) {
                    if row.grab_focus() {
                        return true;
                    }
                }
                root.child_focus(gtk4::DirectionType::TabForward)
            }
            Take::Last => root.child_focus(gtk4::DirectionType::TabBackward),
            Take::First => root.child_focus(gtk4::DirectionType::TabForward),
            Take::Widget(w) => w.is_sensitive() && w.grab_focus(),
        }
    }
}

impl AgentTerminalWindow {
    /// The regions shown now, in F6 order. None while a dialog is open over the window (focus
    /// stays in it) or the window is closing.
    pub(super) fn focus_regions(&self) -> Vec<Region> {
        let obj = self.obj();
        if obj.visible_dialog().is_some() || self.is_closing() {
            return Vec::new();
        }
        let window: gtk4::Widget = obj.clone().upcast();
        let here = |w: &gtk4::Widget| {
            w.is_mapped() && w.is_sensitive() && w.root().is_some_and(|r| r == window)
        };
        let mut regions = Vec::new();
        let sidebar_shown = self
            .split_view
            .borrow()
            .as_ref()
            .is_none_or(adw::OverlaySplitView::shows_sidebar);
        if let Some(sidebar) = self.sidebar.borrow().as_ref() {
            let root: gtk4::Widget = sidebar.root.clone().upcast();
            if sidebar_shown && here(&root) {
                regions.push(Region {
                    name: "sidebar",
                    roots: vec![root],
                    take: Take::Sidebar(sidebar.list.clone()),
                });
            }
        }
        let Some(page) = self.selected_page() else {
            return regions;
        };
        let parts = self.with_page_tab(&page, |tab| {
            let view = tab.chat.as_ref().and_then(|c| c.view.clone());
            let terminal: gtk4::Widget = tab.terminal.clone().upcast();
            let terminal_roots: Vec<gtk4::Widget> = match tab.chat.as_ref() {
                Some(chat) => vec![chat.drawer.clone().upcast()],
                None => vec![terminal.clone(), tab.search_bar.clone().upcast()],
            };
            (
                view,
                terminal,
                terminal_roots,
                tab.diff_panel.region_root(),
                tab.diff_panel.is_beside(),
            )
        });
        let Some((view, terminal, terminal_roots, diff, diff_beside)) = parts else {
            return regions;
        };
        if let Some((transcript, composer, field)) = view.and_then(|v| v.region_widgets()) {
            if here(&transcript) {
                regions.push(Region {
                    name: "transcript",
                    roots: vec![transcript],
                    take: Take::Last,
                });
            }
            if here(&composer) {
                regions.push(Region {
                    name: "composer",
                    roots: vec![composer],
                    take: Take::Widget(field),
                });
            }
        }
        if here(&terminal_roots[0]) && here(&terminal) {
            regions.push(Region {
                name: "terminal",
                roots: terminal_roots,
                take: Take::Widget(terminal),
            });
        }
        if diff_beside && here(&diff) {
            regions.push(Region {
                name: "changes",
                roots: vec![diff],
                take: Take::First,
            });
        }
        regions
    }

    /// Moves focus to the next region (`forward`) or the previous one; the name of the region
    /// that took it, or `None` when focus could not move. Leaving a sidebar laid over the
    /// thread (a collapsed split view) hides it once another region has the focus, so focus
    /// never stays behind it; when none takes it the sidebar stays shown.
    pub(super) fn cycle_region(&self, forward: bool) -> Option<&'static str> {
        let regions = self.focus_regions();
        let focus = gtk4::prelude::GtkWindowExt::focus(&*self.obj());
        let current = focus
            .as_ref()
            .and_then(|f| regions.iter().position(|r| r.holds(f)));
        let overlaid = self
            .split_view
            .borrow()
            .as_ref()
            .filter(|s| s.is_collapsed() && s.shows_sidebar())
            .cloned();
        let changes_overlaid = self
            .selected_page()
            .and_then(|page| self.with_page_tab(&page, |t| t.diff_panel.split()))
            .flatten()
            .filter(|s| s.is_collapsed() && s.shows_sidebar());
        let mut at = current;
        for _ in 0..regions.len() {
            at = step(regions.len(), at, forward);
            let i = at?;
            if Some(i) == current {
                continue;
            }
            let region = &regions[i];
            if region.focus() {
                let leaving = [
                    ("sidebar", overlaid.as_ref()),
                    ("changes", changes_overlaid.as_ref()),
                ];
                for (name, split) in leaving {
                    let Some(split) = split.filter(|_| region.name != name) else {
                        continue;
                    };
                    split.set_show_sidebar(false);
                    let held = gtk4::prelude::GtkWindowExt::focus(&*self.obj())
                        .is_some_and(|f| region.holds(&f));
                    if !held {
                        region.focus();
                    }
                }
                return Some(region.name);
            }
        }
        None
    }

    /// The region that holds the window's focus now.
    #[cfg(test)]
    pub(super) fn region_of_focus(&self) -> Option<&'static str> {
        let focus = gtk4::prelude::GtkWindowExt::focus(&*self.obj())?;
        self.focus_regions()
            .iter()
            .find(|r| r.holds(&focus))
            .map(|r| r.name)
    }

    /// Whether the window's focus is in a terminal, whose program owns its F6.
    fn focus_in_terminal(&self) -> bool {
        gtk4::prelude::GtkWindowExt::focus(&*self.obj())
            .is_some_and(|f| f.ancestor(super::Terminal::static_type()).is_some())
    }

    /// Bare F6 and Shift+F6, in the window's capture phase, ahead of the panes that bind F6
    /// themselves; left to a focused terminal, and handled only when focus moved.
    pub(super) fn install_region_keys(&self) {
        let keys = gtk4::EventControllerKey::new();
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let weak = self.obj().downgrade();
        keys.connect_key_pressed(move |_, key, _, state| {
            let Some(forward) = region_key(key, state) else {
                return glib::Propagation::Proceed;
            };
            let Some(obj) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let imp = obj.imp();
            if imp.focus_in_terminal() || imp.cycle_region(forward).is_none() {
                return glib::Propagation::Proceed;
            }
            glib::Propagation::Stop
        });
        self.obj().add_controller(keys);
    }
}

#[cfg(test)]
mod tests {
    use super::{region_key, step};
    use gtk4::gdk::{Key, ModifierType as M};

    #[test]
    fn regions_wrap_both_ways() {
        assert_eq!(step(0, None, true), None);
        assert_eq!(step(3, None, true), Some(0));
        assert_eq!(step(3, None, false), Some(2));
        assert_eq!(step(3, Some(2), true), Some(0));
        assert_eq!(step(3, Some(0), false), Some(2));
        assert_eq!(step(3, Some(1), true), Some(2));
        assert_eq!(step(1, Some(0), true), Some(0));
    }

    #[test]
    fn only_bare_f6_and_shift_f6_are_region_keys() {
        assert_eq!(region_key(Key::F6, M::empty()), Some(true));
        assert_eq!(region_key(Key::F6, M::SHIFT_MASK), Some(false));
        assert_eq!(region_key(Key::F6, M::LOCK_MASK), Some(true));
        assert_eq!(region_key(Key::F6, M::CONTROL_MASK), None);
        assert_eq!(region_key(Key::F6, M::CONTROL_MASK | M::SHIFT_MASK), None);
        assert_eq!(region_key(Key::F6, M::ALT_MASK), None);
        assert_eq!(region_key(Key::F5, M::empty()), None);
    }
}
