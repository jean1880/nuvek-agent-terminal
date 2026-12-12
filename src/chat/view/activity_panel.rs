//! The activity panel above the composer, so what the workers do never gets lost in the history.
//! It shows a one-line summary ("2 workers active · 1 finished"), collapsed by default; opened, it
//! is a card for this session with a line down to a card for each docked sub-agent, each under the
//! one that started it (the session when that is not known), saying what that one is running now (`Run cargo test`, `Read src/config.rs`) or how it ended. A card opens
//! its sub-agent on its own (the explorer's dialog). The cards are widgets on a `card_canvas.rs`
//! surface, which draws the lines.
//!
//! A sub-agent docks when it is seen running and stays docked after it finishes, until the next
//! prompt is sent or "Clear finished" is pressed; then the panel slides away once none runs.
//! Sub-agents that finished before the thread was opened (replayed history) never dock: the
//! header's sub-agent button lists those.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use agent_core::adapter::Driver;
use agent_core::panel_layout::{Step, Tree};
use gtk4::glib;
use gtk4::prelude::*;

use super::card_canvas::CardCanvas;
use super::cards::label;
use super::model::{Activity, Body, SubagentSummary, ToolStatus, Transcript};
use super::payload;
use super::shelf::Shelf;
use super::subagents::{counts, set_if_changed};

/// How tall the open panel grows before its cards scroll.
const PANEL_HEIGHT: i32 = 340;

/// The panel's one-line summary: the running ones, then the finished ones still docked.
pub fn title_text(running: usize, finished: usize, unknown: usize) -> String {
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

/// The sub-agents at work, and everyone above them: who a running one hangs from stays shown.
fn at_work(agents: &[SubagentSummary]) -> HashSet<String> {
    let mut found = HashSet::new();
    for agent in agents.iter().filter(|a| a.running()) {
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

/// A sub-agent's card: a button that opens it.
struct AgentCard {
    id: String,
    button: gtk4::Button,
    face: Face,
}

impl AgentCard {
    fn new(id: &str, open: &Rc<dyn Fn(&str)>) -> Rc<Self> {
        let face = Face::new();
        let button = gtk4::Button::builder()
            .child(&face.body)
            .css_classes(["agent-card"])
            .build();
        button.connect_clicked({
            let (id, open) = (id.to_owned(), open.clone());
            move |_| open(&id)
        });
        Rc::new(Self {
            id: id.to_owned(),
            button,
            face,
        })
    }

    /// `starter`: the name of the card its line comes from.
    fn fill(&self, agent: &SubagentSummary, step: Option<&str>, starter: &str) {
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
        set_tone(&self.button, agent.waiting_on_user, failed);
        let now = activity
            .map(|s| format!("Last reported activity: {s}"))
            .unwrap_or_else(|| "No activity reported".to_owned());
        self.button.set_tooltip_text(Some(&format!(
            "{}\n{}\n{}\n{now}\nOpen this worker",
            agent.name,
            super::subagents::identity_text(agent),
            agent.task_text()
        )));
        self.button.update_property(&[
            gtk4::accessible::Property::Label(&agent.name),
            gtk4::accessible::Property::Description(&format!(
                "{state}; started by {starter}; {}; {now}",
                agent.task_text()
            )),
        ]);
    }
}

pub struct ActivityPanel {
    shelf: Shelf,
    canvas: CardCanvas,
    /// This session's card, which every line starts from.
    session: gtk4::Box,
    session_face: Face,
    /// The docked sub-agents' cards, in order.
    cards: RefCell<Vec<Rc<AgentCard>>>,
    /// Who started whom among them.
    tree: RefCell<Tree>,
    /// Every sub-agent seen running since the last prompt or "Clear finished": what stays docked
    /// after it finishes.
    docked: RefCell<HashSet<String>>,
    /// "Clear finished": shown while a finished sub-agent is docked.
    clear: gtk4::Button,
    open: Rc<dyn Fn(&str)>,
}

impl ActivityPanel {
    /// `open` is called with a sub-agent's item id when its card is chosen; `cleared` after
    /// "Clear finished" emptied the dock, to redraw it.
    pub fn new(open: impl Fn(&str) + 'static, cleared: impl Fn() + 'static) -> Rc<Self> {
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
            "This session and its sub-agents",
        )]);
        let shelf = Shelf::new(
            crate::icons::SUBAGENT_ICON,
            "what the sub-agents are doing",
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
        this
    }

    /// Moves the focus from the card that has it along the lines, where there is a card that way.
    /// False when no card has it.
    fn step(&self, step: Step) -> bool {
        let cards = self.cards.borrow().clone();
        let Some(at) = cards.iter().position(|c| c.button.has_focus()) else {
            return false;
        };
        let to = self.tree.borrow().step(at, step);
        if let Some(card) = to.and_then(|to| cards.get(to)) {
            card.button.grab_focus();
        }
        true
    }

    /// The panel, for the stack above the composer.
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

    /// Follows the thread's sub-agents: a card per docked one (every one seen running since the
    /// last prompt or "Clear finished"), with its current step or how it ended; shown while any
    /// is docked. A card lives as long as its sub-agent is docked.
    pub fn set(&self, model: &Transcript, agents: &[SubagentSummary]) {
        let shown: Vec<&SubagentSummary> = {
            let mut docked = self.docked.borrow_mut();
            docked.extend(at_work(agents));
            agents.iter().filter(|a| docked.contains(&a.id)).collect()
        };
        self.shelf.show(!shown.is_empty());
        if shown.is_empty() {
            return;
        }
        let (running, finished, unknown) = counts(shown.iter().copied());
        set_if_changed(&self.shelf.title, &title_text(running, finished, unknown));
        // One that something at work still hangs from stays, so it is not offered.
        let held = at_work(agents);
        let clearable = |a: &&SubagentSummary| (a.finished() || a.idle()) && !held.contains(&a.id);
        self.clear.set_visible(shown.iter().any(clearable));
        let place = |id: &String| shown.iter().position(|a| a.id == *id);
        let parents: Vec<Option<usize>> = shown
            .iter()
            .map(|a| a.parent.as_ref().and_then(place))
            .collect();
        let tree = Tree::new(&parents);
        let old = self.cards.borrow().clone();
        let cards: Vec<Rc<AgentCard>> = shown
            .iter()
            .zip(&tree.parents)
            .map(|(agent, parent)| {
                let card = old.iter().find(|c| c.id == agent.id).cloned();
                let card = card.unwrap_or_else(|| AgentCard::new(&agent.id, &self.open));
                let starter = parent.map_or("this session", |p| &shown[p].name);
                card.fill(agent, current_step(model, &agent.id).as_deref(), starter);
                card
            })
            .collect();
        let same =
            old.len() == cards.len() && old.iter().zip(&cards).all(|(a, b)| Rc::ptr_eq(a, b));
        if !same || *self.tree.borrow() != tree {
            self.cards.replace(cards.clone());
            self.tree.replace(tree.clone());
            let cards = cards.iter().map(|c| c.button.clone().upcast()).collect();
            self.canvas.set_cards(cards, tree);
        }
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
        assert_eq!(title_text(1, 0, 0), "1 worker active");
        assert_eq!(title_text(3, 0, 0), "3 workers active");
        assert_eq!(title_text(0, 1, 0), "1 worker finished");
        assert_eq!(title_text(0, 2, 0), "2 workers finished");
        assert_eq!(title_text(1, 2, 0), "1 worker active · 2 finished");
    }

    #[test]
    fn an_unknown_worker_is_not_called_finished() {
        let t = transcript(&[subagent("s1", "Explore")]);
        let mut worker = t.subagents().remove(0);
        worker.lifecycle = Some(agent_core::event::WorkerState::Unknown);
        let (running, finished, unknown) = counts([&worker]);
        assert_eq!((running, finished, unknown), (0, 0, 1));
        assert_eq!(title_text(running, finished, unknown), "1 worker unknown");
        assert_eq!(
            title_text(2, 1, 3),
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
        assert!(at_work(&agents).is_empty());
        agents[1].parent = Some("a".into());
        agents[2].parent = Some("b".into());
        agents[2].status = ToolStatus::Running;
        let held = at_work(&agents);
        assert_eq!(held, ["a", "b", "c"].map(str::to_owned).into());
        // Links that go round end.
        agents[0].parent = Some("c".into());
        assert_eq!(at_work(&agents).len(), 3);
    }

    /// Shown, collapsed, while a sub-agent runs; a card per running one with its current step,
    /// following the set as it changes; a card opens its sub-agent (and that may update the panel
    /// re-entrantly); gone once none runs. Needs GTK (run from `chat::view::tests::ui_checks`).
    pub(crate) fn panel_follows_running_subagents() {
        let opened = Rc::new(RefCell::new(Vec::<String>::new()));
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
                move |id| {
                    opened.borrow_mut().push(id.to_owned());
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

        let first = shelf.cards.borrow()[0].button.clone();
        first.emit_clicked();
        assert_eq!(*opened.borrow(), ["s1"], "the card opened its sub-agent");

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
            shelf.cards.borrow()[0].button,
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
