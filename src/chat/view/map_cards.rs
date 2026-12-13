//! The Map's live cards (`activity_map.rs`), under its rows: one for each branch at work and each
//! background task. A card glows in its kind's colour while it runs, with the activity panel's
//! classes and colour names (`at_glow_agent`, `at_glow_task`); its state is also said in words, in
//! its accessible name. A card waiting on the user does not glow and says so.
//!
//! The rows above are the history: nothing here adds to them or takes from them.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use agent_core::activity::{Activity, TrackId, MAIN};
use gtk4::prelude::*;

use super::activity_map::{track_name, MapEvent};
use super::activity_panel::{glow_class, set_glow, Key, PanelTask};
use super::background::kind_text;
use super::model::task_name;

/// What one card says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Spec {
    pub key: Key,
    /// Choosing it shows something.
    pub openable: bool,
    /// What the card shows.
    pub line: String,
    /// Its accessible name: who, and the state in words.
    pub name: String,
    /// What it does now.
    pub description: String,
    pub waiting: bool,
}

impl Spec {
    /// Whether the card glows: at work, and not waiting on the user.
    pub fn glows(&self) -> bool {
        !self.waiting
    }
}

/// Whether branch `t` waits on the user: a request of its own is open, or the view says so
/// (`waiting`: sub-agents' and workers' ids).
fn waits(a: &Activity, t: TrackId, waiting: &HashSet<String>) -> bool {
    waiting.contains(&a.tracks[t].key) || a.open_needs().any(|(_, n)| n.track == t)
}

fn track_spec(a: &Activity, t: TrackId, waiting: &HashSet<String>) -> Spec {
    let track = &a.tracks[t];
    let who = track_name(a, t);
    let waiting = waits(a, t, waiting);
    let doing = track.activity.as_deref().unwrap_or("Starting…");
    let waited = if track.awaited {
        " · the thread waits for it"
    } else {
        ""
    };
    let (line, state) = if waiting {
        (
            format!("{who} · waiting on you · {doing}"),
            "waiting on you",
        )
    } else {
        (format!("{who} now · {doing}{waited}"), "working")
    };
    Spec {
        key: Key::Agent(track.key.clone()),
        openable: true,
        line,
        name: format!("{who}, {state}"),
        description: format!("{doing}{waited}"),
        waiting,
    }
}

fn task_spec(listed: &PanelTask) -> Spec {
    let who = task_name(&listed.task);
    let kind = kind_text(listed.task.kind);
    Spec {
        key: Key::Task(listed.key()),
        openable: listed.openable,
        line: format!("{who} now · {kind}"),
        name: format!("{who}, running"),
        description: kind.to_owned(),
        waiting: false,
    }
}

/// The cards there are now: the branches at work, in the order they started, then the
/// background tasks.
pub(super) fn specs(a: &Activity, tasks: &[PanelTask], waiting: &HashSet<String>) -> Vec<Spec> {
    (0..a.tracks.len())
        .filter(|&t| t != MAIN && a.tracks[t].state.is_live())
        .map(|t| track_spec(a, t, waiting))
        .chain(tasks.iter().map(task_spec))
        .collect()
}

/// One card: a button that opens what it stands for, or, when there is nothing to open, a plain
/// card that still takes the focus.
pub(super) struct LiveCard {
    pub key: Key,
    openable: bool,
    pub widget: gtk4::Widget,
    pub label: gtk4::Label,
}

impl LiveCard {
    fn new(spec: &Spec, events: &Rc<dyn Fn(MapEvent)>) -> Rc<Self> {
        let label = gtk4::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .wrap(true)
            .wrap_mode(gtk4::pango::WrapMode::WordChar)
            .css_classes(["caption"])
            .build();
        let widget: gtk4::Widget = if spec.openable {
            let button = gtk4::Button::builder().child(&label).build();
            let event = match &spec.key {
                Key::Agent(key) => MapEvent::OpenTrack(key.clone()),
                Key::Task(key) => MapEvent::OpenTask(key.clone()),
            };
            let events = events.clone();
            button.connect_clicked(move |_| events(event.clone()));
            button.upcast()
        } else {
            let plain = gtk4::Box::builder()
                .accessible_role(gtk4::AccessibleRole::Group)
                .focusable(true)
                .build();
            plain.append(&label);
            plain.upcast()
        };
        widget.add_css_class("agent-card");
        widget.add_css_class(match spec.key {
            Key::Agent(_) => "card-agent",
            Key::Task(_) => "card-task",
        });
        Rc::new(Self {
            key: spec.key.clone(),
            openable: spec.openable,
            widget,
            label,
        })
    }

    fn fill(&self, spec: &Spec) {
        if self.label.text() != spec.line {
            self.label.set_label(&spec.line);
        }
        set_glow(&self.widget, glow_class(&self.key), spec.glows());
        if spec.waiting {
            self.widget.add_css_class("waiting");
        } else {
            self.widget.remove_css_class("waiting");
        }
        self.widget.update_property(&[
            gtk4::accessible::Property::Label(&spec.name),
            gtk4::accessible::Property::Description(&spec.description),
        ]);
    }
}

pub(super) struct LiveCards {
    /// What the Map packs under its rows.
    pub root: gtk4::Box,
    pub cards: RefCell<Vec<Rc<LiveCard>>>,
    /// What runs in the background.
    tasks: RefCell<Vec<PanelTask>>,
    /// The sub-agents and workers the view knows to wait on the user.
    waiting: RefCell<HashSet<String>>,
    events: Rc<dyn Fn(MapEvent)>,
}

impl LiveCards {
    pub fn new(events: Rc<dyn Fn(MapEvent)>) -> Rc<Self> {
        let root = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            // Room for each card's glow.
            .spacing(10)
            .margin_start(12)
            .margin_end(12)
            .margin_top(12)
            .margin_bottom(12)
            .build();
        Rc::new(Self {
            root,
            cards: RefCell::default(),
            tasks: RefCell::default(),
            waiting: RefCell::default(),
            events,
        })
    }

    /// Keeps the background tasks for the next [`Self::update`]. True when they changed.
    pub fn set_tasks(&self, tasks: Vec<PanelTask>) -> bool {
        if *self.tasks.borrow() == tasks {
            return false;
        }
        self.tasks.replace(tasks);
        true
    }

    /// Keeps who waits on the user for the next [`Self::update`]. True when that changed.
    pub fn set_waiting(&self, waiting: HashSet<String>) -> bool {
        if *self.waiting.borrow() == waiting {
            return false;
        }
        self.waiting.replace(waiting);
        true
    }

    /// Draws the cards there are now. One already shown stays the widget it is, so it keeps the
    /// focus and its glow does not start over.
    pub fn update(&self, a: &Activity) {
        let specs = specs(a, &self.tasks.borrow(), &self.waiting.borrow());
        let old = self.cards.borrow().clone();
        let cards: Vec<Rc<LiveCard>> = specs
            .iter()
            .map(|spec| {
                old.iter()
                    .find(|c| c.key == spec.key && c.openable == spec.openable)
                    .cloned()
                    .unwrap_or_else(|| LiveCard::new(spec, &self.events))
            })
            .collect();
        for gone in old
            .iter()
            .filter(|o| !cards.iter().any(|c| Rc::ptr_eq(o, c)))
        {
            self.root.remove(&gone.widget);
        }
        let mut before: Option<gtk4::Widget> = None;
        for (card, spec) in cards.iter().zip(&specs) {
            card.fill(spec);
            if card.widget.parent().is_none() {
                self.root.append(&card.widget);
            }
            if card.widget.prev_sibling() != before {
                self.root.reorder_child_after(&card.widget, before.as_ref());
            }
            before = Some(card.widget.clone());
        }
        self.cards.replace(cards);
    }
}

#[cfg(test)]
mod tests {
    use super::super::activity_panel::TaskKey;
    use super::*;
    use agent_core::event::{BackgroundTask, BackgroundTaskKind, Envelope, Event, ItemKind};
    use serde_json::json;

    fn subagent(id: &str, name: &str) -> Envelope {
        Envelope::new(Event::ItemStarted {
            kind: ItemKind::Subagent,
            title: "Task".to_owned(),
            input: Some(json!({ "description": name })),
            parent: None,
        })
        .item(id)
    }

    fn task(id: &str) -> PanelTask {
        PanelTask {
            task: BackgroundTask {
                id: id.to_owned(),
                kind: BackgroundTaskKind::Shell,
                description: Some("serve".to_owned()),
                tool_use_id: None,
            },
            worker: None,
            owner: None,
            openable: true,
        }
    }

    #[test]
    fn a_card_for_each_branch_at_work_and_each_background_task() {
        let mut a = Activity::new();
        a.apply_root(&subagent("s1", "Survey"), None);
        a.apply_root(&subagent("s2", "Port"), None);
        let none = HashSet::new();
        let cards = specs(&a, &[task("t")], &none);
        assert_eq!(
            cards.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            [
                "S1 (Survey), working",
                "S2 (Port), working",
                "serve, running"
            ]
        );
        assert!(cards.iter().all(Spec::glows));
        assert_eq!(glow_class(&cards[0].key), "glow-agent");
        assert_eq!(glow_class(&cards[2].key), "glow-task");
        assert!(matches!(&cards[2].key, Key::Task(TaskKey { id, .. }) if id == "t"));

        // Waiting on the user: said in words, and no glow.
        let asks = HashSet::from(["s2".to_owned()]);
        let cards = specs(&a, &[], &asks);
        assert_eq!(cards[1].name, "S2 (Port), waiting on you");
        assert!(cards[1].waiting && !cards[1].glows());
        assert!(cards[0].glows());
    }

    /// A running branch's card glows in its kind's colour on the Map, with its state in its
    /// name; the rows above keep its history when it ends.
    #[test]
    #[ignore = "native GTK layout; run alone in an isolated display"]
    fn native_a_running_branch_glows_on_the_map() {
        use super::super::tests::StubBackend;
        use super::super::ChatView;
        use agent_core::adapter::Driver;
        use agent_core::event::ItemStatus;
        let ctx = crate::testutil::native_init();
        let view = ChatView::new(StubBackend::fixed(Driver::Claude));
        let window = gtk4::Window::new();
        window.set_default_size(900, 640);
        window.set_child(Some(&view));
        window.present();
        crate::testutil::settle(&ctx);
        let inner = view.inner().expect("built view");
        view.apply(&subagent("s1", "Survey"));
        view.apply(&Envelope::new(Event::BackgroundTasks {
            tasks: vec![task("t").task],
        }));
        inner.show_map(true);
        crate::testutil::settle(&ctx);

        let cards = inner.map.live.cards.borrow().clone();
        assert_eq!(cards.len(), 2);
        let (agent, shell) = (&cards[0].widget, &cards[1].widget);
        assert!(agent.is_mapped() && agent.is_focusable());
        assert!(agent.has_css_class("card-agent") && agent.has_css_class("glow-agent"));
        assert!(shell.has_css_class("card-task") && shell.has_css_class("glow-task"));
        assert_eq!(cards[0].label.text(), "S1 (Survey) now · Starting…");
        crate::testutil::capture_window(&window, "activity-map-live");

        view.apply(
            &Envelope::new(Event::ItemCompleted {
                status: ItemStatus::Failed,
                output: None,
                error: None,
            })
            .item("s1"),
        );
        crate::testutil::settle(&ctx);
        assert_eq!(
            inner.map.live.cards.borrow().len(),
            1,
            "the task still runs"
        );
        assert!(agent.parent().is_none(), "a stopped branch is no live card");
        assert!(
            inner
                .map
                .shown_rows()
                .contains(&"✕ S1 (Survey) failed".to_owned()),
            "history stays: {:?}",
            inner.map.shown_rows()
        );
        window.destroy();
    }
}
