//! The activity panel above the composer, so what the workers do never gets lost in the history.
//! It shows a one-line summary ("2 workers active · 1 finished"), collapsed by default; opened, it
//! is a card for this session with a line down to a card for each docked sub-agent, each under the
//! one that started it (the session when that is not known), saying what that one is running now
//! (`Run cargo test`, `Read src/config.rs`) or how it ended. A card opens its sub-agent on its own
//! (the explorer's dialog). What runs in the background has a card too, under whoever started it,
//! which opens its output (`background.rs`). The cards are widgets on a `card_canvas.rs` surface,
//! which draws the lines.
//!
//! A sub-agent docks when it is seen running. A card glows in its kind's colour while it works (the
//! state is also said in words, in its accessible description), bubbles in when it is new, and
//! once its agent or task has finished shows how it ended for a beat ([`BEAT`]) before bubbling
//! out: a card waiting on the user never leaves, nor does the session's own. What leaves stays
//! in the transcript and the sub-agent's own view. "Clear finished" and a new prompt take the
//! rest off at once; the panel slides away once none is left. Sub-agents that finished before
//! the thread was opened (replayed history) never dock: the header's sub-agent button lists those.
//!
//! The open panel's height is the user's to drag, from a handle on its top edge, for every thread
//! until the app closes ([`CHOSEN_HEIGHT`]).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use agent_core::adapter::Driver;
use agent_core::delegation::{ProcessGeneration, WorkerId};
use agent_core::event::BackgroundTask;
use agent_core::panel_layout::{
    clamp_height, focus_after_removal, height_limits, Step, Tree, RESIZE_STEP,
};
use gtk4::glib;
use gtk4::prelude::*;

use super::background::{kind_icon, kind_text};
use super::card_canvas::{CardCanvas, Way};
use super::cards::label;
use super::model::{task_name, Activity, Body, SubagentSummary, ToolStatus, Transcript};
use super::payload;
use super::shelf::Shelf;
use super::subagents::{counts, set_if_changed};

/// How tall the open panel grows before its cards scroll, in a thread of `height`: a third of it,
/// so the conversation keeps its place.
fn cards_height(height: i32) -> i32 {
    (height / 3).clamp(80, PANEL_HEIGHT)
}
const PANEL_HEIGHT: i32 = 340;

thread_local! {
    /// The height the user dragged the open panel to, for every thread's panel, until the app
    /// closes (never stored). `None`: [`cards_height`].
    static CHOSEN_HEIGHT: Cell<Option<i32>> = const { Cell::new(None) };
}
thread_local! {
    /// Every panel alive, so a height chosen on one reaches the rest (another thread's, another
    /// window's) at once.
    static PANELS: RefCell<Vec<std::rc::Weak<ActivityPanel>>> = const { RefCell::new(Vec::new()) };
}
/// The grip's room above the panel's header, and how far it is from the edge, in pixels.
const GRIP_HEIGHT: i32 = 12;
/// How often the cards of background tasks say anew how long those have run, in seconds.
const CLOCK_SECS: u32 = 15;

/// How long a card is outlined in the colour of how its sub-agent ended.
const ENDED: Duration = Duration::from_millis(1500);
/// How long a card that has finished shows how it ended before it leaves.
pub(super) const BEAT: Duration = Duration::from_secs(2);
/// How long a card takes to bubble out (the stylesheet's `bubble-out`), and how long its
/// `bubble-in` class stays.
pub(super) const BUBBLE_OUT: Duration = Duration::from_millis(220);
const BUBBLE_IN: Duration = Duration::from_millis(400);
/// How long news waits for the card it is about, which the registry may list a moment later.
const NEWS_WAITS: Duration = Duration::from_secs(3);

/// Something seen happening just now (never in replayed history) between a sub-agent and the one
/// that started it, by the sub-agent's card id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum News {
    /// It was sent a message or its task.
    Told(String),
    /// It sent a message back.
    Said(String),
    /// It was started. Only a card that is new says so.
    Began(String),
}

impl News {
    fn about(&self) -> &str {
        match self {
            Self::Told(id) | Self::Said(id) | Self::Began(id) => id,
        }
    }
}

/// What a card stands for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Key {
    /// A sub-agent, by its item id.
    Agent(String),
    /// A background task.
    Task(TaskKey),
}

/// Which background task: two agents, or two processes of one, may each have one of the same id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TaskKey {
    /// The delegated worker whose process runs it, and which process (`None`: the thread's own).
    pub worker: Option<(WorkerId, ProcessGeneration)>,
    pub id: String,
}

/// A background task as the panel shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct PanelTask {
    pub task: BackgroundTask,
    /// Whose it is, when not the thread's own agent's ([`TaskKey::worker`]).
    pub worker: Option<(WorkerId, ProcessGeneration)>,
    /// The sub-agent whose call started it (`None`: the session, or not known yet).
    pub owner: Option<String>,
    /// Choosing it shows something.
    pub openable: bool,
}

impl PanelTask {
    pub fn key(&self) -> TaskKey {
        TaskKey {
            worker: self.worker.clone(),
            id: self.task.id.clone(),
        }
    }
}

/// The panel's one-line summary: the sub-agents ([`agents_text`]), then the background tasks.
pub fn title_text(running: usize, finished: usize, unknown: usize, tasks: usize) -> String {
    let agents =
        (running + finished + unknown > 0).then(|| agents_text(running, finished, unknown));
    let tasks = match tasks {
        0 => None,
        1 => Some("1 background task".to_owned()),
        n => Some(format!("{n} background tasks")),
    };
    let parts: Vec<String> = agents.into_iter().chain(tasks).collect();
    parts.join(" · ")
}

/// The running sub-agents, then the finished ones still docked.
fn agents_text(running: usize, finished: usize, unknown: usize) -> String {
    let active = match running {
        1 => "1 worker active".to_owned(),
        n => format!("{n} workers active"),
    };
    let done = match finished {
        1 => "1 worker finished".to_owned(),
        n => format!("{n} workers finished"),
    };
    let known = match (running, finished) {
        (_, 0) => active,
        (0, _) => done,
        (_, n) => format!("{active} · {n} finished"),
    };
    match (running + finished, unknown) {
        (_, 0) => known,
        (0, 1) => "1 worker unknown".to_owned(),
        (0, n) => format!("{n} workers unknown"),
        (_, n) => format!("{known} · {n} unknown"),
    }
}

/// What sub-agent `id` is doing now: its running step, else its latest one (`None`: no step
/// yet), titled as its card is (`Run <command>`, `Read <path>`, …).
pub fn current_step(model: &Transcript, id: &str) -> Option<String> {
    let agent = model.get(id)?;
    // Newest first: the first running step wins; failing that, the newest step of all.
    let mut latest = None;
    let mut running = None;
    for step in agent.children.iter().rev().filter_map(|c| model.get(c)) {
        let Body::Tool(tool) = &step.body else {
            continue;
        };
        latest.get_or_insert(tool);
        if tool.status == ToolStatus::Running {
            running = Some(tool);
            break;
        }
    }
    let step = running.or(latest)?;
    // The step card's own title, so the panel and the card say the same.
    Some(
        payload::tool_title(
            step.kind,
            &step.title,
            step.input.as_ref(),
            &step.input_text,
        )
        .text(),
    )
}

/// The sub-agents at work or with a background task still running, and everyone above them: who a
/// running one hangs from stays shown.
fn at_work(agents: &[SubagentSummary], tasks: &[PanelTask]) -> HashSet<String> {
    let mut found = HashSet::new();
    let has_task = |a: &&SubagentSummary| tasks.iter().any(|t| t.owner.as_ref() == Some(&a.id));
    for agent in agents.iter().filter(|a| a.running() || has_task(a)) {
        let mut next = Some(agent);
        while let Some(agent) = next.filter(|a| found.insert(a.id.clone())) {
            let parent = agent.parent.as_ref();
            next = parent.and_then(|id| agents.iter().find(|a| a.id == *id));
        }
    }
    found
}

/// How far a key on the resize handle moves the panel's height, up being taller.
fn key_step(key: gtk4::gdk::Key) -> Option<i32> {
    match key {
        gtk4::gdk::Key::Up => Some(RESIZE_STEP),
        gtk4::gdk::Key::Down => Some(-RESIZE_STEP),
        gtk4::gdk::Key::Page_Up => Some(RESIZE_STEP * 4),
        gtk4::gdk::Key::Page_Down => Some(-RESIZE_STEP * 4),
        _ => None,
    }
}

/// The header with the finished background tasks that are still shown added to it.
fn with_ended_tasks(title: String, ended: usize) -> String {
    let tasks = match ended {
        0 => return title,
        1 => "1 task finished".to_owned(),
        n => format!("{n} tasks finished"),
    };
    if title.is_empty() {
        tasks
    } else {
        format!("{title} · {tasks}")
    }
}

/// What a card does when its beat is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Departure {
    Stay,
    Leave,
}

/// Whether a card whose beat was armed at `armed` leaves now: only one still in the very state it
/// was in then (`epoch` counts its changes between at work and ended), ended, and not waiting on
/// the user. One that ran again meanwhile stays, as does one that is being asked about.
fn departure(armed: u32, epoch: u32, ended: bool, waiting: bool) -> Departure {
    if armed == epoch && ended && !waiting {
        Departure::Leave
    } else {
        Departure::Stay
    }
}

/// How long a leaving card bubbles out before it is taken off; `None` with the desktop's
/// animations off: it goes at once, nothing moves.
fn bubble_out_for(animations: bool) -> Option<Duration> {
    animations.then_some(BUBBLE_OUT)
}

/// Where a card is in its beat. The panel's cards and the Map's (`map_cards.rs`) keep one each,
/// so they leave by the same rules.
#[derive(Default)]
pub(super) struct Beat {
    /// It was last drawn finished: it leaves after its beat.
    ended: Cell<bool>,
    /// It was last drawn waiting on the user.
    pub waiting: Cell<bool>,
    /// Counts its changes between finished and not, so a beat that was armed for one state
    /// finds out if the card has been in another since.
    epoch: Cell<u32>,
}

impl Beat {
    /// Records whether `card`'s agent or task is finished. True when it just became so, and its
    /// beat begins ([`schedule_leave`]). Running again takes back a bubble-out that had begun.
    pub fn mark(&self, card: &gtk4::Widget, ended: bool) -> bool {
        if self.ended.replace(ended) == ended {
            return false;
        }
        self.epoch.set(self.epoch.get().wrapping_add(1));
        if !ended {
            card.remove_css_class("bubble-out");
        }
        ended
    }

    fn departure(&self, armed: u32) -> Departure {
        departure(
            armed,
            self.epoch.get(),
            self.ended.get(),
            self.waiting.get(),
        )
    }
}

/// A card that leaves once its beat is over.
pub(super) trait Leaves {
    fn widget(&self) -> &gtk4::Widget;
    fn beat(&self) -> &Beat;
}

/// A finished card's beat: after `after`, it bubbles out (at once with animations off) and
/// `retire` takes it off `owner`, unless by then it has changed state (it ran again), waits on
/// the user, or `owner` is gone.
pub(super) fn schedule_leave<O: 'static, C: Leaves + 'static>(
    owner: &Rc<O>,
    card: &Rc<C>,
    after: Duration,
    retire: fn(&O, &C),
) {
    let armed = card.beat().epoch.get();
    let (owner, card) = (Rc::downgrade(owner), Rc::downgrade(card));
    glib::timeout_add_local_once(after, move || {
        let (Some(owner), Some(card)) = (owner.upgrade(), card.upgrade()) else {
            return;
        };
        if card.beat().departure(armed) == Departure::Stay {
            return;
        }
        let Some(bubble) = bubble_out_for(crate::brand::animations_enabled()) else {
            retire(&owner, &card);
            return;
        };
        card.widget().add_css_class("bubble-out");
        let (owner, card) = (Rc::downgrade(&owner), Rc::downgrade(&card));
        glib::timeout_add_local_once(bubble, move || {
            let (Some(owner), Some(card)) = (owner.upgrade(), card.upgrade()) else {
                return;
            };
            if card.beat().departure(armed) == Departure::Leave {
                retire(&owner, &card);
            }
        });
    });
}

/// A new card bubbles up from small. The class goes again, so showing it later does not play
/// it over.
pub(super) fn bubble_in(card: &gtk4::Widget) {
    card.add_css_class("bubble-in");
    let weak = card.downgrade();
    glib::timeout_add_local_once(BUBBLE_IN, move || {
        if let Some(card) = weak.upgrade() {
            card.remove_css_class("bubble-in");
        }
    });
}

/// The class a card glows with while it runs.
pub(super) fn glow_class(key: &Key) -> &'static str {
    match key {
        Key::Agent(_) => "glow-agent",
        Key::Task(_) => "glow-task",
    }
}

/// Lights or puts out a running card's glow.
pub(super) fn set_glow(card: &impl IsA<gtk4::Widget>, class: &str, on: bool) {
    if on {
        card.add_css_class(class);
    } else {
        card.remove_css_class(class);
    }
}

/// What the card says of the agent's state, in words: no state is told by colour alone.
fn state_text(agent: &SubagentSummary) -> &'static str {
    match agent.state_label() {
        _ if agent.waiting_on_user => "waiting on you",
        "status unknown" => "unknown",
        state => state,
    }
}

/// How long something has run, to the minute (`None`: under one).
fn minutes_text(ran: Duration) -> Option<String> {
    match ran.as_secs() / 60 {
        0 => None,
        m @ 1..=59 => Some(format!("{m} min")),
        m => Some(format!("{} h {} min", m / 60, m % 60)),
    }
}

/// The inside of one card: a brand mark, a name, its state in words (not while it works: the glow
/// says it, and the card's accessible description), what it was asked and what it does now. Its
/// labels are set in place.
struct Face {
    body: gtk4::Box,
    mark: gtk4::Image,
    name: gtk4::Label,
    state: gtk4::Label,
    detail: gtk4::Label,
    now: gtk4::Label,
}

impl Face {
    fn new() -> Self {
        let line = |classes: &[&str]| {
            let l = label("", classes);
            l.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            l
        };
        let body = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        let top = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        let mark = super::subagents::brand_slot(14);
        top.append(&mark);
        let name = line(&["subagent-name"]);
        name.set_hexpand(true);
        top.append(&name);
        let state = label("", &["agent-card-state"]);
        state.set_visible(false);
        top.append(&state);
        body.append(&top);
        let detail = line(&["subagent-task", "dim-label"]);
        body.append(&detail);
        let now = line(&["agent-card-now"]);
        body.append(&now);
        Self {
            body,
            mark,
            name,
            state,
            detail,
            now,
        }
    }

    /// `state`: what the card shows of its state (empty: nothing, while it works).
    fn set(&self, name: &str, state: &str, detail: &str, now: &str) {
        // The widget's own `visible`, not `is_visible()`: that is false for every card while the
        // panel is collapsed.
        if self.state.property::<bool>("visible") == state.is_empty() {
            self.state.set_visible(!state.is_empty());
        }
        set_if_changed(&self.name, name);
        set_if_changed(&self.state, state);
        set_if_changed(&self.detail, detail);
        set_if_changed(&self.now, now);
    }
}

/// Marks `card` as waiting on the user or failed, for its outline.
fn set_tone(card: &impl IsA<gtk4::Widget>, waiting: bool, failed: bool) {
    for (class, on) in [("waiting", waiting), ("failed", failed)] {
        if on {
            card.add_css_class(class);
        } else {
            card.remove_css_class(class);
        }
    }
}

/// A sub-agent's or a background task's card: a button that opens it, or, when there is nothing
/// to open, a plain card that still takes the focus, so the keyboard reaches what it says.
struct Card {
    key: Key,
    openable: bool,
    widget: gtk4::Widget,
    face: Face,
    /// The name of the card its line comes from.
    starter: RefCell<String>,
    /// It was last drawn at work.
    working: Cell<bool>,
    beat: Beat,
}

impl Leaves for Card {
    fn widget(&self) -> &gtk4::Widget {
        &self.widget
    }

    fn beat(&self) -> &Beat {
        &self.beat
    }
}

impl Card {
    fn new(key: Key, openable: bool, open: &Rc<dyn Fn(&Key)>) -> Rc<Self> {
        let face = Face::new();
        let widget: gtk4::Widget = if openable {
            let button = gtk4::Button::builder()
                .child(&face.body)
                .css_classes(["agent-card"])
                .build();
            button.connect_clicked({
                let (key, open) = (key.clone(), open.clone());
                move |_| open(&key)
            });
            button.upcast()
        } else {
            face.body.set_hexpand(true);
            let plain = gtk4::Box::builder()
                .accessible_role(gtk4::AccessibleRole::Group)
                .focusable(true)
                .css_classes(["agent-card"])
                .build();
            plain.append(&face.body);
            plain.upcast()
        };
        let kind = match key {
            Key::Agent(_) => "card-agent",
            Key::Task(_) => "card-task",
        };
        widget.add_css_class(kind);
        bubble_in(&widget);
        Rc::new(Self {
            key,
            openable,
            widget,
            face,
            starter: RefCell::default(),
            working: Cell::new(false),
            beat: Beat::default(),
        })
    }

    /// Outlines the card for a moment in the colour of how its sub-agent ended.
    fn flash(&self, state: &str) {
        let class = match state {
            "completed" => "ended-well",
            "failed" | "declined" => "ended-badly",
            _ => "ended",
        };
        self.widget.add_css_class(class);
        let weak = self.widget.downgrade();
        glib::timeout_add_local_once(ENDED, move || {
            if let Some(widget) = weak.upgrade() {
                widget.remove_css_class(class);
            }
        });
    }

    fn fill_agent(&self, agent: &SubagentSummary, step: Option<&str>) {
        super::subagents::set_brand(&self.face.mark, agent.driver);
        let state = state_text(agent);
        let activity = agent.activity.as_deref().or(step);
        let working = agent.running() && !agent.waiting_on_user;
        set_glow(&self.widget, glow_class(&self.key), working);
        self.face.set(
            &agent.name,
            if working { "" } else { state },
            agent.task_text(),
            activity.unwrap_or("No activity reported"),
        );
        let failed = matches!(state, "failed" | "declined");
        set_tone(&self.widget, agent.waiting_on_user, failed);
        let now = activity
            .map(|s| format!("Last reported activity: {s}"))
            .unwrap_or_else(|| "No activity reported".to_owned());
        self.describe(
            &format!(
                "{}\n{}\n{}\n{now}\nOpen this worker",
                agent.name,
                super::subagents::identity_text(agent),
                agent.task_text()
            ),
            &agent.name,
            &format!(
                "{state}; started by {}; {}; {now}",
                self.starter.borrow(),
                agent.task_text()
            ),
        );
    }

    /// `seen`: how long this view has seen it running. The agent does not say when it started.
    fn fill_task(&self, listed: &PanelTask, seen: Duration) {
        let name = task_name(&listed.task);
        let kind = kind_text(listed.task.kind);
        // The glow says it runs; how long it has is all the card adds in words.
        let (state, ran) = match minutes_text(seen) {
            Some(ran) => (ran.clone(), format!("running, seen here for {ran}")),
            None => (String::new(), "running".to_owned()),
        };
        let now = if listed.openable {
            "Open to follow its output"
        } else {
            "Nothing to show"
        };
        self.face
            .mark
            .set_icon_name(Some(kind_icon(listed.task.kind)));
        self.face.mark.set_visible(true);
        set_glow(&self.widget, glow_class(&self.key), true);
        self.face.set(&name, &state, kind, now);
        self.describe(
            &format!("{name}\n{kind}, {ran}\n{now}"),
            &name,
            &format!("{kind}; {ran}; started by {}; {now}", self.starter.borrow()),
        );
    }

    /// A background task that is no longer listed: it shows that it finished until its beat is
    /// over. The agent does not say how it ended.
    fn fill_ended_task(&self, listed: &PanelTask) {
        let name = task_name(&listed.task);
        let kind = kind_text(listed.task.kind);
        self.face
            .mark
            .set_icon_name(Some(kind_icon(listed.task.kind)));
        self.face.mark.set_visible(true);
        set_glow(&self.widget, glow_class(&self.key), false);
        self.face.set(&name, "finished", kind, "Finished");
        let now = if listed.openable {
            "Open to read its last output"
        } else {
            "Nothing to show"
        };
        self.describe(
            &format!("{name}\n{kind}, finished\n{now}"),
            &name,
            &format!(
                "{kind}; finished, how it ended is not reported; started by {}; {now}",
                self.starter.borrow()
            ),
        );
    }

    /// The card's tooltip and its accessible name and description.
    fn describe(&self, tooltip: &str, name: &str, description: &str) {
        self.widget.set_tooltip_text(Some(tooltip));
        self.widget.update_property(&[
            gtk4::accessible::Property::Label(name),
            gtk4::accessible::Property::Description(description),
        ]);
    }
}

pub struct ActivityPanel {
    shelf: Shelf,
    canvas: CardCanvas,
    /// This session's card, which every line starts from.
    session: gtk4::Box,
    session_face: Face,
    /// The docked sub-agents' cards, then the background tasks', each in order.
    cards: RefCell<Vec<Rc<Card>>>,
    /// Who started whom among them.
    tree: RefCell<Tree>,
    /// Every sub-agent seen running since the last prompt or "Clear finished": what stays docked
    /// after it finishes.
    docked: RefCell<HashSet<String>>,
    /// Sub-agents whose card has left after its beat: not shown again unless one runs again.
    retired: RefCell<HashSet<String>>,
    /// What runs in the background, and when this panel first saw each.
    tasks: RefCell<Vec<PanelTask>>,
    /// Background tasks that were listed and no longer are: their cards show that they finished,
    /// until their beat is over.
    ended: RefCell<Vec<PanelTask>>,
    seen: RefCell<HashMap<TaskKey, Instant>>,
    /// What happened since the cards were last drawn, and when.
    news: RefCell<Vec<(News, Instant)>>,
    /// How often a card was to be brought into view: only the last still counts.
    scrolls: Cell<u32>,
    /// The clock of the tasks' times runs.
    clock: Cell<bool>,
    /// "Clear finished": shown while a finished sub-agent is docked.
    clear: gtk4::Button,
    open: Rc<dyn Fn(&Key)>,
    /// Draws the panel again, once a card has left.
    redraw: Rc<dyn Fn()>,
    /// How long a finished card shows how it ended (tests shorten it).
    beat: Cell<Duration>,
    /// The handle on the open panel's top edge that its height is dragged by.
    grip: gtk4::Box,
    /// The thread view's height and its transcript's, as last given to [`Self::set_room`].
    room: Cell<i32>,
    transcript: Cell<i32>,
    /// Takes the keyboard focus when the panel goes with the focus in it.
    focus_fallback: RefCell<Option<Box<dyn Fn()>>>,
}

impl ActivityPanel {
    /// `open` is called with what a card stands for when it is chosen; `cleared` after
    /// "Clear finished" emptied the dock, or a card left, to redraw it.
    pub fn new(open: impl Fn(&Key) + 'static, cleared: impl Fn() + 'static) -> Rc<Self> {
        let clear = gtk4::Button::builder()
            .label("Clear finished")
            .halign(gtk4::Align::End)
            .css_classes(["flat", "shelf-action"])
            .tooltip_text("Take the finished workers off this panel")
            .visible(false)
            .build();
        let session_face = Face::new();
        session_face.detail.set_visible(false);
        let session = gtk4::Box::builder()
            .accessible_role(gtk4::AccessibleRole::Group)
            .css_classes(["agent-card", "session-card"])
            .build();
        session_face.body.set_hexpand(true);
        session.append(&session_face.body);
        let canvas = CardCanvas::new(&session);
        canvas.update_property(&[gtk4::accessible::Property::Label(
            "This session, its sub-agents and background tasks",
        )]);
        let shelf = Shelf::new(
            crate::icons::SUBAGENT_ICON,
            "what the sub-agents and background tasks are doing",
            &canvas,
            PANEL_HEIGHT,
            Some(&clear),
        );
        shelf.fold.card.add_css_class("activity-panel");
        session.add_css_class("card-agent");
        let grip = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .css_classes(["panel-grip"])
            .height_request(GRIP_HEIGHT)
            .focusable(true)
            .accessible_role(gtk4::AccessibleRole::Slider)
            .tooltip_text("Drag, or press Up and Down, to resize the panel")
            .visible(false)
            .build();
        grip.set_cursor_from_name(Some("ns-resize"));
        grip.update_property(&[
            gtk4::accessible::Property::Label("Resize the activity panel"),
            gtk4::accessible::Property::Orientation(gtk4::Orientation::Vertical),
        ]);
        grip.append(
            &gtk4::Box::builder()
                .css_classes(["panel-grip-bar"])
                .halign(gtk4::Align::Center)
                .valign(gtk4::Align::Center)
                .hexpand(true)
                .build(),
        );
        shelf.frame.prepend(&grip);
        let this = Rc::new(Self {
            shelf,
            canvas,
            session,
            session_face,
            cards: RefCell::new(Vec::new()),
            tree: RefCell::default(),
            docked: RefCell::new(HashSet::new()),
            retired: RefCell::default(),
            tasks: RefCell::default(),
            ended: RefCell::default(),
            seen: RefCell::default(),
            news: RefCell::default(),
            scrolls: Cell::new(0),
            clock: Cell::new(false),
            clear,
            open: Rc::new(open),
            redraw: Rc::new(cleared),
            beat: Cell::new(BEAT),
            grip,
            room: Cell::new(0),
            transcript: Cell::new(0),
            focus_fallback: RefCell::new(None),
        });
        PANELS.with(|all| {
            let mut all = all.borrow_mut();
            all.retain(|p| p.strong_count() > 0);
            all.push(Rc::downgrade(&this));
        });
        let weak = Rc::downgrade(&this);
        this.clear.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.clear_finished();
                (this.redraw)();
            }
        });
        this.connect_grip();
        let keys = gtk4::EventControllerKey::new();
        let weak = Rc::downgrade(&this);
        keys.connect_key_pressed(move |_, key, _, held| {
            let step = match key {
                gtk4::gdk::Key::Up => Step::Starter,
                gtk4::gdk::Key::Down => Step::Started,
                gtk4::gdk::Key::Left => Step::Before,
                gtk4::gdk::Key::Right => Step::After,
                _ => return glib::Propagation::Proceed,
            };
            let plain = !held.intersects(
                gtk4::gdk::ModifierType::CONTROL_MASK
                    | gtk4::gdk::ModifierType::ALT_MASK
                    | gtk4::gdk::ModifierType::SHIFT_MASK,
            );
            match weak.upgrade() {
                Some(this) if plain && this.step(step) => glib::Propagation::Stop,
                _ => glib::Propagation::Proceed,
            }
        });
        this.canvas.add_controller(keys);
        // Just opened, or back on its page: whoever waits on the user is in view.
        let weak = Rc::downgrade(&this);
        this.canvas.connect_map(move |_| {
            if let Some(this) = weak.upgrade() {
                this.apply_height();
                let cards = this.cards.borrow().clone();
                if let Some(card) = cards.iter().find(|c| c.beat.waiting.get()) {
                    this.bring_into_view(card, true);
                }
            }
        });
        this
    }

    /// Moves the focus from the card that has it along the lines, where there is a card that way.
    /// False when no card has it.
    fn step(&self, step: Step) -> bool {
        let cards = self.cards.borrow().clone();
        let Some(at) = cards.iter().position(|c| c.widget.has_focus()) else {
            return false;
        };
        let to = self.tree.borrow().step(at, step);
        if let Some(card) = to.and_then(|to| cards.get(to)) {
            card.widget.grab_focus();
        }
        true
    }

    /// Fits the open panel to a thread view `height` tall, whose transcript is `transcript`
    /// tall: the height the user chose, held to what the thread has room for, else
    /// [`cards_height`].
    pub fn set_room(&self, height: i32, transcript: i32) {
        self.room.set(height);
        self.transcript.set(transcript);
        self.apply_height();
    }

    /// Hands the keyboard focus to `focus` when the panel goes away with it in the panel.
    pub fn set_focus_fallback(&self, focus: impl Fn() + 'static) {
        self.focus_fallback.replace(Some(Box::new(focus)));
    }

    /// The least and the most the cards may be tall now ([`height_limits`]). What else the view
    /// holds is what is not the transcript and not this panel, as drawn.
    fn limits(&self) -> (i32, i32) {
        let own = self.shelf.frame.height();
        let others = if self.transcript.get() > 0 {
            (self.room.get() - self.transcript.get() - own).max(0)
        } else {
            0
        };
        let chrome = (own - self.shelf.scroller.height()).max(0);
        // One card row: the session's card, and the canvas's margins around it.
        let row = self.session.measure(gtk4::Orientation::Vertical, -1).1 + self.canvas_margins();
        height_limits(self.room.get(), others, chrome, row)
    }

    fn canvas_margins(&self) -> i32 {
        self.canvas.margin_top() + self.canvas.margin_bottom()
    }

    /// Gives the cards' scroller the chosen height, or its default. A chosen height is a ceiling
    /// and what the canvas asks for when there is room, never a minimum: the window can still
    /// get smaller, and the panel then shrinks (it scrolls).
    fn apply_height(&self) {
        let scroller = &self.shelf.scroller;
        let (max, floor, now) = match CHOSEN_HEIGHT.with(Cell::get) {
            Some(want) => {
                let h = clamp_height(want, self.limits());
                (h, h - self.canvas_margins(), Some(h))
            }
            None => (cards_height(self.room.get()), 0, None),
        };
        if scroller.min_content_height() != -1 {
            scroller.set_min_content_height(-1);
        }
        if scroller.max_content_height() != max {
            scroller.set_max_content_height(max);
        }
        self.canvas.set_natural_floor(floor.max(0));
        // Nothing is said of a size before it has one.
        if self.shelf.frame.height() <= 0 {
            return;
        }
        let (lo, hi) = self.limits();
        let value = f64::from(now.unwrap_or_else(|| scroller.height()).clamp(lo, hi));
        self.grip.update_property(&[
            gtk4::accessible::Property::ValueMin(f64::from(lo)),
            gtk4::accessible::Property::ValueMax(f64::from(hi)),
            gtk4::accessible::Property::ValueNow(value),
            gtk4::accessible::Property::ValueText(&format!("{value:.0} pixels tall")),
        ]);
    }

    /// The height of the open panel's cards as drawn now.
    fn current_height(&self) -> i32 {
        let drawn = self.shelf.scroller.height();
        if drawn > 0 {
            drawn
        } else {
            CHOSEN_HEIGHT
                .with(Cell::get)
                .unwrap_or_else(|| cards_height(self.room.get()))
        }
    }

    /// Makes the open panel `want` tall (held to its limits) for every thread, until the app
    /// closes.
    fn resize_to(&self, want: i32) {
        let h = clamp_height(want, self.limits());
        CHOSEN_HEIGHT.with(|c| c.set(Some(h)));
        self.apply_height();
        // Every other panel alive takes it too.
        let others: Vec<Rc<Self>> = PANELS.with(|all| {
            all.borrow()
                .iter()
                .filter_map(std::rc::Weak::upgrade)
                .filter(|p| !std::ptr::eq(Rc::as_ptr(p), self))
                .collect()
        });
        for panel in others {
            panel.apply_height();
        }
    }

    /// The handle's top edge in the window's coordinates: it moves as the panel does.
    fn grip_top(&self) -> f64 {
        let root = self.grip.root();
        root.and_then(|root| {
            self.grip
                .compute_point(&root, &gtk4::graphene::Point::new(0.0, 0.0))
        })
        .map_or(0.0, |p| f64::from(p.y()))
    }

    /// Wires the handle: a drag (up is taller), the arrow keys, its showing with the open panel,
    /// and the chosen height back whenever the panel opens or is laid out.
    fn connect_grip(self: &Rc<Self>) {
        let drag = gtk4::GestureDrag::new();
        drag.set_button(gtk4::gdk::BUTTON_PRIMARY);
        let start = Rc::new(Cell::new((0, 0.0)));
        let weak = Rc::downgrade(self);
        drag.connect_drag_begin({
            let start = start.clone();
            move |gesture, _, _| {
                if let Some(this) = weak.upgrade() {
                    start.set((this.current_height(), this.grip_top()));
                    this.grip.grab_focus();
                    gesture.set_state(gtk4::EventSequenceState::Claimed);
                }
            }
        });
        let weak = Rc::downgrade(self);
        drag.connect_drag_update(move |_, _, offset_y| {
            if let Some(this) = weak.upgrade() {
                let (height, top) = start.get();
                // The offset is in the handle's own coordinates, which move with the panel: what
                // the pointer travelled is the offset and how far the handle moved since.
                let travelled = offset_y + (this.grip_top() - top);
                this.resize_to(height - travelled.round() as i32);
            }
        });
        self.grip.add_controller(drag);

        let keys = gtk4::EventControllerKey::new();
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, held| {
            let Some(by) = key_step(key) else {
                return glib::Propagation::Proceed;
            };
            let plain = !held.intersects(
                gtk4::gdk::ModifierType::CONTROL_MASK
                    | gtk4::gdk::ModifierType::ALT_MASK
                    | gtk4::gdk::ModifierType::SHIFT_MASK,
            );
            match weak.upgrade() {
                Some(this) if plain => {
                    this.resize_to(this.current_height() + by);
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        });
        self.grip.add_controller(keys);

        // Only an open panel has a handle; opening it brings back the chosen height, and the
        // limits are read again once it has its size.
        let weak = Rc::downgrade(self);
        let body = &self.shelf.fold.body;
        body.connect_reveal_child_notify({
            let weak = weak.clone();
            move |body| {
                if let Some(this) = weak.upgrade() {
                    this.grip.set_visible(body.reveals_child());
                    this.apply_height();
                }
            }
        });
        body.connect_child_revealed_notify(move |_| {
            if let Some(this) = weak.upgrade() {
                this.apply_height();
            }
        });
    }

    /// The pointer is over the panel or the keyboard focus is in it: it is being read.
    fn in_use(&self) -> bool {
        let frame = &self.shelf.frame;
        let focus = frame.root().and_then(|root| root.focus());
        frame.state_flags().contains(gtk4::StateFlags::PRELIGHT)
            || focus.is_some_and(|w| w.is_ancestor(frame))
    }

    /// Scrolls the open panel until `card`, which waits on the user, shows, once it has its
    /// place. Not when by then it no longer waits, another is asked for, or the panel is in use:
    /// while `opening`, only by the focus in a card, since the pointer is on what opened it.
    fn bring_into_view(self: &Rc<Self>, card: &Rc<Card>, opening: bool) {
        let asked = self.scrolls.get() + 1;
        self.scrolls.set(asked);
        let (this, card) = (Rc::downgrade(self), Rc::downgrade(card));
        let placed = Cell::new(false);
        self.canvas.add_tick_callback(move |canvas, _| {
            if !canvas.is_mapped() {
                return glib::ControlFlow::Break;
            }
            // A frame's callbacks run before its layout: the next frame has the card's place, or
            // the one after the panel has slid open.
            let (Some(this), Some(card)) = (this.upgrade(), card.upgrade()) else {
                return glib::ControlFlow::Break;
            };
            let used = if opening {
                canvas.focus_child().is_some()
            } else {
                this.in_use()
            };
            if this.scrolls.get() != asked || !card.beat.waiting.get() || used {
                return glib::ControlFlow::Break;
            }
            let open = this.shelf.fold.body.is_child_revealed();
            if !placed.replace(open) || !open {
                return glib::ControlFlow::Continue;
            }
            if let Some(at) = card.widget.compute_bounds(canvas) {
                let (top, bottom) = (f64::from(at.y()), f64::from(at.y() + at.height()));
                this.shelf.scroller.vadjustment().clamp_page(top, bottom);
            }
            glib::ControlFlow::Break
        });
    }

    /// The panel, for the column above the composer.
    pub fn widget(&self) -> &gtk4::Box {
        &self.shelf.frame
    }

    #[cfg(test)]
    pub fn revealer(&self) -> &gtk4::Revealer {
        &self.shelf.revealer
    }

    /// Fills this session's card: the agent it runs on and what its own turn does.
    pub fn set_session(&self, driver: Driver, activity: &Activity) {
        super::subagents::set_brand(&self.session_face.mark, Some(driver));
        let waiting = matches!(activity, Activity::NeedsApproval | Activity::NeedsAnswer);
        let failed = *activity == Activity::Failed;
        let state = if waiting {
            "waiting on you"
        } else if failed {
            "failed"
        } else if activity.busy() {
            "working"
        } else {
            "idle"
        };
        let now = activity.text().unwrap_or_else(|| "Ready".to_owned());
        let working = activity.busy() && !waiting;
        set_glow(&self.session, "glow-agent", working);
        self.session_face
            .set("This session", if working { "" } else { state }, "", &now);
        set_tone(&self.session, waiting, failed);
        self.session.update_property(&[
            gtk4::accessible::Property::Label("This session"),
            gtk4::accessible::Property::Description(&format!(
                "{}; {state}; {now}",
                driver.info().label
            )),
        ]);
    }

    /// Takes the background tasks [`Self::set`] is to show. True when they are not those it
    /// showed last, so the caller redraws.
    pub fn set_tasks(&self, tasks: Vec<PanelTask>) -> bool {
        let changed = *self.tasks.borrow() != tasks;
        if changed {
            let mut seen = self.seen.borrow_mut();
            seen.retain(|key, _| tasks.iter().any(|t| t.key() == *key));
            for listed in &tasks {
                seen.entry(listed.key()).or_insert_with(Instant::now);
            }
            // One that ran again is not finished; one that went shows that for its beat. A
            // sub-agent's own task is its card's now, never a finished one.
            let mut ended = self.ended.borrow_mut();
            ended.retain(|e| !tasks.iter().any(|t| t.key() == e.key()));
            for gone in self.tasks.borrow().iter() {
                let listed = |t: &PanelTask| t.key() == gone.key();
                if !tasks.iter().any(listed)
                    && !ended.iter().any(listed)
                    && gone.task.kind != agent_core::event::BackgroundTaskKind::Agent
                {
                    ended.push(gone.clone());
                }
            }
            drop(ended);
            self.tasks.replace(tasks);
        }
        changed
    }

    /// Follows the thread's sub-agents: a card per docked one (every one seen running since the
    /// last prompt or "Clear finished"), with its current step or how it ended, then one per
    /// background task; shown while there is any. A card lives as long as what it stands for is
    /// shown.
    pub fn set(self: &Rc<Self>, model: &Transcript, agents: &[SubagentSummary]) {
        let tasks = self.tasks.borrow().clone();
        // One that something at work still hangs from stays, so clearing it is not offered.
        let held = at_work(agents, &tasks);
        let shown: Vec<&SubagentSummary> = {
            let mut docked = self.docked.borrow_mut();
            docked.extend(held.iter().cloned());
            // A card that left stays away until its agent is at work or has something at work
            // under it again.
            let mut retired = self.retired.borrow_mut();
            retired.retain(|id| {
                !held.contains(id) && agents.iter().any(|a| a.id == *id && a.finished())
            });
            agents
                .iter()
                .filter(|a| docked.contains(&a.id) && !retired.contains(&a.id))
                .collect()
        };
        let old = self.cards.borrow().clone();
        // Finished tasks show only where they were drawn: one that went before it was shown never is.
        let finished: Vec<PanelTask> = self
            .ended
            .borrow()
            .iter()
            .filter(|t| old.iter().any(|c| c.key == Key::Task(t.key())))
            .cloned()
            .collect();
        let any = !shown.is_empty() || !tasks.is_empty() || !finished.is_empty();
        self.shelf.show(any);
        if !any {
            // The panel is on its way out: nothing of it is kept for a card that comes back.
            self.keep_focus(&old, &vec![true; old.len()], false);
            self.cards.take();
            return;
        }
        let (running, finished_count, unknown) = counts(shown.iter().copied());
        set_if_changed(
            &self.shelf.title,
            &with_ended_tasks(
                title_text(running, finished_count, unknown, tasks.len()),
                finished.len(),
            ),
        );
        let clearable = |a: &&SubagentSummary| (a.finished() || a.idle()) && !held.contains(&a.id);
        self.clear.set_visible(shown.iter().any(clearable));
        let place = |id: &String| shown.iter().position(|a| a.id == *id);
        let parents: Vec<Option<usize>> = shown
            .iter()
            .map(|a| a.parent.as_ref())
            .chain(tasks.iter().chain(&finished).map(|t| t.owner.as_ref()))
            .map(|id| id.and_then(place))
            .collect();
        let tree = Tree::new(&parents);
        let card = |key: Key, openable: bool, at: usize| {
            let kept = old.iter().find(|c| c.key == key && c.openable == openable);
            let card = kept
                .cloned()
                .unwrap_or_else(|| Card::new(key, openable, &self.open));
            let starter = tree.parents[at].map_or("this session", |p| &shown[p].name);
            card.starter.replace(starter.to_owned());
            card
        };
        let mut cards = Vec::with_capacity(parents.len());
        let mut beats = Vec::new();
        for agent in &shown {
            let card = card(Key::Agent(agent.id.clone()), true, cards.len());
            card.fill_agent(agent, current_step(model, &agent.id).as_deref());
            if card
                .beat
                .mark(&card.widget, agent.finished() && !held.contains(&agent.id))
            {
                beats.push(card.clone());
            }
            cards.push(card);
        }
        for listed in &tasks {
            let card = card(Key::Task(listed.key()), listed.openable, cards.len());
            card.fill_task(listed, self.seen_for(listed));
            card.beat.mark(&card.widget, false);
            cards.push(card);
        }
        for listed in &finished {
            let card = card(Key::Task(listed.key()), listed.openable, cards.len());
            card.fill_ended_task(listed);
            if card.beat.mark(&card.widget, true) {
                beats.push(card.clone());
            }
            cards.push(card);
        }
        let same =
            old.len() == cards.len() && old.iter().zip(&cards).all(|(a, b)| Rc::ptr_eq(a, b));
        if !same || *self.tree.borrow() != tree {
            let gone: Vec<bool> = old
                .iter()
                .map(|o| !cards.iter().any(|c| Rc::ptr_eq(o, c)))
                .collect();
            self.keep_focus(&old, &gone, true);
            let widgets = cards.iter().map(|c| c.widget.clone()).collect();
            self.cards.replace(cards);
            self.tree.replace(tree.clone());
            self.canvas.set_cards(widgets, tree);
        }
        for card in &beats {
            schedule_leave(self, card, self.beat.get(), Self::retire);
        }
        self.show_news(&shown, &old);
        self.show_waiting(&shown);
        self.run_clock();
    }

    /// If the card among `old` that has the keyboard focus is one of those `gone` says go (one
    /// entry per card), moves the focus to a neighbour that stays, else to the panel's header: it
    /// is never left on a widget that is taken away.
    fn keep_focus(&self, old: &[Rc<Card>], gone: &[bool], panel_stays: bool) {
        // The focus anywhere in the panel (a card, the grip, the header's toggle, "Clear
        // finished") goes with it when it hides.
        let frame = &self.shelf.frame;
        let inside = frame
            .root()
            .and_then(|root| root.focus())
            .is_some_and(|w| w == *frame.upcast_ref::<gtk4::Widget>() || w.is_ancestor(frame));
        if !panel_stays && inside {
            self.hand_focus_on();
            return;
        }
        let Some(at) = old.iter().position(|c| c.widget.has_focus()) else {
            return;
        };
        if !gone.get(at).copied().unwrap_or(false) {
            return;
        }
        match focus_after_removal(gone, at) {
            Some(to) => {
                old[to].widget.grab_focus();
            }
            None if panel_stays => {
                self.shelf.fold.toggle.grab_focus();
            }
            None => self.hand_focus_on(),
        }
    }

    /// The panel is going: its focus goes to where the caller says, else nowhere is worse than
    /// nothing, so it is left to GTK.
    fn hand_focus_on(&self) {
        if let Some(focus) = self.focus_fallback.borrow().as_ref() {
            focus();
        }
    }

    /// Takes a finished card off the panel and draws it again.
    fn retire(&self, card: &Card) {
        match &card.key {
            Key::Agent(id) => {
                self.retired.borrow_mut().insert(id.clone());
            }
            Key::Task(key) => self.ended.borrow_mut().retain(|t| t.key() != *key),
        }
        (self.redraw)();
    }

    /// A background task that finished and whose card is still shown, so choosing the card can
    /// still read what it last wrote.
    pub fn ended_task(&self, key: &TaskKey) -> Option<PanelTask> {
        self.ended
            .borrow()
            .iter()
            .find(|t| t.key() == *key)
            .cloned()
    }

    /// Keeps `news` for the next [`Self::set`], which the caller sees to.
    pub fn tell(&self, news: News) {
        let mut waiting = self.news.borrow_mut();
        // A burst says no more than its first few: they are shown together.
        if waiting.len() < 64 && !waiting.iter().any(|(n, _)| *n == news) {
            waiting.push((news, Instant::now()));
        }
    }

    /// Runs a pulse along the lines of the cards something just happened to: the news, and each
    /// sub-agent of `shown` that was at work when last drawn and has ended. `old`: the cards
    /// there were before.
    fn show_news(&self, shown: &[&SubagentSummary], old: &[Rc<Card>]) {
        let cards = self.cards.borrow().clone();
        let card_of = |id: &str| {
            cards
                .iter()
                .find(|c| matches!(&c.key, Key::Agent(at) if at == id))
        };
        let mut waiting = self.news.take();
        waiting.retain(|(news, since)| {
            let Some(card) = card_of(news.about()) else {
                return since.elapsed() < NEWS_WAITS;
            };
            let way = match news {
                News::Told(_) => Some(Way::Down),
                News::Said(_) => Some(Way::Up),
                News::Began(_) => (!old.iter().any(|c| Rc::ptr_eq(c, card))).then_some(Way::Down),
            };
            if let Some(way) = way {
                self.canvas.pulse(&card.widget, way);
            }
            false
        });
        // Nothing redraws the view from in here, so nothing was told meanwhile.
        self.news.replace(waiting);
        for agent in shown {
            let Some(card) = card_of(&agent.id) else {
                continue;
            };
            let worked = card.working.replace(agent.running());
            if worked && (agent.finished() || agent.idle()) {
                self.canvas.pulse(&card.widget, Way::Up);
                card.flash(state_text(agent));
            }
        }
    }

    /// Brings a sub-agent of `shown` that has just begun to wait on the user into view, unless the
    /// panel is in use: it never moves under the pointer or away from the focus.
    fn show_waiting(self: &Rc<Self>, shown: &[&SubagentSummary]) {
        let cards = self.cards.borrow().clone();
        // The sub-agents' cards come first, in the same order.
        let mut began = None;
        for (agent, card) in shown.iter().zip(&cards) {
            if agent.waiting_on_user && !card.beat.waiting.replace(agent.waiting_on_user) {
                began = began.or(Some(card));
            }
            card.beat.waiting.set(agent.waiting_on_user);
        }
        if let Some(card) = began.filter(|_| self.canvas.is_mapped() && !self.in_use()) {
            self.bring_into_view(card, false);
        }
    }

    fn seen_for(&self, listed: &PanelTask) -> Duration {
        let seen = self.seen.borrow();
        seen.get(&listed.key())
            .map_or(Duration::ZERO, Instant::elapsed)
    }

    /// Keeps the background tasks' times current, for as long as there are any.
    fn run_clock(self: &Rc<Self>) {
        if self.tasks.borrow().is_empty() || self.clock.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::timeout_add_seconds_local(CLOCK_SECS, move || {
            let Some(this) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let tasks = this.tasks.borrow().clone();
            if tasks.is_empty() {
                this.clock.set(false);
                return glib::ControlFlow::Break;
            }
            let cards = this.cards.borrow().clone();
            for listed in &tasks {
                let key = Key::Task(listed.key());
                if let Some(card) = cards.iter().find(|c| c.key == key) {
                    card.fill_task(listed, this.seen_for(listed));
                }
            }
            glib::ControlFlow::Continue
        });
    }

    /// Takes the finished sub-agents off the dock (a new prompt, or "Clear finished"). Running
    /// ones dock again at the next [`Self::set`]; the caller redraws.
    pub fn clear_finished(&self) {
        self.docked.borrow_mut().clear();
        self.retired.borrow_mut().clear();
        self.ended.borrow_mut().clear();
    }

    /// Opens the panel, deterministic demo scenes included.
    pub(crate) fn set_expanded(&self, expanded: bool) {
        self.shelf.set_expanded(expanded);
    }

    /// The background tasks' cards, in order: name, state and whether each opens (tests).
    #[cfg(test)]
    pub fn listed(&self) -> Vec<(String, String, bool)> {
        let cards = self.cards.borrow();
        let tasks = cards.iter().filter(|c| matches!(c.key, Key::Task(_)));
        tasks
            .map(|c| {
                let text = |l: &gtk4::Label| l.text().to_string();
                let opens = c.widget.is::<gtk4::Button>();
                (text(&c.face.name), text(&c.face.state), opens)
            })
            .collect()
    }

    /// Sets how long a finished card shows how it ended (tests).
    #[cfg(test)]
    pub fn set_beat(&self, beat: Duration) {
        self.beat.set(beat);
    }

    /// The pulses on their way: whose card each is about and which way it goes; and whether the
    /// frame clock runs for them (tests).
    #[cfg(test)]
    pub fn pulses(&self) -> (Vec<(Key, Way)>, bool) {
        let (pulses, ticking) = self.canvas.pulses();
        let cards = self.cards.borrow();
        let key = |w: &gtk4::Widget| cards.iter().find(|c| c.widget == *w).map(|c| c.key.clone());
        let pulses = pulses
            .iter()
            .filter_map(|(w, way)| Some((key(w)?, *way)))
            .collect();
        (pulses, ticking)
    }

    /// The name of the card that the line to `key`'s card comes from (tests).
    #[cfg(test)]
    pub fn starter(&self, key: &Key) -> Option<String> {
        let cards = self.cards.borrow();
        let card = cards.iter().find(|c| c.key == *key)?;
        let starter = card.starter.borrow().clone();
        Some(starter)
    }

    /// Whether the panel shows, whether it is open, and each card's current step (tests).
    #[cfg(test)]
    pub fn state(&self) -> (bool, bool, Vec<String>) {
        (
            self.shelf.shown(),
            self.shelf.expanded(),
            self.cards
                .borrow()
                .iter()
                .map(|c| c.face.now.text().to_string())
                .collect(),
        )
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The least height of the stand-in for a thread's transcript in the layout tests.
    const TRANSCRIPT_STANDIN: i32 = 96;
    use agent_core::event::{Envelope, ItemKind};

    #[test]
    #[ignore = "native GTK; run alone in an isolated display"]
    fn native_unknown_worker_has_no_clear_finished_button() {
        crate::testutil::gtk_init().expect("GTK init");
        let t = transcript(&[subagent("s1", "Explore")]);
        let shelf = ActivityPanel::new(|_| {}, || {});
        let mut workers = t.subagents();
        shelf.set(&t, &workers);
        workers[0].lifecycle = Some(agent_core::event::WorkerState::Unknown);
        shelf.set(&t, &workers);
        assert_eq!(shelf.shelf.title.text(), "1 worker unknown");
        assert!(!shelf.clear.property::<bool>("visible"));
        assert!(shelf.state().0);
    }

    /// A finished card leaves only if it is still in the state its beat was armed for, ended, and
    /// not waiting on the user.
    #[test]
    fn a_beat_ends_only_a_card_still_finished_and_not_asked_about() {
        use Departure::{Leave, Stay};
        assert_eq!(departure(3, 3, true, false), Leave);
        // It ran again (and may have ended again, under a newer beat) since this one began.
        assert_eq!(departure(3, 4, true, false), Stay);
        assert_eq!(departure(3, 4, false, false), Stay);
        assert_eq!(departure(3, 3, false, false), Stay);
        // Waiting on the user: never.
        assert_eq!(departure(3, 3, true, true), Stay);
        // The counter wraps without matching an old beat by luck of order.
        assert_eq!(departure(u32::MAX, 0, true, false), Stay);
    }

    #[test]
    fn a_title_counts_finished_tasks_while_they_are_shown() {
        assert_eq!(with_ended_tasks(String::new(), 0), "");
        assert_eq!(with_ended_tasks(String::new(), 1), "1 task finished");
        assert_eq!(
            with_ended_tasks("1 worker active".into(), 2),
            "1 worker active · 2 tasks finished"
        );
        assert_eq!(
            with_ended_tasks("1 background task".into(), 0),
            "1 background task"
        );
        // Up and Down on the handle are opposite steps; others are not its keys.
        assert_eq!(key_step(gtk4::gdk::Key::Up), Some(RESIZE_STEP));
        assert_eq!(key_step(gtk4::gdk::Key::Down), Some(-RESIZE_STEP));
        assert_eq!(key_step(gtk4::gdk::Key::Left), None);
    }

    #[test]
    fn nothing_bubbles_with_animations_off() {
        assert_eq!(bubble_out_for(false), None);
        assert_eq!(bubble_out_for(true), Some(BUBBLE_OUT));
        // The glow's class follows what the card is.
        assert_eq!(glow_class(&Key::Agent("a".into())), "glow-agent");
        let task = Key::Task(TaskKey {
            worker: None,
            id: "t".into(),
        });
        assert_eq!(glow_class(&task), "glow-task");
    }

    /// A card that finished, then runs again before its beat is over, stays; one that finishes
    /// for good leaves, the panel draws again and goes once it is empty; and a beat that comes
    /// after the panel is gone does nothing. Also: the chosen height is the same for every
    /// panel, held to its limits, and comes back when the panel is opened again.
    #[test]
    #[ignore = "native GTK; run alone in an isolated display"]
    fn native_finished_cards_leave_after_their_beat_and_height_is_chosen() {
        crate::testutil::gtk_init().expect("GTK init");
        let ctx = glib::MainContext::default();
        let t = Rc::new(transcript(&[subagent("s1", "Explore")]));
        let agents: Rc<RefCell<Vec<SubagentSummary>>> = Rc::new(RefCell::new(t.subagents()));
        let slot: Rc<RefCell<Option<Rc<ActivityPanel>>>> = Rc::default();
        let panel = ActivityPanel::new(|_| {}, {
            let (t, agents, slot) = (t.clone(), agents.clone(), slot.clone());
            move || {
                // The view's own redraw: the panel again, from the agents as they are now.
                if let Some(panel) = slot.borrow().as_ref() {
                    panel.set(&t, &agents.borrow());
                }
            }
        });
        panel.beat.set(Duration::from_millis(40));
        *slot.borrow_mut() = Some(panel.clone());
        let status = |status| {
            let mut all = t.subagents();
            all[0].status = status;
            *agents.borrow_mut() = all;
            panel.set(&t, &agents.borrow());
        };
        status(ToolStatus::Running);
        let card = panel.cards.borrow()[0].widget.clone();
        assert!(card.has_css_class("glow-agent"), "a running card glows");
        assert!(card.has_css_class("bubble-in"), "a new card bubbles in");

        // Finished, then running again inside its beat: it stays, and glows.
        status(ToolStatus::Completed);
        assert!(!card.has_css_class("glow-agent"));
        assert_eq!(panel.cards.borrow()[0].face.state.text(), "completed");
        status(ToolStatus::Running);
        pump_for(&ctx, Duration::from_millis(300));
        assert_eq!(panel.cards.borrow().len(), 1, "it ran again, so it stayed");
        assert!(!card.has_css_class("bubble-out"));
        assert!(card.has_css_class("glow-agent"));

        // Finished for good: it leaves, and the panel goes with its last card.
        status(ToolStatus::Completed);
        assert!(
            crate::testutil::pump_until(&ctx, 5, || panel.cards.borrow().is_empty()),
            "a finished card leaves after its beat"
        );
        assert!(!panel.state().0, "the panel goes once it is empty");
        // Running again brings it back, as a new card.
        status(ToolStatus::Running);
        assert_eq!(panel.cards.borrow().len(), 1);
        assert_ne!(panel.cards.borrow()[0].widget, card);

        // A beat that comes after its panel: nothing happens.
        status(ToolStatus::Completed);
        slot.borrow_mut().take();
        drop(panel);
        pump_for(&ctx, Duration::from_millis(400));

        CHOSEN_HEIGHT.with(|c| c.set(None));
    }

    /// The chosen height is one for every panel alive (none has to be asked again), held to
    /// the limits, and kept over closing and opening the panel; it is a ceiling and what the panel
    /// asks for when there is room, never a minimum size.
    #[test]
    #[ignore = "native GTK; run alone in an isolated display"]
    fn native_chosen_height_reaches_every_panel_and_is_never_a_minimum() {
        crate::testutil::gtk_init().expect("GTK init");
        CHOSEN_HEIGHT.with(|c| c.set(None));
        let one = ActivityPanel::new(|_| {}, || {});
        let two = ActivityPanel::new(|_| {}, || {});
        one.set_room(1000, 0);
        two.set_room(1000, 0);
        assert_eq!(one.shelf.scroller.max_content_height(), 333);
        one.resize_to(500);
        assert_eq!(one.shelf.scroller.max_content_height(), 500);
        assert_eq!(
            one.shelf.scroller.min_content_height(),
            -1,
            "never a minimum size"
        );
        assert_eq!(
            two.shelf.scroller.max_content_height(),
            500,
            "another panel, with no call of its own"
        );
        one.resize_to(1);
        let least = one.shelf.scroller.max_content_height();
        assert!(least > 1 && least < 200, "held to one card row: {least}");
        one.resize_to(100_000);
        let most = one.shelf.scroller.max_content_height();
        assert!(most < 1000, "held below the thread's height: {most}");
        one.resize_to(400);
        one.set_expanded(true);
        one.set_expanded(false);
        one.set_expanded(true);
        assert_eq!(
            one.shelf.scroller.max_content_height(),
            400,
            "kept on reopening"
        );
        one.set_room(300, 0);
        assert!(
            one.shelf.scroller.max_content_height() <= 300,
            "a smaller window pulls it back"
        );
        CHOSEN_HEIGHT.with(|c| c.set(None));
    }

    /// Dragged tall in a tall window, the panel does not stop the window from getting smaller:
    /// the column's least height stays small, and once the room is smaller the panel is held to
    /// what leaves the transcript its few lines and the composer whole.
    #[test]
    #[ignore = "native GTK; run alone in an isolated display"]
    fn native_a_tall_panel_lets_the_window_shrink() {
        let ctx = crate::testutil::native_init();
        CHOSEN_HEIGHT.with(|c| c.set(None));
        let t = transcript(&[subagent("s1", "Explore")]);
        let panel = ActivityPanel::new(|_| {}, || {});
        let column = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        let conversation = gtk4::Box::builder()
            .vexpand(true)
            .height_request(TRANSCRIPT_STANDIN)
            .build();
        let composer = gtk4::Box::builder().height_request(60).build();
        column.append(&conversation);
        column.append(panel.widget());
        column.append(&composer);
        let window = gtk4::Window::builder()
            .default_width(600)
            .default_height(900)
            .child(&column)
            .build();
        window.present();
        panel.set(&t, &t.subagents());
        panel.set_expanded(true);
        let room = |panel: &ActivityPanel| {
            panel.set_room(column.height(), conversation.height());
        };
        assert!(crate::testutil::pump_until(&ctx, 5, || column.height() >= 800));
        room(&panel);
        crate::testutil::settle(&ctx);
        panel.resize_to(100_000);
        crate::testutil::settle(&ctx);
        room(&panel);
        crate::testutil::settle(&ctx);
        assert!(
            conversation.height() >= TRANSCRIPT_STANDIN,
            "the transcript kept its lines: {}",
            conversation.height()
        );
        let least = crate::testutil::min_size(column.upcast_ref(), gtk4::Orientation::Vertical);
        assert!(
            least < 400,
            "a tall panel is not a minimum size: the column needs {least}"
        );
        // Smaller: the window follows, the panel is held, the composer stays whole.
        window.set_default_size(600, 420);
        assert!(
            crate::testutil::pump_until(&ctx, 5, || column.height() <= 430),
            "the window shrank"
        );
        room(&panel);
        crate::testutil::settle(&ctx);
        let (_, most) = panel.limits();
        assert!(panel.shelf.scroller.max_content_height() <= most.max(1));
        let bounds = composer.compute_bounds(&column).expect("composer bounds");
        assert!(
            bounds.y() + bounds.height() <= column.height() as f32 + 0.5,
            "the composer is whole: {bounds:?} in {}",
            column.height()
        );
        window.destroy();
        CHOSEN_HEIGHT.with(|c| c.set(None));
    }

    /// A card waiting on the user stays through a beat, also one that finished and then started
    /// waiting within it; the card that finished beside it leaves.
    #[test]
    #[ignore = "native GTK; run alone in an isolated display"]
    fn native_a_card_waiting_on_the_user_never_leaves() {
        crate::testutil::gtk_init().expect("GTK init");
        let ctx = glib::MainContext::default();
        let t = Rc::new(transcript(&[
            subagent("s1", "Explore"),
            subagent("s2", "Plan"),
            subagent("s3", "Review"),
        ]));
        let agents: Rc<RefCell<Vec<SubagentSummary>>> = Rc::new(RefCell::new(t.subagents()));
        let slot: Rc<RefCell<Option<Rc<ActivityPanel>>>> = Rc::default();
        let panel = ActivityPanel::new(|_| {}, {
            let (t, agents, slot) = (t.clone(), agents.clone(), slot.clone());
            move || {
                if let Some(panel) = slot.borrow().as_ref() {
                    panel.set(&t, &agents.borrow());
                }
            }
        });
        panel.beat.set(Duration::from_millis(40));
        *slot.borrow_mut() = Some(panel.clone());
        panel.set(&t, &agents.borrow());
        // s2 asks from the start; s1 finishes, then s3 finishes and starts asking within its beat.
        agents.borrow_mut()[1].waiting_on_user = true;
        agents.borrow_mut()[0].status = ToolStatus::Completed;
        agents.borrow_mut()[2].status = ToolStatus::Completed;
        panel.set(&t, &agents.borrow());
        agents.borrow_mut()[2].status = ToolStatus::Running;
        agents.borrow_mut()[2].waiting_on_user = true;
        panel.set(&t, &agents.borrow());
        assert!(
            crate::testutil::pump_until(&ctx, 5, || panel.cards.borrow().len() == 2),
            "the finished card left"
        );
        pump_for(&ctx, Duration::from_millis(400));
        let keys: Vec<Key> = panel.cards.borrow().iter().map(|c| c.key.clone()).collect();
        assert_eq!(keys, [Key::Agent("s2".into()), Key::Agent("s3".into())]);
        assert!(panel
            .cards
            .borrow()
            .iter()
            .all(|c| !c.widget.has_css_class("bubble-out")));
        slot.borrow_mut().take();
    }

    /// The focus on a card that leaves moves to the card before it, else the one after; with
    /// no card left it goes to the fallback, the composer in the app.
    #[test]
    #[ignore = "native GTK; run alone in an isolated display"]
    fn native_focus_moves_off_a_card_that_leaves() {
        let ctx = crate::testutil::native_init();
        CHOSEN_HEIGHT.with(|c| c.set(None));
        let t = Rc::new(transcript(&[
            subagent("s1", "Explore"),
            subagent("s2", "Plan"),
        ]));
        let agents: Rc<RefCell<Vec<SubagentSummary>>> = Rc::new(RefCell::new(t.subagents()));
        let slot: Rc<RefCell<Option<Rc<ActivityPanel>>>> = Rc::default();
        let panel = ActivityPanel::new(|_| {}, {
            let (t, agents, slot) = (t.clone(), agents.clone(), slot.clone());
            move || {
                if let Some(panel) = slot.borrow().as_ref() {
                    panel.set(&t, &agents.borrow());
                }
            }
        });
        panel.beat.set(Duration::from_millis(40));
        *slot.borrow_mut() = Some(panel.clone());
        let handed = Rc::new(Cell::new(0));
        panel.set_focus_fallback({
            let handed = handed.clone();
            move || handed.set(handed.get() + 1)
        });
        let window = gtk4::Window::builder()
            .default_width(600)
            .default_height(500)
            .child(panel.widget())
            .build();
        window.present();
        panel.set(&t, &agents.borrow());
        panel.set_expanded(true);
        assert!(crate::testutil::pump_until(&ctx, 5, || panel
            .revealer()
            .is_child_revealed()));
        crate::testutil::settle(&ctx);
        let second = panel.cards.borrow()[1].widget.clone();
        second.grab_focus();
        assert!(second.has_focus());
        agents.borrow_mut()[1].status = ToolStatus::Completed;
        panel.set(&t, &agents.borrow());
        assert!(
            crate::testutil::pump_until(&ctx, 5, || panel.cards.borrow().len() == 1),
            "the card left"
        );
        let first = panel.cards.borrow()[0].widget.clone();
        assert!(first.has_focus(), "the focus went to its neighbour");
        assert_eq!(handed.get(), 0);
        agents.borrow_mut()[0].status = ToolStatus::Completed;
        panel.set(&t, &agents.borrow());
        assert!(
            crate::testutil::pump_until(&ctx, 5, || panel.cards.borrow().is_empty()),
            "the last card left"
        );
        assert_eq!(handed.get(), 1, "with no card left the fallback has it");
        slot.borrow_mut().take();
        window.destroy();
    }

    /// Pressing "Clear finished" from the keyboard, with the panel going when it empties, hands
    /// the focus on rather than losing it.
    #[test]
    #[ignore = "native GTK; run alone in an isolated display"]
    fn native_clearing_finished_from_the_keyboard_keeps_the_focus() {
        let ctx = crate::testutil::native_init();
        CHOSEN_HEIGHT.with(|c| c.set(None));
        let t = Rc::new(transcript(&[subagent("s1", "Explore")]));
        let agents: Rc<RefCell<Vec<SubagentSummary>>> = Rc::new(RefCell::new(t.subagents()));
        let slot: Rc<RefCell<Option<Rc<ActivityPanel>>>> = Rc::default();
        let panel = ActivityPanel::new(|_| {}, {
            let (t, agents, slot) = (t.clone(), agents.clone(), slot.clone());
            move || {
                if let Some(panel) = slot.borrow().as_ref() {
                    panel.set(&t, &agents.borrow());
                }
            }
        });
        // Its card stays for the whole test: only "Clear finished" takes it off.
        panel.beat.set(Duration::from_secs(3600));
        *slot.borrow_mut() = Some(panel.clone());
        let handed = Rc::new(Cell::new(0));
        panel.set_focus_fallback({
            let handed = handed.clone();
            move || handed.set(handed.get() + 1)
        });
        let window = gtk4::Window::builder()
            .default_width(600)
            .default_height(500)
            .child(panel.widget())
            .build();
        window.present();
        panel.set(&t, &agents.borrow());
        agents.borrow_mut()[0].status = ToolStatus::Completed;
        panel.set(&t, &agents.borrow());
        panel.set_expanded(true);
        assert!(crate::testutil::pump_until(&ctx, 5, || panel
            .revealer()
            .is_child_revealed()));
        crate::testutil::settle(&ctx);
        assert!(panel.clear.is_visible(), "a finished card offers to clear");
        panel.clear.grab_focus();
        assert!(panel.clear.has_focus());
        panel.clear.emit_clicked();
        assert!(!panel.state().0, "the panel goes once cleared");
        assert_eq!(
            handed.get(),
            1,
            "the focus went on, not lost with the button"
        );
        slot.borrow_mut().take();
        window.destroy();
    }

    /// The handle is a vertical slider with a name and a value; its keys are the steps.
    #[test]
    #[ignore = "native GTK; run alone in an isolated display"]
    fn native_the_grip_is_a_named_vertical_slider_moved_by_keys() {
        let ctx = crate::testutil::native_init();
        CHOSEN_HEIGHT.with(|c| c.set(None));
        let t = transcript(&[subagent("s1", "Explore")]);
        let panel = ActivityPanel::new(|_| {}, || {});
        let column = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        let conversation = gtk4::Box::builder()
            .vexpand(true)
            .height_request(TRANSCRIPT_STANDIN)
            .build();
        column.append(&conversation);
        column.append(panel.widget());
        let window = gtk4::Window::builder()
            .default_width(600)
            .default_height(800)
            .child(&column)
            .build();
        window.present();
        panel.set(&t, &t.subagents());
        assert!(!panel.grip.is_visible(), "no handle on a closed panel");
        panel.set_expanded(true);
        assert!(crate::testutil::pump_until(&ctx, 5, || panel
            .revealer()
            .is_child_revealed()));
        crate::testutil::settle(&ctx);
        panel.set_room(column.height(), column.height() - panel.widget().height());
        crate::testutil::settle(&ctx);
        assert!(panel.grip.is_visible() && panel.grip.is_focusable());
        assert_eq!(panel.grip.accessible_role(), gtk4::AccessibleRole::Slider);
        let widget: &gtk4::Widget = panel.grip.upcast_ref();
        assert!(crate::testutil::has_accessible_label(
            widget,
            "Resize the activity panel"
        ));
        assert!(crate::testutil::has_accessible_orientation(
            widget,
            gtk4::Orientation::Vertical
        ));
        let (lo, hi) = panel.limits();
        assert!(lo > 0 && hi >= lo, "limits {lo}..{hi}");
        // Real key presses on the handle: each moves the height by its step, held to the limits.
        assert_eq!(key_step(gtk4::gdk::Key::Up), Some(RESIZE_STEP));
        assert_eq!(key_step(gtk4::gdk::Key::Page_Up), Some(RESIZE_STEP * 4));
        assert_eq!(key_step(gtk4::gdk::Key::Down), Some(-RESIZE_STEP));
        panel.grip.grab_focus();
        match crate::testutil::XKeyboard::open(&window) {
            Ok(keyboard) => {
                use gtk4::glib::translate::IntoGlib;
                for (key, by) in [
                    (gtk4::gdk::Key::Up, RESIZE_STEP),
                    (gtk4::gdk::Key::Page_Up, RESIZE_STEP * 4),
                    (gtk4::gdk::Key::Down, -RESIZE_STEP),
                ] {
                    // As the app does after each layout: the room as it now is.
                    crate::testutil::settle(&ctx);
                    panel.set_room(column.height(), conversation.height());
                    let before = CHOSEN_HEIGHT
                        .with(Cell::get)
                        .unwrap_or_else(|| panel.current_height());
                    let want = clamp_height(before + by, panel.limits());
                    keyboard.tap(u64::from(key.into_glib()), false);
                    assert!(
                        crate::testutil::pump_until(&ctx, 5, || CHOSEN_HEIGHT.with(Cell::get)
                            == Some(want)),
                        "{key:?} did not make the panel {want} tall"
                    );
                }
                crate::testutil::settle(&ctx);
                let now = CHOSEN_HEIGHT.with(Cell::get).expect("chosen");
                assert!(crate::testutil::has_accessible_value_now(
                    widget,
                    f64::from(now)
                ));
            }
            Err(why) => {
                assert!(
                    !crate::testutil::real_keys_required(),
                    "no key presses: {why}"
                );
                eprintln!("SKIPPED the handle's keys: {why}");
            }
        }
        window.destroy();
        CHOSEN_HEIGHT.with(|c| c.set(None));
    }

    fn pump_for(ctx: &glib::MainContext, span: Duration) {
        let until = Instant::now() + span;
        while Instant::now() < until {
            if !ctx.iteration(false) {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    #[test]
    fn titles_count_the_running_ones() {
        assert_eq!(title_text(1, 0, 0, 0), "1 worker active");
        assert_eq!(title_text(3, 0, 0, 0), "3 workers active");
        assert_eq!(title_text(0, 1, 0, 0), "1 worker finished");
        assert_eq!(title_text(0, 2, 0, 0), "2 workers finished");
        assert_eq!(title_text(1, 2, 0, 0), "1 worker active · 2 finished");
        assert_eq!(title_text(0, 0, 0, 1), "1 background task");
        assert_eq!(
            title_text(1, 2, 0, 3),
            "1 worker active · 2 finished · 3 background tasks"
        );
    }

    #[test]
    fn how_long_is_said_to_the_minute() {
        let text = |secs| minutes_text(Duration::from_secs(secs));
        assert_eq!(text(59), None);
        assert_eq!(text(60).as_deref(), Some("1 min"));
        assert_eq!(text(3599).as_deref(), Some("59 min"));
        assert_eq!(text(3900).as_deref(), Some("1 h 5 min"));
    }

    #[test]
    fn an_unknown_worker_is_not_called_finished() {
        let t = transcript(&[subagent("s1", "Explore")]);
        let mut worker = t.subagents().remove(0);
        worker.lifecycle = Some(agent_core::event::WorkerState::Unknown);
        let (running, finished, unknown) = counts([&worker]);
        assert_eq!((running, finished, unknown), (0, 0, 1));
        assert_eq!(
            title_text(running, finished, unknown, 0),
            "1 worker unknown"
        );
        assert_eq!(
            title_text(2, 1, 3, 0),
            "2 workers active · 1 finished · 3 unknown"
        );
    }

    fn start(
        id: &str,
        kind: ItemKind,
        title: &str,
        input: serde_json::Value,
        parent: Option<&str>,
    ) -> Envelope {
        Envelope::item_started(id, kind, title, Some(input), parent)
    }

    fn done(id: &str) -> Envelope {
        Envelope::item_completed(id, agent_core::event::ItemStatus::Completed, None, None)
    }

    fn subagent(id: &str, name: &str) -> Envelope {
        start(
            id,
            ItemKind::Subagent,
            "Task",
            serde_json::json!({"subagent_type": name, "description": "Find the writers"}),
            None,
        )
    }

    fn command(id: &str, parent: &str, cmd: &str) -> Envelope {
        start(
            id,
            ItemKind::Command,
            "Bash",
            serde_json::json!({ "command": cmd }),
            Some(parent),
        )
    }

    fn read(id: &str, parent: &str, path: &str) -> Envelope {
        start(
            id,
            ItemKind::FileRead,
            "Read",
            serde_json::json!({ "file_path": path }),
            Some(parent),
        )
    }

    fn transcript(envs: &[Envelope]) -> Transcript {
        let mut t = Transcript::new();
        for env in envs {
            t.apply(env, Driver::Claude);
        }
        t
    }

    #[test]
    fn current_step_prefers_the_running_one_then_the_latest() {
        // A command still running, then a read that already finished: the command is what the
        // sub-agent is doing.
        let t = transcript(&[
            subagent("s1", "Explore"),
            command("c1", "s1", "cargo test"),
            read("r1", "s1", "src/config.rs"),
            done("r1"),
        ]);
        assert_eq!(current_step(&t, "s1").as_deref(), Some("Run cargo test"));

        // Everything finished: the newest step, a tool other than a command by title + target.
        let t = transcript(&[
            subagent("s1", "Explore"),
            command("c1", "s1", "cargo test"),
            done("c1"),
            read("r1", "s1", "src/config.rs"),
            done("r1"),
        ]);
        assert_eq!(
            current_step(&t, "s1").as_deref(),
            Some("Read src/config.rs")
        );

        // The shelf line is exactly the step card's title (one grammar).
        let step = match &t.get("r1").expect("step").body {
            Body::Tool(tool) => tool.clone(),
            other => panic!("{other:?}"),
        };
        let (action, target) = payload::card_title_and_summary(
            step.kind,
            &step.title,
            step.input.as_ref(),
            &step.input_text,
        );
        assert_eq!(current_step(&t, "s1"), Some(format!("{action} {target}")));

        // No step yet, or no such sub-agent.
        let t = transcript(&[subagent("s1", "Explore")]);
        assert_eq!(current_step(&t, "s1"), None);
        assert_eq!(current_step(&t, "nope"), None);
    }

    /// One started inside another's steps names it, whatever lies between; one the thread's own
    /// agent started names none.
    #[test]
    fn a_sub_agent_names_the_one_that_started_it() {
        let mut inner = subagent("s2", "Review");
        if let agent_core::event::Event::ItemStarted { parent, .. } = &mut inner.event {
            *parent = Some("s1".into());
        }
        let t = transcript(&[subagent("s1", "Explore"), inner, subagent("s3", "Plan")]);
        let parents: Vec<_> = t
            .subagents()
            .into_iter()
            .map(|a| (a.id, a.parent))
            .collect();
        assert_eq!(
            parents,
            [
                ("s1".to_owned(), None),
                ("s2".to_owned(), Some("s1".to_owned())),
                ("s3".to_owned(), None)
            ]
        );
    }

    /// A finished sub-agent stays for as long as something under it runs, at any depth.
    #[test]
    fn who_a_running_one_hangs_from_is_kept() {
        let t = transcript(&["a", "b", "c", "d"].map(|id| subagent(id, "Explore")));
        let mut agents = t.subagents();
        for agent in &mut agents {
            agent.status = ToolStatus::Completed;
        }
        assert!(at_work(&agents, &[]).is_empty());
        // A background task keeps who started it, and everyone above.
        agents[3].parent = Some("a".into());
        let task = PanelTask {
            task: BackgroundTask {
                id: "t".into(),
                kind: agent_core::event::BackgroundTaskKind::Shell,
                description: None,
                tool_use_id: None,
            },
            worker: None,
            owner: Some("d".into()),
            openable: true,
        };
        assert_eq!(
            at_work(&agents, &[task]),
            ["a", "d"].map(str::to_owned).into()
        );
        agents[1].parent = Some("a".into());
        agents[2].parent = Some("b".into());
        agents[2].status = ToolStatus::Running;
        let held = at_work(&agents, &[]);
        assert_eq!(held, ["a", "b", "c"].map(str::to_owned).into());
        // Links that go round end.
        agents[0].parent = Some("c".into());
        assert_eq!(at_work(&agents, &[]).len(), 3);
    }

    /// Shown, collapsed, while a sub-agent runs; a card per running one with its current step,
    /// following the set as it changes; a card opens its sub-agent (and that may update the panel
    /// re-entrantly); gone once none runs. Needs GTK (run from `chat::view::tests::ui_checks`).
    pub(crate) fn panel_follows_running_subagents() {
        let opened = Rc::new(RefCell::new(Vec::<Key>::new()));
        let shelf_slot: Rc<RefCell<Option<Rc<ActivityPanel>>>> = Rc::default();
        let t = transcript(&[
            subagent("s1", "Explore"),
            command("c1", "s1", "rg write_atomic"),
        ]);
        let cleared = Rc::new(std::cell::Cell::new(0));
        let shelf = ActivityPanel::new(
            {
                let (opened, shelf_slot) = (opened.clone(), shelf_slot.clone());
                let t = transcript(&[subagent("s1", "Explore")]);
                move |key| {
                    opened.borrow_mut().push(key.clone());
                    // Opening runs the view's refresh, which updates the shelf from in here.
                    if let Some(shelf) = shelf_slot.borrow().as_ref() {
                        shelf.set(&t, &t.subagents());
                    }
                }
            },
            {
                let cleared = cleared.clone();
                move || cleared.set(cleared.get() + 1)
            },
        );
        *shelf_slot.borrow_mut() = Some(shelf.clone());
        // In a window, as in the app: activating a row moves focus, which needs a root.
        let window = gtk4::Window::new();
        window.set_child(Some(shelf.revealer()));

        shelf.set(&t, &t.subagents());
        assert_eq!(
            shelf.state(),
            (true, false, vec!["Run rg write_atomic".to_owned()]),
            "shown, collapsed by default, with the running command"
        );
        shelf.shelf.fold.toggle.emit_clicked();
        assert!(shelf.state().1, "one click opens it");
        shelf.shelf.fold.toggle.emit_clicked();
        assert!(!shelf.state().1, "and another closes it");

        let first = shelf.cards.borrow()[0].widget.clone();
        first
            .downcast_ref::<gtk4::Button>()
            .expect("a button")
            .emit_clicked();
        assert_eq!(
            *opened.borrow(),
            [Key::Agent("s1".into())],
            "the card opened its sub-agent"
        );

        let two = transcript(&[
            subagent("s1", "Explore"),
            command("c1", "s1", "rg write_atomic"),
            subagent("s2", "general-purpose"),
        ]);
        shelf.set(&two, &two.subagents());
        assert_eq!(shelf.shelf.title.text(), "2 workers active");
        assert_eq!(
            shelf.state().2,
            ["Run rg write_atomic", "No activity reported"],
            "a card each, in order"
        );
        assert_eq!(
            shelf.cards.borrow()[0].widget,
            first,
            "a second sub-agent leaves the first one's card in place"
        );

        let finished: Vec<SubagentSummary> = two
            .subagents()
            .into_iter()
            .map(|mut a| {
                a.status = ToolStatus::Completed;
                a
            })
            .collect();
        // Finished, they stay docked (not lost in the history), with how they ended, and the
        // card offers to clear them.
        shelf.set(&two, &finished);
        assert!(shelf.state().0, "still docked once they finish");
        assert_eq!(shelf.shelf.title.text(), "2 workers finished");
        // The `visible` property itself: `is_visible()` also needs every parent shown, and the
        // card is collapsed here.
        assert!(shelf.clear.property::<bool>("visible"));
        let ended: Vec<String> = shelf
            .cards
            .borrow()
            .iter()
            .map(|c| c.face.state.text().to_string())
            .collect();
        assert_eq!(ended, ["completed", "completed"]);
        assert!(
            shelf
                .cards
                .borrow()
                .iter()
                .all(|c| !c.widget.has_css_class("glow-agent")),
            "no glow once they finished"
        );

        // "Clear finished" takes them off and asks the view to redraw; then the card goes.
        shelf.clear.emit_clicked();
        assert_eq!(cleared.get(), 1);
        shelf.set(&two, &finished);
        assert!(!shelf.state().0, "gone once cleared and none runs");

        // A sub-agent that finished before the thread was shown (replayed history) never docks.
        let fresh = ActivityPanel::new(|_| {}, || {});
        fresh.set(&two, &finished);
        assert!(!fresh.state().0, "replayed finished workers are not docked");

        // Clearing keeps a running one: it docks again at the next update.
        shelf.set(&two, &two.subagents());
        shelf.clear_finished();
        shelf.set(&two, &two.subagents());
        assert_eq!(shelf.shelf.title.text(), "2 workers active");
        shelf_slot.borrow_mut().take();
        window.destroy();
    }
}
