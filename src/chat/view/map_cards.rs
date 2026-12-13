//! The Map's live cards (`activity_map.rs`), under its rows: one for each branch at work and each
//! background task. A card glows in its kind's colour while it runs, with the activity panel's
//! classes and colour names (`at_glow_agent`, `at_glow_task`); its state is also said in words, in
//! its accessible name. A card waiting on the user does not glow and says so.
//!
//! As in the panel, a new card bubbles in, and one whose branch or task has finished shows how it
//! ended for a beat ([`BEAT`]) before bubbling out (at once with the desktop's animations off).
//! A card waiting on the user never leaves. The focus on a card that leaves moves to a neighbour.
//!
//! Only these cards leave: the rows above are the history, and nothing here takes from them.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use agent_core::activity::{Activity, EndKind, TrackId, TrackState, MAIN};
use agent_core::panel_layout::focus_after_removal;
use gtk4::glib;
use gtk4::prelude::*;

use super::activity_map::{state_text, track_name, MapEvent};
use super::activity_panel::{
    bubble_out_for, departure, glow_class, set_glow, Departure, Key, PanelTask, BEAT, BUBBLE_IN,
};
use super::background::kind_text;
use super::model::task_name;

/// How a finished card ended, for its outline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum End {
    Well,
    Badly,
    /// Stopped, closed, or not reported.
    Other,
}

impl End {
    /// The stylesheet's classes, as the activity panel outlines a finished card.
    const CLASSES: [(Self, &'static str); 3] = [
        (Self::Well, "ended-well"),
        (Self::Badly, "ended-badly"),
        (Self::Other, "ended"),
    ];
}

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
    /// At work.
    pub live: bool,
    pub waiting: bool,
    /// Finished and not asked about: it leaves after its beat.
    pub end: Option<End>,
}

impl Spec {
    /// Whether the card glows: at work, and not waiting on the user.
    pub fn glows(&self) -> bool {
        self.live && !self.waiting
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
    let doing = track.activity.as_deref();
    let live = track.state.is_live();
    let waited = if live && track.awaited {
        " · the thread waits for it"
    } else {
        ""
    };
    let doing = doing.unwrap_or(if live {
        "Starting…"
    } else {
        "No activity reported"
    });
    let end = match track.state {
        _ if waiting => None,
        TrackState::Running => None,
        TrackState::Joined(_) | TrackState::Uncollected => Some(End::Well),
        TrackState::Ended(EndKind::Failed) => Some(End::Badly),
        TrackState::Ended(EndKind::Stopped | EndKind::Closed) => Some(End::Other),
    };
    let (line, state) = if waiting {
        let state = "waiting on you".to_owned();
        (format!("{who} · {state} · {doing}"), state)
    } else if live {
        (format!("{who} now · {doing}{waited}"), "working".to_owned())
    } else {
        let state = state_text(track.state);
        (format!("{who} · {state}"), state)
    };
    Spec {
        key: Key::Agent(track.key.clone()),
        openable: true,
        line,
        name: format!("{who}, {state}"),
        description: format!("{doing}{waited}"),
        live,
        waiting,
        end,
    }
}

/// `live`: still listed. One that no longer is has finished; how is not reported.
fn task_spec(listed: &PanelTask, live: bool) -> Spec {
    let who = task_name(&listed.task);
    let kind = kind_text(listed.task.kind);
    let (line, state) = if live {
        (format!("{who} now · {kind}"), "running")
    } else {
        (format!("{who} · finished"), "finished")
    };
    Spec {
        key: Key::Task(listed.key()),
        openable: listed.openable,
        line,
        name: format!("{who}, {state}"),
        description: kind.to_owned(),
        live,
        waiting: false,
        end: (!live).then_some(End::Other),
    }
}

/// The cards there are now: the branches at work, in the order they started, then the background
/// tasks, then those of `gone` (tasks no longer listed). A finished branch or task has one only
/// while its card is `held`: what finished before it had a card never gets one.
pub(super) fn specs(
    a: &Activity,
    tasks: &[PanelTask],
    gone: &[PanelTask],
    waiting: &HashSet<String>,
    held: &HashSet<Key>,
) -> Vec<Spec> {
    let held_track = |t: TrackId| held.contains(&Key::Agent(a.tracks[t].key.clone()));
    (0..a.tracks.len())
        .filter(|&t| t != MAIN && (a.tracks[t].state.is_live() || held_track(t)))
        .map(|t| track_spec(a, t, waiting))
        .chain(tasks.iter().map(|t| task_spec(t, true)))
        .chain(
            gone.iter()
                .filter(|t| held.contains(&Key::Task(t.key())))
                .map(|t| task_spec(t, false)),
        )
        .collect()
}

/// One card: a button that opens what it stands for, or, when there is nothing to open, a plain
/// card that still takes the focus.
pub(super) struct LiveCard {
    pub key: Key,
    openable: bool,
    pub widget: gtk4::Widget,
    pub label: gtk4::Label,
    /// It was last drawn finished: it leaves after its beat.
    ended: Cell<bool>,
    /// It was last drawn waiting on the user.
    waiting: Cell<bool>,
    /// Counts its changes between finished and not, so a beat that was armed for one state finds
    /// out if the card has been in another since.
    epoch: Cell<u32>,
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
        // New: it bubbles in. The class goes again, so showing the Map later does not play it
        // over.
        widget.add_css_class("bubble-in");
        let weak = widget.downgrade();
        glib::timeout_add_local_once(BUBBLE_IN, move || {
            if let Some(widget) = weak.upgrade() {
                widget.remove_css_class("bubble-in");
            }
        });
        Rc::new(Self {
            key: spec.key.clone(),
            openable: spec.openable,
            widget,
            label,
            ended: Cell::new(false),
            waiting: Cell::new(false),
            epoch: Cell::new(0),
        })
    }

    /// Draws `spec`. True when the card just became finished, and its beat begins. One that no
    /// longer is takes back a bubble-out that had begun.
    fn fill(&self, spec: &Spec) -> bool {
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
        for (end, class) in End::CLASSES {
            if spec.end == Some(end) {
                self.widget.add_css_class(class);
            } else {
                self.widget.remove_css_class(class);
            }
        }
        self.waiting.set(spec.waiting);
        let ended = spec.end.is_some();
        if self.ended.replace(ended) == ended {
            return false;
        }
        self.epoch.set(self.epoch.get().wrapping_add(1));
        if !ended {
            self.widget.remove_css_class("bubble-out");
        }
        ended
    }

    /// Whether the card leaves now, its beat having been armed at `armed`.
    fn departure(&self, armed: u32) -> Departure {
        departure(
            armed,
            self.epoch.get(),
            self.ended.get(),
            self.waiting.get(),
        )
    }
}

pub(super) struct LiveCards {
    /// What the Map packs under its rows.
    pub root: gtk4::Box,
    pub cards: RefCell<Vec<Rc<LiveCard>>>,
    /// What runs in the background.
    tasks: RefCell<Vec<PanelTask>>,
    /// Background tasks that were listed and no longer are, until their cards have left.
    gone: RefCell<Vec<PanelTask>>,
    /// How long a finished card stays.
    pub beat: Cell<Duration>,
    /// Where the focus goes when the last card leaves with it.
    fallback: Box<dyn Fn()>,
    /// The sub-agents and workers the view knows to wait on the user.
    waiting: RefCell<HashSet<String>>,
    events: Rc<dyn Fn(MapEvent)>,
}

impl LiveCards {
    pub fn new(events: Rc<dyn Fn(MapEvent)>, fallback: Box<dyn Fn()>) -> Rc<Self> {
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
            gone: RefCell::default(),
            beat: Cell::new(BEAT),
            fallback,
            waiting: RefCell::default(),
            events,
        })
    }

    /// Keeps the background tasks for the next [`Self::update`]. True when they changed.
    pub fn set_tasks(&self, tasks: Vec<PanelTask>) -> bool {
        if *self.tasks.borrow() == tasks {
            return false;
        }
        let old = self.tasks.replace(tasks);
        let listed = self.tasks.borrow();
        let relisted = |t: &PanelTask| listed.iter().any(|n| n.key() == t.key());
        let mut gone = self.gone.borrow_mut();
        gone.retain(|t| !relisted(t));
        gone.extend(old.into_iter().filter(|t| !relisted(t)));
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
    pub fn update(self: &Rc<Self>, a: &Activity) {
        let old = self.cards.borrow().clone();
        let held: HashSet<Key> = old.iter().map(|c| c.key.clone()).collect();
        // One that went before it had a card never gets one.
        self.gone
            .borrow_mut()
            .retain(|t| held.contains(&Key::Task(t.key())));
        let specs = specs(
            a,
            &self.tasks.borrow(),
            &self.gone.borrow(),
            &self.waiting.borrow(),
            &held,
        );
        let cards: Vec<Rc<LiveCard>> = specs
            .iter()
            .map(|spec| {
                old.iter()
                    .find(|c| c.key == spec.key && c.openable == spec.openable)
                    .cloned()
                    .unwrap_or_else(|| LiveCard::new(spec, &self.events))
            })
            .collect();
        let focused = old.iter().position(|c| c.widget.has_focus());
        let stays: Vec<bool> = old
            .iter()
            .map(|o| cards.iter().any(|c| Rc::ptr_eq(o, c)))
            .collect();
        let mut beats = Vec::new();
        let mut before: Option<gtk4::Widget> = None;
        for (card, spec) in cards.iter().zip(&specs) {
            if card.fill(spec) {
                beats.push(card.clone());
            }
            if card.widget.parent().is_none() {
                self.root.append(&card.widget);
            }
            if card.widget.prev_sibling() != before {
                self.root.reorder_child_after(&card.widget, before.as_ref());
            }
            before = Some(card.widget.clone());
        }
        self.cards.replace(cards.clone());
        // Before anything is taken off, so the focus is never on a widget that is gone.
        if let Some(at) = focused.filter(|&at| !stays[at]) {
            match cards.iter().find(|c| c.key == old[at].key) {
                Some(card) => {
                    card.widget.grab_focus();
                }
                None => self.focus_neighbour(&old, at),
            }
        }
        for (card, stays) in old.iter().zip(stays) {
            if !stays {
                self.root.remove(&card.widget);
            }
        }
        for card in &beats {
            self.begin_beat(card);
        }
    }

    /// Moves the focus from card `at` of `cards`, which is leaving, to the one before it, else
    /// the one after, else wherever the Map says.
    fn focus_neighbour(&self, cards: &[Rc<LiveCard>], at: usize) {
        let gone: Vec<bool> = (0..cards.len()).map(|i| i == at).collect();
        match focus_after_removal(&gone, at) {
            Some(to) => {
                cards[to].widget.grab_focus();
            }
            None => (self.fallback)(),
        }
    }

    /// A finished card's beat: after it, the card leaves, unless by then it has changed state
    /// (it ran again), waits on the user, or the Map is gone.
    fn begin_beat(self: &Rc<Self>, card: &Rc<LiveCard>) {
        let armed = card.epoch.get();
        let (this, card) = (Rc::downgrade(self), Rc::downgrade(card));
        glib::timeout_add_local_once(self.beat.get(), move || {
            let (Some(this), Some(card)) = (this.upgrade(), card.upgrade()) else {
                return;
            };
            if card.departure(armed) == Departure::Stay {
                return;
            }
            let Some(bubble) = bubble_out_for(crate::brand::animations_enabled()) else {
                this.retire(&card);
                return;
            };
            card.widget.add_css_class("bubble-out");
            let (this, card) = (Rc::downgrade(&this), Rc::downgrade(&card));
            glib::timeout_add_local_once(bubble, move || {
                let (Some(this), Some(card)) = (this.upgrade(), card.upgrade()) else {
                    return;
                };
                if card.departure(armed) == Departure::Leave {
                    this.retire(&card);
                }
            });
        });
    }

    /// Takes a finished card off; the ones under it close up.
    fn retire(&self, card: &Rc<LiveCard>) {
        let cards = self.cards.borrow().clone();
        let Some(at) = cards.iter().position(|c| Rc::ptr_eq(c, card)) else {
            return;
        };
        if card.widget.has_focus() {
            self.focus_neighbour(&cards, at);
        }
        self.cards.borrow_mut().remove(at);
        self.root.remove(&card.widget);
        if let Key::Task(key) = &card.key {
            self.gone.borrow_mut().retain(|t| t.key() != *key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::activity_map::ActivityMap;
    use super::super::activity_panel::TaskKey;
    use super::*;
    use agent_core::event::{
        BackgroundTask, BackgroundTaskKind, Envelope, Event, ItemKind, ItemStatus,
    };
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

    fn done(id: &str, status: ItemStatus) -> Envelope {
        Envelope::new(Event::ItemCompleted {
            status,
            output: None,
            error: None,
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
        let held = HashSet::new();
        let cards = specs(&a, &[task("t")], &[], &none, &held);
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
        let cards = specs(&a, &[], &[], &asks, &held);
        assert_eq!(cards[1].name, "S2 (Port), waiting on you");
        assert!(cards[1].waiting && !cards[1].glows());
        assert!(cards[0].glows());
    }

    /// What finished has a card only while it had one, says how it ended, and is not counting
    /// down while it waits on the user.
    #[test]
    fn a_finished_card_says_how_it_ended_and_a_waiting_one_is_not_counted_down() {
        let mut a = Activity::new();
        for (id, name) in [("s1", "Survey"), ("s2", "Port"), ("s3", "Check")] {
            a.apply_root(&subagent(id, name), None);
        }
        for (id, status) in [
            ("s1", ItemStatus::Completed),
            ("s2", ItemStatus::Failed),
            ("s3", ItemStatus::Interrupted),
        ] {
            a.apply_root(&done(id, status), None);
        }
        let none = HashSet::new();
        let gone = [task("t")];
        assert!(
            specs(&a, &[], &gone, &none, &HashSet::new()).is_empty(),
            "replayed history gets no card"
        );
        let held: HashSet<Key> = ["s1", "s2", "s3"]
            .map(|id| Key::Agent(id.to_owned()))
            .into_iter()
            .chain([Key::Task(gone[0].key())])
            .collect();
        let cards = specs(&a, &[], &gone, &none, &held);
        assert_eq!(
            cards.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            [
                "S1 (Survey), Came back with its result",
                "S2 (Port), Failed",
                "S3 (Check), Stopped",
                "serve, finished"
            ]
        );
        assert_eq!(
            cards.iter().map(|c| c.end).collect::<Vec<_>>(),
            [
                Some(End::Well),
                Some(End::Badly),
                Some(End::Other),
                Some(End::Other)
            ]
        );
        assert!(cards.iter().all(|c| !c.glows()));

        let asks = HashSet::from(["s2".to_owned()]);
        let cards = specs(&a, &[], &[], &asks, &held);
        assert_eq!(cards[1].name, "S2 (Port), waiting on you");
        assert_eq!(cards[1].end, None);
    }

    /// A running branch's card glows in its kind's colour on the Map, with its state in its
    /// name; the rows above keep its history when it ends.
    #[test]
    #[ignore = "native GTK layout; run alone in an isolated display"]
    fn native_a_running_branch_glows_on_the_map() {
        use super::super::tests::StubBackend;
        use super::super::ChatView;
        use agent_core::adapter::Driver;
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
        // Looked at as soon as they are made: the class goes again after a moment.
        assert!(crate::testutil::pump_until(&ctx, 5, || {
            inner.map.live.cards.borrow().len() == 2
        }));
        assert!(
            inner.map.live.cards.borrow()[0]
                .widget
                .has_css_class("bubble-in"),
            "a new card bubbles in"
        );
        crate::testutil::settle(&ctx);

        let cards = inner.map.live.cards.borrow().clone();
        assert_eq!(cards.len(), 2);
        let (agent, shell) = (&cards[0].widget, &cards[1].widget);
        assert!(agent.is_mapped() && agent.is_focusable());
        assert!(agent.has_css_class("card-agent") && agent.has_css_class("glow-agent"));
        assert!(shell.has_css_class("card-task") && shell.has_css_class("glow-task"));
        assert_eq!(cards[0].label.text(), "S1 (Survey) now · Starting…");
        crate::testutil::capture_window(&window, "activity-map-live");

        inner.map.live.beat.set(Duration::from_millis(40));

        view.apply(&done("s1", ItemStatus::Failed));
        assert!(
            crate::testutil::pump_until(&ctx, 5, || agent.has_css_class("ended-badly")),
            "it shows how it ended"
        );
        assert!(!agent.has_css_class("glow-agent"), "no glow once it stops");
        assert!(
            crate::testutil::pump_until(&ctx, 5, || agent.parent().is_none()),
            "and leaves after its beat"
        );
        assert_eq!(
            inner.map.live.cards.borrow().len(),
            1,
            "the task still runs"
        );
        assert!(
            inner
                .map
                .shown_rows()
                .contains(&"✕ S1 (Survey) failed".to_owned()),
            "history stays: {:?}",
            inner.map.shown_rows()
        );

        // The task goes: its card says so, then leaves too.
        view.apply(&Envelope::new(Event::BackgroundTasks { tasks: Vec::new() }));
        assert!(
            crate::testutil::pump_until(&ctx, 5, || shell.has_css_class("ended")),
            "a task no longer listed shows that it finished"
        );
        assert!(crate::testutil::pump_until(&ctx, 5, || {
            inner.map.live.cards.borrow().is_empty()
        }));
        window.destroy();
    }

    /// The focus on a card that leaves moves to the one before it, else the one after, else to
    /// the rows; a card waiting on the user stays, and with animations off nothing bubbles.
    #[test]
    #[ignore = "native GTK; run alone in an isolated display"]
    fn native_a_leaving_map_card_hands_its_focus_on_and_a_waiting_one_stays() {
        let ctx = crate::testutil::native_init();
        let settings = gtk4::Settings::default().expect("settings");
        settings.set_gtk_enable_animations(false);
        let activity = Rc::new(std::cell::RefCell::new(Activity::new()));
        for (id, name) in [("s1", "Survey"), ("s2", "Port"), ("s3", "Check")] {
            activity.borrow_mut().apply_root(&subagent(id, name), None);
        }
        let map = ActivityMap::new(activity.clone(), Rc::new(|_| {}));
        map.live.beat.set(Duration::from_millis(40));
        let window = gtk4::Window::builder()
            .default_width(900)
            .default_height(600)
            .child(&map.root)
            .build();
        window.present();
        map.refresh();
        crate::testutil::settle(&ctx);
        let cards = map.live.cards.borrow().clone();
        let widget = |i: usize| cards[i].widget.clone();
        let finish = |id: &str| {
            activity
                .borrow_mut()
                .apply_root(&done(id, ItemStatus::Completed), None);
            map.refresh();
        };
        let left = |i: usize| {
            assert!(crate::testutil::pump_until(&ctx, 5, || widget(i)
                .parent()
                .is_none()));
            assert!(!widget(i).has_css_class("bubble-out"), "no bubble");
        };

        // s3 asks, then finishes: it stays through its beat.
        map.set_waiting(HashSet::from(["s3".to_owned()]));
        finish("s3");
        widget(1).grab_focus();
        finish("s2");
        left(1);
        assert!(widget(0).has_focus(), "to the card before it");
        finish("s1");
        left(0);
        assert!(widget(2).has_focus(), "else the one after it");
        assert!(widget(2).has_css_class("waiting"));

        // Answered: now it counts down, and the focus goes to the rows.
        map.set_waiting(HashSet::new());
        left(2);
        let focused = gtk4::prelude::RootExt::focus(&window).expect("focus");
        assert!(
            focused.is_ancestor(&map.root) && focused.parent().is_some(),
            "{focused:?}"
        );
        assert!(map.live.cards.borrow().is_empty());
        settings.set_gtk_enable_animations(true);
        window.destroy();
    }
}
