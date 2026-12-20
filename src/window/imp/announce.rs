use std::cell::{Cell, RefCell};
use std::time::Duration;

use adw::subclass::prelude::*;
use agent_core::a11y_announce::{self, Announcement, Urgency};
use gtk4::glib;
use gtk4::prelude::*;

use super::AgentTerminalWindow;

const POLITE_DELAY: Duration = Duration::from_millis(200);

/// The two live-region labels and what waits to be shown in them.
#[derive(Default)]
pub(super) struct LiveRegions {
    status: RefCell<Option<gtk4::Label>>,
    alert: RefCell<Option<gtk4::Label>>,
    pending: RefCell<a11y_announce::Pending>,
    polite_queued: Cell<bool>,
    alert_queued: Cell<bool>,
}

/// Builds one live region label with a role and name.
fn region(role: gtk4::AccessibleRole, name: &str) -> gtk4::Label {
    let label = gtk4::Label::builder()
        .accessible_role(role)
        .halign(gtk4::Align::Start)
        .valign(gtk4::Align::Start)
        .ellipsize(gtk4::pango::EllipsizeMode::End)
        .max_width_chars(1)
        .single_line_mode(true)
        .can_target(false)
        .can_focus(false)
        .focusable(false)
        .opacity(0.0)
        .css_classes(["live-region"])
        .build();
    label.set_widget_name(name);
    label
}

/// Shows `text` in `label` so its change is announced.
fn say(label: &gtk4::Label, text: &str) {
    if label.text() == text {
        label.set_text("");
    }
    label.set_text(text);
}

impl AgentTerminalWindow {
    /// Builds the live regions' holder for the window's overlay.
    pub(super) fn build_live_regions(&self) -> gtk4::Widget {
        let holder = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .halign(gtk4::Align::Start)
            .valign(gtk4::Align::Start)
            .can_target(false)
            .build();
        let status = region(gtk4::AccessibleRole::Status, "announcements");
        let alert = region(gtk4::AccessibleRole::Alert, "announcement-alerts");
        holder.append(&status);
        holder.append(&alert);
        *self.live.status.borrow_mut() = Some(status);
        *self.live.alert.borrow_mut() = Some(alert);
        holder.upcast()
    }

    /// Queues `announcement` for its live region.
    pub(super) fn announce(&self, announcement: Announcement) {
        if !self.config.borrow().announce_events || self.is_closing() {
            return;
        }
        let urgency = announcement.urgency;
        self.live.pending.borrow_mut().push(announcement);
        let queued = match urgency {
            Urgency::Polite => &self.live.polite_queued,
            Urgency::Assertive => &self.live.alert_queued,
        };
        if queued.replace(true) {
            return;
        }
        let weak = self.obj().downgrade();
        let flush = move || {
            if let Some(obj) = weak.upgrade() {
                obj.imp().flush_announcements(urgency);
            }
        };
        match urgency {
            Urgency::Polite => {
                glib::timeout_add_local_once(POLITE_DELAY, flush);
            }
            Urgency::Assertive => {
                glib::idle_add_local_once(flush);
            }
        }
    }

    /// Queues what `event` on `thread` says, if anything.
    pub(super) fn announce_event(
        &self,
        event: &agent_core::event::Event,
        title: &str,
        looking: bool,
        notified: bool,
        finished: bool,
    ) {
        let cx = a11y_announce::Context {
            thread: title,
            looking,
            notified,
            finished,
        };
        if let Some(announcement) = a11y_announce::announce(event, &cx) {
            self.announce(announcement);
        }
    }

    /// Shows what waits of `urgency` in its region.
    fn flush_announcements(&self, urgency: Urgency) {
        let (queued, label) = match urgency {
            Urgency::Polite => (&self.live.polite_queued, &self.live.status),
            Urgency::Assertive => (&self.live.alert_queued, &self.live.alert),
        };
        queued.set(false);
        let text = self.live.pending.borrow_mut().take(urgency);
        if !self.config.borrow().announce_events || self.is_closing() {
            self.live.pending.borrow_mut().clear();
            return;
        }
        if let (Some(label), Some(text)) = (label.borrow().as_ref(), text) {
            say(label, &text);
        }
    }

    /// Returns the status and alert regions' texts.
    #[cfg(test)]
    pub(super) fn live_region_texts(&self) -> (String, String) {
        let text = |l: &RefCell<Option<gtk4::Label>>| {
            l.borrow()
                .as_ref()
                .map(|l| l.text().to_string())
                .unwrap_or_default()
        };
        (text(&self.live.status), text(&self.live.alert))
    }

    /// Returns the status and alert region labels.
    #[cfg(test)]
    pub(super) fn live_region_labels(&self) -> (gtk4::Label, gtk4::Label) {
        let get = |l: &RefCell<Option<gtk4::Label>>| l.borrow().clone().expect("a live region");
        (get(&self.live.status), get(&self.live.alert))
    }

    /// Returns whether a flush of either region is queued.
    #[cfg(test)]
    pub(super) fn live_region_queued(&self) -> bool {
        self.live.polite_queued.get() || self.live.alert_queued.get()
    }
}
