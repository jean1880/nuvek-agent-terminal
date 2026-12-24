use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use agent_core::text_selection::{
    byte_at, char_at, line_at, nearest, ordered, scroll_speed, slice, span, still_holds, stretches,
    turns_text, word_at, write_parts, Area, Kind, Part, Place,
};
use gtk4::graphene::{Point, Rect};
use gtk4::prelude::*;
use gtk4::subclass::prelude::*;
use gtk4::{gdk, glib, pango};

use super::follow::Follow;

const BETWEEN_ROWS: &str = "\n\n";
const BUILT_AT_ONCE: usize = 40;
const COPY_BUDGET: Duration = Duration::from_millis(6);
const LEAST_WIDTH: f32 = 4.0;

/// The rows of a conversation in reading order, built or not.
pub trait Rows {
    /// Returns how many rows there are.
    fn count(&self) -> usize;
    /// Returns the name of the row at `at`.
    fn key(&self, at: usize) -> Option<String>;
    /// Returns where the row named `key` is.
    fn index(&self, key: &str) -> Option<usize>;
    /// Returns the widget of the row at `at`, if it is built.
    fn widget(&self, at: usize) -> Option<gtk4::Widget>;
    /// Returns which rows are built.
    fn built(&self) -> Range<usize>;
    /// Returns the row shown above the built ones out of its place, if there is one.
    fn above(&self) -> Option<usize> {
        None
    }
    /// Builds a copy of an unbuilt row that is never shown.
    fn detached(&self, _at: usize) -> Option<gtk4::Widget> {
        None
    }
    /// Keeps the view where it is while the pointer selects.
    fn hold(&self, _holding: bool) {}
}

/// The rows of a box whose steps sit in a box of their own.
pub struct BoxRows {
    body: gtk4::Box,
    steps: gtk4::Box,
    known: RefCell<Option<Known>>,
    _watched: [gtk4::gio::ListModel; 2],
    scroller: gtk4::ScrolledWindow,
    follow: Rc<Follow>,
    #[cfg(test)]
    read: Cell<usize>,
}

/// The row widgets as last read, and where each is.
#[derive(Default)]
struct Known {
    rows: Vec<gtk4::Widget>,
    at: HashMap<String, usize>,
}

impl BoxRows {
    pub fn new(
        body: &gtk4::Box,
        steps: &gtk4::Box,
        scroller: &gtk4::ScrolledWindow,
        follow: Rc<Follow>,
    ) -> Rc<Self> {
        Rc::new_cyclic(|this: &Weak<Self>| Self {
            body: body.clone(),
            steps: steps.clone(),
            known: RefCell::new(None),
            _watched: [body, steps].map(|parent| {
                let list = parent.observe_children();
                let this = this.clone();
                list.connect_items_changed(move |_, _, _, _| {
                    if let Some(this) = this.upgrade() {
                        this.known.take();
                    }
                });
                list
            }),
            scroller: scroller.clone(),
            follow,
            #[cfg(test)]
            read: Cell::new(0),
        })
    }

    /// Runs `f` on the rows, read again only once they changed.
    fn with_known<R>(&self, f: impl FnOnce(&Known) -> R) -> R {
        let mut known = self.known.borrow_mut();
        f(known.get_or_insert_with(|| {
            let rows = self.all();
            #[cfg(test)]
            self.read.set(self.read.get() + rows.len());
            let at = rows
                .iter()
                .enumerate()
                .map(|(at, row)| (Self::name(row), at))
                .collect();
            Known { rows, at }
        }))
    }

    /// Returns how many rows were read from the widgets, for tests.
    #[cfg(test)]
    pub fn rows_read(&self) -> usize {
        self.read.get()
    }

    /// Returns every row widget in reading order.
    fn all(&self) -> Vec<gtk4::Widget> {
        children(self.body.upcast_ref())
            .flat_map(|child| {
                if child == *self.steps.upcast_ref::<gtk4::Widget>() {
                    children(&child).collect()
                } else {
                    vec![child]
                }
            })
            .collect()
    }

    /// Returns the name of a row widget.
    fn name(widget: &gtk4::Widget) -> String {
        format!("{:p}", widget.as_ptr())
    }
}

impl Rows for BoxRows {
    fn count(&self) -> usize {
        self.with_known(|known| known.rows.len())
    }

    fn key(&self, at: usize) -> Option<String> {
        self.with_known(|known| known.rows.get(at).map(Self::name))
    }

    fn index(&self, key: &str) -> Option<usize> {
        self.with_known(|known| known.at.get(key).copied())
    }

    fn widget(&self, at: usize) -> Option<gtk4::Widget> {
        self.with_known(|known| known.rows.get(at).cloned())
    }

    fn built(&self) -> Range<usize> {
        0..self.count()
    }

    fn hold(&self, holding: bool) {
        self.follow.hold(&self.scroller.vadjustment(), holding);
    }
}

/// Iterates over a widget's children.
fn children(widget: &gtk4::Widget) -> impl Iterator<Item = gtk4::Widget> {
    std::iter::successors(widget.first_child(), gtk4::Widget::next_sibling)
}

/// A text shown in a row.
struct Piece {
    widget: glib::WeakRef<gtk4::Widget>,
    gap: &'static str,
    kind: Kind,
    text: String,
    aside: bool,
}

/// Returns whether `button` shows a command rather than text of the conversation.
fn is_action(button: &gtk4::Button) -> bool {
    button.label().is_some()
        || button.has_css_class("diff-open")
        || button
            .child()
            .is_none_or(|c| c.is::<gtk4::Image>() || c.is::<adw::ButtonContent>())
}

/// Returns whether `widget` holds nothing to select.
fn is_skipped(widget: &gtk4::Widget) -> bool {
    !widget.is_visible()
        || !widget.is_child_visible()
        || widget.is::<gtk4::Editable>()
        || widget.is::<gtk4::Popover>()
        || widget.is::<gtk4::MenuButton>()
        || widget.is::<gtk4::Scrollbar>()
        || widget.has_css_class("stream-caret")
        || widget.downcast_ref::<gtk4::Button>().is_some_and(is_action)
        || widget
            .downcast_ref::<gtk4::Revealer>()
            .is_some_and(|r| !r.reveals_child())
}

/// Returns whether a code block shows a table.
fn is_table(block: &gtk4::Widget) -> bool {
    block
        .first_child()
        .and_then(|header| header.first_child())
        .and_downcast::<gtk4::Label>()
        .is_some_and(|lang| lang.has_css_class("code-lang") && lang.text() == "table")
}

/// Returns whether `view` draws a table.
fn draws_table(view: &gtk4::Widget) -> bool {
    std::iter::successors(view.parent(), gtk4::Widget::parent)
        .find(|w| w.has_css_class("code-block"))
        .is_some_and(|block| is_table(&block))
}

/// Returns what separates `child` from the text before it in `parent`.
fn gap_in(
    parent: &gtk4::Widget,
    before: Option<&gtk4::Widget>,
    child: &gtk4::Widget,
) -> &'static str {
    const BLOCKS: [&str; 5] = [
        "markdown",
        "reasoning-text",
        "card-body",
        "card-children",
        "transcript",
    ];
    if BLOCKS.iter().any(|class| parent.has_css_class(class)) {
        return "\n\n";
    }
    if let (Some(grid), Some(before)) = (parent.downcast_ref::<gtk4::Grid>(), before) {
        let same_row = grid.query_child(before).1 == grid.query_child(child).1;
        return if same_row { "\t" } else { "\n" };
    }
    let across = parent
        .dynamic_cast_ref::<gtk4::Orientable>()
        .is_some_and(|o| o.orientation() == gtk4::Orientation::Horizontal);
    if across && !parent.is::<gtk4::FlowBox>() {
        " "
    } else {
        "\n"
    }
}

/// Adds the texts shown in `widget` to `out`, the first after `gap`.
fn gather(widget: &gtk4::Widget, gap: &'static str, table: bool, out: &mut Vec<Piece>) {
    if is_skipped(widget) {
        return;
    }
    let mut add = |kind: Kind, text: String| {
        if !text.is_empty() {
            out.push(Piece {
                widget: widget.downgrade(),
                gap,
                kind,
                text,
                aside: widget.has_css_class("code-lang"),
            });
        }
    };
    if let Some(label) = widget.downcast_ref::<gtk4::Label>() {
        return add(Kind::Prose, label.text().into());
    }
    if let Some(view) = widget.downcast_ref::<gtk4::TextView>() {
        if !view.is_editable() {
            let (start, end) = view.buffer().bounds();
            let kind = if table { Kind::Table } else { Kind::Verbatim };
            add(kind, view.buffer().slice(&start, &end, true).into());
        }
        return;
    }
    let table = table || (widget.has_css_class("code-block") && is_table(widget));
    let mut last: Option<gtk4::Widget> = None;
    for child in children(widget) {
        let had = out.len();
        let own = match &last {
            None => gap,
            Some(before) => gap_in(widget, Some(before), &child),
        };
        gather(&child, own, table, out);
        if out.len() > had {
            last = Some(child);
        }
    }
}

/// Returns the texts shown in a row.
fn pieces_of(row: &gtk4::Widget) -> Vec<Piece> {
    let mut out = Vec::new();
    gather(row, "\n", false, &mut out);
    out
}

/// Where in a row an end of the selection is.
#[derive(Clone)]
enum Spot {
    Start,
    End,
    Text {
        widget: glib::WeakRef<gtk4::Widget>,
        piece: usize,
        offset: usize,
    },
}

/// An end of the selection.
#[derive(Clone)]
struct End {
    row: String,
    spot: Spot,
}

impl End {
    fn widget(&self) -> Option<gtk4::Widget> {
        match &self.spot {
            Spot::Text { widget, .. } => widget.upgrade(),
            _ => None,
        }
    }
}

/// What the pointer was pressed on.
enum Under {
    Control,
    Text {
        native: Option<gtk4::Widget>,
        clickable: bool,
    },
}

/// A press of the pointer that may become a selection.
struct Press {
    at: (f64, f64),
    on: glib::WeakRef<gtk4::Widget>,
    native: Option<gtk4::Widget>,
}

/// The window around a conversation and what is connected to it.
struct Outside {
    root: gtk4::Widget,
    presses: gtk4::EventController,
    active: Option<glib::SignalHandlerId>,
}

/// What a copy of a long selection has yet to read.
struct LongCopy {
    keys: Vec<String>,
    next: usize,
    from: Place,
    to: Place,
    out: String,
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Marks {
        pub rects: RefCell<Vec<Rect>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Marks {
        const NAME: &'static str = "AtSelectionMarks";
        type Type = super::Marks;
        type ParentType = gtk4::Widget;

        fn class_init(klass: &mut Self::Class) {
            klass.set_accessible_role(gtk4::AccessibleRole::Presentation);
        }
    }

    impl ObjectImpl for Marks {}

    impl WidgetImpl for Marks {
        fn snapshot(&self, snapshot: &gtk4::Snapshot) {
            let colour = self.obj().color();
            for rect in self.rects.borrow().iter() {
                snapshot.append_color(&colour, rect);
            }
        }
    }
}

glib::wrapper! {
    /// The highlight drawn over the selected text.
    pub struct Marks(ObjectSubclass<imp::Marks>)
        @extends gtk4::Widget,
        @implements gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget;
}

impl Marks {
    pub fn new() -> Self {
        let marks: Self = glib::Object::builder().build();
        marks.set_can_target(false);
        marks.set_can_focus(false);
        marks.set_overflow(gtk4::Overflow::Hidden);
        marks.add_css_class("selection-marks");
        marks
    }

    /// Draws `rects` from the next frame on.
    fn show(&self, rects: Vec<Rect>) {
        if *self.imp().rects.borrow() != rects {
            self.imp().rects.replace(rects);
            self.queue_draw();
        }
    }
}

/// The selection that reaches across the texts of a conversation.
pub struct Selection {
    this: Weak<Self>,
    scroller: gtk4::ScrolledWindow,
    view: gtk4::Widget,
    marks: Marks,
    rows: Weak<dyn Rows>,
    ends: RefCell<Option<(End, End)>>,
    parked: RefCell<Option<(End, End)>>,
    pivot: RefCell<Option<End>>,
    offers: Cell<u64>,
    outside: RefCell<Option<Outside>>,
    press: RefCell<Option<Press>>,
    native: glib::WeakRef<gtk4::Widget>,
    dragging: Cell<bool>,
    holding: Cell<bool>,
    pointer: Cell<(f64, f64)>,
    pieces: RefCell<HashMap<String, Rc<Vec<Piece>>>>,
    held: RefCell<HashMap<String, Vec<String>>>,
    watched: RefCell<Vec<glib::WeakRef<gtk4::Adjustment>>>,
    scrolling: RefCell<Option<gtk4::TickCallbackId>>,
    layout: RefCell<Option<(gdk::FrameClock, glib::SignalHandlerId)>>,
}

impl Drop for Selection {
    fn drop(&mut self) {
        if let Some((clock, handler)) = self.layout.get_mut().take() {
            clock.disconnect(handler);
        }
        self.leave_window();
    }
}

impl Selection {
    /// Lets the pointer select across `rows`, shown in `scroller` under `marks`.
    pub fn new(scroller: &gtk4::ScrolledWindow, marks: &Marks, rows: Weak<dyn Rows>) -> Rc<Self> {
        let view = scroller
            .child()
            .unwrap_or_else(|| scroller.clone().upcast());
        let selection = Rc::new_cyclic(|this| Self {
            this: this.clone(),
            scroller: scroller.clone(),
            view,
            marks: marks.clone(),
            rows,
            ends: RefCell::new(None),
            parked: RefCell::new(None),
            pivot: RefCell::new(None),
            offers: Cell::new(0),
            outside: RefCell::new(None),
            press: RefCell::new(None),
            native: glib::WeakRef::new(),
            dragging: Cell::new(false),
            holding: Cell::new(false),
            pointer: Cell::new((0.0, 0.0)),
            pieces: RefCell::default(),
            held: RefCell::default(),
            watched: RefCell::default(),
            scrolling: RefCell::new(None),
            layout: RefCell::new(None),
        });
        selection.connect_pointer();
        selection.connect_keys();
        selection.connect_layout();
        selection
    }

    /// Returns a callback that runs `f` while the selection lives.
    fn with<A: 'static>(&self, f: impl Fn(&Self, A) + 'static) -> impl Fn(A) + 'static {
        let this = self.this.clone();
        move |arg| {
            if let Some(this) = this.upgrade() {
                f(&this, arg);
            }
        }
    }

    fn connect_pointer(&self) {
        let click = gtk4::GestureClick::new();
        click.set_button(gdk::BUTTON_PRIMARY);
        click.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let events = gtk4::EventControllerLegacy::new();
        events.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let menu = gtk4::GestureClick::new();
        menu.set_button(gdk::BUTTON_SECONDARY);
        menu.set_propagation_phase(gtk4::PropagationPhase::Capture);
        self.view.add_controller(click.clone());
        self.view.add_controller(events.clone());
        self.view.add_controller(menu.clone());

        let pressed = self.with(
            |this, (click, times, x, y): (gtk4::GestureClick, i32, f64, f64)| {
                this.pressed(&click, times, x, y);
            },
        );
        click.connect_pressed(move |click, times, x, y| pressed((click.clone(), times, x, y)));
        let cancelled = self.with(|this, ()| this.cancel());
        click.connect_cancel(move |_, _| cancelled(()));
        let this = self.this.clone();
        events.connect_event(move |_, event| {
            if let Some(this) = this.upgrade() {
                this.followed(event);
            }
            glib::Propagation::Proceed
        });
        let asked = self.with(|this, (menu, x, y): (gtk4::GestureClick, f64, f64)| {
            if this.has_menu_at(x, y) {
                menu.set_state(gtk4::EventSequenceState::Claimed);
                let focus = this.scroller.root().and_then(|root| root.focus());
                this.adopt(focus.as_ref());
                this.open_menu(x, y);
            }
        });
        menu.connect_pressed(move |menu, _, x, y| asked((menu.clone(), x, y)));
    }

    fn connect_keys(&self) {
        let keys = gtk4::EventControllerKey::new();
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let this = self.this.clone();
        keys.connect_key_pressed(move |_, key, _, state| {
            this.upgrade()
                .filter(|this| this.key(key, state))
                .map_or(glib::Propagation::Proceed, |_| glib::Propagation::Stop)
        });
        self.scroller.add_controller(keys);
    }

    /// Clears the selection on a press elsewhere in the window and ends a drag when it is left.
    fn watch_window(&self) {
        self.leave_window();
        let Some(root) = self.view.root().map(|root| root.upcast::<gtk4::Widget>()) else {
            return;
        };
        let presses = gtk4::EventControllerLegacy::new();
        presses.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let this = self.this.clone();
        presses.connect_event(move |_, event| {
            let primary = event
                .downcast_ref::<gdk::ButtonEvent>()
                .is_some_and(|e| e.button() == gdk::BUTTON_PRIMARY)
                && event.event_type() == gdk::EventType::ButtonPress;
            if let Some(this) = this.upgrade().filter(|this| primary && this.is_active()) {
                if !this.is_on_view(event) {
                    this.park();
                }
            }
            glib::Propagation::Proceed
        });
        root.add_controller(presses.clone());
        let left = self.with(|this, ()| this.cancel());
        let active = root.downcast_ref::<gtk4::Window>().map(|window| {
            window.connect_is_active_notify(move |window| {
                if !window.is_active() {
                    left(());
                }
            })
        });
        self.outside.replace(Some(Outside {
            root,
            presses: presses.upcast(),
            active,
        }));
    }

    /// Stops watching the window's presses.
    fn leave_window(&self) {
        if let Some(outside) = self.outside.take() {
            outside.root.remove_controller(&outside.presses);
            if let Some(active) = outside.active {
                outside.root.disconnect(active);
            }
        }
    }

    /// Returns whether an event is on the conversation.
    fn is_on_view(&self, event: &gdk::Event) -> bool {
        let Some(root) = self.view.root().map(|root| root.upcast::<gtk4::Widget>()) else {
            return false;
        };
        self.position_in(event, &root)
            .and_then(|(x, y)| root.pick(x, y, gtk4::PickFlags::DEFAULT))
            .is_some_and(|on| on == self.view || on.is_ancestor(&self.view))
    }

    fn connect_layout(&self) {
        let shown = self.with(|this, ()| {
            this.watch_window();
            let Some(clock) = this.view.frame_clock() else {
                return;
            };
            let laid_out = this.with(|this, ()| this.laid_out());
            let handler = clock.connect_local("layout", true, move |_| {
                laid_out(());
                None
            });
            if let Some((clock, old)) = this.layout.replace(Some((clock, handler))) {
                clock.disconnect(old);
            }
        });
        self.view.connect_map(move |_| shown(()));
        let hidden = self.with(|this, ()| {
            this.cancel();
            this.leave_window();
            if let Some((clock, handler)) = this.layout.take() {
                clock.disconnect(handler);
            }
        });
        self.view.connect_unmap(move |_| hidden(()));
    }

    /// Returns whether text is selected across the conversation.
    pub fn is_active(&self) -> bool {
        self.ends.borrow().is_some()
    }

    /// Returns whether a selection is shown, or was until a press elsewhere.
    pub fn is_kept(&self) -> bool {
        self.is_active() || self.parked.borrow().is_some()
    }

    /// Takes the highlight away and keeps what it covered for a saved prompt.
    fn park(&self) {
        let ends = self.ends.borrow().clone();
        self.clear();
        self.parked.replace(ends);
    }

    /// Forgets what was selected before a press elsewhere.
    pub fn forget(&self) {
        self.parked.take();
    }

    /// Takes the selection and any drag away.
    pub fn drop_all(&self) {
        self.cancel();
        self.pivot.take();
        self.clear();
    }

    /// Ends the drag under way and keeps what it selected.
    fn cancel(&self) {
        self.stop_scrolling();
        self.hold_rows(false);
        if self.press.borrow().is_none() {
            return;
        }
        self.let_go();
        self.press.take();
        self.pivot.take();
        if self.dragging.replace(false) {
            self.offer_primary();
        }
    }

    /// Takes the selection away.
    pub fn clear(&self) {
        self.stop_scrolling();
        self.parked.take();
        if self.ends.take().is_some() {
            tracing::debug!("chat transcript: selection cleared");
        }
        self.held.borrow_mut().clear();
        self.pieces.borrow_mut().clear();
        self.marks.show(Vec::new());
    }

    /// Selects the whole conversation.
    pub fn select_all(&self) {
        let Some(rows) = self.rows.upgrade() else {
            return;
        };
        let last = rows.count().checked_sub(1).and_then(|at| rows.key(at));
        let (Some(first), Some(last)) = (rows.key(0), last) else {
            return;
        };
        self.drop_native(None);
        let start = End {
            row: first,
            spot: Spot::Start,
        };
        self.pivot.replace(Some(start.clone()));
        self.set_ends(
            start,
            End {
                row: last,
                spot: Spot::End,
            },
        );
        self.offer_primary();
    }

    /// Checks the selection against a row that was changed or taken away.
    pub fn row_changed(&self, key: &str) {
        self.pieces.borrow_mut().remove(key);
        let parked = self.parked.borrow().clone();
        if let Some(ends) = parked {
            let at = self.rows.upgrade().and_then(|rows| rows.index(key));
            let kept = self
                .places_of(&ends)
                .zip(at)
                .is_some_and(|((from, to), at)| !(from.row..=to.row).contains(&at));
            if !kept {
                self.forget();
            }
        }
        if !self.is_active() {
            return;
        }
        let Some((from, to)) = self.places() else {
            self.clear();
            return;
        };
        if !self.held.borrow().contains_key(key) {
            return;
        }
        let at = self.rows.upgrade().and_then(|rows| rows.index(key));
        match at {
            Some(at) if (from.row..=to.row).contains(&at) && !self.holds(key, at, from, to) => {
                self.clear();
            }
            Some(_) => {}
            None => self.clear(),
        }
    }

    /// Returns the text a press elsewhere took the highlight from, or its beginning.
    pub fn parked_text(&self, enough: usize) -> Option<String> {
        let ends = self.parked.borrow().clone()?;
        self.read(self.places_of(&ends)?, enough)
    }

    /// Returns the selected text, or its beginning once it is longer than `enough` bytes.
    pub fn text(&self, enough: usize) -> Option<String> {
        self.read(self.places()?, enough)
    }

    /// Returns the text between two places, or its beginning.
    fn read(&self, places: (Place, Place), enough: usize) -> Option<String> {
        let mut copy = self.long_copy(places)?;
        while copy.next < copy.keys.len() && copy.out.len() < enough {
            self.copy_row(&mut copy);
        }
        (!copy.out.is_empty()).then_some(copy.out)
    }

    /// Puts the selected text on the clipboard.
    pub fn copy(&self) {
        self.gather_text(
            |_| true,
            |this, text| this.scroller.clipboard().set_text(text),
        );
    }

    /// Reads the selected text while `wanted` and gives it to `done`, at once when it is short.
    fn gather_text(
        &self,
        wanted: impl Fn(&Self) -> bool + 'static,
        done: impl Fn(&Self, &str) + 'static,
    ) {
        let Some(mut copy) = self.places().and_then(|places| self.long_copy(places)) else {
            return;
        };
        if self.unbuilt() <= BUILT_AT_ONCE {
            while copy.next < copy.keys.len() {
                self.copy_row(&mut copy);
            }
            done(self, &copy.out);
            return;
        }
        let this = self.this.clone();
        glib::idle_add_local(move || {
            let Some(this) = this.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if !wanted(&this) {
                return glib::ControlFlow::Break;
            }
            let started = Instant::now();
            while copy.next < copy.keys.len() {
                if started.elapsed() > COPY_BUDGET {
                    return glib::ControlFlow::Continue;
                }
                this.copy_row(&mut copy);
            }
            done(&this, &copy.out);
            glib::ControlFlow::Break
        });
    }

    /// Returns a copy of what is between two places with nothing read yet.
    fn long_copy(&self, (from, to): (Place, Place)) -> Option<LongCopy> {
        let rows = self.rows.upgrade()?;
        Some(LongCopy {
            keys: (from.row..=to.row).filter_map(|at| rows.key(at)).collect(),
            next: 0,
            from,
            to,
            out: String::new(),
        })
    }

    /// Reads the next row of a copy.
    fn copy_row(&self, copy: &mut LongCopy) {
        let at = copy.from.row + copy.next;
        let key = &copy.keys[copy.next];
        copy.next += 1;
        let Some(rows) = self.rows.upgrade() else {
            return;
        };
        let now = if rows.key(at).as_ref() == Some(key) {
            Some(at)
        } else {
            rows.index(key)
        };
        let row = now.and_then(|now| rows.widget(now).or_else(|| rows.detached(now)));
        if let Some(row) = row {
            let parts = selected(&pieces_of(&row), at, copy.from, copy.to);
            write_parts(&mut copy.out, BETWEEN_ROWS, &parts);
        }
    }

    /// Returns how many selected rows are not built.
    fn unbuilt(&self) -> usize {
        let (Some((from, to)), Some(rows)) = (self.places(), self.rows.upgrade()) else {
            return 0;
        };
        let built = rows.built();
        let both = (to.row + 1)
            .min(built.end)
            .saturating_sub(from.row.max(built.start));
        (to.row + 1 - from.row) - both
    }

    /// Offers the selected text for a middle click.
    fn offer_primary(&self) {
        if !self.is_active() {
            return;
        }
        let offer = self.offers.get() + 1;
        self.offers.set(offer);
        let empty = gdk::ContentProvider::for_value(&"".to_value());
        if self.unbuilt() > BUILT_AT_ONCE {
            let primary = self.scroller.primary_clipboard();
            if let Err(error) = primary.set_content(Some(&empty)) {
                tracing::debug!(%error, "chat transcript: could not clear the primary selection");
            }
        }
        let ours = move |this: &Self| {
            this.offers.get() == offer
                && this.scroller.primary_clipboard().content().as_ref() == Some(&empty)
        };
        self.gather_text(ours, |this, text| {
            this.scroller.primary_clipboard().set_text(text);
        });
    }

    /// Returns the texts of the row named `key`.
    fn pieces(&self, rows: &dyn Rows, key: &str, at: usize) -> Rc<Vec<Piece>> {
        if let Some(found) = self.pieces.borrow().get(key) {
            return found.clone();
        }
        let row = rows.widget(at).or_else(|| rows.detached(at));
        let pieces = Rc::new(row.as_ref().map(pieces_of).unwrap_or_default());
        self.pieces
            .borrow_mut()
            .insert(key.to_owned(), pieces.clone());
        pieces
    }

    /// Returns where an end is now.
    fn place(&self, end: &End) -> Option<Place> {
        let rows = self.rows.upgrade()?;
        let row = rows.index(&end.row)?;
        let (piece, offset) = match &end.spot {
            Spot::Start => (0, 0),
            Spot::End => (usize::MAX, usize::MAX),
            Spot::Text {
                widget,
                piece,
                offset,
            } => {
                let pieces = self.pieces(rows.as_ref(), &end.row, row);
                let shown = rows.widget(row);
                let there =
                    |w: &gtk4::Widget| shown.as_ref().is_some_and(|r| w == r || w.is_ancestor(r));
                let piece = match widget.upgrade().filter(there) {
                    Some(widget) => pieces
                        .iter()
                        .position(|p| p.widget.upgrade().as_ref() == Some(&widget))?,
                    None => *piece,
                };
                let len = pieces.get(piece)?.text.chars().count();
                (piece, (*offset).min(len))
            }
        };
        Some(Place { row, piece, offset })
    }

    /// Returns the ends of the selection in reading order.
    fn places(&self) -> Option<(Place, Place)> {
        let ends = self.ends.borrow().clone()?;
        self.places_of(&ends)
    }

    /// Returns where two ends are, in reading order.
    fn places_of(&self, ends: &(End, End)) -> Option<(Place, Place)> {
        Some(ordered(self.place(&ends.0)?, self.place(&ends.1)?))
    }

    /// Selects from `from` to `to`.
    fn set_ends(&self, from: End, to: End) {
        self.held.borrow_mut().clear();
        self.parked.take();
        self.ends.replace(Some((from, to)));
        self.paint();
    }

    /// Returns whether the selected text of a row is what it was, and notes it.
    fn holds(&self, key: &str, at: usize, from: Place, to: Place) -> bool {
        let Some(rows) = self.rows.upgrade() else {
            return false;
        };
        let now: Vec<String> = selected(&self.pieces(rows.as_ref(), key, at), at, from, to)
            .into_iter()
            .map(|part| part.text)
            .collect();
        let mut held = self.held.borrow_mut();
        if held
            .get(key)
            .is_some_and(|before| !still_holds(before, &now))
        {
            return false;
        }
        held.insert(key.to_owned(), now);
        true
    }

    /// Follows the texts to where a layout put them.
    fn laid_out(&self) {
        if self.is_active() {
            if let Some(rows) = self.rows.upgrade() {
                self.pieces
                    .borrow_mut()
                    .retain(|key, _| rows.index(key).is_some_and(|at| rows.widget(at).is_none()));
            }
            self.paint();
        }
    }

    /// Draws the highlight over the rows on screen.
    fn paint(&self) {
        if !self.is_active() {
            return;
        }
        let (Some((from, to)), Some(rows)) = (self.places(), self.rows.upgrade()) else {
            self.clear();
            return;
        };
        let height = self.view.height() as f32;
        let mut rects = Vec::new();
        let Some((first, _)) = self.row_at(rows.as_ref(), 0.0) else {
            self.marks.show(rects);
            return;
        };
        let built = rows.built();
        for at in rows
            .above()
            .into_iter()
            .chain(first.max(built.start)..built.end)
        {
            let Some(bounds) = self.row_bounds(rows.as_ref(), at) else {
                continue;
            };
            if bounds.y() > height || at > to.row {
                break;
            }
            let Some(key) = rows.key(at).filter(|_| at >= from.row) else {
                continue;
            };
            if !self.holds(&key, at, from, to) {
                self.clear();
                return;
            }
            for (i, piece) in self.pieces(rows.as_ref(), &key, at).iter().enumerate() {
                let len = piece.text.chars().count();
                if let Some(range) = span(from, to, at, i, len) {
                    self.mark(piece, range, &mut rects);
                }
            }
        }
        let offset = self
            .view
            .compute_point(&self.marks, &Point::zero())
            .unwrap_or_else(Point::zero);
        let rects = rects
            .iter()
            .map(|r| r.offset_r(offset.x(), offset.y()))
            .collect();
        self.marks.show(rects);
    }

    /// Adds the areas of the selected characters `range` of `piece` to `rects`.
    fn mark(&self, piece: &Piece, range: Range<usize>, rects: &mut Vec<Rect>) {
        let Some(widget) = piece.widget.upgrade() else {
            return;
        };
        let Some(clip) = self.area(&widget, true) else {
            return;
        };
        let Some(origin) = widget.compute_point(&self.view, &Point::zero()) else {
            return;
        };
        let mut push = |x: f32, y: f32, width: f32, height: f32| {
            let rect = Rect::new(origin.x() + x, origin.y() + y, width, height);
            if let Some(shown) = rect.intersection(&clip) {
                rects.push(shown);
            }
        };
        if let Some(label) = widget.downcast_ref::<gtk4::Label>() {
            mark_label(label, &piece.text, range, &mut push);
        } else if let Some(view) = widget.downcast_ref::<gtk4::TextView>() {
            mark_view(view, range, &mut push);
        }
    }

    /// Returns the part of `widget` that shows, in the view's coordinates.
    fn area(&self, widget: &gtk4::Widget, watch: bool) -> Option<Rect> {
        let mut area = widget
            .compute_bounds(&self.view)
            .filter(|_| widget.width() > 0 && widget.height() > 0)?;
        let mut at = widget.parent();
        while let Some(parent) = at.filter(|p| *p != self.view) {
            if let Some(scrolled) = parent.downcast_ref::<gtk4::ScrolledWindow>() {
                area = area.intersection(&parent.compute_bounds(&self.view)?)?;
                if watch {
                    self.watch(&scrolled.hadjustment());
                    self.watch(&scrolled.vadjustment());
                }
            }
            at = parent.parent();
        }
        Some(area)
    }

    /// Draws again whenever `adjustment` scrolls.
    fn watch(&self, adjustment: &gtk4::Adjustment) {
        let mut watched = self.watched.borrow_mut();
        watched.retain(|known| known.upgrade().is_some());
        if watched
            .iter()
            .any(|known| known.upgrade().as_ref() == Some(adjustment))
        {
            return;
        }
        watched.push(adjustment.downgrade());
        let scrolled = self.with(|this, ()| {
            if this.is_active() {
                this.marks.queue_allocate();
            }
        });
        adjustment.connect_value_changed(move |_| scrolled(()));
    }

    /// Returns where the built row at `at` is in the view, once it is laid out.
    fn row_bounds(&self, rows: &dyn Rows, at: usize) -> Option<Rect> {
        rows.widget(at)
            .filter(|w| w.is_visible() && w.height() > 0)?
            .compute_bounds(&self.view)
    }

    /// Returns the first row that ends below `y`.
    fn row_at(&self, rows: &dyn Rows, y: f32) -> Option<(usize, Rect)> {
        let above = rows
            .above()
            .and_then(|at| Some((at, self.row_bounds(rows, at)?)))
            .filter(|(_, bounds)| bounds.y() + bounds.height() > y);
        if above.is_some() {
            return above;
        }
        let Range { mut start, mut end } = rows.built();
        let mut found = None;
        while start < end {
            let middle = start + (end - start) / 2;
            let probe = (middle..end).find_map(|at| Some((at, self.row_bounds(rows, at)?)));
            match probe {
                Some((at, bounds)) if bounds.y() + bounds.height() <= y => start = at + 1,
                Some(row) => {
                    found = Some(row);
                    end = middle;
                }
                None => end = middle,
            }
        }
        found
    }

    /// Returns the end a pointer at a point of the view gives.
    fn end_at(&self, x: f64, y: f64) -> Option<End> {
        let rows = self.rows.upgrade()?;
        let Some((at, bounds)) = self.row_at(rows.as_ref(), y as f32) else {
            let last = rows.built().end.checked_sub(1)?;
            return Some(End {
                row: rows.key(last)?,
                spot: Spot::End,
            });
        };
        let row = rows.key(at)?;
        if y < f64::from(bounds.y()) {
            return Some(End {
                row,
                spot: Spot::Start,
            });
        }
        let pieces = self.pieces(rows.as_ref(), &row, at);
        let shown: Vec<(usize, gtk4::Widget, Area)> = pieces
            .iter()
            .enumerate()
            .filter_map(|(i, piece)| {
                let widget = piece.widget.upgrade()?;
                let area = self.area(&widget, false)?;
                let area = Area {
                    x: area.x().into(),
                    y: area.y().into(),
                    width: area.width().into(),
                    height: area.height().into(),
                };
                Some((i, widget, area))
            })
            .collect();
        let areas: Vec<Area> = shown.iter().map(|(_, _, area)| *area).collect();
        let Some((piece, widget, area)) = nearest(x, y, &areas).map(|n| &shown[n]) else {
            let middle = f64::from(bounds.y() + bounds.height() / 2.0);
            let spot = if y < middle { Spot::Start } else { Spot::End };
            return Some(End { row, spot });
        };
        let text = &pieces[*piece].text;
        let offset = if y < area.y {
            0
        } else if y > area.y + area.height {
            text.chars().count()
        } else {
            self.view
                .compute_point(widget, &Point::new(x as f32, y as f32))
                .map_or(0, |at| offset_at(widget, text, at))
        };
        Some(End {
            row,
            spot: Spot::Text {
                widget: widget.downgrade(),
                piece: *piece,
                offset,
            },
        })
    }

    /// Returns what is at a point of the view.
    fn under(&self, x: f64, y: f64) -> Under {
        let mut at = self.view.pick(x, y, gtk4::PickFlags::DEFAULT);
        let (mut native, mut clickable) = (None, false);
        while let Some(widget) = at.filter(|w| *w != self.view) {
            let selectable = widget
                .downcast_ref::<gtk4::Label>()
                .is_some_and(gtk4::Label::is_selectable);
            let view = widget.downcast_ref::<gtk4::TextView>();
            if view.is_some_and(gtk4::TextView::is_editable)
                || widget.is::<gtk4::Editable>()
                || widget.is::<gtk4::Scrollbar>()
                || widget.is::<gtk4::Range>()
                || widget.is::<gtk4::Switch>()
                || widget.is::<gtk4::MenuButton>()
                || widget.has_css_class("image-tile")
            {
                return Under::Control;
            }
            if selectable || view.is_some() {
                native.get_or_insert(widget.clone());
            }
            if let Some(button) = widget.downcast_ref::<gtk4::Button>() {
                if is_action(button) {
                    return Under::Control;
                }
                clickable = true;
            }
            clickable |= widget.is::<gtk4::CheckButton>();
            at = widget.parent();
        }
        Under::Text { native, clickable }
    }

    /// Collapses the last selection a text made itself, unless it is in `keep`.
    fn drop_native(&self, keep: Option<&gtk4::Widget>) {
        let focus = self.scroller.root().and_then(|root| root.focus());
        let focus = focus.filter(|f| f.is_ancestor(&self.view));
        for widget in [self.native.upgrade(), focus].into_iter().flatten() {
            if Some(&widget) != keep {
                collapse(&widget);
            }
        }
    }

    fn pressed(&self, click: &gtk4::GestureClick, times: i32, x: f64, y: f64) {
        self.cancel();
        let touch = click
            .current_event_device()
            .is_some_and(|d| d.source() == gdk::InputSource::Touchscreen);
        if touch {
            return;
        }
        let Under::Text { native, clickable } = self.under(x, y) else {
            self.clear();
            return;
        };
        let table = native.as_ref().is_some_and(draws_table);
        let native = native.filter(|_| !table);
        self.pointer.set((x, y));
        let on = self
            .view
            .pick(x, y, gtk4::PickFlags::DEFAULT)
            .map(|w| w.downgrade())
            .unwrap_or_default();
        let Some(end) = self.end_at(x, y) else {
            self.clear();
            return;
        };
        let shift = click
            .current_event_state()
            .contains(gdk::ModifierType::SHIFT_MASK);
        let start = self.ends.borrow().as_ref().map(|ends| ends.0.clone());
        let pivot = self.pivot.borrow().clone().or(start);
        if let Some(pivot) = pivot.filter(|p| shift && self.place(p).is_some()) {
            let within = native.is_some() && pivot.widget() == native && end.widget() == native;
            if self.is_active() || !within {
                click.set_state(gtk4::EventSequenceState::Claimed);
                self.press.replace(Some(Press {
                    at: (x, y),
                    on,
                    native,
                }));
                self.take_over();
                self.set_ends(pivot, end);
            }
            return;
        }
        self.clear();
        self.drop_native(native.as_ref());
        self.native.set(native.as_ref());
        self.pivot.replace(Some(end.clone()));
        if table {
            click.set_state(gtk4::EventSequenceState::Claimed);
            self.take_focus();
        }
        if times > 1 && native.is_none() && !clickable {
            self.select_around(&end, times == 2);
        }
        self.press.replace(Some(Press {
            at: (x, y),
            on,
            native,
        }));
    }

    /// Selects the word, or the line, at `end`.
    fn select_around(&self, end: &End, word: bool) {
        let (Some(place), Some(rows)) = (self.place(end), self.rows.upgrade()) else {
            return;
        };
        let Spot::Text { widget, piece, .. } = &end.spot else {
            return;
        };
        let pieces = self.pieces(rows.as_ref(), &end.row, place.row);
        let Some(text) = pieces.get(place.piece).map(|p| &p.text) else {
            return;
        };
        let range = if word {
            word_at(text, place.offset)
        } else {
            line_at(text, place.offset)
        };
        let at = |offset: usize| End {
            row: end.row.clone(),
            spot: Spot::Text {
                widget: widget.clone(),
                piece: *piece,
                offset,
            },
        };
        self.pivot.replace(Some(at(range.start)));
        self.take_focus();
        self.set_ends(at(range.start), at(range.end));
        self.offer_primary();
    }

    /// Follows a pressed pointer.
    fn followed(&self, event: &gdk::Event) {
        if self.press.borrow().is_none() {
            return;
        }
        let held = event
            .modifier_state()
            .contains(gdk::ModifierType::BUTTON1_MASK);
        match event.event_type() {
            gdk::EventType::GrabBroken => self.cancel(),
            gdk::EventType::MotionNotify if held => {
                if let Some((x, y)) = self.position(event) {
                    self.moved(x, y);
                }
            }
            gdk::EventType::MotionNotify | gdk::EventType::ButtonRelease => self.released(),
            _ => {}
        }
    }

    /// Returns where an event is in the view.
    fn position(&self, event: &gdk::Event) -> Option<(f64, f64)> {
        self.position_in(event, &self.view)
    }

    /// Returns where an event is in `widget`.
    fn position_in(&self, event: &gdk::Event, widget: &gtk4::Widget) -> Option<(f64, f64)> {
        let (x, y) = event.position()?;
        let native = self.view.native()?;
        let (left, top) = native.surface_transform();
        let at = Point::new((x - left) as f32, (y - top) as f32);
        let at = native.compute_point(widget, &at)?;
        Some((at.x().into(), at.y().into()))
    }

    fn moved(&self, x: f64, y: f64) {
        let Some((from, native)) = self
            .press
            .borrow()
            .as_ref()
            .map(|p| (p.at, p.native.clone()))
        else {
            return;
        };
        self.pointer.set((x, y));
        let outside = scroll_speed(y, self.view.height().into()) != 0.0;
        if !self.dragging.get() {
            if !self
                .view
                .drag_check_threshold(from.0 as i32, from.1 as i32, x as i32, y as i32)
            {
                return;
            }
            let still_native = native.is_some()
                && !outside
                && self.end_at(x, y).and_then(|end| end.widget()) == native;
            self.hold_rows(true);
            if still_native {
                return;
            }
            self.let_go();
            self.take_over();
        }
        self.reach_pointer();
        if outside {
            self.start_scrolling();
        } else {
            self.stop_scrolling();
        }
    }

    /// Ends what the pressed widgets make of the press.
    fn let_go(&self) {
        let pressed = self.press.borrow().as_ref().and_then(|p| p.on.upgrade());
        let mut at = pressed;
        while let Some(widget) = at.filter(|w| *w != self.view) {
            let controllers = widget.observe_controllers();
            for gesture in controllers
                .iter::<glib::Object>()
                .flatten()
                .filter_map(|c| c.downcast::<gtk4::Gesture>().ok())
            {
                gesture.reset();
            }
            at = widget.parent();
        }
    }

    /// Makes the press a selection across the conversation.
    fn take_over(&self) {
        self.dragging.set(true);
        self.drop_native(None);
        self.take_focus();
        self.hold_rows(true);
    }

    /// Keeps the rows where they are while the pointer selects, or lets them move again.
    fn hold_rows(&self, hold: bool) {
        if self.holding.replace(hold) != hold {
            if let Some(rows) = self.rows.upgrade() {
                rows.hold(hold);
            }
        }
    }

    /// Moves the keyboard focus to the conversation unless a text in it has it.
    fn take_focus(&self) {
        let focus = self.scroller.root().and_then(|root| root.focus());
        let there = focus.is_some_and(|f| {
            !takes_typing(&f) && (f == self.scroller || f.is_ancestor(&self.scroller))
        });
        if !there {
            self.scroller.grab_focus();
        }
    }

    /// Selects up to where the pointer is.
    fn reach_pointer(&self) {
        let (x, y) = self.pointer.get();
        let y = y.clamp(0.0, (f64::from(self.view.height()) - 1.0).max(0.0));
        let pivot = self.pivot.borrow().clone();
        if let (Some(pivot), Some(end)) = (pivot, self.end_at(x, y)) {
            self.set_ends(pivot, end);
        }
    }

    fn released(&self) {
        self.press.take();
        self.stop_scrolling();
        self.hold_rows(false);
        if !self.dragging.replace(false) {
            return;
        }
        if !self.hand_over() {
            self.offer_primary();
        }
    }

    /// Turns a selection inside one selectable text into that text's own.
    fn hand_over(&self) -> bool {
        let (Some((from, to)), Some(ends)) = (self.places(), self.ends.borrow().clone()) else {
            return false;
        };
        if from == to {
            self.clear();
            return true;
        }
        let Some(widget) = ends
            .0
            .widget()
            .filter(|w| ends.1.widget().as_ref() == Some(w))
        else {
            return false;
        };
        let (start, end) = (from.offset as i32, to.offset as i32);
        if let Some(label) = widget
            .downcast_ref::<gtk4::Label>()
            .filter(|l| l.is_selectable())
        {
            self.clear();
            label.grab_focus();
            label.select_region(start, end);
        } else if let Some(view) = widget
            .downcast_ref::<gtk4::TextView>()
            .filter(|_| !draws_table(&widget))
        {
            self.clear();
            view.grab_focus();
            let buffer = view.buffer();
            buffer.select_range(&buffer.iter_at_offset(end), &buffer.iter_at_offset(start));
        } else {
            return false;
        }
        self.native.set(Some(&widget));
        true
    }

    /// Scrolls and selects on while the pointer is past an edge.
    fn start_scrolling(&self) {
        if self.scrolling.borrow().is_some() {
            return;
        }
        let this = self.this.clone();
        let last = Cell::new(None::<i64>);
        let tick = self.scroller.add_tick_callback(move |scroller, clock| {
            let Some(this) = this.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let now = clock.frame_time();
            let seconds = last
                .replace(Some(now))
                .map_or(0.0, |t| (now - t) as f64 / 1e6);
            let speed = scroll_speed(this.pointer.get().1, this.view.height().into());
            let adjustment = scroller.vadjustment();
            adjustment.set_value(adjustment.value() + speed * seconds.min(0.1));
            this.reach_pointer();
            glib::ControlFlow::Continue
        });
        self.scrolling.replace(Some(tick));
    }

    fn stop_scrolling(&self) {
        if let Some(tick) = self.scrolling.take() {
            tick.remove();
        }
    }

    /// Handles a key pressed in the conversation and returns whether it did.
    fn key(&self, key: gdk::Key, state: gdk::ModifierType) -> bool {
        let focus = self.scroller.root().and_then(|root| root.focus());
        if focus.as_ref().is_some_and(takes_typing) {
            return false;
        }
        let control = state.contains(gdk::ModifierType::CONTROL_MASK);
        let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
        let copies = matches!(key.to_lower(), gdk::Key::c | gdk::Key::Insert) && control;
        let menu = key == gdk::Key::Menu || (key == gdk::Key::F10 && shift);
        if copies || menu {
            self.adopt(focus.as_ref());
        }
        if key == gdk::Key::Escape {
            self.forget();
        }
        let active = self.is_active();
        match key.to_lower() {
            gdk::Key::a if control && !shift => {
                self.select_all();
                true
            }
            gdk::Key::c | gdk::Key::Insert if control && !shift && active => {
                self.copy();
                true
            }
            gdk::Key::Escape if active || self.press.borrow().is_some() => {
                self.drop_all();
                self.drop_native(None);
                true
            }
            gdk::Key::Escape => focus.is_some_and(|f| f != self.scroller && collapse(&f)),
            gdk::Key::Menu if active => self.open_menu_inside(),
            gdk::Key::F10 if shift && active => self.open_menu_inside(),
            gdk::Key::Left | gdk::Key::Right | gdk::Key::Up | gdk::Key::Down if shift => {
                self.clear();
                false
            }
            _ => false,
        }
    }

    /// Takes over a selection a table made itself.
    fn adopt(&self, focus: Option<&gtk4::Widget>) {
        let table = focus.filter(|w| !self.is_active() && draws_table(w));
        let (Some(table), Some(rows)) = (table, self.rows.upgrade()) else {
            return;
        };
        let picked = table
            .downcast_ref::<gtk4::TextView>()
            .and_then(|view| view.buffer().selection_bounds());
        let row = std::iter::successors(Some(table.clone()), gtk4::Widget::parent)
            .find_map(|w| self.key_of(rows.as_ref(), &w));
        let (Some((from, to)), Some((at, row))) = (picked, row) else {
            return;
        };
        let pieces = self.pieces(rows.as_ref(), &row, at);
        let Some(piece) = pieces
            .iter()
            .position(|p| p.widget.upgrade().as_ref() == Some(table))
        else {
            return;
        };
        let end = |iter: gtk4::TextIter| End {
            row: row.clone(),
            spot: Spot::Text {
                widget: table.downgrade(),
                piece,
                offset: usize::try_from(iter.offset()).unwrap_or(0),
            },
        };
        self.set_ends(end(from), end(to));
        collapse(table);
        self.offer_primary();
    }

    /// Returns where the shown row `widget` is and its name.
    fn key_of(&self, rows: &dyn Rows, widget: &gtk4::Widget) -> Option<(usize, String)> {
        let bounds = widget.compute_bounds(&self.view)?;
        let (at, _) = self.row_at(rows, bounds.y() + bounds.height() / 2.0)?;
        (rows.widget(at).as_ref() == Some(widget)).then(|| rows.key(at).map(|key| (at, key)))?
    }

    /// Returns whether a secondary click at a point opens the conversation's menu.
    fn has_menu_at(&self, x: f64, y: f64) -> bool {
        match self.under(x, y) {
            Under::Control => false,
            Under::Text { native, .. } => {
                self.is_active() || native.is_none_or(|text| draws_table(&text))
            }
        }
    }

    /// Opens the menu in the middle of the view.
    fn open_menu_inside(&self) -> bool {
        self.open_menu(
            f64::from(self.view.width()) / 2.0,
            f64::from(self.view.height()) / 2.0,
        );
        true
    }

    /// Opens the menu with Copy and Select All.
    fn open_menu(&self, x: f64, y: f64) {
        let popover = gtk4::Popover::new();
        popover.set_has_arrow(false);
        popover.set_halign(gtk4::Align::Start);
        popover.add_css_class("menu");
        let list = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        let item = |text: &str, act: fn(&Self)| {
            let button = gtk4::Button::with_label(text);
            button.add_css_class("flat");
            button.add_css_class("selection-menu-item");
            if let Some(label) = button.child().and_downcast::<gtk4::Label>() {
                label.set_xalign(0.0);
            }
            let chosen = self.with(move |this, ()| act(this));
            let menu = popover.downgrade();
            button.connect_clicked(move |_| {
                if let Some(menu) = menu.upgrade() {
                    menu.popdown();
                }
                chosen(());
            });
            list.append(&button);
            button
        };
        item("Copy", Self::copy).set_sensitive(self.is_active());
        item("Select All", Self::select_all);
        popover.set_child(Some(&list));
        popover.set_parent(&self.scroller);
        popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        let hidden = self.scroller.connect_unmap(glib::clone!(
            #[weak]
            popover,
            move |_| {
                popover.popdown();
                if popover.parent().is_some() {
                    popover.unparent();
                }
            }
        ));
        let hidden = RefCell::new(Some(hidden));
        let scroller = self.scroller.downgrade();
        popover.connect_closed(move |popover| {
            if let (Some(scroller), Some(id)) = (scroller.upgrade(), hidden.take()) {
                scroller.disconnect(id);
            }
            let popover = popover.clone();
            glib::idle_add_local_once(move || {
                if popover.parent().is_some() {
                    popover.unparent();
                }
            });
        });
        popover.popup();
    }

    /// Returns the widget that draws the highlight, for tests.
    #[cfg(test)]
    pub fn marks(&self) -> &Marks {
        &self.marks
    }

    /// Returns the areas highlighted, for tests.
    #[cfg(test)]
    pub fn marked(&self) -> Vec<Rect> {
        self.marks.imp().rects.borrow().clone()
    }
}

/// Returns whether typing goes into `widget`.
fn takes_typing(widget: &gtk4::Widget) -> bool {
    widget
        .downcast_ref::<gtk4::TextView>()
        .is_some_and(gtk4::TextView::is_editable)
        || widget.is::<gtk4::Editable>()
}

/// Returns the selected parts of a row's texts.
fn selected(pieces: &[Piece], row: usize, from: Place, to: Place) -> Vec<Part> {
    let mut passed = None;
    let mut out = Vec::new();
    for (i, piece) in pieces.iter().enumerate() {
        let Some(range) = span(from, to, row, i, piece.text.chars().count()) else {
            continue;
        };
        let ends_here = [from, to].iter().any(|p| (p.row, p.piece) == (row, i));
        if piece.aside && !ends_here {
            passed.get_or_insert(piece.gap);
            continue;
        }
        out.push(Part {
            gap: passed.take().unwrap_or(piece.gap),
            kind: piece.kind,
            text: slice(&piece.text, range).to_owned(),
        });
    }
    out
}

/// Takes away the selection `widget` made itself and returns whether it had one.
fn collapse(widget: &gtk4::Widget) -> bool {
    if let Some(label) = widget.downcast_ref::<gtk4::Label>() {
        if let Some((_, end)) = label.selection_bounds() {
            label.select_region(end, end);
            return true;
        }
    } else if let Some(view) = widget
        .downcast_ref::<gtk4::TextView>()
        .filter(|v| !v.is_editable())
    {
        let buffer = view.buffer();
        if let Some((_, end)) = buffer.selection_bounds() {
            buffer.place_cursor(&end);
            return true;
        }
    }
    false
}

/// Returns the character of `text` nearest a point of the widget that shows it.
fn offset_at(widget: &gtk4::Widget, text: &str, at: Point) -> usize {
    if let Some(label) = widget.downcast_ref::<gtk4::Label>() {
        let (x, y) = label.layout_offsets();
        let units = |v: f32| (v * pango::SCALE as f32) as i32;
        let (_, byte, trailing) = label
            .layout()
            .xy_to_index(units(at.x() - x as f32), units(at.y() - y as f32));
        return char_at(text, usize::try_from(byte).unwrap_or(0))
            + usize::try_from(trailing).unwrap_or(0);
    }
    let Some(view) = widget.downcast_ref::<gtk4::TextView>() else {
        return 0;
    };
    let (x, y) =
        view.window_to_buffer_coords(gtk4::TextWindowType::Widget, at.x() as i32, at.y() as i32);
    let offset = match view.iter_at_position(x, y) {
        Some((iter, trailing)) => iter.offset() + trailing,
        None => beside_line(view, x, y).offset(),
    };
    usize::try_from(offset).unwrap_or(0)
}

/// Returns the end of the shown line at `y` that is nearest `x`.
fn beside_line(view: &gtk4::TextView, x: i32, y: i32) -> gtk4::TextIter {
    let mut first = view.line_at_y(y).0;
    loop {
        let mut next = first;
        if !view.forward_display_line(&mut next)
            || next.line() != first.line()
            || view.iter_location(&next).y() > y
        {
            break;
        }
        first = next;
    }
    let mut last = first;
    if !last.ends_line() {
        view.forward_display_line_end(&mut last);
    }
    let far = |iter: &gtk4::TextIter| (view.iter_location(iter).x() - x).abs();
    if far(&first) < far(&last) {
        first
    } else {
        last
    }
}

/// Returns the edges of each stretch of one direction in `from..to` of a line of `view`.
fn edges_of(
    view: &gtk4::TextView,
    line: &str,
    from: gtk4::TextIter,
    to: gtk4::TextIter,
) -> Vec<(i32, i32)> {
    let start = from.offset() - from.line_offset();
    let (from, to) = (from.offset(), to.offset());
    let layout = view.create_pango_layout(Some(line));
    let runs = layout
        .line_readonly(0)
        .map(|l| l.runs())
        .unwrap_or_default();
    let place = |byte: i32| start + char_at(line, usize::try_from(byte).unwrap_or(0)) as i32;
    let edge = |at: i32| {
        let spot = view.iter_location(&view.buffer().iter_at_offset(at));
        (spot.x(), spot.x() + spot.width())
    };
    runs.iter()
        .filter_map(|run| {
            let item = run.item();
            let first = place(item.offset()).max(from);
            let last = place(item.offset() + item.length()).min(to) - 1;
            if first > last {
                return None;
            }
            let ((a, b), (c, d)) = (edge(first), edge(last));
            Some((a.min(b).min(c).min(d), a.max(b).max(c).max(d)))
        })
        .collect()
}

/// Calls `push` with the area of each line of characters `range` in `label`.
fn mark_label(
    label: &gtk4::Label,
    text: &str,
    range: Range<usize>,
    push: &mut impl FnMut(f32, f32, f32, f32),
) {
    let (left, top) = label.layout_offsets();
    let (start, end) = (byte_at(text, range.start), byte_at(text, range.end));
    let units = |v: i32| v as f32 / pango::SCALE as f32;
    let layout = label.layout();
    let mut lines = layout.iter();
    loop {
        if let Some(line) = lines.line_readonly() {
            let first = usize::try_from(line.start_index()).unwrap_or(0);
            let last = first + usize::try_from(line.length()).unwrap_or(0);
            let (from, to) = (start.max(first), end.min(last));
            if from < to {
                let (y0, y1) = lines.line_yrange();
                for run in line.x_ranges(from as i32, to as i32).as_chunks::<2>().0 {
                    push(
                        left as f32 + units(run[0]),
                        top as f32 + units(y0),
                        units(run[1] - run[0]).max(1.0),
                        units(y1 - y0),
                    );
                }
            }
        }
        if !lines.next_line() {
            break;
        }
    }
}

/// Calls `push` with the area of each shown line of characters `range` in `view`.
fn mark_view(
    view: &gtk4::TextView,
    range: Range<usize>,
    push: &mut impl FnMut(f32, f32, f32, f32),
) {
    let buffer = view.buffer();
    let (start, end) = (
        buffer.iter_at_offset(range.start as i32),
        buffer.iter_at_offset(range.end as i32),
    );
    let shown = view.visible_rect();
    let top = view.line_at_y(shown.y()).0.line();
    let bottom = view.line_at_y(shown.y() + shown.height()).0.line();
    for line in start.line().max(top)..=end.line().min(bottom) {
        let from = if line == start.line() {
            start
        } else {
            match buffer.iter_at_line(line) {
                Some(iter) => iter,
                None => return,
            }
        };
        let to = if line == end.line() {
            end
        } else {
            let mut iter = from;
            if !iter.ends_line() {
                iter.forward_to_line_end();
            }
            iter
        };
        if line == end.line() && from == to {
            continue;
        }
        let (left, right) = (view.iter_location(&from), view.iter_location(&to));
        let mut whole = from;
        whole.set_line_offset(0);
        let mut finish = whole;
        if !finish.ends_line() {
            finish.forward_to_line_end();
        }
        let text = buffer.slice(&whole, &finish, true);
        let edges = if text.chars().any(turns_text) {
            edges_of(view, &text, from, to)
        } else {
            vec![(left.x(), right.x())]
        };
        let edges = if edges.is_empty() {
            vec![(left.x(), left.x())]
        } else {
            edges
        };
        for (start, width) in stretches(&edges) {
            let (x, y) =
                view.buffer_to_window_coords(gtk4::TextWindowType::Widget, start, left.y());
            push(
                x as f32,
                y as f32,
                (width as f32).max(LEAST_WIDTH),
                left.height() as f32,
            );
        }
    }
}
