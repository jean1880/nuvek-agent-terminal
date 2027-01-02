use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use gtk4::glib;
use gtk4::prelude::*;

use super::cards::{Row, RowSink};
use super::model::{ApprovalState, Body, FormState, ItemId, QuestionState, Transcript};
use super::selection::{Marks, Rows, Selection};

const ENTRANCE_MS: u64 = 600;

/// Returns the entrance a row arriving live makes.
fn entrance(this: &Body, before: Option<&Body>) -> Option<&'static str> {
    match (this, before) {
        (Body::Switch { .. }, _) => Some("divider-settle"),
        (Body::User { .. }, _) | (_, Some(Body::User { queued: false, .. })) => Some("row-enter"),
        _ => None,
    }
}

pub const WINDOW: usize = 150;
pub const PAGE: usize = 60;
pub const FIRST_PAINT: usize = 30;
pub const ROW_BUDGET: usize = 600;
pub const CHILD_CAP: usize = 40;
const FILL_BUDGET: Duration = Duration::from_millis(6);
const STICK_SLOP: f64 = 48.0;

/// The scroll position and the two heights it depends on, at one moment.
#[derive(Debug, Clone, Copy)]
pub struct Look {
    pub value: f64,
    pub upper: f64,
    pub page: f64,
}

pub struct TranscriptView {
    root: gtk4::Overlay,
    scroller: gtk4::ScrolledWindow,
    list: gtk4::Box,
    jump: gtk4::Button,
    rows: RefCell<HashMap<ItemId, Row>>,
    first: Cell<usize>,
    tail: Cell<usize>,
    newer_queued: Cell<bool>,
    evict_due: Cell<bool>,
    earlier: RefCell<HashMap<ItemId, (usize, gtk4::Button)>>,
    later: RefCell<HashMap<ItemId, (usize, gtk4::Button)>>,
    uncapped: RefCell<HashSet<ItemId>>,
    pinned: RefCell<Option<ItemId>>,
    this: Weak<Self>,
    stick: Cell<bool>,
    own_move: Cell<bool>,
    last_value: Cell<f64>,
    last_upper: Cell<f64>,
    last_page: Cell<f64>,
    anchor: Cell<Option<f64>>,
    restore_to: Cell<Option<f64>>,
    settle_queued: Cell<bool>,
    layout_handler: RefCell<Option<(gtk4::gdk::FrameClock, glib::SignalHandlerId)>>,
    tick: RefCell<Option<gtk4::TickCallbackId>>,
    #[cfg(test)]
    ticks: Cell<u64>,
    #[cfg(test)]
    settles: Cell<u64>,
    #[cfg(test)]
    moves: Cell<u64>,
    sink: RowSink,
    empty: gtk4::Box,
    empty_dots: gtk4::Box,
    model: RefCell<Weak<RefCell<Transcript>>>,
    fill: RefCell<Option<glib::SourceId>>,
    jump_to: RefCell<Option<String>>,
    jump_since: Cell<Option<i64>>,
    #[cfg(test)]
    never_laid_out: Cell<bool>,
    #[cfg(test)]
    clock_offset: Cell<i64>,
    reveal_after_jump: Cell<bool>,
    selection: Rc<Selection>,
    holding: Cell<bool>,
}

impl Rows for TranscriptView {
    fn count(&self) -> usize {
        self.with_model(|model| model.order().len()).unwrap_or(0)
    }

    fn key(&self, at: usize) -> Option<String> {
        self.with_model(|model| model.order().get(at).cloned())?
    }

    fn index(&self, key: &str) -> Option<usize> {
        self.with_model(|model| model.position(key))?
    }

    fn widget(&self, at: usize) -> Option<gtk4::Widget> {
        self.with_model(|model| {
            let id = model.order().get(at)?;
            self.rows.borrow().get(id).map(Row::widget)
        })?
    }

    fn built(&self) -> std::ops::Range<usize> {
        self.first.get()..self.count().saturating_sub(self.tail.get())
    }

    fn above(&self) -> Option<usize> {
        let id = self.pinned.borrow().clone()?;
        self.index(&id).filter(|at| *at < self.first.get())
    }

    fn detached(&self, at: usize) -> Option<gtk4::Widget> {
        self.with_model(|model| Self::build_copy(model, model.order().get(at)?))?
    }

    fn hold(&self, holding: bool) {
        self.holding.set(holding);
    }
}

impl Drop for TranscriptView {
    fn drop(&mut self) {
        if let Some((clock, handler)) = self.layout_handler.get_mut().take() {
            clock.disconnect(handler);
        }
        if let Some(fill) = self.fill.get_mut().take() {
            fill.remove();
        }
    }
}

impl TranscriptView {
    pub fn new(sink: RowSink) -> Rc<Self> {
        let list = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(14)
            .accessible_role(gtk4::AccessibleRole::List)
            .build();
        list.update_property(&[gtk4::accessible::Property::Label("Messages")]);
        list.add_css_class("transcript");
        list.set_valign(gtk4::Align::End);
        let clamp = adw::Clamp::new();
        clamp.set_maximum_size(908);
        clamp.set_tightening_threshold(688);
        clamp.set_child(Some(&list));

        let scroller = gtk4::ScrolledWindow::new();
        scroller.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
        scroller.set_vexpand(true);
        let viewport = gtk4::Viewport::new(None::<&gtk4::Adjustment>, None::<&gtk4::Adjustment>);
        viewport.set_vscroll_policy(gtk4::ScrollablePolicy::Natural);
        viewport.set_scroll_to_focus(false);
        viewport.set_child(Some(&clamp));
        scroller.set_child(Some(&viewport));
        scroller.add_css_class("transcript-scroller");

        let empty = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        empty.add_css_class("transcript-empty");
        empty.set_valign(gtk4::Align::Center);
        empty.set_halign(gtk4::Align::Center);
        let title = gtk4::Label::new(Some("Start a Conversation"));
        title.add_css_class("empty-title");
        let hint = gtk4::Label::new(Some("Type a message below. / for commands, @ for files."));
        hint.add_css_class("empty-hint");
        let empty_dots = crate::brand::dots();
        empty_dots.set_halign(gtk4::Align::Center);
        empty.append(&empty_dots);
        empty.append(&title);
        empty.append(&hint);
        empty.set_can_target(false);

        let jump = gtk4::Button::from_icon_name("at-go-bottom-symbolic");
        jump.add_css_class("circular");
        jump.add_css_class("osd");
        jump.add_css_class("jump-button");
        jump.set_halign(gtk4::Align::End);
        jump.set_valign(gtk4::Align::End);
        jump.set_margin_end(24);
        jump.set_margin_bottom(16);
        jump.set_tooltip_text(Some("Jump to the latest message"));
        jump.update_property(&[gtk4::accessible::Property::Label(
            "Jump to the latest message",
        )]);
        jump.set_visible(false);

        let root = gtk4::Overlay::builder()
            .accessible_role(gtk4::AccessibleRole::Region)
            .build();
        root.update_property(&[gtk4::accessible::Property::Label("Transcript")]);
        root.set_child(Some(&scroller));
        let marks = Marks::new();
        root.add_overlay(&marks);
        root.add_overlay(&empty);
        root.add_overlay(&jump);

        let view = Rc::new_cyclic(|this: &Weak<Self>| Self {
            selection: Selection::new(&scroller, &marks, this.clone()),
            holding: Cell::new(false),
            root,
            scroller,
            list,
            jump,
            rows: RefCell::new(HashMap::new()),
            first: Cell::new(0),
            tail: Cell::new(0),
            newer_queued: Cell::new(false),
            evict_due: Cell::new(false),
            earlier: RefCell::new(HashMap::new()),
            later: RefCell::new(HashMap::new()),
            uncapped: RefCell::new(HashSet::new()),
            pinned: RefCell::new(None),
            this: this.clone(),
            stick: Cell::new(true),
            own_move: Cell::new(false),
            last_value: Cell::new(0.0),
            last_upper: Cell::new(0.0),
            last_page: Cell::new(0.0),
            anchor: Cell::new(None),
            restore_to: Cell::new(None),
            settle_queued: Cell::new(false),
            layout_handler: RefCell::new(None),
            tick: RefCell::new(None),
            #[cfg(test)]
            ticks: Cell::new(0),
            #[cfg(test)]
            settles: Cell::new(0),
            #[cfg(test)]
            moves: Cell::new(0),
            sink,
            empty,
            empty_dots,
            model: RefCell::new(Weak::new()),
            fill: RefCell::new(None),
            jump_to: RefCell::new(None),
            jump_since: Cell::new(None),
            #[cfg(test)]
            never_laid_out: Cell::new(false),
            #[cfg(test)]
            clock_offset: Cell::new(0),
            reveal_after_jump: Cell::new(false),
        });
        view.connect_scrolling();
        view
    }

    /// Lights `driver`'s dot over the empty transcript.
    pub fn set_agent(&self, driver: agent_core::adapter::Driver) {
        crate::brand::set_lead(&self.empty_dots, Some(driver));
    }

    /// Returns which dot over the empty transcript is lit, for tests.
    #[cfg(test)]
    pub fn empty_lead(&self) -> Option<String> {
        let mut dot = self.empty_dots.first_child();
        while let Some(d) = dot {
            if d.has_css_class("lead") {
                return d
                    .css_classes()
                    .iter()
                    .find_map(|c| c.strip_prefix("dot-").map(str::to_owned));
            }
            dot = d.next_sibling();
        }
        None
    }

    /// Returns whether the viewport scrolls to keyboard focus, for tests.
    #[cfg(test)]
    pub fn scrolls_to_focus(&self) -> bool {
        self.scroller
            .child()
            .and_then(|c| c.downcast::<gtk4::Viewport>().ok())
            .is_none_or(|v| v.is_scroll_to_focus())
    }

    /// The jump button and the scroll position, for realised-window tests.
    #[cfg(test)]
    pub fn scroll_parts(&self) -> (gtk4::Button, gtk4::Adjustment) {
        (self.jump.clone(), self.scroller.vadjustment())
    }

    /// A materialised row's bounds in the actual viewport, and its allocated width.
    #[cfg(test)]
    pub fn row_bounds_in_viewport(&self, id: &str) -> Option<(gtk4::graphene::Rect, i32)> {
        let viewport = self.scroller.child()?;
        self.with_row(id, |row| {
            row.widget()
                .compute_bounds(&viewport)
                .map(|bounds| (bounds, viewport.width()))
        })
        .flatten()
    }

    /// Returns how far the last row is below the visible area and whether the view follows the bottom.
    #[cfg(test)]
    pub fn last_row_overflow(&self) -> Option<(f64, bool)> {
        let last = self.list.last_child()?;
        let bounds = last.compute_bounds(&self.scroller)?;
        let bottom = f64::from(bounds.y() + bounds.height());
        Some((bottom - f64::from(self.scroller.height()), self.stick.get()))
    }

    /// Returns the frames the window's frame clock has drawn.
    #[cfg(test)]
    pub fn frames(&self) -> u64 {
        self.scroller
            .frame_clock()
            .map_or(0, |c| u64::try_from(c.frame_counter()).unwrap_or(0))
    }

    /// Times the frame tick has run, for tests and measurements.
    #[cfg(test)]
    pub fn tick_count(&self) -> u64 {
        self.ticks.get()
    }

    /// Times `settle` and `move_to` have run, for measurements.
    #[cfg(test)]
    pub fn settle_counts(&self) -> (u64, u64) {
        (self.settles.get(), self.moves.get())
    }

    /// The numbers behind [`Self::last_row_overflow`], for a test to print.
    #[cfg(test)]
    pub fn scroll_debug(&self) -> String {
        let adj = self.scroller.vadjustment();
        let content = self
            .scroller
            .child()
            .and_then(|v| v.first_child())
            .map(|c| c.height())
            .unwrap_or(-1);
        let rect = |w: &gtk4::Widget| {
            w.compute_bounds(&self.scroller)
                .map_or("-".to_owned(), |b| {
                    format!("y {:.0} h {:.0}", b.y(), b.height())
                })
        };
        let mut rows = Vec::new();
        let mut child = self.list.last_child();
        while let Some(c) = child.filter(|_| rows.len() < 3) {
            let (_, natural, _, _) = c.measure(gtk4::Orientation::Vertical, self.list.width());
            rows.push(format!(
                "{} vis {} [{}] alloc h {} nat {}",
                c.css_classes().join("."),
                c.is_visible(),
                rect(&c),
                c.height(),
                natural
            ));
            child = c.prev_sibling();
        }
        let pair = |a: &gtk4::Widget, b: &gtk4::Widget| {
            a.compute_bounds(b)
                .map_or("-".to_owned(), |r| format!("{:.0}", r.y()))
        };
        let drawn = match self.scroller.child() {
            Some(viewport) => viewport
                .first_child()
                .map_or("-".to_owned(), |clamp| pair(&clamp, &viewport)),
            None => "-".to_owned(),
        };
        let offsets = format!("ticks {} | content drawn at y {drawn}", self.ticks.get());
        format!(
            "{offsets} | value {:.0} page {:.0} upper {:.0} end {:.0} | scroller {} list {} [{}] clamp {} | {}",
            adj.value(),
            adj.page_size(),
            adj.upper(),
            adj.upper() - adj.page_size(),
            self.scroller.height(),
            self.list.height(),
            rect(self.list.upcast_ref()),
            content,
            rows.join(" ; ")
        )
    }

    /// Calls `changed` after each layout that gave the conversation another height.
    pub fn connect_height(&self, changed: impl Fn() + 'static) {
        let changed = Rc::new(changed);
        let adj = self.scroller.vadjustment();
        adj.connect_page_size_notify(move |_| {
            let changed = changed.clone();
            glib::idle_add_local_once(move || changed());
        });
    }

    pub fn widget(&self) -> &gtk4::Overlay {
        &self.root
    }

    /// Runs `f` on the model while nothing is changing it.
    fn with_model<R>(&self, f: impl FnOnce(&Transcript) -> R) -> Option<R> {
        let model = self.model.borrow().upgrade()?;
        let model = model.try_borrow().ok()?;
        Some(f(&model))
    }

    /// Returns the text selected across rows, or its beginning once longer than `enough` bytes.
    pub fn selected_text(&self, enough: usize) -> Option<String> {
        self.selection
            .text(enough)
            .or_else(|| self.selection.parked_text(enough))
            .filter(|text| !text.trim().is_empty())
    }

    /// Returns the selection across rows, for tests.
    #[cfg(test)]
    pub fn selection(&self) -> &Rc<Selection> {
        &self.selection
    }

    /// Returns whether the view stays put for the pointer, for tests.
    #[cfg(test)]
    pub fn is_held(&self) -> bool {
        self.holding.get()
    }

    /// Checks the selection after the item `id` changed.
    fn recheck_selection(&self, model: &Transcript, id: &str) {
        if !self.selection.is_kept() {
            return;
        }
        let mut top = id;
        while let Some(parent) = model.get(top).and_then(|item| item.parent.as_deref()) {
            top = parent;
        }
        self.selection.row_changed(top);
    }

    /// Builds a row and its shown children without keeping them.
    fn build_copy(model: &Transcript, id: &str) -> Option<gtk4::Widget> {
        let item = model.get(id)?;
        let sink: RowSink = Rc::new(|_| {});
        let row = Row::build(item, &sink);
        if let Some(children) = row.children_box() {
            let from = item.children.len().saturating_sub(CHILD_CAP);
            for child in &item.children[from..] {
                if let Some(widget) = Self::build_copy(model, child) {
                    children.append(&widget);
                }
            }
        }
        Some(row.widget())
    }

    /// Moves the view itself.
    fn move_to(&self, value: f64) {
        #[cfg(test)]
        self.moves.set(self.moves.get() + 1);
        let adj = self.scroller.vadjustment();
        self.own_move.set(true);
        adj.set_value(value);
        self.own_move.set(false);
        self.last_value.set(adj.value());
        self.last_upper.set(adj.upper());
        self.last_page.set(adj.page_size());
    }

    /// Moves the value to the bottom while following, or to the place to restore.
    fn settle(&self) {
        #[cfg(test)]
        self.settles.set(self.settles.get() + 1);
        let adj = self.scroller.vadjustment();
        let pending = self.jump_to.borrow().clone();
        if let Some(id) = pending {
            let row = self.rows.borrow().get(&id).map(Row::widget);
            let waiting = match &row {
                Some(w) if self.opening(w) => {
                    self.jump_since.set(None);
                    return;
                }
                Some(w) if w.is_mapped() => !self.laid_out_at_value(&adj) || w.height() == 0,
                Some(_) => true,
                None => {
                    self.clear_jump();
                    self.reveal_after_jump.set(false);
                    false
                }
            };
            if waiting {
                if self.fill.borrow().is_some() || !self.scroller.is_mapped() {
                    self.jump_since.set(None);
                    return;
                }
                if !self.jump_gives_up(&id) {
                    return;
                }
            } else if let Some(w) = row.filter(|_| self.jump_to.borrow().is_some()) {
                self.clear_jump();
                let reveal = self.reveal_after_jump.replace(false);
                if let Some(bounds) = w.compute_bounds(&self.scroller) {
                    self.anchor.set(None);
                    self.restore_to.set(None);
                    self.move_to(self.jump_target(&adj, bounds.y(), reveal));
                    return;
                }
            }
            if adj.value() >= adj.upper() - adj.page_size() - 0.5 {
                self.stick.set(true);
            }
        }
        let end = adj.upper() - adj.page_size();
        if self.stick.get() && self.holding.get() {
            return;
        }
        if self.stick.get() {
            self.restore_to.set(None);
            self.evict_due.set(false);
            if adj.value() < end - 0.5 {
                self.move_to(end);
            }
        } else if let Some(target) = self.restore_to.take() {
            self.move_to(target);
            if self.evict_due.replace(false) {
                self.queue_evict_newer();
            }
        }
    }

    /// Queues a settle right after the current layout.
    fn queue_settle(self: &Rc<Self>) {
        if self.settle_queued.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_full(glib::Priority::HIGH_IDLE, move || {
            if let Some(view) = weak.upgrade() {
                view.settle_queued.set(false);
                view.settle();
            }
            glib::ControlFlow::Break
        });
    }

    /// Returns whether a move the view did not make is the user scrolling up.
    pub fn user_moved_up(now: Look, last: Look) -> bool {
        now.value < last.value - 0.5 && Self::user_moved(now, last)
    }

    /// Returns whether a move the view did not make is the user scrolling.
    pub fn user_moved(now: Look, last: Look) -> bool {
        (now.value - last.value).abs() > 0.5
            && (now.upper - last.upper).abs() < 0.5
            && (now.page - last.page).abs() < 0.5
    }

    fn connect_scrolling(self: &Rc<Self>) {
        let keys = gtk4::EventControllerKey::new();
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, _| {
            if matches!(key, gtk4::gdk::Key::Tab | gtk4::gdk::Key::ISO_Left_Tab) {
                let weak = weak.clone();
                glib::idle_add_local_once(move || {
                    if let Some(view) = weak.upgrade() {
                        if let Some(focus) = view.scroller.root().and_then(|r| r.focus()) {
                            if focus.is_ancestor(&view.list) {
                                view.reveal_widget(&focus);
                            }
                        }
                    }
                });
            }
            glib::Propagation::Proceed
        });
        self.scroller.add_controller(keys);
        let weak = Rc::downgrade(self);
        self.scroller.connect_map(move |_| {
            if let Some(view) = weak.upgrade() {
                view.on_mapped();
            }
        });
        if self.scroller.is_mapped() {
            self.on_mapped();
        }
        let weak = Rc::downgrade(self);
        self.scroller.connect_unmap(move |_| {
            if let Some(view) = weak.upgrade() {
                if let Some((clock, handler)) = view.layout_handler.borrow_mut().take() {
                    clock.disconnect(handler);
                }
                if let Some(tick) = view.tick.borrow_mut().take() {
                    tick.remove();
                }
            }
        });
        let adj = self.scroller.vadjustment();
        let weak = Rc::downgrade(self);
        adj.connect_value_changed(move |adj| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            if view.own_move.get() {
                return;
            }
            let now = Look {
                value: adj.value(),
                upper: adj.upper(),
                page: adj.page_size(),
            };
            let last = Look {
                value: view.last_value.replace(now.value),
                upper: view.last_upper.replace(now.upper),
                page: view.last_page.replace(now.page),
            };
            if Self::user_moved(now, last) {
                view.clear_jump();
                view.reveal_after_jump.set(false);
            }
            if Self::user_moved_up(now, last) {
                view.stick.set(false);
            } else if now.value > last.value && now.value + now.page >= now.upper - STICK_SLOP {
                if view.tail.get() > 0 {
                    view.queue_load_newer();
                } else {
                    view.stick.set(true);
                    view.jump.set_visible(false);
                }
            }
        });
        let weak = Rc::downgrade(self);
        let on_size = move |adj: &gtk4::Adjustment| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            view.queue_settle();
            if let Some(from_end) = view.anchor.take() {
                if !view.stick.get() {
                    view.restore_to.set(Some((adj.upper() - from_end).max(0.0)));
                }
            }
            view.last_upper.set(adj.upper());
            view.last_page.set(adj.page_size());
        };
        adj.connect_upper_notify(on_size.clone());
        adj.connect_page_size_notify(on_size);
        let weak = Rc::downgrade(self);
        self.jump.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.scroll_to_end();
            }
        });
    }

    /// Starts the backstop tick and the post-layout settle when the scroller is shown.
    fn on_mapped(self: &Rc<Self>) {
        if self.tick.borrow().is_none() {
            *self.tick.borrow_mut() = Some(self.add_tick());
        }
        if self.layout_handler.borrow().is_some() {
            return;
        }
        let Some(clock) = self.scroller.frame_clock() else {
            return;
        };
        let weak = Rc::downgrade(self);
        let handler = clock.connect_local("layout", true, move |_| {
            if let Some(view) = weak.upgrade() {
                view.settle();
            }
            None
        });
        *self.layout_handler.borrow_mut() = Some((clock, handler));
    }

    /// Adds a per-frame tick that settles content without a size notification.
    fn add_tick(self: &Rc<Self>) -> gtk4::TickCallbackId {
        let weak = Rc::downgrade(self);
        self.scroller.add_tick_callback(move |_, _| {
            let Some(view) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            #[cfg(test)]
            view.ticks.set(view.ticks.get() + 1);
            view.settle();
            glib::ControlFlow::Continue
        })
    }

    /// Connects the "scrolled to the top" edge to loading older rows.
    pub fn connect_load_older(self: &Rc<Self>, model: Rc<RefCell<Transcript>>) {
        *self.model.borrow_mut() = Rc::downgrade(&model);
        let weak = Rc::downgrade(self);
        let weak_model = Rc::downgrade(&model);
        self.scroller.connect_edge_reached(move |_, pos| {
            if pos != gtk4::PositionType::Top {
                return;
            }
            let (Some(view), Some(model)) = (weak.upgrade(), weak_model.upgrade()) else {
                return;
            };
            super::once_beside_redraws(move || {
                if !view.stick.get() {
                    view.load_older(&model.borrow());
                }
            });
        });
        let weak = Rc::downgrade(self);
        let weak_model = Rc::downgrade(&model);
        self.scroller
            .vadjustment()
            .connect_value_changed(move |adj| {
                let at_bottom = adj.value() + adj.page_size() >= adj.upper() - 1.0;
                if !at_bottom {
                    return;
                }
                if let (Some(view), Some(model)) = (weak.upgrade(), weak_model.upgrade()) {
                    if let Ok(m) = model.try_borrow() {
                        if view.stick.get() {
                            view.build_all_later(&m);
                        }
                        view.trim(&m);
                    }
                }
            });
    }

    pub fn scroll_to_end(&self) {
        self.clear_jump();
        self.reveal_after_jump.set(false);
        self.stick.set(true);
        self.anchor.set(None);
        self.restore_to.set(None);
        self.jump.set_visible(false);
        if self.tail.get() > 0 || !self.later.borrow().is_empty() {
            self.build_tail();
        }
        let adj = self.scroller.vadjustment();
        self.move_to(adj.upper() - adj.page_size());
    }

    /// Builds the unbuilt rows at the end.
    fn build_tail(&self) {
        let Some(model) = self.model.borrow().upgrade() else {
            return;
        };
        if let Ok(model) = model.try_borrow() {
            self.build_tail_of(&model);
        };
    }

    fn build_tail_of(&self, model: &Transcript) {
        self.build_all_later(model);
        if self.tail.get() > WINDOW && self.may_start_over(model) {
            if let Some(this) = self.this.upgrade() {
                this.reset(model);
                return;
            }
        }
        let order = model.order();
        for id in &order[order.len() - self.tail.get()..] {
            if let Some(w) = self.build_tree(model, id) {
                self.list.append(&w);
            }
        }
        self.tail.set(0);
        self.trim(model);
    }

    /// Whether keyboard focus is on a row of the transcript.
    fn focus_in_list(&self) -> bool {
        self.list
            .root()
            .and_then(|r| r.focus())
            .is_some_and(|f| f.is_ancestor(&self.list))
    }

    /// Builds the next page of the tail on idle.
    fn queue_load_newer(&self) {
        if self.newer_queued.replace(true) {
            return;
        }
        let weak = self.this.clone();
        super::once_beside_redraws(move || {
            let Some(view) = weak.upgrade() else {
                return;
            };
            view.newer_queued.set(false);
            let Some(model) = view.model.borrow().upgrade() else {
                return;
            };
            if let Ok(model) = model.try_borrow() {
                view.load_newer(&model);
            };
        });
    }

    /// Materialises up to [`PAGE`] rows of the tail, below the built ones.
    fn load_newer(&self, model: &Transcript) {
        let tail = self.tail.get();
        if tail == 0 {
            return;
        }
        let order = model.order();
        let start = order.len() - tail;
        let end = (start + PAGE).min(order.len());
        for id in &order[start..end] {
            if let Some(w) = self.build_tree(model, id) {
                self.list.append(&w);
            }
        }
        self.tail.set(order.len() - end);
        tracing::debug!(
            tail = order.len() - end,
            "chat transcript: loaded newer rows"
        );
        self.evict_older(model);
    }

    /// The top and bottom of `row` in the scrolled content, as last laid out.
    fn extent(&self, row: &gtk4::Widget) -> Option<(f64, f64)> {
        let content = self.scroller.child()?.first_child()?;
        let bounds = row.compute_bounds(&content)?;
        (bounds.height() > 0.0).then(|| {
            let top = f64::from(bounds.y());
            (top, top + f64::from(bounds.height()))
        })
    }

    /// Takes the newest built rows below the visible area down into the tail.
    fn evict_newer(&self, model: &Transcript) {
        if self.stick.get() {
            return;
        }
        if self.anchor.get().is_some() || self.restore_to.get().is_some() {
            self.evict_due.set(true);
            return;
        }
        let adj = self.scroller.vadjustment();
        let edge = adj.value() + adj.page_size();
        let order = model.order();
        let first = self.first.get();
        let mut end = order.len() - self.tail.get();
        while self.rows.borrow().len() > ROW_BUDGET && end > first + FIRST_PAINT {
            let id = &order[end - 1];
            if self.protected(model, id) {
                break;
            }
            let widget = self.rows.borrow().get(id).map(Row::widget);
            if let Some(w) = widget {
                if self.extent(&w).is_some_and(|(top, _)| top <= edge) {
                    break;
                }
                self.list.remove(&w);
            }
            self.unregister_tree(model, id);
            end -= 1;
        }
        self.tail.set(order.len() - end);
        if end < order.len() {
            self.jump.set_visible(true);
        }
    }

    fn queue_evict_newer(&self) {
        let weak = self.this.clone();
        super::once_beside_redraws(move || {
            let Some(view) = weak.upgrade() else {
                return;
            };
            let Some(model) = view.model.borrow().upgrade() else {
                return;
            };
            if let Ok(model) = model.try_borrow() {
                view.evict_newer(&model);
            };
        });
    }

    /// Takes the oldest built rows above the visible area down.
    fn evict_older(&self, model: &Transcript) {
        if self.stick.get() {
            return;
        }
        let adj = self.scroller.vadjustment();
        let value = adj.value();
        let order = model.order();
        let end = order.len() - self.tail.get();
        let first = self.first.get();
        let top_of = |at: usize| {
            let widget = self.rows.borrow().get(&order[at]).map(Row::widget)?;
            self.extent(&widget)
        };
        let Some((before, _)) = (first < end).then(|| top_of(first)).flatten() else {
            return;
        };
        let mut at = first;
        let mut after = before;
        while self.rows.borrow().len() > ROW_BUDGET && at + FIRST_PAINT < end {
            let id = &order[at];
            if self.protected(model, id) || top_of(at).is_none_or(|(_, bottom)| bottom > value) {
                break;
            }
            let Some((next, _)) = top_of(at + 1) else {
                break;
            };
            let widget = self.rows.borrow().get(id).map(Row::widget);
            if let Some(w) = widget {
                self.list.remove(&w);
            }
            self.unregister_tree(model, id);
            after = next;
            at += 1;
        }
        if at == first {
            return;
        }
        self.first.set(at);
        self.move_to((value - (after - before)).max(0.0));
    }

    /// Scrolls the transcript to the row for `id`, or to the end if not found.
    pub fn scroll_to_card(&self, id: &str) {
        self.clear_jump();
        self.reveal_after_jump.set(false);
        let opened = self.open_ancestors(id);
        if opened || !self.rows.borrow().contains_key(id) {
            if !self.rows.borrow().contains_key(id)
                && !(self.finish_fill() && self.rows.borrow().contains_key(id))
            {
                self.build_for(id);
            }
            if self.rows.borrow().contains_key(id) {
                self.stick.set(false);
                self.anchor.set(None);
                self.restore_to.set(None);
                self.jump_since.set(None);
                *self.jump_to.borrow_mut() = Some(id.to_owned());
                return;
            }
        }
        if self.rows.borrow().contains_key(id) {
            self.stick.set(false);
            self.anchor.set(None);
            self.restore_to.set(None);
            self.jump_since.set(None);
            *self.jump_to.borrow_mut() = Some(id.to_owned());
            return;
        }
        self.scroll_to_end();
    }

    /// Expands every collapsed card `id` sits in and returns whether any was collapsed.
    fn open_ancestors(&self, id: &str) -> bool {
        let Some(model) = self.model.borrow().upgrade() else {
            return false;
        };
        let closed: Vec<ItemId> = {
            let Ok(m) = model.try_borrow() else {
                return false;
            };
            let mut closed = Vec::new();
            let mut next = m.get(id).and_then(|i| i.parent.clone());
            while let Some(parent) = next {
                let item = m.get(&parent);
                if item.is_some_and(|i| !i.expanded) {
                    closed.push(parent.clone());
                }
                next = item.and_then(|i| i.parent.clone());
            }
            closed
        };
        if closed.is_empty() {
            return false;
        }
        let Ok(mut m) = model.try_borrow_mut() else {
            return false;
        };
        for card in &closed {
            m.set_expanded(card, true);
        }
        drop(m);
        if let Ok(m) = model.try_borrow() {
            for card in &closed {
                if let (Some(item), Some(row)) = (m.get(card), self.rows.borrow().get(card)) {
                    row.update(item);
                }
            }
        }
        true
    }

    /// Returns whether the content is allocated at the adjustment's scroll position.
    fn laid_out_at_value(&self, adj: &gtk4::Adjustment) -> bool {
        #[cfg(test)]
        if self.never_laid_out.get() {
            return false;
        }
        let Some(viewport) = self.scroller.child() else {
            return true;
        };
        let Some(content) = viewport.first_child() else {
            return true;
        };
        content
            .compute_bounds(&viewport)
            .is_none_or(|b| (f64::from(b.y()) + adj.value()).abs() < 1.0)
    }

    /// Ends the pending jump without moving.
    fn clear_jump(&self) {
        self.jump_to.take();
        self.jump_since.set(None);
    }

    const JUMP_PATIENCE_US: i64 = 2_000_000;

    /// Returns the frame clock's time in microseconds.
    fn clock_us(&self) -> Option<i64> {
        let now = self.scroller.frame_clock()?.frame_time();
        #[cfg(test)]
        let now = now + self.clock_offset.get();
        Some(now)
    }

    /// Returns whether a pending jump has waited long enough and is dropped.
    fn jump_gives_up(&self, id: &str) -> bool {
        let Some(now) = self.clock_us() else {
            return false;
        };
        match self.jump_since.get() {
            None => {
                self.jump_since.set(Some(now));
                false
            }
            Some(since) if now - since > Self::JUMP_PATIENCE_US => {
                tracing::debug!(
                    id,
                    waited_ms = (now - since) / 1000,
                    "chat transcript: gave up a jump"
                );
                self.clear_jump();
                self.reveal_after_jump.set(false);
                true
            }
            Some(_) => false,
        }
    }

    /// Returns whether the card `widget` sits in is still opening.
    fn opening(&self, widget: &gtk4::Widget) -> bool {
        let mut at = widget.parent();
        while let Some(w) = at.filter(|w| w != self.list.upcast_ref::<gtk4::Widget>()) {
            if let Some(r) = w.downcast_ref::<gtk4::Revealer>() {
                if r.reveals_child() && !r.is_child_revealed() {
                    return true;
                }
            }
            at = w.parent();
        }
        false
    }

    /// Returns where the view goes to show a card at `y`.
    fn card_target(adj: &gtk4::Adjustment, y: f32) -> f64 {
        Self::clamp_value(adj, adj.value() + f64::from(y) - 40.0)
    }

    fn clamp_value(adj: &gtk4::Adjustment, value: f64) -> f64 {
        value.clamp(
            adj.lower(),
            (adj.upper() - adj.page_size()).max(adj.lower()),
        )
    }

    /// Returns the scroll target for a pending jump.
    fn jump_target(&self, adj: &gtk4::Adjustment, y: f32, reveal_focus: bool) -> f64 {
        let target = Self::card_target(adj, y);
        let focus = reveal_focus
            .then(|| self.scroller.root().and_then(|r| r.focus()))
            .flatten()
            .filter(|f| f.is_ancestor(&self.list))
            .and_then(|f| f.compute_bounds(&self.scroller));
        match focus {
            Some(b) => {
                let bottom = adj.value() + f64::from(b.y() + b.height());
                if bottom + 16.0 > target + adj.page_size() {
                    Self::clamp_value(adj, bottom + 16.0 - adj.page_size())
                } else {
                    target
                }
            }
            None => target,
        }
    }

    /// Reveals and focuses a card's first pending choice and returns whether it could.
    pub fn focus_pending_card(&self, id: &str) -> bool {
        self.scroll_to_card(id);
        let focused = self
            .rows
            .borrow()
            .get(id)
            .is_some_and(Row::focus_pending_action);
        if focused {
            if self.jump_to.borrow().is_some() {
                self.reveal_after_jump.set(true);
            } else if let Some(focus) = self.scroller.root().and_then(|r| r.focus()) {
                self.reveal_widget(&focus);
            }
        }
        focused
    }

    /// Opens the changes region in a deterministic in-memory demo fixture.
    pub(crate) fn expand_demo_changes(&self, id: &str) {
        if let Some(Row::Tool(card)) = self.rows.borrow().get(id) {
            card.set_changes_expanded(true);
        }
    }

    fn reveal_widget(&self, widget: &gtk4::Widget) {
        let Some(bounds) = widget.compute_bounds(&self.scroller) else {
            return;
        };
        let adj = self.scroller.vadjustment();
        let top = f64::from(bounds.y());
        let bottom = top + f64::from(bounds.height());
        let target = if top < 0.0 {
            Some(adj.value() + top)
        } else if bottom > adj.page_size() {
            Some(adj.value() + bottom - adj.page_size())
        } else {
            None
        };
        if let Some(target) = target {
            self.stick.set(false);
            self.move_to(target.clamp(
                adj.lower(),
                (adj.upper() - adj.page_size()).max(adj.lower()),
            ));
        }
    }

    /// Rebuilds everything from the model.
    pub fn reset(self: &Rc<Self>, model: &Transcript) {
        if let Some(fill) = self.fill.take() {
            fill.remove();
        }
        self.clear_jump();
        self.reveal_after_jump.set(false);
        self.clear_rows();
        let order = model.order();
        let first = order.len().saturating_sub(FIRST_PAINT);
        self.first.set(first);
        for id in &order[first..] {
            if let Some(w) = self.build_tree(model, id) {
                self.list.append(&w);
            }
        }
        self.empty.set_visible(order.is_empty());
        self.stick.set(true);
        if first > order.len().saturating_sub(WINDOW) {
            self.queue_fill();
        }
    }

    /// Fills the window up to its row count one step per idle.
    fn queue_fill(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        let started = Instant::now();
        let source = glib::idle_add_local_full(glib::Priority::DEFAULT_IDLE, move || {
            let Some(view) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let Some(model) = view.model.borrow().upgrade() else {
                view.fill.take();
                return glib::ControlFlow::Break;
            };
            let Ok(model) = model.try_borrow() else {
                return glib::ControlFlow::Continue;
            };
            if !view.fill_step(&model, FILL_BUDGET) {
                return glib::ControlFlow::Continue;
            }
            view.fill.take();
            tracing::debug!(
                ms = started.elapsed().as_millis() as u64,
                "chat transcript: filled the window"
            );
            glib::ControlFlow::Break
        });
        *self.fill.borrow_mut() = Some(source);
    }

    /// Prepends older rows until the window is full or `budget` is spent; returns whether it is full.
    fn fill_step(&self, model: &Transcript, budget: Duration) -> bool {
        let order = model.order();
        let target = (order.len() - self.tail.get()).saturating_sub(WINDOW);
        let full =
            |view: &Self| view.first.get() <= target || view.rows.borrow().len() >= ROW_BUDGET;
        if full(self) {
            return true;
        }
        let started = Instant::now();
        self.hold_place();
        let mut pin = self.pin_index(model);
        while !full(self) && started.elapsed() < budget {
            let first = self.first.get() - 1;
            self.prepend_at(model, first, &mut pin);
            self.first.set(first);
        }
        full(self)
    }

    /// Builds the rest of the window now and returns whether a fill was pending.
    fn finish_fill(&self) -> bool {
        let Some(fill) = self.fill.take() else {
            return false;
        };
        fill.remove();
        if let Some(model) = self.model.borrow().upgrade() {
            if let Ok(model) = model.try_borrow() {
                self.fill_step(&model, Duration::MAX);
            }
        }
        true
    }

    /// Keeps the viewport where it is before rows are prepended.
    fn hold_place(&self) {
        let adj = self.scroller.vadjustment();
        self.anchor.set(Some(adj.upper() - adj.value()));
    }

    /// Builds a row and its nested children.
    fn build_tree(&self, model: &Transcript, id: &str) -> Option<gtk4::Widget> {
        let item = model.get(id)?;
        let row = Row::build(item, &self.sink);
        row.allow_comments();
        let widget = row.widget();
        if let Some(children) = row.children_box() {
            let from = if self.uncapped.borrow().contains(id) {
                0
            } else {
                item.children.len().saturating_sub(CHILD_CAP)
            };
            if from > 0 {
                let button = self.earlier_button(id, from);
                children.append(&button);
                self.earlier
                    .borrow_mut()
                    .insert(id.to_owned(), (from, button));
            }
            for child in &item.children[from..] {
                if let Some(w) = self.build_tree(model, child) {
                    children.append(&w);
                }
            }
        }
        self.rows.borrow_mut().insert(id.to_owned(), row);
        Some(widget)
    }

    fn unregister_tree(&self, model: &Transcript, id: &str) {
        self.rows.borrow_mut().remove(id);
        self.earlier.borrow_mut().remove(id);
        self.later.borrow_mut().remove(id);
        self.uncapped.borrow_mut().remove(id);
        if let Some(item) = model.get(id) {
            for child in &item.children {
                self.unregister_tree(model, child);
            }
        }
    }

    /// Takes every row down.
    fn clear_rows(&self) {
        for (_, row) in self.rows.borrow_mut().drain() {
            if row.widget().parent().as_ref() == Some(self.list.upcast_ref()) {
                self.list.remove(&row.widget());
            }
        }
        self.earlier.borrow_mut().clear();
        self.later.borrow_mut().clear();
        self.uncapped.borrow_mut().clear();
        self.pinned.take();
        self.tail.set(0);
    }

    /// The pinned row's index in the order and its widget.
    fn pin_index(&self, model: &Transcript) -> Option<(usize, gtk4::Widget)> {
        let id = self.pinned.borrow().clone()?;
        let widget = self.rows.borrow().get(&id).map(Row::widget)?;
        let at = model.order().iter().position(|o| *o == id)?;
        Some((at, widget))
    }

    /// Builds the top-level row at `index` just above the window.
    fn prepend_at(
        &self,
        model: &Transcript,
        index: usize,
        pin: &mut Option<(usize, gtk4::Widget)>,
    ) {
        match pin {
            Some((at, _)) if *at == index => {
                self.pinned.take();
                *pin = None;
            }
            Some((at, under)) if *at < index => {
                if let Some(w) = self.build_tree(model, &model.order()[index]) {
                    self.list.insert_child_after(&w, Some(&*under));
                }
            }
            _ => {
                if let Some(w) = self.build_tree(model, &model.order()[index]) {
                    self.list.prepend(&w);
                }
            }
        }
    }

    /// The pinned row goes once focus has left it.
    fn release_pin(&self, model: &Transcript) {
        let Some(id) = self.pinned.borrow().clone() else {
            return;
        };
        if self.holds_focus(&id) {
            return;
        }
        self.pinned.take();
        let widget = self.rows.borrow().get(&id).map(Row::widget);
        if let Some(w) = widget {
            self.list.remove(&w);
        }
        self.unregister_tree(model, &id);
    }

    /// The button above a card's built children that builds the `count` earlier ones.
    fn earlier_button(&self, id: &str, count: usize) -> gtk4::Button {
        let button = gtk4::Button::new();
        button.add_css_class("flat");
        button.add_css_class("earlier-steps");
        button.set_halign(gtk4::Align::Start);
        Self::set_earlier_count(&button, count);
        let weak = self.this.clone();
        let id = id.to_owned();
        button.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.show_earlier(&id);
            }
        });
        button
    }

    fn set_earlier_count(button: &gtk4::Button, count: usize) {
        Self::set_step_count(button, count, "earlier");
    }

    /// Words a step button as "3 earlier steps" or "1 later step".
    fn set_step_count(button: &gtk4::Button, count: usize, which: &str) {
        let steps = if count == 1 { "step" } else { "steps" };
        button.set_label(&format!("{count} {which} {steps}"));
        button.set_tooltip_text(Some(if which == "later" {
            "Show the steps after these"
        } else {
            "Show the steps before these"
        }));
        button.update_property(&[gtk4::accessible::Property::Label(&format!(
            "Show {count} {which} {steps}"
        ))]);
    }

    /// Builds the button that builds the children that arrived since.
    fn later_button(&self, id: &str, count: usize) -> gtk4::Button {
        let button = gtk4::Button::new();
        button.add_css_class("flat");
        button.add_css_class("later-steps");
        button.set_halign(gtk4::Align::Start);
        Self::set_step_count(&button, count, "later");
        let weak = self.this.clone();
        let id = id.to_owned();
        button.connect_clicked(move |_| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            let Some(model) = view.model.borrow().upgrade() else {
                return;
            };
            if let Ok(model) = model.try_borrow() {
                view.build_later(&model, &id, false);
            };
        });
        button
    }

    /// Builds the children of card `id` that waited under its "later steps" button.
    fn build_later(&self, model: &Transcript, id: &str, compact: bool) {
        let Some((count, button)) = self.later.borrow_mut().remove(id) else {
            return;
        };
        let (Some(item), Some(children)) = (
            model.get(id),
            self.rows
                .borrow()
                .get(id)
                .and_then(|r| r.children_box().cloned()),
        ) else {
            return;
        };
        let n = item.children.len();
        let start = n.saturating_sub(count);
        let from = self.earlier.borrow().get(id).map_or(0, |(from, _)| *from);
        let built = &item.children[from.min(start)..start];
        let had_focus = button.is_focus();
        let start_over = compact
            && !had_focus
            && !self.uncapped.borrow().contains(id)
            && count >= CHILD_CAP
            && !built.iter().any(|c| self.protected(model, c));
        if start_over {
            for child in built {
                let widget = self.rows.borrow().get(child).map(Row::widget);
                if let Some(w) = widget {
                    children.remove(&w);
                }
                self.unregister_tree(model, child);
            }
            children.remove(&button);
            let from = n - CHILD_CAP;
            for child in &item.children[from..] {
                if let Some(w) = self.build_tree(model, child) {
                    children.append(&w);
                }
            }
            let mut earlier = self.earlier.borrow_mut();
            match earlier.get_mut(id) {
                Some(entry) => {
                    entry.0 = from;
                    Self::set_earlier_count(&entry.1, from);
                }
                None => {
                    let button = self.earlier_button(id, from);
                    children.prepend(&button);
                    earlier.insert(id.to_owned(), (from, button));
                }
            }
            return;
        }
        let mut first = None;
        for child in &item.children[start..] {
            if let Some(w) = self.build_tree(model, child) {
                children.insert_child_after(&w, button.prev_sibling().as_ref());
                first.get_or_insert(w);
            }
        }
        if had_focus {
            if let Some(w) = &first {
                w.child_focus(gtk4::DirectionType::TabForward);
            }
        }
        children.remove(&button);
        if compact {
            self.cap_children(model, id);
        }
    }

    /// Builds every card's waiting steps.
    fn build_all_later(&self, model: &Transcript) {
        let cards: Vec<ItemId> = self.later.borrow().keys().cloned().collect();
        for card in cards {
            self.build_later(model, &card, true);
        }
    }

    /// Builds all of a card's earlier children and keeps focus on the first.
    fn show_earlier(&self, id: &str) {
        let Some(model) = self.model.borrow().upgrade() else {
            return;
        };
        let Ok(model) = model.try_borrow() else {
            return;
        };
        self.uncapped.borrow_mut().insert(id.to_owned());
        self.build_earlier(&model, id, 0);
    }

    /// Builds the children of card `id` up to its first built one and returns the first row built.
    fn build_earlier(&self, model: &Transcript, id: &str, to: usize) -> Option<gtk4::Widget> {
        let (from, button) = self
            .earlier
            .borrow()
            .get(id)
            .map(|(from, button)| (*from, button.clone()))?;
        let item = model.get(id)?;
        let children = self
            .rows
            .borrow()
            .get(id)
            .and_then(|r| r.children_box().cloned())?;
        let from = from.min(item.children.len());
        let mut after: gtk4::Widget = button.clone().upcast();
        let mut first = None;
        for child in &item.children[to.min(from)..from] {
            if let Some(w) = self.build_tree(model, child) {
                children.insert_child_after(&w, Some(&after));
                after = w.clone();
                first.get_or_insert(w);
            }
        }
        if to == 0 {
            if button.is_focus() {
                if let Some(w) = &first {
                    w.child_focus(gtk4::DirectionType::TabForward);
                }
            }
            self.earlier.borrow_mut().remove(id);
            children.remove(&button);
        } else if let Some(entry) = self.earlier.borrow_mut().get_mut(id) {
            entry.0 = to;
            Self::set_earlier_count(&entry.1, to);
        }
        first
    }

    /// Keeps a capped card at its newest built children after one was added.
    fn cap_children(&self, model: &Transcript, id: &str) {
        if self.uncapped.borrow().contains(id) {
            return;
        }
        let (Some(item), Some(children)) = (
            model.get(id),
            self.rows
                .borrow()
                .get(id)
                .and_then(|r| r.children_box().cloned()),
        ) else {
            return;
        };
        let mut from = self.earlier.borrow().get(id).map_or(0, |(from, _)| *from);
        let later = self.later.borrow().get(id).map_or(0, |(n, _)| *n);
        while item.children.len().saturating_sub(from + later) > CHILD_CAP {
            let oldest = &item.children[from];
            let widget = self.rows.borrow().get(oldest).map(Row::widget);
            if let Some(w) = &widget {
                if self.moves_view(w) || self.protected(model, oldest) {
                    break;
                }
                children.remove(w);
            }
            self.unregister_tree(model, oldest);
            from += 1;
        }
        let mut earlier = self.earlier.borrow_mut();
        match earlier.get_mut(id) {
            Some(entry) => {
                entry.0 = from;
                Self::set_earlier_count(&entry.1, from);
            }
            None if from > 0 => {
                let button = self.earlier_button(id, from);
                children.prepend(&button);
                earlier.insert(id.to_owned(), (from, button));
            }
            None => {}
        }
    }

    /// Returns whether taking `widget` out would move what the user sees.
    fn moves_view(&self, widget: &gtk4::Widget) -> bool {
        if self.stick.get() || !widget.is_mapped() {
            return false;
        }
        widget
            .compute_bounds(&self.scroller)
            .is_some_and(|b| f64::from(b.y()) < f64::from(self.scroller.height()))
    }

    /// Returns whether the row for `id` must stay built.
    fn protected(&self, model: &Transcript, id: &str) -> bool {
        self.holds_focus(id) || Self::waits_on_user(model, id)
    }

    /// Returns whether the window may be taken down and built again elsewhere.
    fn may_start_over(&self, model: &Transcript) -> bool {
        !self.focus_in_list()
            && !self.rows.borrow().keys().any(|id| {
                model.get(id).is_some_and(|item| match &item.body {
                    Body::Approval(a) => a.state == ApprovalState::Pending,
                    Body::Question(q) => q.state == QuestionState::Pending,
                    Body::Form(f) => f.state == FormState::Pending,
                    _ => false,
                })
            })
    }

    /// Whether the row for `id`, or a widget in it, has keyboard focus.
    fn holds_focus(&self, id: &str) -> bool {
        let focus = self.list.root().and_then(|r| r.focus());
        let row = self.rows.borrow().get(id).map(Row::widget);
        matches!((focus, row), (Some(focus), Some(row)) if focus == row || focus.is_ancestor(&row))
    }

    /// Returns whether `id` or an item inside it waits on the user.
    fn waits_on_user(model: &Transcript, id: &str) -> bool {
        fn pending(model: &Transcript, id: &str) -> bool {
            let Some(item) = model.get(id) else {
                return false;
            };
            let waiting = match &item.body {
                Body::Approval(a) => a.state == ApprovalState::Pending,
                Body::Question(q) => q.state == QuestionState::Pending,
                Body::Form(f) => f.state == FormState::Pending,
                _ => false,
            };
            waiting || item.children.iter().any(|c| pending(model, c))
        }
        pending(model, id)
    }

    /// Builds what a jump to `id` needs.
    fn build_for(&self, id: &str) {
        let Some(model) = self.model.borrow().upgrade() else {
            return;
        };
        let Ok(model) = model.try_borrow() else {
            return;
        };
        let mut chain = vec![id.to_owned()];
        let mut item = model.get(id);
        while let Some(parent) = item.and_then(|i| i.parent.clone()) {
            item = model.get(&parent);
            chain.push(parent);
        }
        chain.reverse();
        if !self.rows.borrow().contains_key(&chain[0]) {
            let Some(index) = model.order().iter().position(|o| *o == chain[0]) else {
                return;
            };
            self.build_window_at(&model, index);
        }
        for pair in chain.windows(2) {
            let (card, child) = (&pair[0], &pair[1]);
            if self.rows.borrow().contains_key(child) {
                continue;
            }
            let at = model
                .get(card)
                .and_then(|c| c.children.iter().position(|x| x == child));
            let Some(at) = at else {
                return;
            };
            let waiting = self.later.borrow().get(card).map_or(0, |(n, _)| *n);
            let n = model.get(card).map_or(0, |c| c.children.len());
            if at + waiting >= n && waiting > 0 {
                self.build_later(&model, card, true);
            }
            if !self.rows.borrow().contains_key(child) {
                self.build_earlier(&model, card, at);
            }
        }
    }

    /// Makes the top-level item at `index` part of the window.
    fn build_window_at(&self, model: &Transcript, index: usize) {
        let order = model.order();
        let first = self.first.get();
        let end = order.len() - self.tail.get();
        let keep = !self.may_start_over(model);
        if index >= end && (index - end < WINDOW || keep) {
            for id in &order[end..=index] {
                if let Some(w) = self.build_tree(model, id) {
                    self.list.append(&w);
                }
            }
            self.tail.set(order.len() - index - 1);
            return;
        }
        if index < first && (first - index <= WINDOW || keep) {
            let mut pin = self.pin_index(model);
            for at in (index..first).rev() {
                self.prepend_at(model, at, &mut pin);
            }
            self.first.set(index);
            return;
        }
        self.clear_rows();
        let mut end = index;
        while end < order.len()
            && (end - index < FIRST_PAINT
                || (end - index < WINDOW && self.rows.borrow().len() < ROW_BUDGET))
        {
            if let Some(w) = self.build_tree(model, &order[end]) {
                self.list.append(&w);
            }
            end += 1;
        }
        self.first.set(index);
        self.tail.set(order.len() - end);
        self.jump.set_visible(self.tail.get() > 0);
    }

    /// Reads the window's bounds back from its first and last rows.
    fn resync_bounds(&self, model: &Transcript) {
        let order = model.order();
        let id_of = |w: Option<gtk4::Widget>| {
            let w = w?;
            self.rows
                .borrow()
                .iter()
                .find(|(_, row)| row.widget() == w)
                .map(|(id, _)| id.clone())
        };
        let position = |id: Option<String>| id.and_then(|id| order.iter().position(|o| *o == id));
        let pinned = self.pin_index(model).map(|(_, w)| w);
        let first = self
            .list
            .first_child()
            .filter(|w| Some(w) != pinned.as_ref())
            .or_else(|| self.list.first_child().and_then(|w| w.next_sibling()));
        match (
            position(id_of(first)),
            position(id_of(self.list.last_child())),
        ) {
            (Some(first), Some(last)) => {
                self.first.set(first);
                self.tail.set(order.len() - last - 1);
            }
            _ => {
                self.first.set(order.len());
                self.tail.set(0);
            }
        }
    }

    /// Puts `widget` into `container` where `id` sits among `siblings`.
    fn place(&self, container: &gtk4::Box, siblings: &[String], id: &str, widget: &gtk4::Widget) {
        if siblings.last().is_some_and(|s| s == id) {
            container.append(widget);
            return;
        }
        let pos = siblings.iter().position(|s| s == id);
        if pos.is_none_or(|p| p + 1 == siblings.len()) {
            container.append(widget);
            return;
        }
        let before = pos
            .and_then(|p| p.checked_sub(1))
            .and_then(|p| siblings.get(p))
            .and_then(|p| self.rows.borrow().get(p).map(Row::widget))
            .filter(|w| w.parent().as_ref() == Some(container.upcast_ref()));
        let button = container
            .first_child()
            .filter(|c| c.has_css_class("earlier-steps"));
        let pinned = || {
            let id = self.pinned.borrow().clone()?;
            self.rows
                .borrow()
                .get(&id)
                .map(Row::widget)
                .filter(|w| w.parent().as_ref() == Some(container.upcast_ref()))
        };
        match before.or(button).or_else(pinned) {
            Some(before) => container.insert_child_after(widget, Some(&before)),
            None => container.prepend(widget),
        }
    }

    /// Shows an item that was added to the model.
    pub fn added(&self, model: &Transcript, id: &str) {
        let Some(item) = model.get(id) else {
            return;
        };
        self.empty.set_visible(false);
        if matches!(item.body, Body::User { .. }) {
            self.selection.forget();
        }
        match &item.parent {
            Some(parent) => {
                let parent_box = self
                    .rows
                    .borrow()
                    .get(parent)
                    .and_then(|r| r.children_box().cloned());
                if let Some(children) = parent_box {
                    let siblings = model.get(parent).map_or(&[][..], |p| &p.children[..]);
                    let pos = if siblings.last().is_some_and(|s| s == id) {
                        siblings.len() - 1
                    } else {
                        siblings
                            .iter()
                            .position(|s| s == id)
                            .unwrap_or(siblings.len())
                    };
                    let later = self.later.borrow().get(parent).map(|(n, _)| *n);
                    if let Some(later) = later {
                        if let Some(entry) = self.later.borrow_mut().get_mut(parent) {
                            entry.0 = later + 1;
                            Self::set_step_count(&entry.1, later + 1, "later");
                        }
                        if self.stick.get() {
                            self.build_later(model, parent, true);
                        }
                        self.updated(model, parent);
                        if self.stick.get() {
                            self.trim(model);
                        }
                        return;
                    } else if pos + 1 == siblings.len()
                        && !self.stick.get()
                        && self.rows.borrow().len() >= ROW_BUDGET
                    {
                        let button = self.later_button(parent, 1);
                        children.append(&button);
                        self.later.borrow_mut().insert(parent.clone(), (1, button));
                        self.updated(model, parent);
                        self.jump.set_visible(true);
                        return;
                    }
                    let from = self.earlier.borrow().get(parent).map(|(from, _)| *from);
                    match from {
                        Some(from) if pos < from => {
                            if let Some(entry) = self.earlier.borrow_mut().get_mut(parent) {
                                entry.0 = from + 1;
                                Self::set_earlier_count(&entry.1, from + 1);
                            }
                        }
                        _ => {
                            if let Some(w) = self.build_tree(model, id) {
                                self.place(&children, siblings, id, &w);
                            }
                            self.cap_children(model, parent);
                        }
                    }
                    self.updated(model, parent);
                    if self.stick.get() {
                        self.trim(model);
                    }
                }
            }
            None => {
                let order = model.order();
                let pos = if order.last().is_some_and(|o| o == id) {
                    order.len() - 1
                } else {
                    order.iter().position(|o| o == id).unwrap_or(order.len())
                };
                if pos < self.first.get() {
                    self.first.set(self.first.get() + 1);
                    return;
                }
                let tail = self.tail.get();
                let in_tail = if tail > 0 {
                    pos + 1 + tail >= order.len()
                } else {
                    pos + 1 == order.len()
                        && !self.stick.get()
                        && self.rows.borrow().len() >= ROW_BUDGET
                };
                if in_tail {
                    self.tail.set(tail + 1);
                    if self.stick.get() {
                        self.build_tail_of(model);
                    } else {
                        self.jump.set_visible(true);
                    }
                    return;
                }
                if let Some(w) = self.build_tree(model, id) {
                    let before = pos
                        .checked_sub(1)
                        .and_then(|p| order.get(p))
                        .and_then(|p| model.get(p))
                        .map(|p| &p.body);
                    if let Some(class) = entrance(&item.body, before) {
                        w.add_css_class(class);
                        let row = w.downgrade();
                        glib::timeout_add_local_once(
                            Duration::from_millis(ENTRANCE_MS),
                            move || {
                                if let Some(row) = row.upgrade() {
                                    row.remove_css_class(class);
                                }
                            },
                        );
                    }
                    self.place(&self.list, order, id, &w);
                }
                if self.stick.get() {
                    self.trim(model);
                } else {
                    self.jump.set_visible(true);
                }
            }
        }
    }

    /// A materialised row, for GTK checks in tests.
    #[cfg(test)]
    pub fn with_row<R>(&self, id: &str, f: impl FnOnce(&Row) -> R) -> Option<R> {
        self.rows.borrow().get(id).map(f)
    }

    /// Hands a computed diff to the file-change card of item `id`.
    pub fn show_diff(&self, id: &str, reply: &crate::chat::DiffReply) {
        if let Some(Row::Tool(card)) = self.rows.borrow().get(id) {
            card.show_diff(reply);
        }
        self.with_model(|model| self.recheck_selection(model, id));
    }

    pub fn updated(&self, model: &Transcript, id: &str) {
        if let (Some(item), Some(row)) = (model.get(id), self.rows.borrow().get(id)) {
            row.update(item);
        }
        self.recheck_selection(model, id);
        if !self.stick.get() && model.order().last().map(String::as_str) == Some(id) {
            self.jump.set_visible(true);
        }
    }

    /// Handles an item removed from the transcript.
    pub fn removed(&self, model: &Transcript, id: &str) {
        let row = self.rows.borrow_mut().remove(id);
        self.earlier.borrow_mut().remove(id);
        self.later.borrow_mut().remove(id);
        self.uncapped.borrow_mut().remove(id);
        if self.pinned.borrow().as_deref() == Some(id) {
            self.pinned.take();
        }
        match row {
            Some(row) => row.widget().unparent(),
            None => self.resync_bounds(model),
        }
        self.recheck_selection(model, id);
    }

    /// Builds older top-level rows above the current window.
    pub fn load_older(&self, model: &Transcript) {
        let first = self.first.get();
        if first == 0 {
            return;
        }
        let new_first = first.saturating_sub(PAGE);
        self.hold_place();
        let mut pin = self.pin_index(model);
        for index in (new_first..first).rev() {
            self.prepend_at(model, index, &mut pin);
        }
        self.first.set(new_first);
        tracing::debug!(first = new_first, "chat transcript: loaded older rows");
        if self.rows.borrow().len() > ROW_BUDGET {
            self.evict_due.set(true);
        }
    }

    /// Drops the oldest rows beyond the window and row budget.
    fn trim(&self, model: &Transcript) {
        if self.tail.get() > 0 {
            return;
        }
        self.release_pin(model);
        let order = model.order();
        let first = self.first.get();
        let over_window = order.len().saturating_sub(first) > WINDOW + PAGE;
        let over_budget = self.rows.borrow().len() > ROW_BUDGET;
        if !over_window && !over_budget {
            return;
        }
        let keep = order.len().saturating_sub(FIRST_PAINT);
        let mut at = first;
        while at < keep {
            let needed = (over_window && order.len() - at > WINDOW)
                || (over_budget && self.rows.borrow().len() > ROW_BUDGET - PAGE);
            if !needed || Self::waits_on_user(model, &order[at]) {
                break;
            }
            if self.holds_focus(&order[at]) {
                if self.pinned.borrow().is_some() {
                    break;
                }
                *self.pinned.borrow_mut() = Some(order[at].clone());
                at += 1;
                continue;
            }
            let widget = self.rows.borrow().get(&order[at]).map(Row::widget);
            if let Some(w) = widget {
                self.list.remove(&w);
            }
            self.unregister_tree(model, &order[at]);
            at += 1;
        }
        self.first.set(at);
    }

    /// Runs [`Self::settle`] now (tests).
    #[cfg(test)]
    pub fn settle_now(&self) {
        self.settle();
    }

    /// Whether a jump is waiting to be placed.
    pub fn jump_pending(&self) -> bool {
        self.jump_to.borrow().is_some()
    }

    /// Whether the row for `id` is built and its top is within the visible area (tests).
    #[cfg(test)]
    pub fn row_in_view(&self, id: &str) -> bool {
        let page = self.scroller.vadjustment().page_size();
        self.rows
            .borrow()
            .get(id)
            .and_then(|row| row.widget().compute_bounds(&self.scroller))
            .is_some_and(|b| f64::from(b.y()) >= -1.0 && f64::from(b.y()) < page)
    }

    /// Whether the view is at the newest end of the transcript (tests).
    #[cfg(test)]
    pub fn at_end(&self) -> bool {
        let adj = self.scroller.vadjustment();
        adj.value() >= adj.upper() - adj.page_size() - 1.0
    }

    /// The item a jump waiting to be placed goes to (tests).
    #[cfg(test)]
    pub fn pending_jump_id(&self) -> Option<String> {
        self.jump_to.borrow().clone()
    }

    /// Whether the pending jump's row sits in a card that is still opening (tests).
    #[cfg(test)]
    pub fn jump_opening(&self) -> bool {
        let id = self.jump_to.borrow().clone();
        id.and_then(|id| self.rows.borrow().get(&id).map(Row::widget))
            .is_some_and(|w| self.opening(&w))
    }

    /// Makes the content never count as laid out, as if its layout never came (tests).
    #[cfg(test)]
    pub fn set_never_laid_out(&self, never: bool) {
        self.never_laid_out.set(never);
    }

    /// Moves the transcript's view of the frame clock on by `us` (tests).
    #[cfg(test)]
    pub fn age_clock(&self, us: i64) {
        self.clock_offset.set(self.clock_offset.get() + us);
    }

    /// Rows built as widgets, nested ones included (tests and measurements).
    #[cfg(test)]
    pub fn row_count(&self) -> usize {
        self.rows.borrow().len()
    }

    /// Top-level items after the built ones, not built (tests).
    #[cfg(test)]
    pub fn tail_len(&self) -> usize {
        self.tail.get()
    }

    /// A card's "earlier steps" button and how many children it stands for (tests).
    #[cfg(test)]
    pub fn earlier_of(&self, id: &str) -> Option<(usize, gtk4::Button)> {
        self.earlier.borrow().get(id).cloned()
    }

    /// A card's "later steps" button and how many children wait under it (tests).
    #[cfg(test)]
    pub fn later_of(&self, id: &str) -> Option<(usize, gtk4::Button)> {
        self.later.borrow().get(id).cloned()
    }

    /// Whether the jump-to-latest button shows (tests).
    #[cfg(test)]
    pub fn jump_shown(&self) -> bool {
        self.jump.is_visible()
    }

    /// Top-level rows built as widgets.
    #[cfg(test)]
    pub fn materialised(&self) -> usize {
        let mut n = 0;
        let mut child = self.list.first_child();
        while let Some(c) = child {
            n += 1;
            child = c.next_sibling();
        }
        n
    }
}

#[cfg(test)]
mod tests {
    use agent_core::adapter::Driver;

    use super::super::model::{Body, Tone};
    use super::entrance;

    /// Tests that only a turn's first rows and a switch make an entrance.
    #[test]
    fn only_a_turns_first_rows_and_a_switch_make_an_entrance() {
        let user = Body::User {
            text: "hi".into(),
            queued: false,
            scheduled: false,
            attachments: Vec::new(),
        };
        let reply = Body::Assistant {
            text: String::new(),
            driver: Driver::Claude,
            streaming: true,
            images: Vec::new(),
        };
        let notice = Body::Notice {
            text: "note".into(),
            tone: Tone::Info,
        };
        let switch = Body::Switch {
            driver: Driver::Agy,
            model: None,
            agent_changed: true,
            returned: false,
        };
        assert_eq!(entrance(&user, None), Some("row-enter"));
        assert_eq!(entrance(&user, Some(&reply)), Some("row-enter"));
        assert_eq!(entrance(&reply, Some(&user)), Some("row-enter"));
        assert_eq!(entrance(&notice, Some(&user)), Some("row-enter"));
        assert_eq!(entrance(&switch, Some(&reply)), Some("divider-settle"));
        assert_eq!(entrance(&reply, Some(&notice)), None);
        assert_eq!(entrance(&notice, Some(&reply)), None);
        assert_eq!(entrance(&reply, None), None);
        let queued = Body::User {
            text: "next".into(),
            queued: true,
            scheduled: false,
            attachments: Vec::new(),
        };
        assert_eq!(entrance(&queued, Some(&reply)), Some("row-enter"));
        assert_eq!(
            entrance(&notice, Some(&queued)),
            None,
            "a queued message is not answered by what follows it"
        );
    }
}
