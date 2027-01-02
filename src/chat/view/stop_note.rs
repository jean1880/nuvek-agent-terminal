use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk4::glib;
use gtk4::prelude::*;

use super::cards::wrapped_text;

const SHOWN_AFTER: Duration = Duration::from_secs(120);

/// The note's widgets and the Stop it counts from.
struct NoteInner {
    revealer: gtk4::Revealer,
    text: gtk4::Label,
    end: gtk4::Button,
    agent: Cell<&'static str>,
    since: Cell<Option<Instant>>,
    timer: RefCell<Option<glib::SourceId>>,
}

impl NoteInner {
    /// Shows the time since the Stop as it is now.
    fn tick(&self) {
        let Some(waited) = self.since.get().map(|since| since.elapsed()) else {
            return;
        };
        if waited < SHOWN_AFTER {
            return;
        }
        self.text.set_text(&note_text(self.agent.get(), waited));
        self.revealer.set_visible(true);
        self.revealer.set_sensitive(true);
        self.revealer.set_reveal_child(true);
    }

    fn stop_timer(&self) {
        if let Some(timer) = self.timer.take() {
            timer.remove();
        }
    }
}

impl Drop for NoteInner {
    fn drop(&mut self) {
        self.stop_timer();
    }
}

/// Says that the agent has not answered a Stop, and offers to end its process.
pub struct StopNote {
    pub revealer: gtk4::Revealer,
    inner: Rc<NoteInner>,
}

impl StopNote {
    pub fn new() -> Self {
        let card = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        card.add_css_class("context-offer");
        card.add_css_class("stop-note");
        let text = wrapped_text("", &["context-offer-text"]);
        text.set_xalign(0.0);
        card.append(&text);
        let end = gtk4::Button::new();
        end.add_css_class("pill");
        end.add_css_class("destructive-action");
        end.set_halign(gtk4::Align::End);
        card.append(&end);
        let revealer = gtk4::Revealer::builder()
            .transition_type(gtk4::RevealerTransitionType::SlideUp)
            .transition_duration(180)
            .reveal_child(false)
            .child(&card)
            .visible(false)
            .build();
        revealer.connect_child_revealed_notify(|r| {
            if !r.reveals_child() && !r.is_child_revealed() {
                r.set_visible(false);
            }
        });
        let inner = Rc::new(NoteInner {
            revealer: revealer.clone(),
            text,
            end,
            agent: Cell::new(""),
            since: Cell::new(None),
            timer: RefCell::new(None),
        });
        Self { revealer, inner }
    }

    /// Calls `f` when the user chooses to end the agent.
    pub fn connect_end(&self, f: impl Fn() + 'static) {
        self.inner.end.connect_clicked(move |_| f());
    }

    /// Follows the unanswered Stop, and returns whether a note that held the focus went away.
    pub fn set(&self, agent: &'static str, since: Option<Instant>) -> bool {
        let inner = &self.inner;
        if inner.agent.replace(agent) != agent {
            let spoken = format!("End the {agent} process");
            let after = format!("The next message starts {agent} again in the same conversation.");
            inner.end.set_label(&format!("End {agent}"));
            inner.end.set_tooltip_text(Some(&after));
            inner.end.update_property(&[
                gtk4::accessible::Property::Label(&spoken),
                gtk4::accessible::Property::Description(&after),
            ]);
        }
        inner.since.set(since);
        if since.is_none() {
            let focused = inner.end.has_focus();
            inner.stop_timer();
            self.revealer.set_sensitive(false);
            self.revealer.set_reveal_child(false);
            return focused;
        }
        inner.tick();
        if inner.timer.borrow().is_none() {
            let weak = Rc::downgrade(inner);
            let timer = glib::timeout_add_local(Duration::from_secs(1), move || {
                let Some(inner) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                inner.tick();
                glib::ControlFlow::Continue
            });
            *inner.timer.borrow_mut() = Some(timer);
        }
        false
    }

    /// Returns what the note says while it is shown.
    #[cfg(test)]
    pub fn shown(&self) -> Option<String> {
        let shown = self.revealer.reveals_child();
        shown.then(|| self.inner.text.text().to_string())
    }
}

/// Returns what the note says `waited` after the Stop.
fn note_text(agent: &str, waited: Duration) -> String {
    let secs = waited.as_secs();
    let ago = match (secs / 3600, secs / 60 % 60, secs % 60) {
        (0, 0, s) => format!("{s} s"),
        (0, m, s) => format!("{m} min {s} s"),
        (h, m, _) => format!("{h} h {m} min"),
    };
    format!("You asked {agent} to stop {ago} ago. {agent} has not answered yet.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_note_says_how_long_ago_the_stop_was() {
        let ago = |secs| note_text("Claude", Duration::from_secs(secs));
        assert_eq!(
            ago(5),
            "You asked Claude to stop 5 s ago. Claude has not answered yet."
        );
        assert!(ago(65).contains(" 1 min 5 s ago"));
        assert!(ago(3600 * 26 + 61).contains(" 26 h 1 min ago"));
    }
}
