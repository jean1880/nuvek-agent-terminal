use super::*;
use crate::chat::view::model::{Body, Transcript};

const MOST_TRIES: usize = 4;

/// What a thread shows once `events` have reached it, a row each.
fn rows<'a>(events: impl Iterator<Item = &'a Envelope>, driver: Driver) -> Vec<String> {
    let mut thread = Transcript::new();
    for event in events {
        thread.apply(event, driver);
    }
    let mut rows = Vec::new();
    let mut next: Vec<&String> = thread.order().iter().rev().collect();
    while let Some(item) = next.pop().and_then(|id| thread.get(id)) {
        rows.push(row(item.body.clone()));
        next.extend(item.children.iter().rev());
    }
    rows
}

/// A row as text, with a tool's input read from its streamed text when it came only as that.
fn row(mut body: Body) -> String {
    if let Body::Tool(tool) = &mut body {
        let streamed = serde_json::from_str(&std::mem::take(&mut tool.input_text)).ok();
        let whole = tool.input.take().filter(|input| !input.is_null());
        tool.input = whole.or(streamed);
    }
    format!("{body:?}")
}

impl Replay<'_> {
    /// Checks a run that is at rest against every rule.
    pub(super) fn check_the_rules(&self) {
        self.the_thread_takes_a_new_message();
        self.each_message_is_kept_and_sent_once();
        self.the_saved_thread_is_the_shown_one();
    }

    /// Checks that each open card was asked for by a process that still runs.
    pub(super) fn no_card_waits_for_a_dead_process(&self) {
        let cards = self.cards.borrow();
        let orphan = cards.open.iter().find(|(_, agent)| !agent.alive.get());
        if let Some((request, _)) = orphan {
            panic!("a card is open for a dead process: {request}");
        }
    }

    /// Checks that no turn goes on with an agent whose stdin is known to be broken.
    pub(super) fn a_deaf_agent_is_noticed(&self) {
        let (_, agent) = self.agent();
        let status = self.session.status();
        assert!(
            !(status.alive && status.running_turn && agent.stdin.get() == Stdin::Broken),
            "the thread takes no new message: its turn goes on with an agent that cannot hear"
        );
    }

    /// Checks that an agent reads what the user sends next.
    fn the_thread_takes_a_new_message(&self) {
        for _ in 0..MOST_TRIES {
            let text = self.say("One more thing.");
            self.settle();
            while self.clock.end_next_wait(Duration::MAX) {
                self.settle();
            }
            if self.deliveries(&text).contains(&true) {
                return;
            }
            self.a_deaf_agent_is_noticed();
            let (_, agent) = self.agent();
            if self.session.status().alive {
                assert!(
                    agent.hung.get() || agent.stdin.get() == Stdin::Unread,
                    "the thread takes no new message: a sound agent never got {text:?}"
                );
                self.session.reload_session();
            }
        }
        panic!("the thread takes no new message: {MOST_TRIES} were sent and none was read");
    }

    /// Whether the agent could read `text`, for each time it was written to one.
    fn deliveries(&self, text: &str) -> Vec<bool> {
        let agents = self.launcher.agents.borrow();
        let of = |agent: &Rc<AgentState>| -> Vec<bool> {
            let messages = agent.messages.borrow();
            let same = messages.iter().filter(|message| message.text == text);
            same.map(|message| message.read).collect()
        };
        agents.iter().flat_map(of).collect()
    }

    /// Checks that each message of the user is in the thread once and went to an agent once.
    fn each_message_is_kept_and_sent_once(&self) {
        let driver = self.session.driver();
        let mut saved = Transcript::new();
        for (_, event) in self.stored() {
            saved.apply(&event, driver);
        }
        let saved = saved.user_messages();
        for text in self.sent.borrow().iter() {
            let kept = saved.iter().filter(|message| *message == text).count();
            assert_eq!(kept, 1, "a message is lost: {text:?} is saved {kept} times");
            let times = self.deliveries(text).len();
            assert!(times > 0, "a message is lost: no agent was sent {text:?}");
            assert!(
                times < 2,
                "a message is sent twice: {text:?}, {times} times"
            );
        }
    }

    /// Checks that a thread opened again shows what it showed before.
    fn the_saved_thread_is_the_shown_one(&self) {
        let driver = self.session.driver();
        let stored = self.stored();
        let saved = rows(stored.iter().map(|(_, event)| event), driver);
        let shown = rows(self.seen.borrow().iter(), driver);
        let most = saved.len().max(shown.len());
        if let Some(at) = (0..most).find(|at| saved.get(*at) != shown.get(*at)) {
            panic!(
                "the saved thread is not the shown one: row {at} is saved as {:?}, shown as {:?}",
                saved.get(at),
                shown.get(at)
            );
        }
    }
}
