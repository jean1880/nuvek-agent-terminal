//! The shelf the activity panel (`activity_panel.rs`) is built on: a collapsible card docked above
//! the composer, its header a one-line summary, over content that scrolls inside it.

use gtk4::prelude::*;

use super::cards::label;

/// One shelf: a collapsible card whose header says what it holds, over content that scrolls
/// inside the card, and an optional action under it.
pub struct Shelf {
    /// The whole of it: gone while the shelf is hidden, once its closing slide is over, so it
    /// leaves no gap.
    pub frame: gtk4::Box,
    pub revealer: gtk4::Revealer,
    pub title: gtk4::Label,
    /// What the content scrolls in.
    pub scroller: gtk4::ScrolledWindow,
    pub fold: super::cards::Collapsible,
}

impl Shelf {
    /// `icon` and `what` head the card ("Show `what`"); `footer`, if any, sits under `content`,
    /// which scrolls past `height` pixels. Collapsed and hidden to start with.
    pub fn new(
        icon: &str,
        what: &'static str,
        content: &impl IsA<gtk4::Widget>,
        height: i32,
        footer: Option<&gtk4::Button>,
    ) -> Self {
        let title = label("", &["plan-title", "shelf-title"]);
        // Every count at once is wider than a narrow window has room for.
        title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        // Long content scrolls inside the card rather than pushing the composer away.
        let scroller = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vscrollbar_policy(gtk4::PolicyType::Automatic)
            .propagate_natural_height(true)
            .max_content_height(height)
            .child(content)
            .build();
        let body = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
        body.add_css_class("shelf-body");
        body.append(&scroller);
        if let Some(footer) = footer {
            body.append(footer);
        }
        let fold = super::cards::collapsible(icon, &title, &body, false, what);
        fold.card.add_css_class("shelf");
        let revealer = gtk4::Revealer::builder()
            .transition_type(gtk4::RevealerTransitionType::SlideUp)
            .reveal_child(false)
            .child(&fold.card)
            .build();
        // A group a screen reader names: what runs beside the turn.
        let frame = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .accessible_role(gtk4::AccessibleRole::Group)
            .css_classes(["shelf-frame"])
            .overflow(gtk4::Overflow::Hidden)
            .visible(false)
            .build();
        frame.update_property(&[gtk4::accessible::Property::Label(
            "Sub-agents and background work",
        )]);
        frame.append(&revealer);
        let weak = frame.downgrade();
        let sync = move |revealer: &gtk4::Revealer| {
            if let Some(frame) = weak.upgrade() {
                frame.set_visible(revealer.reveals_child() || revealer.is_child_revealed());
            }
        };
        revealer.connect_reveal_child_notify(sync.clone());
        revealer.connect_child_revealed_notify(sync);
        Self {
            frame,
            revealer,
            title,
            scroller,
            fold,
        }
    }

    /// Shows or hides the shelf.
    pub fn show(&self, shown: bool) {
        if self.revealer.reveals_child() != shown {
            self.revealer.set_reveal_child(shown);
        }
    }

    #[cfg(test)]
    pub fn shown(&self) -> bool {
        self.revealer.reveals_child()
    }

    /// Opens or closes the card.
    pub fn set_expanded(&self, expanded: bool) {
        if self.fold.body.reveals_child() != expanded {
            self.fold.toggle.emit_clicked();
        }
    }

    #[cfg(test)]
    pub fn expanded(&self) -> bool {
        self.fold.body.reveals_child()
    }
}
