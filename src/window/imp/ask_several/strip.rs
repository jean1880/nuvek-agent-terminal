//! A source thread's live comparison shelf, above its composer.
//!
//! The shelf is read again when what the sidebar draws changes (a thread's state, or the store's
//! list) and when its thread comes into view. A participant in another window changes neither
//! here, so it is also polled, but only while the comparison is unfinished and its thread is the
//! one on screen. Its widgets are kept and written over, so a keyboard user keeps their place.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::time::Duration;

use adw::prelude::*;
use agent_core::ask_several::CompareGroup;
use agent_core::event::{Event, TurnState};
use gtk4::glib;

use super::super::threads::{store_job, thread_owner};
use super::super::*;
use super::{load_group_compare, Reread};
use crate::chat::view::ChatView;
use crate::window::sidebar_model::{Badge, RowKey, ThreadActivity};

const POLL: Duration = Duration::from_secs(1);
const ACTIONS: [&str; 4] = ["Open", "Keep", "Discard", "Keep this thread instead"];

pub(in crate::window) struct CompareStrip {
    view: glib::WeakRef<ChatView>,
    source: String,
    /// At most one store read is in flight; a change during it asks for one more.
    reading: Cell<bool>,
    again: Cell<bool>,
    poll: RefCell<Option<glib::SourceId>>,
    drawn: RefCell<Option<Drawn>>,
    #[cfg(test)]
    pub(super) reads: Cell<u32>,
}

impl CompareStrip {
    fn stop_poll(&self) {
        if let Some(source) = self.poll.take() {
            source.remove();
        }
    }

    #[cfg(test)]
    pub(super) fn is_polling(&self) -> bool {
        self.poll.borrow().is_some()
    }
}

/// The widgets on screen, kept for as long as they show the same group and participants.
struct Drawn {
    group: String,
    participants: Vec<String>,
    title: gtk4::Label,
    compare: gtk4::Button,
    rows: Vec<DrawnParticipant>,
}

struct DrawnParticipant {
    label: gtk4::Label,
    buttons: [gtk4::Button; 4],
}

/// Whether a participant in this state may still change without anyone acting on it.
fn may_change(state: &str) -> bool {
    matches!(
        state,
        "Working" | "Needs approval" | "Waiting for limit" | "Waiting"
    )
}

type Outcomes = HashMap<String, Option<TurnState>>;

impl AgentTerminalWindow {
    pub(in crate::window::imp) fn attach_compare_strip(&self, thread: &str, view: &ChatView) {
        let strip = Rc::new(CompareStrip {
            view: view.downgrade(),
            source: thread.to_owned(),
            reading: Cell::new(false),
            again: Cell::new(false),
            poll: RefCell::new(None),
            drawn: RefCell::new(None),
            #[cfg(test)]
            reads: Cell::new(0),
        });
        let (obj, weak) = (self.obj().downgrade(), Rc::downgrade(&strip));
        view.connect_map(move |_| {
            if let (Some(obj), Some(strip)) = (obj.upgrade(), weak.upgrade()) {
                obj.imp().refresh_compare_strip(&strip);
            }
        });
        let weak = Rc::downgrade(&strip);
        view.connect_unmap(move |_| {
            if let Some(strip) = weak.upgrade() {
                strip.stop_poll();
            }
        });
        self.compare_strips.borrow_mut().push(strip.clone());
        self.refresh_compare_strip(&strip);
    }

    /// Something the shelves show may have changed: reads again the ones on screen.
    pub(in crate::window::imp) fn refresh_compare_strips(&self) {
        let strips = {
            let mut strips = self.compare_strips.borrow_mut();
            strips.retain(|strip| strip.view.upgrade().is_some());
            strips.clone()
        };
        for strip in strips {
            self.refresh_compare_strip(&strip);
        }
    }

    fn refresh_compare_strip(&self, strip: &Rc<CompareStrip>) {
        let Some(view) = strip.view.upgrade() else {
            return;
        };
        if self.is_closing() || !view.is_mapped() {
            strip.stop_poll();
            return;
        }
        // Loaded with the thread list, so a thread nothing was asked from reads nothing.
        if !self
            .compare_sources
            .borrow()
            .values()
            .any(|source| *source == strip.source)
        {
            strip.stop_poll();
            if strip.drawn.take().is_some() {
                view.set_compare_strip(None);
            }
            return;
        }
        if strip.reading.replace(true) {
            strip.again.set(true);
            return;
        }
        #[cfg(test)]
        strip.reads.set(strip.reads.get() + 1);
        let (obj, weak): (_, Weak<CompareStrip>) = (self.obj().downgrade(), Rc::downgrade(strip));
        let source = strip.source.clone();
        glib::MainContext::default().spawn_local(async move {
            let read = store_job(move |s| -> agent_kit::store::Result<_> {
                // The latest run fits above the composer; the picker retains older runs.
                let group = s.compare_groups_for_source(&source)?.into_iter().next();
                let mut outcomes = Outcomes::new();
                for p in group.iter().flat_map(|g| &g.participants) {
                    let max = s.max_seq(&p.thread_id)?;
                    let after = max.saturating_sub(512).max(p.after_seq);
                    let events = s.events(&p.thread_id, Some(after), 512)?;
                    let state = events.iter().rev().find_map(|(_, e)| match e.event {
                        Event::TurnCompleted { state, .. } => Some(state),
                        _ => None,
                    });
                    outcomes.insert(p.thread_id.clone(), state);
                }
                Ok((group, outcomes))
            })
            .await;
            let (Some(obj), Some(strip)) = (obj.upgrade(), weak.upgrade()) else {
                return;
            };
            strip.reading.set(false);
            let imp = obj.imp();
            if strip.again.replace(false) {
                imp.refresh_compare_strip(&strip);
                return;
            }
            let (Some(view), Some(Ok((group, outcomes)))) = (strip.view.upgrade(), read) else {
                return;
            };
            let unfinished = imp.draw_compare_strip(&strip, &view, group, &outcomes);
            if unfinished && view.is_mapped() {
                imp.poll_compare_strip(&strip);
            } else {
                strip.stop_poll();
            }
        });
    }

    fn poll_compare_strip(&self, strip: &Rc<CompareStrip>) {
        if strip.poll.borrow().is_some() {
            return;
        }
        let (obj, weak) = (self.obj().downgrade(), Rc::downgrade(strip));
        let source = glib::timeout_add_local(POLL, move || {
            let Some(strip) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let Some(obj) = obj.upgrade() else {
                strip.poll.take();
                return glib::ControlFlow::Break;
            };
            obj.imp().refresh_compare_strip(&strip);
            // A refresh that ends the poll has taken and removed this source.
            glib::ControlFlow::Continue
        });
        strip.poll.replace(Some(source));
    }

    /// Writes the group onto the shelf; true while it is unfinished.
    fn draw_compare_strip(
        &self,
        strip: &CompareStrip,
        view: &ChatView,
        group: Option<CompareGroup>,
        outcomes: &Outcomes,
    ) -> bool {
        let Some(group) = group.filter(|g| !g.participants.is_empty()) else {
            if strip.drawn.take().is_some() {
                view.set_compare_strip(None);
            }
            return false;
        };
        let own = self.sidebar_rows();
        let states: Vec<&'static str> = group
            .participants
            .iter()
            .map(|p| {
                let elsewhere = thread_owner(&p.thread_id).map(|w| w.imp().sidebar_rows());
                let row = elsewhere
                    .as_ref()
                    .unwrap_or(&own)
                    .iter()
                    .find(|r| r.key == RowKey::Thread(p.thread_id.clone()));
                let Some(row) = row else { return "Unavailable" };
                if row.archived {
                    return "Discarded";
                }
                agent_core::ask_several::participant_status(
                    row.badge == Some(Badge::NeedsApproval),
                    row.badge == Some(Badge::RateLimited),
                    matches!(row.badge, Some(Badge::Running | Badge::Background))
                        || row.activity == Some(ThreadActivity::Starting),
                    outcomes.get(&p.thread_id).copied().flatten(),
                )
            })
            .collect();
        let unfinished = group.kept_thread.is_none() && states.iter().any(|s| may_change(s));

        let ids: Vec<String> = group
            .participants
            .iter()
            .map(|p| p.thread_id.clone())
            .collect();
        let same = strip
            .drawn
            .borrow()
            .as_ref()
            .is_some_and(|d| d.group == group.id && d.participants == ids);
        if !same {
            // The participants changed: the focused button's successor takes the focus.
            let focused = strip.drawn.borrow().as_ref().and_then(|d| {
                d.rows.iter().zip(&d.participants).find_map(|(row, id)| {
                    let action = row.buttons.iter().position(|b| b.is_focus())?;
                    Some((id.clone(), action))
                })
            });
            let had_compare = strip
                .drawn
                .borrow()
                .as_ref()
                .is_some_and(|d| d.compare.is_focus());
            let (widget, drawn) = self.build_compare_strip(&group);
            write_compare_strip(&drawn, &group, &states);
            view.set_compare_strip(Some(&widget));
            if let Some((id, action)) = focused {
                let row = ids.iter().position(|i| *i == id).unwrap_or(0);
                if let Some(row) = drawn.rows.get(row) {
                    let button = &row.buttons[action];
                    if !(button.is_sensitive() && button.grab_focus()) {
                        row.buttons[0].grab_focus();
                    }
                }
            } else if had_compare {
                drawn.compare.grab_focus();
            }
            strip.drawn.replace(Some(drawn));
        } else if let Some(drawn) = strip.drawn.borrow().as_ref() {
            write_compare_strip(drawn, &group, &states);
        }
        unfinished
    }

    fn build_compare_strip(&self, group: &CompareGroup) -> (gtk4::Box, Drawn) {
        let shelf = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        let header = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        let title = gtk4::Label::builder().hexpand(true).xalign(0.0).build();
        header.append(&title);
        let compare = gtk4::Button::with_label("Compare");
        let (weak, gid) = (self.obj().downgrade(), group.id.clone());
        compare.connect_clicked(move |_| {
            if let Some(obj) = weak.upgrade() {
                obj.imp().open_group_compare(&gid);
            }
        });
        header.append(&compare);
        shelf.append(&header);
        let rows = group
            .participants
            .iter()
            .enumerate()
            .map(|(index, p)| {
                let row = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
                let label = gtk4::Label::builder()
                    .hexpand(true)
                    .xalign(0.0)
                    .wrap(true)
                    .build();
                row.append(&label);
                let actions = gtk4::FlowBox::builder()
                    .selection_mode(gtk4::SelectionMode::None)
                    .column_spacing(6)
                    .row_spacing(6)
                    .max_children_per_line(4)
                    .build();
                let buttons = ACTIONS.map(|action| {
                    let button = gtk4::Button::with_label(action);
                    let (weak, gid, id) = (
                        self.obj().downgrade(),
                        group.id.clone(),
                        p.thread_id.clone(),
                    );
                    button.connect_clicked(move |_| {
                        let Some(obj) = weak.upgrade() else { return };
                        match action {
                            "Open" => {
                                obj.imp().open_thread(&id, true);
                            }
                            "Keep" => {
                                let over = obj.imp().open_group_compare(&gid);
                                let (weak, gid_r) = (over.downgrade(), gid.clone());
                                let reread = Reread::new(move || {
                                    if let Some(over) = weak.upgrade() {
                                        load_group_compare(&over, gid_r);
                                    }
                                });
                                obj.imp()
                                    .confirm_keep_group(&over, gid.clone(), index, reread);
                            }
                            "Discard" => obj.imp().set_thread_archived(&id, true),
                            _ => {
                                let (gid, id) = (gid.clone(), id.clone());
                                obj.imp()
                                    .write_store("detach comparison participant", move |s| {
                                        s.detach_compare_participant(&gid, &id)
                                    });
                            }
                        }
                    });
                    actions.insert(&button, -1);
                    button
                });
                row.append(&actions);
                shelf.append(&row);
                DrawnParticipant { label, buttons }
            })
            .collect();
        let drawn = Drawn {
            group: group.id.clone(),
            participants: group
                .participants
                .iter()
                .map(|p| p.thread_id.clone())
                .collect(),
            title,
            compare,
            rows,
        };
        (shelf, drawn)
    }
}

/// Writes each participant's state and what may be done with it onto the drawn widgets.
fn write_compare_strip(drawn: &Drawn, group: &CompareGroup, states: &[&'static str]) {
    let title = if group.kept_thread.is_some() {
        "Agent comparison · answer kept"
    } else if states.iter().all(|s| *s == "Discarded") {
        "Agent comparison · all participants discarded"
    } else {
        "Agent comparison"
    };
    drawn.title.set_label(title);
    for ((row, p), state) in drawn.rows.iter().zip(&group.participants).zip(states) {
        let kept = group.kept_thread.as_deref() == Some(&p.thread_id);
        let state = if kept { "Kept" } else { state };
        let text = format!("{} · {state}", p.label);
        let renamed = row.label.label() != text;
        row.label.set_label(&text);
        for (action, button) in ACTIONS.iter().zip(&row.buttons) {
            if renamed {
                button.update_property(&[gtk4::accessible::Property::Label(&format!(
                    "{action}: {}",
                    p.label
                ))]);
            }
            let sensitive = match *action {
                "Keep" => {
                    group.kept_thread.is_none()
                        && !matches!(
                            state,
                            "Discarded"
                                | "Unavailable"
                                | "Working"
                                | "Needs approval"
                                | "Waiting for limit"
                        )
                }
                "Discard" => state != "Discarded" && !kept,
                _ => true,
            };
            // An insensitive button drops the focus to nowhere: its row's Open takes it.
            if !sensitive && button.is_focus() {
                row.buttons[0].grab_focus();
            }
            button.set_sensitive(sensitive);
        }
    }
}
