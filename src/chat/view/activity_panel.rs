//! The activity panel above the composer, so what the workers do never gets lost in the history.
//! It shows a one-line summary ("2 workers active · 1 finished"), collapsed by default; opened, it
//! is a card for this session with a line down to a card for each docked sub-agent, each under the
//! one that started it (the session when that is not known), saying what that one is running now
//! (`Run cargo test`, `Read src/config.rs`) or how it ended. A card opens its sub-agent on its own
//! (the explorer's dialog). What runs in the background has a card too, under whoever started it,
//! which opens its output (`background.rs`). The cards are widgets on a `card_canvas.rs` surface,
//! which draws the lines.
//!
//! A sub-agent docks when it is seen running and stays docked after it finishes, until the next
//! prompt is sent or "Clear finished" is pressed; then the panel slides away once none runs.
//! Sub-agents that finished before the thread was opened (replayed history) never dock: the
//! header's sub-agent button lists those. A background task's card goes when the task ends.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use agent_core::adapter::Driver;
use agent_core::delegation::{ProcessGeneration, WorkerId};
use agent_core::event::BackgroundTask;
use agent_core::panel_layout::{Step, Tree};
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
/// How often the cards of background tasks say anew how long those have run, in seconds.
const CLOCK_SECS: u32 = 15;

/// How long a card is outlined in the colour of how its sub-agent ended.
const ENDED: Duration = Duration::from_millis(1500);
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

/// The inside of one card: a brand mark, a name, a spinner while it works beside its state in
/// words, what it was asked and what it does now. Its labels are set in place.
struct Face {
    body: gtk4::Box,
    mark: gtk4::Image,
    name: gtk4::Label,
    spinner: gtk4::Spinner,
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
        let spinner = gtk4::Spinner::new();
        spinner.add_css_class("thread-background");
        spinner.set_visible(false);
        top.append(&spinner);
        let state = label("", &["agent-card-state"]);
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
            spinner,
            state,
            detail,
            now,
        }
    }

    fn set(&self, name: &str, state: &str, working: bool, detail: &str, now: &str) {
        // The widget's own `visible`, not `is_visible()`: that is false for every card while the
        // panel is collapsed.
        if self.spinner.property::<bool>("visible") != working {
            self.spinner.set_visible(working);
            self.spinner.set_spinning(working);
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
    /// It was last drawn waiting on the user.
    waiting: Cell<bool>,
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
        Rc::new(Self {
            key,
            openable,
            widget,
            face,
            starter: RefCell::default(),
            working: Cell::new(false),
            waiting: Cell::new(false),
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
        self.face.set(
            &agent.name,
            state,
            agent.running() && !agent.waiting_on_user,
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
        let (state, ran) = match minutes_text(seen) {
            Some(ran) => (
                format!("running · {ran}"),
                format!("running, seen here for {ran}"),
            ),
            None => ("running".to_owned(), "running".to_owned()),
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
        self.face.set(&name, &state, true, kind, now);
        self.describe(
            &format!("{name}\n{kind}, {ran}\n{now}"),
            &name,
            &format!("{kind}; {ran}; started by {}; {now}", self.starter.borrow()),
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
    /// What runs in the background, and when this panel first saw each.
    tasks: RefCell<Vec<PanelTask>>,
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
}

impl ActivityPanel {
    /// `open` is called with what a card stands for when it is chosen; `cleared` after
    /// "Clear finished" emptied the dock, to redraw it.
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
        let this = Rc::new(Self {
            shelf,
            canvas,
            session,
            session_face,
            cards: RefCell::new(Vec::new()),
            tree: RefCell::default(),
            docked: RefCell::new(HashSet::new()),
            tasks: RefCell::default(),
            seen: RefCell::default(),
            news: RefCell::default(),
            scrolls: Cell::new(0),
            clock: Cell::new(false),
            clear,
            open: Rc::new(open),
        });
        let weak = Rc::downgrade(&this);
        this.clear.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.clear_finished();
                cleared();
            }
        });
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
                let cards = this.cards.borrow().clone();
                if let Some(card) = cards.iter().find(|c| c.waiting.get()) {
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

    /// Fits the open panel to a thread `height` tall.
    pub fn set_room(&self, height: i32) {
        let most = cards_height(height);
        if self.shelf.scroller.max_content_height() != most {
            self.shelf.scroller.set_max_content_height(most);
        }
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
            if this.scrolls.get() != asked || !card.waiting.get() || used {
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
        self.session_face
            .set("This session", state, activity.busy(), "", &now);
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
            agents.iter().filter(|a| docked.contains(&a.id)).collect()
        };
        let any = !shown.is_empty() || !tasks.is_empty();
        self.shelf.show(any);
        if !any {
            return;
        }
        let (running, finished, unknown) = counts(shown.iter().copied());
        set_if_changed(
            &self.shelf.title,
            &title_text(running, finished, unknown, tasks.len()),
        );
        let clearable = |a: &&SubagentSummary| (a.finished() || a.idle()) && !held.contains(&a.id);
        self.clear.set_visible(shown.iter().any(clearable));
        let place = |id: &String| shown.iter().position(|a| a.id == *id);
        let parents: Vec<Option<usize>> = shown
            .iter()
            .map(|a| a.parent.as_ref())
            .chain(tasks.iter().map(|t| t.owner.as_ref()))
            .map(|id| id.and_then(place))
            .collect();
        let tree = Tree::new(&parents);
        let old = self.cards.borrow().clone();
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
        for agent in &shown {
            let card = card(Key::Agent(agent.id.clone()), true, cards.len());
            card.fill_agent(agent, current_step(model, &agent.id).as_deref());
            cards.push(card);
        }
        for listed in &tasks {
            let card = card(Key::Task(listed.key()), listed.openable, cards.len());
            card.fill_task(listed, self.seen_for(listed));
            cards.push(card);
        }
        let same =
            old.len() == cards.len() && old.iter().zip(&cards).all(|(a, b)| Rc::ptr_eq(a, b));
        if !same || *self.tree.borrow() != tree {
            let widgets = cards.iter().map(|c| c.widget.clone()).collect();
            self.cards.replace(cards);
            self.tree.replace(tree.clone());
            self.canvas.set_cards(widgets, tree);
        }
        self.show_news(&shown, &old);
        self.show_waiting(&shown);
        self.run_clock();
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
            if agent.waiting_on_user && !card.waiting.replace(agent.waiting_on_user) {
                began = began.or(Some(card));
            }
            card.waiting.set(agent.waiting_on_user);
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
        assert!(shelf
            .cards
            .borrow()
            .iter()
            .all(|c| !c.face.spinner.property::<bool>("visible")));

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
