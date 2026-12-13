//! The thread's live Map: what the main thread, its sub-agents and its workers did, as a graph
//! beside the conversation. Branches leave the main line where they were started and come back
//! where their result was taken; each row is a phase, a reply, a fork, a join, an end, a message
//! or a request waiting for the user. Picking a row shows it in the side pane, with what can be
//! done about it: show it in the conversation, open a branch's transcript, message, stop or close
//! a worker, and bring a branch's result into the main thread's draft.
//!
//! It only reads [`Activity`], the fold the view keeps; every action goes back to the view as a
//! [`MapEvent`], which takes the routes the rest of the view already uses.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use agent_core::activity::{
    Activity, EndKind, Layout, NeedKind, PhaseKind, RowKind, StepSort, StepStatus, Target, TrackId,
    TrackOrigin, TrackState, MAIN,
};
use gtk4::glib;

use super::activity_panel::{PanelTask, TaskKey};
use super::map_cards::LiveCards;

/// Pixels between two lanes of the gutter.
const LANE: f64 = 14.0;
/// Rows the Map draws at most; older ones are summarised in one line at the top.
const SHOWN_MAX: usize = 3_000;

/// What the user asked for on the Map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MapEvent {
    /// Bring the main thread's item into view in the conversation.
    ShowItem(String),
    /// Open a branch's own transcript (a worker's inspector or a sub-agent's panel), by its key.
    OpenTrack(String),
    /// Open a background task's output.
    OpenTask(TaskKey),
    /// Go to a request waiting for the user (`track` key, empty for the main thread; request).
    Review(String, String),
    /// Send a worker a message.
    Send(String, String),
    Stop(String),
    Close(String),
    /// Put a branch's last reply in the main thread's draft.
    BringResult(TrackId),
}

/// What a sort of step is drawn in, from the scheme in use (never the only cue: its glyph and
/// its dot's shape say it too).
pub(super) fn sort_colour(sort: StepSort) -> (f64, f64, f64) {
    let c = crate::palette::kind_rgb(sort);
    (c.0, c.1, c.2)
}

/// A track's name as a row says it: `W1 (Port the parser)`.
pub(super) fn track_name(a: &Activity, t: TrackId) -> String {
    let Some(track) = a.tracks.get(t) else {
        return String::new();
    };
    match &track.name {
        Some(name) if t != MAIN => format!("{} ({name})", track.label),
        _ => track.label.clone(),
    }
}

/// What a track is doing, in words.
pub(super) fn state_text(state: TrackState) -> String {
    match state {
        TrackState::Running => "Working".to_owned(),
        TrackState::Joined(how) => format!("Came back {}", how.label()),
        TrackState::Uncollected => "Finished, result not taken yet".to_owned(),
        TrackState::Ended(how) => how.label().to_owned(),
    }
}

/// A row's line of text and its accessible name (the same words).
pub(super) fn row_text(a: &Activity, index: usize) -> String {
    let Some(row) = a.rows.get(index) else {
        return String::new();
    };
    let on = |t: TrackId| {
        if t == MAIN {
            String::new()
        } else {
            format!("{} · ", a.tracks.get(t).map_or("", |tr| tr.label.as_str()))
        }
    };
    match &row.kind {
        RowKind::Turn {
            index,
            prompt,
            state,
        } => {
            let what = match prompt {
                Some(p) if !p.is_empty() => p.clone(),
                _ => "Started without a prompt (woken)".to_owned(),
            };
            let end = match state {
                Some(agent_core::event::TurnState::Failed) => " · failed",
                Some(agent_core::event::TurnState::Interrupted) => " · stopped",
                _ => "",
            };
            format!("Turn {index} · {what}{end}")
        }
        RowKind::Phase(p) => match a.phases.get(*p) {
            Some(phase) => {
                let thinking = if phase.thinking > 0 {
                    " · after thinking"
                } else {
                    ""
                };
                format!("{}{}{thinking}", on(row.track), a.phase_text(phase))
            }
            None => String::new(),
        },
        RowKind::Reply { text } if text.is_empty() => format!("{}Replying…", on(row.track)),
        RowKind::Reply { text } => format!(
            "{}Replied · {}",
            on(row.track),
            agent_core::activity::summary(text, 160)
        ),
        RowKind::Fork { child } => {
            let agent = a
                .tracks
                .get(*child)
                .and_then(|t| t.agent.clone())
                .map(|g| format!(" · {g}"))
                .unwrap_or_default();
            format!("↳ Started {}{agent}", track_name(a, *child))
        }
        RowKind::Join { child, how } => {
            format!("↲ {} came back {}", track_name(a, *child), how.label())
        }
        RowKind::End { how } => {
            let mark = match how {
                EndKind::Failed => "✕",
                EndKind::Stopped => "■",
                EndKind::Closed => "□",
            };
            format!(
                "{mark} {} {}",
                track_name(a, row.track),
                how.label().to_lowercase()
            )
        }
        RowKind::Message { from, to, text } => format!(
            "{} → {} · {text}",
            a.tracks.get(*from).map_or("", |t| t.label.as_str()),
            a.tracks.get(*to).map_or("", |t| t.label.as_str())
        ),
        RowKind::Need(n) => match a.needs.get(*n) {
            Some(need) => {
                let kind = match need.kind {
                    NeedKind::Approval => "Approval",
                    NeedKind::Question => "Question",
                    NeedKind::Form => "Form",
                };
                let state = if need.open { "Needs you" } else { "Answered" };
                format!("{}{state} · {kind} · {}", on(row.track), need.title)
            }
            None => String::new(),
        },
    }
}

/// The dot a row's track gets in the gutter: a phase's busiest sort, else neutral.
fn row_sort(a: &Activity, index: usize) -> Option<StepSort> {
    let RowKind::Phase(p) = &a.rows.get(index)?.kind else {
        return None;
    };
    let phase = a.phases.get(*p)?;
    let (counts, _) = a.phase_counts(phase);
    StepSort::ALL
        .iter()
        .copied()
        .max_by_key(|s| counts[s.index()])
        .filter(|s| counts[s.index()] > 0)
}

/// The glyph a sort of step is drawn with: the one its transcript card carries.
pub(super) fn sort_icon(sort: StepSort) -> &'static str {
    match sort {
        StepSort::Read => "at-x-office-document-symbolic",
        StepSort::Search => "at-system-search-symbolic",
        StepSort::Edit => "at-document-edit-symbolic",
        StepSort::Command => "at-utilities-terminal-symbolic",
        StepSort::Mcp => crate::icons::MCP_ICON,
        StepSort::Web => "at-network-server-symbolic",
        StepSort::Agent => crate::icons::SUBAGENT_ICON,
        StepSort::Other => "at-applications-engineering-symbolic",
    }
}

/// A row's leading glyph and what it stands for (its tooltip): a phase shows its busiest sort,
/// every other row what kind of row it is.
pub(super) fn row_icon(a: &Activity, index: usize) -> (&'static str, &'static str) {
    let Some(row) = a.rows.get(index) else {
        return ("at-applications-engineering-symbolic", "");
    };
    match &row.kind {
        RowKind::Turn { .. } => ("at-chat-message-new-symbolic", "Your prompt"),
        RowKind::Phase(_) => row_sort(a, index).map_or(
            ("at-applications-engineering-symbolic", "Tool calls"),
            |s| (sort_icon(s), s.title()),
        ),
        RowKind::Reply { .. } => ("at-view-list-bullet-symbolic", "Reply"),
        RowKind::Fork { .. } => (crate::icons::SUBAGENT_ICON, "Branch started"),
        RowKind::Join { .. } => ("at-object-select-symbolic", "Branch came back"),
        RowKind::End { how } => match how {
            EndKind::Failed => ("at-dialog-error-symbolic", "Branch failed"),
            EndKind::Stopped => ("at-media-playback-stop-symbolic", "Branch stopped"),
            EndKind::Closed => ("at-window-close-symbolic", "Branch closed"),
        },
        RowKind::Message { .. } => ("at-go-next-symbolic", "Message"),
        RowKind::Need(n) => match a.needs.get(*n).map(|n| n.kind) {
            Some(NeedKind::Question) => ("at-dialog-question-symbolic", "Question"),
            Some(NeedKind::Form) => ("at-document-properties-symbolic", "Form"),
            _ => ("at-security-medium-symbolic", "Approval"),
        },
    }
}

/// A phase row's chips: each sort it holds with its count, in [`StepSort::ALL`] order, and its
/// failures (empty for any other row).
pub(super) fn row_chips(a: &Activity, index: usize) -> (Vec<(StepSort, usize)>, usize) {
    let Some(RowKind::Phase(p)) = a.rows.get(index).map(|r| &r.kind) else {
        return (Vec::new(), 0);
    };
    let Some(phase) = a.phases.get(*p) else {
        return (Vec::new(), 0);
    };
    let (counts, failed) = a.phase_counts(phase);
    let chips = StepSort::ALL
        .iter()
        .filter(|s| counts[s.index()] > 0)
        .map(|&s| (s, counts[s.index()]))
        .collect();
    (chips, failed)
}

/// A sort's glyph drawn in its colour ([`crate::palette::kind_class`]), its name the tooltip.
pub(super) fn sort_glyph(sort: StepSort) -> gtk4::Image {
    gtk4::Image::builder()
        .icon_name(sort_icon(sort))
        .tooltip_text(sort.title())
        .css_classes([crate::palette::kind_class(sort)])
        .accessible_role(gtk4::AccessibleRole::Presentation)
        .build()
}

/// A sort's chip: its coloured glyph and its count, the words in the tooltip.
pub(super) fn sort_chip(sort: StepSort, n: usize) -> gtk4::Box {
    chip(
        sort_icon(sort),
        n,
        &sort.noun(n),
        None,
        Some(crate::palette::kind_class(sort)),
    )
}

/// One chip: a glyph (in `glyph_class`, when given) and a number, its words in the tooltip;
/// `class` styles the whole chip.
fn chip(
    icon: &str,
    n: usize,
    tooltip: &str,
    class: Option<&str>,
    glyph_class: Option<&str>,
) -> gtk4::Box {
    let chip = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(2)
        .tooltip_text(tooltip)
        .accessible_role(gtk4::AccessibleRole::Presentation)
        .build();
    let image = gtk4::Image::from_icon_name(icon);
    image.set_pixel_size(12);
    if let Some(glyph_class) = glyph_class {
        image.add_css_class(glyph_class);
    }
    chip.append(&image);
    let label = gtk4::Label::builder()
        .label(n.to_string())
        .css_classes(["caption", "numeric"])
        .build();
    chip.append(&label);
    if let Some(class) = class {
        chip.add_css_class(class);
    }
    chip
}

/// The style classes a row's label takes from its kind: a turn reads as a heading, a reply
/// and an answered request recede, a branch's end in failure reads as an error.
fn row_classes(a: &Activity, index: usize) -> &'static [&'static str] {
    match a.rows.get(index).map(|r| &r.kind) {
        Some(RowKind::Turn { .. }) => &["heading"],
        Some(RowKind::Reply { .. }) => &["dim-label"],
        Some(RowKind::End {
            how: EndKind::Failed,
        }) => &["error"],
        Some(RowKind::Need(n)) if !a.needs.get(*n).is_some_and(|n| n.open) => &["dim-label"],
        _ => &[],
    }
}

/// Everything a gutter's draw function reads: the layout, which track is hovered or focused,
/// and each row's track and dot.
#[derive(Default)]
struct Gutters {
    layout: Layout,
    /// The track each row is on, and the sort its dot is drawn in.
    rows: Vec<(TrackId, Option<StepSort>, bool)>,
    /// Followed branch: the others are drawn faint.
    follow: Option<TrackId>,
    /// The track whose lane each lane index holds at each row is not kept; the follow dims by
    /// the row's own track and by lanes the followed track uses.
    follow_lane: Option<usize>,
}

/// One built row.
struct Built {
    row: gtk4::ListBoxRow,
    gutter: gtk4::DrawingArea,
    icon: gtk4::Image,
    label: gtk4::Label,
    chips: gtk4::Box,
    review: gtk4::Button,
    text: String,
    /// What the glyph, chips and classes were drawn from, so a refresh redraws only a change.
    look: Look,
}

/// A row's glyph, its chips and its label's classes.
#[derive(Clone, PartialEq, Default)]
struct Look {
    icon: (&'static str, &'static str),
    /// The sort whose colour the glyph takes (a phase's busiest).
    kind: Option<StepSort>,
    chips: (Vec<(StepSort, usize)>, usize),
    classes: &'static [&'static str],
}

impl Look {
    fn of(a: &Activity, index: usize) -> Self {
        Self {
            icon: row_icon(a, index),
            kind: row_sort(a, index),
            chips: row_chips(a, index),
            classes: row_classes(a, index),
        }
    }
}

pub(super) struct ActivityMap {
    /// What the view packs: a Region named "Activity map".
    pub root: gtk4::Box,
    activity: Rc<RefCell<Activity>>,
    list: gtk4::ListBox,
    scroller: gtk4::ScrolledWindow,
    older: gtk4::Label,
    /// The branches and background tasks at work, under the rows.
    pub(super) live: Rc<LiveCards>,
    side: gtk4::Box,
    built: RefCell<Vec<Built>>,
    /// The first fold row the list draws (older ones are summarised).
    first: Cell<usize>,
    shown_rev: Cell<u64>,
    /// The fold rows whose words were worked out again (tests).
    #[cfg(test)]
    redrawn: RefCell<Vec<usize>>,
    selected: Cell<Option<usize>>,
    gutters: Rc<RefCell<Gutters>>,
    events: Rc<dyn Fn(MapEvent)>,
    /// The side pane's message field, when the selected branch can be messaged (M goes there).
    field: RefCell<Option<gtk4::Entry>>,
    /// Follow the newest rows until the user scrolls up.
    stick: Rc<Cell<bool>>,
}

impl ActivityMap {
    pub(super) fn new(activity: Rc<RefCell<Activity>>, events: Rc<dyn Fn(MapEvent)>) -> Rc<Self> {
        let root = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .vexpand(true)
            .hexpand(true)
            .accessible_role(gtk4::AccessibleRole::Region)
            .css_classes(["activity-map"])
            .build();
        root.update_property(&[gtk4::accessible::Property::Label("Activity map")]);
        let list = gtk4::ListBox::builder()
            .selection_mode(gtk4::SelectionMode::Single)
            // A click picks a row; Enter or a double click opens it.
            .activate_on_single_click(false)
            .css_classes(["activity-map-list"])
            .build();
        list.update_property(&[gtk4::accessible::Property::Label(
            "What the thread and its branches did, oldest first",
        )]);
        let older = gtk4::Label::builder()
            .xalign(0.0)
            .visible(false)
            .css_classes(["dim-label", "caption"])
            .margin_start(12)
            .margin_top(6)
            .build();
        let map_slot: Rc<std::cell::OnceCell<std::rc::Weak<ActivityMap>>> = Rc::default();
        let live = LiveCards::new(events.clone(), {
            let slot = map_slot.clone();
            Box::new(move || {
                if let Some(map) = slot.get().and_then(std::rc::Weak::upgrade) {
                    map.focus_rows();
                }
            })
        });
        let column = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        column.append(&older);
        column.append(&list);
        column.append(&live.root);
        let scroller = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vexpand(true)
            .hexpand(true)
            .child(&column)
            .build();
        let side = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(8)
            .margin_start(12)
            .margin_end(12)
            .margin_top(12)
            .margin_bottom(12)
            .width_request(260)
            .build();
        side.update_property(&[gtk4::accessible::Property::Label("Selected activity")]);
        let side_scroll = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .child(&side)
            .build();
        let paned = gtk4::Paned::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .start_child(&scroller)
            .end_child(&side_scroll)
            .resize_end_child(false)
            .shrink_end_child(false)
            .vexpand(true)
            .build();
        root.append(&paned);

        let map = Rc::new(Self {
            root,
            activity,
            list,
            scroller,
            older,
            live,
            side,
            built: RefCell::new(Vec::new()),
            first: Cell::new(0),
            shown_rev: Cell::new(u64::MAX),
            #[cfg(test)]
            redrawn: RefCell::default(),
            selected: Cell::new(None),
            gutters: Rc::new(RefCell::new(Gutters::default())),
            events,
            field: RefCell::new(None),
            stick: Rc::new(Cell::new(true)),
        });
        // Set once: the Map is made only here.
        let _ = map_slot.set(Rc::downgrade(&map));
        let weak = Rc::downgrade(&map);
        map.list.connect_row_selected(move |_, row| {
            if let Some(map) = weak.upgrade() {
                let index = row.map(|r| r.index()).filter(|i| *i >= 0);
                map.select(index.map(|i| i as usize + map.first.get()));
            }
        });
        let weak = Rc::downgrade(&map);
        map.list.connect_row_activated(move |_, row| {
            if let Some(map) = weak.upgrade() {
                let index = row.index();
                if index >= 0 {
                    map.activate(index as usize + map.first.get());
                }
            }
        });
        // Scrolled up: stop following; back at the end: follow again.
        let stick = Rc::clone(&map.stick);
        map.scroller
            .vadjustment()
            .connect_value_changed(move |adj| {
                stick.set(adj.value() + adj.page_size() >= adj.upper() - 4.0);
            });
        map.install_keys();
        map.show_nothing();
        map
    }

    /// M: the selected branch's message field; Escape: back to the list.
    fn install_keys(self: &Rc<Self>) {
        let keys = gtk4::EventControllerKey::new();
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, state| {
            let Some(map) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let plain = !state.intersects(
                gtk4::gdk::ModifierType::CONTROL_MASK
                    | gtk4::gdk::ModifierType::ALT_MASK
                    | gtk4::gdk::ModifierType::SUPER_MASK,
            );
            let in_field =
                map.field.borrow().as_ref().is_some_and(|f| {
                    f.has_focus() || f.first_child().is_some_and(|c| c.has_focus())
                });
            match key {
                gtk4::gdk::Key::m | gtk4::gdk::Key::M if plain && !in_field => {
                    if let Some(field) = map.field.borrow().as_ref() {
                        field.grab_focus();
                        return glib::Propagation::Stop;
                    }
                    glib::Propagation::Proceed
                }
                gtk4::gdk::Key::Escape if in_field || map.side_has_focus() => {
                    map.focus_selected();
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        });
        self.root.add_controller(keys);
    }

    fn side_has_focus(&self) -> bool {
        self.root
            .root()
            .and_then(|r| gtk4::prelude::RootExt::focus(&r))
            .is_some_and(|f| f.is_ancestor(&self.side))
    }

    /// Focus on the selected row, or the newest.
    pub(super) fn focus_selected(&self) {
        let built = self.built.borrow();
        let row = self
            .selected
            .get()
            .and_then(|i| i.checked_sub(self.first.get()))
            .and_then(|i| built.get(i))
            .or_else(|| built.last());
        if let Some(b) = row {
            b.row.grab_focus();
        }
    }

    /// Focus on the rows: the selected or newest one, else the empty list.
    fn focus_rows(&self) {
        if self.built.borrow().is_empty() {
            self.list.grab_focus();
        } else {
            self.focus_selected();
        }
    }

    /// Selects the first request still waiting for the user and focuses it. False with none.
    pub(super) fn select_first_need(&self) -> bool {
        let target = {
            let a = self.activity.borrow();
            a.rows.iter().position(
                |r| matches!(r.kind, RowKind::Need(n) if a.needs.get(n).is_some_and(|n| n.open)),
            )
        };
        let Some(index) = target else { return false };
        let Some(b) = index
            .checked_sub(self.first.get())
            .and_then(|i| self.built.borrow().get(i).map(|b| b.row.clone()))
        else {
            return false;
        };
        self.list.select_row(Some(&b));
        b.grab_focus();
        true
    }

    /// Redraws from the fold when it moved since the last time: only the rows that changed, with
    /// the drawn window slid along by taking rows off its head.
    pub(super) fn refresh(self: &Rc<Self>) {
        let since = self.shown_rev.get();
        let a = self.activity.borrow();
        if a.revision == since {
            return;
        }
        self.shown_rev.set(a.revision);
        let first = a.rows.len().saturating_sub(SHOWN_MAX);
        let refocus = self.drop_head(first);
        self.older.set_visible(first > 0);
        if first > 0 {
            self.older.set_label(&format!(
                "{first} earlier rows are summarised in the Activity tab."
            ));
        }
        let renamed = a.renamed > since;
        let (dirty, width, moved, widened) = {
            let mut g = self.gutters.borrow_mut();
            let drawn = g.rows.len();
            let dirty: Vec<usize> = (first..a.rows.len())
                .filter(|&i| i >= drawn || renamed || a.rows[i].changed > since)
                .collect();
            // Lanes follow from the rows alone, so only a new row moves them.
            let moved = drawn != a.rows.len();
            let before = g.layout.width;
            if moved {
                g.layout = a.layout();
                g.rows.resize(a.rows.len(), (MAIN, None, false));
            }
            for &i in &dirty {
                g.rows[i] = (a.rows[i].track, row_sort(&a, i), open_need(&a, i));
            }
            g.follow_lane = g
                .follow
                .and_then(|t| g.layout.track_lanes.get(t).copied().flatten());
            let width = g.layout.width;
            (dirty, width, moved, width != before)
        };
        let mut built = self.built.borrow_mut();
        for &index in &dirty {
            #[cfg(test)]
            self.redrawn.borrow_mut().push(index);
            let text = row_text(&a, index);
            let look = Look::of(&a, index);
            if let Some(b) = built.get_mut(index - first) {
                if b.text != text {
                    b.label.set_label(&text);
                    b.row
                        .update_property(&[gtk4::accessible::Property::Label(&text)]);
                    b.text = text;
                }
                if b.look != look {
                    apply_look(b, &look);
                    b.look = look;
                }
                b.review.set_visible(open_need(&a, index));
                b.gutter.queue_draw();
                continue;
            }
            let mut b = self.build_row(index, &text, width);
            apply_look(&b, &look);
            b.look = look;
            b.review.set_visible(open_need(&a, index));
            self.list.append(&b.row);
            built.push(b);
        }
        if widened {
            for b in built.iter() {
                b.gutter.set_content_width(gutter_width(width));
            }
        }
        if moved {
            for b in built.iter() {
                b.gutter.queue_draw();
            }
        }
        drop(built);
        if refocus {
            self.focus_selected();
        }
        self.live.update(&a);
        drop(a);
        if let Some(i) = self.selected.get() {
            self.show_detail(i);
        }
        if self.stick.get() {
            let adj = self.scroller.vadjustment();
            glib::idle_add_local_once(move || adj.set_value(adj.upper()));
        }
    }

    /// Takes off the rows now older than `first`, the oldest the list draws. Whether one of
    /// them held the focus.
    fn drop_head(&self, first: usize) -> bool {
        let gone = first.saturating_sub(self.first.replace(first));
        // Taken out before they leave the list: a removed row that was selected calls back.
        let dropped: Vec<Built> = {
            let mut built = self.built.borrow_mut();
            let gone = gone.min(built.len());
            built.drain(..gone).collect()
        };
        let mut focused = false;
        for b in dropped {
            focused |= b.row.is_focus() || b.row.focus_child().is_some();
            self.list.remove(&b.row);
        }
        focused
    }

    fn build_row(self: &Rc<Self>, index: usize, text: &str, width: usize) -> Built {
        let gutter = gtk4::DrawingArea::builder()
            .content_width(gutter_width(width))
            .vexpand(true)
            .accessible_role(gtk4::AccessibleRole::Presentation)
            .build();
        let gutters = Rc::clone(&self.gutters);
        gutter.set_draw_func(move |area, cr, w, h| {
            draw_gutter(&gutters.borrow(), index, area, cr, w, h);
        });
        let label = gtk4::Label::builder()
            .label(text)
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(gtk4::pango::WrapMode::WordChar)
            .lines(3)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .hexpand(true)
            .margin_top(4)
            .margin_bottom(4)
            .build();
        let review = gtk4::Button::builder()
            .label("Review…")
            .valign(gtk4::Align::Center)
            .visible(false)
            .css_classes(["suggested-action", "pill", "activity-review"])
            .build();
        let weak = Rc::downgrade(self);
        review.connect_clicked(move |_| {
            if let Some(map) = weak.upgrade() {
                map.review(index);
            }
        });
        // The row's kind at a glance: its glyph (a phase's busiest sort), then the words, then a
        // phase's count of each sort it holds.
        let icon = gtk4::Image::builder()
            .valign(gtk4::Align::Center)
            .accessible_role(gtk4::AccessibleRole::Presentation)
            .build();
        let chips = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .valign(gtk4::Align::Center)
            .visible(false)
            .accessible_role(gtk4::AccessibleRole::Presentation)
            .build();
        let content = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        content.append(&gutter);
        content.append(&icon);
        content.append(&label);
        content.append(&chips);
        content.append(&review);
        content.set_margin_end(8);
        let row = gtk4::ListBoxRow::builder().child(&content).build();
        row.update_property(&[gtk4::accessible::Property::Label(text)]);
        // Hovering or focusing a row follows its branch: the other branches go faint.
        let motion = gtk4::EventControllerMotion::new();
        let weak = Rc::downgrade(self);
        motion.connect_enter(move |_, _, _| {
            if let Some(map) = weak.upgrade() {
                map.follow(Some(index));
            }
        });
        let weak = Rc::downgrade(self);
        motion.connect_leave(move |_| {
            if let Some(map) = weak.upgrade() {
                map.follow(map.selected.get());
            }
        });
        row.add_controller(motion);
        Built {
            row,
            gutter,
            icon,
            label,
            chips,
            review,
            text: text.to_owned(),
            look: Look::default(),
        }
    }

    /// Draws `index`'s branch strongly and the rest faint (`None`: every branch alike).
    fn follow(&self, index: Option<usize>) {
        let track = index.and_then(|i| self.activity.borrow().rows.get(i).map(|r| r.track));
        {
            let mut g = self.gutters.borrow_mut();
            if g.follow == track {
                return;
            }
            g.follow = track;
            g.follow_lane = track.and_then(|t| g.layout.track_lanes.get(t).copied().flatten());
        }
        for b in self.built.borrow().iter() {
            b.gutter.queue_draw();
        }
    }

    /// Draws the live cards under the list, whether the Map is shown or not.
    pub(super) fn refresh_live(&self) {
        self.live.update(&self.activity.borrow());
    }

    /// A finished background task whose card is still here.
    pub(super) fn ended_task(&self, key: &TaskKey) -> Option<PanelTask> {
        self.live.ended_task(key)
    }

    /// What runs in the background: a card each.
    pub(super) fn set_tasks(&self, tasks: Vec<PanelTask>) {
        if self.live.set_tasks(tasks) {
            self.refresh_live();
        }
    }

    /// The sub-agents and workers that wait on the user.
    pub(super) fn set_waiting(&self, waiting: std::collections::HashSet<String>) {
        if self.live.set_waiting(waiting) {
            self.refresh_live();
        }
    }

    fn select(self: &Rc<Self>, index: Option<usize>) {
        self.selected.set(index);
        self.follow(index);
        match index {
            Some(i) => self.show_detail(i),
            None => self.show_nothing(),
        }
    }

    /// Enter on a row: its request when one waits, else the main thread's item in the
    /// conversation, else the branch's transcript.
    fn activate(self: &Rc<Self>, index: usize) {
        if open_need(&self.activity.borrow(), index) {
            self.review(index);
            return;
        }
        let event = {
            let a = self.activity.borrow();
            let Some(row) = a.rows.get(index) else { return };
            match &row.kind {
                RowKind::Phase(p) if row.track == MAIN => a
                    .phases
                    .get(*p)
                    .and_then(|ph| ph.steps.first())
                    .and_then(|s| a.steps.get(*s))
                    .map(|s| MapEvent::ShowItem(s.item.clone())),
                RowKind::Fork { child } | RowKind::Join { child, .. } => a
                    .tracks
                    .get(*child)
                    .map(|t| MapEvent::OpenTrack(t.key.clone())),
                _ if row.track != MAIN => a
                    .tracks
                    .get(row.track)
                    .map(|t| MapEvent::OpenTrack(t.key.clone())),
                _ => None,
            }
        };
        if let Some(event) = event {
            (self.events)(event);
        }
    }

    fn review(&self, index: usize) {
        let event = {
            let a = self.activity.borrow();
            let Some(RowKind::Need(n)) = a.rows.get(index).map(|r| &r.kind) else {
                return;
            };
            let Some(need) = a.needs.get(*n) else { return };
            let key = a
                .tracks
                .get(need.track)
                .map(|t| t.key.clone())
                .unwrap_or_default();
            MapEvent::Review(key, need.request.clone())
        };
        (self.events)(event);
    }

    fn clear_side(&self) {
        while let Some(child) = self.side.first_child() {
            self.side.remove(&child);
        }
        *self.field.borrow_mut() = None;
    }

    fn show_nothing(&self) {
        self.clear_side();
        let label = gtk4::Label::builder()
            .label(
                "Pick a row to see what it did. Enter opens it; M messages a selected worker; \
                 Escape comes back here.",
            )
            .wrap(true)
            .xalign(0.0)
            .css_classes(["dim-label"])
            .build();
        self.side.append(&label);
    }

    fn heading(&self, text: &str) {
        let label = gtk4::Label::builder()
            .label(text)
            .wrap(true)
            .xalign(0.0)
            .css_classes(["heading"])
            .build();
        self.side.append(&label);
    }

    fn note(&self, text: &str) {
        let label = gtk4::Label::builder()
            .label(text)
            .wrap(true)
            .wrap_mode(gtk4::pango::WrapMode::WordChar)
            .xalign(0.0)
            .selectable(true)
            .build();
        self.side.append(&label);
    }

    fn button(self: &Rc<Self>, text: &str, event: MapEvent) -> gtk4::Button {
        let button = gtk4::Button::with_label(text);
        let events = Rc::clone(&self.events);
        button.connect_clicked(move |_| events(event.clone()));
        self.side.append(&button);
        button
    }

    /// The side pane for row `index`: what it is, its steps, and its branch's actions.
    fn show_detail(self: &Rc<Self>, index: usize) {
        // Keep a message being typed: the pane is redrawn as the fold moves.
        let typed = self.field.borrow().as_ref().map(|f| {
            (
                f.text().to_string(),
                f.has_focus() || f.first_child().is_some_and(|c| c.has_focus()),
            )
        });
        self.clear_side();
        let a = self.activity.borrow();
        let Some(row) = a.rows.get(index) else {
            drop(a);
            self.show_nothing();
            return;
        };
        let track_id = match &row.kind {
            RowKind::Fork { child } | RowKind::Join { child, .. } => *child,
            _ => row.track,
        };
        self.heading(&row_text(&a, index));
        if let RowKind::Phase(p) = &row.kind {
            if let Some(phase) = a.phases.get(*p) {
                let kind = match phase.kind {
                    PhaseKind::Explored => "What it read and searched",
                    PhaseKind::Changed => "What it changed",
                    PhaseKind::Ran => "What it ran",
                    PhaseKind::Called => "The MCP tools it called",
                    PhaseKind::Delegated => "What it handed off",
                };
                let label = gtk4::Label::builder()
                    .label(kind)
                    .xalign(0.0)
                    .css_classes(["dim-label", "caption"])
                    .build();
                self.side.append(&label);
                let steps = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
                for &s in phase.steps.iter().take(200) {
                    let Some(step) = a.steps.get(s) else { continue };
                    let mark = match step.status {
                        StepStatus::Running => "…",
                        StepStatus::Completed => "✓",
                        StepStatus::Failed => "✕ failed:",
                        StepStatus::Declined => "✕ declined:",
                        StepStatus::Interrupted => "■ stopped:",
                    };
                    let target = match &step.target {
                        Target::None => " (target not reported)",
                        _ => "",
                    };
                    let text = format!("{mark} {}{target}", step.title);
                    // The step's own sort glyph, so a phase mixing reads, searches and web
                    // calls tells each apart.
                    let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
                    let glyph = sort_glyph(step.sort);
                    glyph.set_valign(gtk4::Align::Start);
                    glyph.set_margin_top(2);
                    line.append(&glyph);
                    let words = gtk4::Label::builder()
                        .label(&text)
                        .xalign(0.0)
                        .hexpand(true)
                        .wrap(true)
                        .wrap_mode(gtk4::pango::WrapMode::WordChar)
                        .build();
                    if step.status.failed() {
                        words.add_css_class("error");
                    }
                    line.append(&words);
                    if row.track == MAIN {
                        let button = gtk4::Button::builder()
                            .child(&line)
                            .tooltip_text("Show in conversation")
                            .css_classes(["flat"])
                            .build();
                        button.update_property(&[gtk4::accessible::Property::Label(&format!(
                            "{text}. Show in conversation"
                        ))]);
                        let events = Rc::clone(&self.events);
                        let item = step.item.clone();
                        button.connect_clicked(move |_| events(MapEvent::ShowItem(item.clone())));
                        steps.append(&button);
                    } else {
                        steps.append(&line);
                    }
                }
                if phase.steps.len() > 200 {
                    steps.append(&gtk4::Label::new(Some(&format!(
                        "And {} more; the Activity tab's table lists them all.",
                        phase.steps.len() - 200
                    ))));
                }
                self.side.append(&steps);
            }
        }
        if let RowKind::Message { text, .. } | RowKind::Reply { text } = &row.kind {
            if !text.is_empty() {
                self.note(text);
            }
        }
        // The branch the row is about.
        let Some(track) = a.tracks.get(track_id).cloned() else {
            return;
        };
        drop(a);
        self.side
            .append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
        let who = match track.origin {
            TrackOrigin::Main => "The main thread".to_owned(),
            TrackOrigin::Native => format!("{}: the agent's own sub-agent", track.label),
            TrackOrigin::Supervised => format!("{}: a delegated worker", track.label),
        };
        self.heading(&who);
        let mut facts = Vec::new();
        if let Some(name) = &track.name {
            facts.push(name.clone());
        }
        if let Some(agent) = &track.agent {
            facts.push(format!("Runs on {agent}"));
        }
        if track_id != MAIN {
            facts.push(state_text(track.state));
        }
        facts.push(format!(
            "{} {}",
            track.steps,
            if track.steps == 1 {
                "action"
            } else {
                "actions"
            }
        ));
        if track.failures > 0 {
            facts.push(format!("{} failed", track.failures));
        }
        self.note(&facts.join(" · "));
        if track_id == MAIN {
            return;
        }
        self.button(
            "Open Full Transcript",
            MapEvent::OpenTrack(track.key.clone()),
        );
        if track
            .last_reply
            .as_ref()
            .is_some_and(|r| !r.trim().is_empty())
        {
            let b = self.button(
                "Bring Result into Main Thread",
                MapEvent::BringResult(track_id),
            );
            b.set_tooltip_text(Some(
                "Puts its last reply in the main thread's message box, marked as data. Nothing is sent.",
            ));
        }
        if track.origin != TrackOrigin::Supervised {
            return;
        }
        let live = track.state.is_live();
        let field = gtk4::Entry::builder()
            .placeholder_text(format!("Message {}", track.label))
            .build();
        field.update_property(&[gtk4::accessible::Property::Label(&format!(
            "Message {}",
            track.label
        ))]);
        let send = gtk4::Button::with_label("Send");
        let key = track.key.clone();
        let events = Rc::clone(&self.events);
        let entry = field.downgrade();
        let go = move || {
            if let Some(entry) = entry.upgrade() {
                let text = entry.text().trim().to_owned();
                if !text.is_empty() {
                    events(MapEvent::Send(key.clone(), text));
                    entry.set_text("");
                }
            }
        };
        let go = Rc::new(go);
        let g = Rc::clone(&go);
        field.connect_activate(move |_| g());
        send.connect_clicked(move |_| go());
        let line = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        field.set_hexpand(true);
        line.append(&field);
        line.append(&send);
        self.side.append(&line);
        if let Some((text, focused)) = typed {
            field.set_text(&text);
            if focused {
                field.grab_focus();
                field.set_position(-1);
            }
        }
        *self.field.borrow_mut() = Some(field);
        let actions = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        let stop = gtk4::Button::with_label("Stop");
        stop.set_sensitive(live);
        let events = Rc::clone(&self.events);
        let key = track.key.clone();
        stop.connect_clicked(move |_| events(MapEvent::Stop(key.clone())));
        let close = gtk4::Button::with_label("Close");
        let events = Rc::clone(&self.events);
        let key = track.key.clone();
        close.connect_clicked(move |_| events(MapEvent::Close(key.clone())));
        close.set_sensitive(!matches!(track.state, TrackState::Ended(EndKind::Closed)));
        actions.append(&stop);
        actions.append(&close);
        self.side.append(&actions);
    }

    /// The rows drawn (tests).
    #[cfg(test)]
    pub(super) fn shown_rows(&self) -> Vec<String> {
        self.built.borrow().iter().map(|b| b.text.clone()).collect()
    }

    /// Picks row `index` as a click would (tests).
    #[cfg(test)]
    pub(super) fn pick(self: &Rc<Self>, index: usize) {
        if let Some(b) = self.built.borrow().get(index) {
            self.list.select_row(Some(&b.row));
        }
    }

    /// The side pane's buttons' labels (tests).
    #[cfg(test)]
    pub(super) fn side_buttons(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![self.side.clone().upcast::<gtk4::Widget>()];
        while let Some(w) = stack.pop() {
            if let Some(b) = w.downcast_ref::<gtk4::Button>() {
                if let Some(l) = b.label() {
                    out.push(l.to_string());
                }
            }
            let mut c = w.first_child();
            while let Some(child) = c {
                c = child.next_sibling();
                stack.push(child);
            }
        }
        out.sort();
        out
    }
}

/// Now, in milliseconds since the epoch, as the fold's times are.
pub(super) fn now_ms() -> u64 {
    u64::try_from(glib::real_time() / 1000).unwrap_or(0)
}

/// What the header's needs button says for `n` requests waiting.
pub(super) fn needs_text(n: usize) -> String {
    if n == 1 {
        "1 needs you".to_owned()
    } else {
        format!("{n} need you")
    }
}

impl super::Inner {
    /// Whether the Map is shown in place of the conversation.
    pub(super) fn map_shown(&self) -> bool {
        self.views.visible_child_name().as_deref() == Some("map")
    }

    /// Shows the Map (`true`) or the conversation, as the header's switch does.
    pub(super) fn show_map(self: &Rc<Self>, map: bool) {
        self.views
            .set_visible_child_name(if map { "map" } else { "conversation" });
        if self.show_map.is_active() != map {
            self.show_map.set_active(map);
        }
        if self.show_conversation.is_active() == map {
            self.show_conversation.set_active(!map);
        }
        if map {
            self.map.refresh();
        }
    }

    /// The header's Conversation / Map switch and its "N need you" button.
    pub(super) fn connect_view_switch(self: &Rc<Self>) {
        self.show_map.set_group(Some(&self.show_conversation));
        let switch = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .valign(gtk4::Align::Center)
            .css_classes(["linked", "activity-switch"])
            .build();
        switch.update_property(&[gtk4::accessible::Property::Label("Thread view")]);
        self.show_conversation
            .set_tooltip_text(Some("The thread's messages and cards"));
        self.show_map.set_tooltip_text(Some(
            "What the thread, its sub-agents and its workers did, as a graph",
        ));
        switch.append(&self.show_conversation);
        switch.append(&self.show_map);
        let weak = Rc::downgrade(self);
        self.show_map.connect_toggled(move |b| {
            if let Some(inner) = weak.upgrade() {
                if inner.map_shown() != b.is_active() {
                    inner.show_map(b.is_active());
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.needs_button.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.show_map(true);
                if !inner.map.select_first_need() {
                    inner.map.focus_selected();
                }
            }
        });
        let slot = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        slot.append(&switch);
        slot.append(&self.needs_button);
        self.header.set_view_switch(&slot);
        // A narrow strip (its gauge dropped) has room for the switch's icons, not its words; the
        // names stay as the buttons' accessible names and tooltips.
        for (button, name) in [
            (&self.show_conversation, "Conversation"),
            (&self.show_map, "Map"),
        ] {
            button.update_property(&[gtk4::accessible::Property::Label(name)]);
        }
        // A narrow strip shows only the way to the other view.
        let narrow = Rc::new(Cell::new(false));
        let fit = {
            let weak = Rc::downgrade(self);
            let narrow = narrow.clone();
            move || {
                let Some(inner) = weak.upgrade() else { return };
                for button in [&inner.show_conversation, &inner.show_map] {
                    button.set_visible(!narrow.get() || !button.is_active());
                }
            }
        };
        let fit = Rc::new(fit);
        for button in [&self.show_conversation, &self.show_map] {
            let fit = fit.clone();
            button.connect_toggled(move |_| fit());
        }
        let weak = Rc::downgrade(self);
        self.header.connect_narrow(move |now| {
            let Some(inner) = weak.upgrade() else { return };
            narrow.set(now);
            fit();
            inner.label_needs(now);
            let narrow = now;
            for (button, name, icon) in [
                (
                    &inner.show_conversation,
                    "Conversation",
                    "at-chat-message-new-symbolic",
                ),
                (&inner.show_map, "Map", "agent-subagent-symbolic"),
            ] {
                if narrow {
                    button.set_icon_name(icon);
                } else {
                    button.set_label(name);
                }
            }
        });
    }

    /// The header's "needs you" button: shown while a request waits, its words cut to the count
    /// on a narrow strip (the words stay its accessible name and tooltip).
    fn label_needs(&self, narrow: bool) {
        let open = self.activity.borrow().open_needs().count();
        self.needs_button.set_visible(open > 0);
        if open == 0 {
            return;
        }
        let text = needs_text(open);
        let shown = if narrow {
            open.to_string()
        } else {
            text.clone()
        };
        self.needs_button.set_label(&shown);
        self.needs_button
            .update_property(&[gtk4::accessible::Property::Label(&text)]);
        self.needs_button.set_tooltip_text(Some(&format!(
            "{text}: show the first request waiting for you on the Map"
        )));
    }

    /// The fold moved: redraw the Map (when shown) and tell the Activity tab, once a frame.
    pub(super) fn queue_activity(self: &Rc<Self>) {
        if self.activity_queued.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let Some(inner) = weak.upgrade() else { return };
            inner.activity_queued.set(false);
            inner.label_needs(inner.header.is_narrow());
            // A shown Map draws its cards with its rows.
            if inner.map_shown() {
                inner.map.refresh();
            } else {
                inner.map.refresh_live();
            }
            let listeners: Vec<_> = inner.activity_listeners.borrow().clone();
            for listener in listeners {
                listener();
            }
        });
    }

    /// Carries out what the Map asked for, through the routes the rest of the view uses.
    pub(super) fn map_event(self: &Rc<Self>, event: MapEvent) {
        use crate::chat::WorkerAction;
        match event {
            MapEvent::ShowItem(id) => {
                let held = self.model.borrow().get(&id).is_some();
                if held {
                    self.show_map(false);
                    self.transcript.scroll_to_card(&id);
                } else {
                    self.worker_notice("That item is no longer in the conversation.");
                }
            }
            MapEvent::OpenTrack(key) => self.open_subagent(&key),
            MapEvent::OpenTask(key) => self.open_card(&super::activity_panel::Key::Task(key)),
            MapEvent::Review(key, request) => {
                if key.is_empty() {
                    self.show_map(false);
                    self.transcript.focus_pending_card(&request);
                } else if !self.open_worker(&key) {
                    // A provider's own sub-agent: its request is on the thread's shelf.
                    self.show_map(false);
                    self.transcript.focus_pending_card(&request);
                }
            }
            MapEvent::Send(key, _) | MapEvent::Stop(key) | MapEvent::Close(key)
                if self.delegation.borrow().live_scope_of(&key).is_none() =>
            {
                self.worker_notice("This worker is not running, so there is nothing to act on.");
            }
            MapEvent::Send(key, text) => {
                self.worker_act(&key, |scope| WorkerAction::Send { scope, text })
            }
            MapEvent::Stop(key) => self.worker_act(&key, |scope| WorkerAction::Cancel { scope }),
            MapEvent::Close(key) => self.worker_act(&key, |scope| WorkerAction::Close { scope }),
            MapEvent::BringResult(track) => self.bring_result(track),
        }
    }

    /// Sends a worker an action on its live run, the scoped route its inspector uses.
    fn worker_act(
        &self,
        key: &str,
        action: impl FnOnce(agent_core::delegation::scope::Scope) -> crate::chat::WorkerAction,
    ) {
        let scope = self.delegation.borrow().live_scope_of(key);
        let Some(scope) = scope else { return };
        if !self.backend.worker_action(action(scope)) {
            self.worker_notice(
                "The worker has moved on, or this action is not available now. Try again from \
                 its transcript.",
            );
        }
    }

    /// Puts a branch's last reply in the composer's draft: redacted, fenced and labelled as
    /// data, never sent.
    fn bring_result(self: &Rc<Self>, track: TrackId) {
        let reply = self
            .activity
            .borrow()
            .tracks
            .get(track)
            .and_then(|t| t.last_reply.clone());
        let excerpt = reply.and_then(|r| {
            agent_core::terminal_excerpt::format_excerpt(
                &r,
                agent_core::terminal_excerpt::Source::Branch,
                agent_core::terminal_excerpt::Caps::default(),
            )
        });
        match excerpt {
            Some(e) => {
                self.composer.insert_block(&e.text);
                self.show_map(false);
                self.composer.grab_focus();
            }
            None => self.worker_notice("That branch has no result to bring in."),
        }
    }
}

/// Draws `look` on a built row: its glyph and tooltip, its chips, its label's classes.
fn apply_look(b: &Built, look: &Look) {
    let (icon, what) = look.icon;
    b.icon.set_icon_name(Some(icon));
    b.icon.set_tooltip_text((!what.is_empty()).then_some(what));
    // A phase's glyph takes its busiest sort's colour; any other row's stays the text's.
    for sort in StepSort::ALL {
        b.icon.remove_css_class(crate::palette::kind_class(sort));
    }
    if let Some(sort) = look.kind {
        b.icon.add_css_class(crate::palette::kind_class(sort));
    }
    for class in ["heading", "dim-label", "error"] {
        b.label.remove_css_class(class);
    }
    for class in look.classes {
        b.label.add_css_class(class);
    }
    while let Some(child) = b.chips.first_child() {
        b.chips.remove(&child);
    }
    let (chips, failed) = &look.chips;
    for &(sort, n) in chips {
        b.chips.append(&sort_chip(sort, n));
    }
    if *failed > 0 {
        b.chips.append(&chip(
            "at-dialog-error-symbolic",
            *failed,
            &format!("{failed} failed"),
            Some("error"),
            None,
        ));
    }
    b.chips.set_visible(!chips.is_empty());
}

/// The mark a row's dot takes, so a sort reads by its shape as well as its colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mark {
    Dot,
    /// Edits: the change that matters most stands out.
    Diamond,
    /// Shell commands.
    Square,
    /// MCP calls.
    Triangle,
    /// Sub-agents.
    Ring,
}

pub(super) fn mark_of(sort: Option<StepSort>) -> Mark {
    match sort {
        Some(StepSort::Edit) => Mark::Diamond,
        Some(StepSort::Command) => Mark::Square,
        Some(StepSort::Mcp) => Mark::Triangle,
        Some(StepSort::Agent) => Mark::Ring,
        _ => Mark::Dot,
    }
}

/// Traces `mark` centred on (`cx`, `cy`) and fills it (a ring is stroked).
pub(super) fn draw_mark(cr: &gtk4::cairo::Context, mark: Mark, cx: f64, cy: f64, r: f64) {
    match mark {
        Mark::Dot => cr.arc(cx, cy, r, 0.0, std::f64::consts::TAU),
        Mark::Ring => {
            cr.arc(cx, cy, r, 0.0, std::f64::consts::TAU);
            cr.set_line_width(2.0);
            let _ = cr.stroke();
            return;
        }
        Mark::Diamond => {
            let r = r + 1.0;
            cr.move_to(cx, cy - r);
            cr.line_to(cx + r, cy);
            cr.line_to(cx, cy + r);
            cr.line_to(cx - r, cy);
            cr.close_path();
        }
        Mark::Square => cr.rectangle(cx - r, cy - r, 2.0 * r, 2.0 * r),
        Mark::Triangle => {
            let r = r + 1.5;
            cr.move_to(cx, cy - r);
            cr.line_to(cx + r, cy + r * 0.8);
            cr.line_to(cx - r, cy + r * 0.8);
            cr.close_path();
        }
    }
    let _ = cr.fill();
}

fn open_need(a: &Activity, index: usize) -> bool {
    matches!(a.rows.get(index).map(|r| &r.kind), Some(RowKind::Need(n)) if a.needs.get(*n).is_some_and(|n| n.open))
}

fn gutter_width(lanes: usize) -> i32 {
    (lanes.max(1) as f64 * LANE + LANE / 2.0) as i32
}

/// One row's gutter, git-graph style: every lane a branch runs in passes through, the row's
/// own lane has its dot, a fork curves out to the new lane and a join curves back in.
fn draw_gutter(
    g: &Gutters,
    index: usize,
    area: &gtk4::DrawingArea,
    cr: &gtk4::cairo::Context,
    _w: i32,
    h: i32,
) {
    let (Some(lanes), Some(&(track, sort, need))) = (g.layout.rows.get(index), g.rows.get(index))
    else {
        return;
    };
    let fg = area.color();
    let (r, gr, b) = (
        f64::from(fg.red()),
        f64::from(fg.green()),
        f64::from(fg.blue()),
    );
    let h = f64::from(h);
    let mid = h / 2.0;
    let x = |lane: usize| LANE / 2.0 + lane as f64 * LANE;
    let faint = |lane: usize| g.follow_lane.is_some_and(|f| f != lane);
    let stroke = |cr: &gtk4::cairo::Context, lane: usize| {
        let alpha = if faint(lane) {
            0.15
        } else if g.follow_lane == Some(lane) {
            0.9
        } else {
            0.45
        };
        cr.set_source_rgba(r, gr, b, alpha);
        let _ = cr.stroke();
    };
    cr.set_line_width(2.0);
    for &lane in &lanes.through {
        let top = if lanes.fork_to == Some(lane) {
            mid
        } else {
            0.0
        };
        cr.move_to(x(lane), top);
        cr.line_to(x(lane), h);
        stroke(cr, lane);
    }
    if !lanes.through.contains(&lanes.lane) {
        // The row's own lane ends here (an end row): from the top to its dot.
        cr.move_to(x(lanes.lane), 0.0);
        cr.line_to(x(lanes.lane), mid);
        stroke(cr, lanes.lane);
    }
    if let Some(to) = lanes.fork_to {
        cr.move_to(x(lanes.lane), mid);
        cr.curve_to(x(to), mid, x(to), mid, x(to), h);
        stroke(cr, to);
    }
    if let Some(from) = lanes.join_from {
        cr.move_to(x(from), 0.0);
        cr.curve_to(x(from), mid, x(from), mid, x(lanes.lane), mid);
        stroke(cr, from);
    }
    let dim = g.follow.is_some_and(|f| f != track);
    let alpha = if dim { 0.3 } else { 1.0 };
    let (dr, dg, db) = if need {
        let w = crate::palette::current().warning;
        (w.0, w.1, w.2)
    } else {
        sort.map_or((r, gr, b), sort_colour)
    };
    cr.set_source_rgba(dr, dg, db, alpha);
    let (mark, radius) = if need {
        (Mark::Dot, 5.0)
    } else {
        (mark_of(sort), 4.0)
    };
    draw_mark(cr, mark, x(lanes.lane), mid, radius);
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::event::{Envelope, Event, ItemKind, ItemStatus};
    use serde_json::json;

    fn started(id: &str, kind: ItemKind, title: &str, input: serde_json::Value) -> Envelope {
        Envelope::new(Event::ItemStarted {
            kind,
            title: title.to_owned(),
            input: Some(input),
            parent: None,
        })
        .item(id)
    }

    #[test]
    #[ignore = "native GTK; run alone in an isolated display"]
    fn native_the_map_redraws_only_changed_rows_and_slides_its_window() {
        let ctx = crate::testutil::native_init();
        let activity = Rc::new(RefCell::new(Activity::new()));
        let prompt = |id: usize| {
            activity.borrow_mut().apply_root(
                &started(&format!("u{id}"), ItemKind::UserMessage, "", json!(null)),
                None,
            );
        };
        for id in 0..SHOWN_MAX - 1 {
            prompt(id);
        }
        let map = ActivityMap::new(activity.clone(), Rc::new(|_| {}));
        let window = gtk4::Window::builder()
            .default_width(900)
            .default_height(600)
            .child(&map.root)
            .build();
        window.present();
        map.refresh();
        map.redrawn.take();
        let row = |i: i32| map.list.row_at_index(i).expect("row");
        let kept = row(2);
        kept.grab_focus();

        activity.borrow_mut().apply_root(
            &started("reply", ItemKind::AssistantMessage, "", json!({})),
            None,
        );
        map.refresh();
        assert_eq!(map.redrawn.take(), [SHOWN_MAX - 1], "only the new row");
        activity.borrow_mut().apply_root(
            &Envelope::delta("reply", agent_core::event::StreamKind::Assistant, "Done"),
            None,
        );
        map.refresh();
        assert_eq!(map.redrawn.take(), [SHOWN_MAX - 1], "only the reply");

        // Past what the list draws: the head row goes, the new one is added, the rest stay.
        prompt(SHOWN_MAX);
        map.refresh();
        assert_eq!(map.redrawn.take(), [SHOWN_MAX]);
        assert_eq!(map.built.borrow().len(), SHOWN_MAX);
        assert_eq!(row(1), kept, "a surviving row is the same widget");
        assert!(kept.is_focus(), "and keeps the focus");
        assert!(map.older.is_visible());
        assert!(map.older.text().starts_with("1 earlier rows"));
        assert_eq!(map.built.borrow()[1].text, row_text(&activity.borrow(), 2));

        // The focused row leaving the window hands the focus on.
        row(0).grab_focus();
        prompt(SHOWN_MAX + 1);
        map.refresh();
        while ctx.iteration(false) {}
        let focused = gtk4::prelude::RootExt::focus(&window).expect("focus");
        assert!(focused.is_ancestor(&map.list), "{focused:?}");
        window.destroy();
    }

    #[test]
    fn rows_read_as_words_with_their_branch() {
        let mut a = Activity::new();
        a.apply_root(
            &started("u", ItemKind::UserMessage, "", serde_json::Value::Null),
            None,
        );
        a.apply_root(
            &started(
                "t",
                ItemKind::Subagent,
                "Task",
                json!({"description": "Survey"}),
            ),
            None,
        );
        a.apply_root(
            &Envelope::new(Event::ItemStarted {
                kind: ItemKind::Command,
                title: "Bash".to_owned(),
                input: Some(json!({"command": "ls"})),
                parent: Some("t".to_owned()),
            })
            .item("c"),
            None,
        );
        a.apply_root(
            &Envelope::new(Event::ItemCompleted {
                status: ItemStatus::Failed,
                output: None,
                error: None,
            })
            .item("t"),
            None,
        );
        let rows: Vec<String> = (0..a.rows.len()).map(|i| row_text(&a, i)).collect();
        assert_eq!(
            rows,
            vec![
                "Turn 1 · Started without a prompt (woken)",
                "Delegated · 1 sub-agent · 1 failed · Subagent Survey",
                "↳ Started S1 (Survey)",
                "S1 · Ran · 1 command · Run ls",
                "✕ S1 (Survey) failed",
            ]
        );
        assert_eq!(state_text(a.tracks[1].state), "Failed");
        assert_eq!(row_sort(&a, 3), Some(StepSort::Command));
        assert_eq!(needs_text(1), "1 needs you");
        assert_eq!(needs_text(3), "3 need you");
    }

    /// Edits, reads, shell commands and MCP calls each have their own glyph and dot shape, a
    /// shell command never shares a row with an MCP call, and a phase's chips count each sort.
    #[test]
    fn each_sort_of_action_has_its_own_glyph_chips_and_mark() {
        let mut a = Activity::new();
        a.apply_root(
            &started("u", ItemKind::UserMessage, "", serde_json::Value::Null),
            None,
        );
        for (id, kind, title, input) in [
            (
                "r1",
                ItemKind::FileRead,
                "Read",
                json!({"file_path": "a.rs"}),
            ),
            (
                "s1",
                ItemKind::FileRead,
                "Grep",
                json!({"pattern": "fn", "path": "src"}),
            ),
            (
                "r2",
                ItemKind::FileRead,
                "Read",
                json!({"file_path": "b.rs"}),
            ),
            (
                "e1",
                ItemKind::FileChange,
                "Edit",
                json!({"file_path": "a.rs", "old_string": "a", "new_string": "b"}),
            ),
            ("c1", ItemKind::Command, "Bash", json!({"command": "ls"})),
            ("m1", ItemKind::McpTool, "mcp__github__get_issue", json!({})),
        ] {
            a.apply_root(&started(id, kind, title, input), None);
        }
        // Turn, explored, changed, ran, called.
        assert_eq!(a.rows.len(), 5, "{:?}", a.rows);
        let icons: Vec<&str> = (0..a.rows.len()).map(|i| row_icon(&a, i).0).collect();
        assert_eq!(
            icons,
            vec![
                "at-chat-message-new-symbolic",
                sort_icon(StepSort::Read),
                sort_icon(StepSort::Edit),
                sort_icon(StepSort::Command),
                sort_icon(StepSort::Mcp),
            ]
        );
        let glyphs: std::collections::HashSet<&str> =
            StepSort::ALL.iter().map(|&s| sort_icon(s)).collect();
        assert_eq!(
            glyphs.len(),
            StepSort::ALL.len(),
            "no two sorts share a glyph"
        );
        assert_eq!(
            row_chips(&a, 1),
            (vec![(StepSort::Read, 2), (StepSort::Search, 1)], 0)
        );
        assert_eq!(row_chips(&a, 0), (Vec::new(), 0), "a turn has no chips");
        assert_eq!(row_classes(&a, 0), &["heading"]);
        let marks: Vec<Mark> = (1..5).map(|i| mark_of(row_sort(&a, i))).collect();
        assert_eq!(
            marks,
            vec![Mark::Dot, Mark::Diamond, Mark::Square, Mark::Triangle]
        );
    }

    /// The header's switch shows the Map in the conversation's place, its rows follow the
    /// stream, picking a branch shows its actions, and Bring Result puts the branch's result in
    /// the draft, redacted and fenced, and sends nothing.
    #[test]
    #[ignore = "native GTK layout; run alone in an isolated display"]
    fn native_the_map_shows_branches_and_brings_a_result_into_the_draft() {
        use super::super::tests::StubBackend;
        use super::super::ChatView;
        use agent_core::adapter::Driver;
        let ctx = crate::testutil::native_init();
        let backend = StubBackend::fixed(Driver::Claude);
        let view = ChatView::new(backend.clone());
        let window = gtk4::Window::new();
        window.set_default_size(900, 640);
        window.set_child(Some(&view));
        window.present();
        crate::testutil::settle(&ctx);
        let inner = view.inner().expect("built view");
        assert!(!inner.map_shown(), "a thread opens on the conversation");

        view.apply(&started(
            "t",
            ItemKind::Subagent,
            "Task",
            json!({"description": "Survey"}),
        ));
        view.apply(
            &Envelope::new(Event::ItemStarted {
                kind: ItemKind::FileRead,
                title: "Read".to_owned(),
                input: Some(json!({"file_path": "docs/a.md"})),
                parent: Some("t".to_owned()),
            })
            .item("c"),
        );
        view.apply(
            &Envelope::new(Event::ItemCompleted {
                status: ItemStatus::Completed,
                output: Some("Found it. token=ghp_abcdefghijklmnopqrstuvwxyz0123456789".to_owned()),
                error: None,
            })
            .item("t"),
        );
        inner.show_map.set_active(true);
        crate::testutil::settle(&ctx);
        assert!(inner.map_shown());
        assert!(inner.map.root.is_mapped());
        let rows = inner.map.shown_rows();
        assert_eq!(rows.len(), 4, "{rows:?}");
        assert_eq!(rows[1], "↳ Started S1 (Survey)");
        assert_eq!(rows[3], "↲ S1 (Survey) came back with its result");
        // The Map is the region F6 reaches in the conversation's place.
        let region = view.region_widgets().expect("regions").0;
        assert_eq!(region, inner.map.root.clone().upcast::<gtk4::Widget>());

        inner.map.pick(1);
        crate::testutil::settle(&ctx);
        let buttons = inner.map.side_buttons();
        assert!(
            buttons.contains(&"Bring Result into Main Thread".to_owned()),
            "{buttons:?}"
        );
        assert!(buttons.contains(&"Open Full Transcript".to_owned()));
        // A provider's own sub-agent cannot be messaged or stopped from here.
        assert!(!buttons.contains(&"Stop".to_owned()));

        // Each sort of action gets its own row glyph and its chips.
        for (id, kind, title, input) in [
            (
                "r1",
                ItemKind::FileRead,
                "Read",
                json!({"file_path": "src/a.rs"}),
            ),
            (
                "r2",
                ItemKind::FileRead,
                "Read",
                json!({"file_path": "src/b.rs"}),
            ),
            (
                "e1",
                ItemKind::FileChange,
                "Edit",
                json!({"file_path": "src/a.rs", "old_string": "a", "new_string": "b"}),
            ),
            (
                "c1",
                ItemKind::Command,
                "Bash",
                json!({"command": "cargo test"}),
            ),
            ("m1", ItemKind::McpTool, "mcp__github__get_issue", json!({})),
            (
                "m2",
                ItemKind::McpTool,
                "mcp__github__list_issues",
                json!({}),
            ),
        ] {
            view.apply(&started(id, kind, title, input));
        }
        crate::testutil::settle(&ctx);
        let rows = inner.map.shown_rows();
        assert_eq!(rows.len(), 8, "{rows:?}");
        let icons: Vec<String> = inner.map.built.borrow()[4..]
            .iter()
            .filter_map(|b| b.icon.icon_name().map(|n| n.to_string()))
            .collect();
        assert_eq!(
            icons,
            [
                StepSort::Read,
                StepSort::Edit,
                StepSort::Command,
                StepSort::Mcp
            ]
            .map(|s| sort_icon(s).to_owned())
        );
        assert!(inner.map.built.borrow()[4].chips.is_visible());
        inner.map.pick(7);
        crate::testutil::settle(&ctx);
        crate::testutil::capture_window(&window, "activity-map-sorts");
        crate::palette::apply(
            crate::config::ThemeChoice::AgentTerminalLight,
            crate::config::ThemePair::default(),
        );
        crate::testutil::settle(&ctx);
        crate::testutil::capture_window(&window, "activity-map-sorts-light");

        inner.map_event(MapEvent::BringResult(1));
        crate::testutil::settle(&ctx);
        let draft = inner.composer.text();
        assert!(
            draft.contains(agent_core::terminal_excerpt::BRANCH_LABEL),
            "{draft}"
        );
        assert!(draft.contains("Found it."));
        assert!(!draft.contains("ghp_abcdef"), "the result is redacted");
        assert!(
            !inner.map_shown(),
            "back on the conversation with the draft"
        );
        assert!(backend.sent.borrow().is_empty(), "nothing is sent");
        window.destroy();
    }
}
