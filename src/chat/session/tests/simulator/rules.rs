use super::*;
use crate::chat::view::model::{Body, Transcript};

const MOST_TRIES: usize = 4;

/// The thread as the view keeps it once `events` have reached it.
fn thread_of<'a>(events: impl Iterator<Item = &'a Envelope>, driver: Driver) -> Transcript {
    let mut thread = Transcript::new();
    for event in events {
        thread.apply(event, driver);
    }
    thread
}

/// What a thread shows, a row each.
fn rows(thread: &Transcript) -> Vec<String> {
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

/// Ends the run over a rule no later check can follow.
fn give_up(name: &str, seen: impl Into<String>) -> ! {
    std::panic::panic_any(Failure::new(name, seen))
}

impl Replay<'_> {
    /// Checks a run that is at rest against every rule.
    pub(super) fn check_the_rules(&self) {
        self.a_new_message_is_answered();
        self.each_message_is_kept_and_sent_once();
        self.the_saved_thread_is_the_shown_one();
    }

    /// Notes a broken rule and lets the run go on.
    pub(super) fn broke(&self, name: &str, seen: impl Into<String>) {
        self.broken.borrow_mut().push(Failure::new(name, seen));
    }

    /// Checks that each open card was asked for by a process that still runs.
    pub(super) fn no_card_waits_for_a_dead_process(&self) {
        let cards = self.cards.borrow();
        let orphan = cards.open.iter().find(|(_, agent)| !agent.alive.get());
        if let Some((request, _)) = orphan {
            give_up("a card is open for a dead process", request.as_str());
        }
    }

    /// Checks that no turn goes on with an agent whose stdin is known to be broken.
    pub(super) fn a_deaf_agent_is_noticed(&self) {
        let (launch, agent) = self.agent();
        let status = self.session.status();
        if status.alive && status.running_turn && agent.stdin.get() == Stdin::Broken {
            give_up(
                "a turn goes on with an agent that cannot hear",
                format!("start {launch}"),
            );
        }
    }

    /// Checks that a session which needs the user's help met a fault that explains it.
    pub(super) fn a_stuck_session_has_a_cause(&self) {
        let (launch, agent) = self.agent();
        let status = self.session.status();
        let fired = agent.fired.borrow();
        let caused = fired
            .iter()
            .any(|fault| fault.kind.stalls() || !status.alive && fault.kind.ends());
        if !caused {
            give_up(
                "stuck without a cause",
                format!(
                    "start {launch}, alive {}, in a turn {}, met only {fired:?}",
                    status.alive, status.running_turn
                ),
            );
        }
    }

    /// Checks that the agent answers what the user sends next, if only after it was started again.
    fn a_new_message_is_answered(&self) {
        for _ in 0..MOST_TRIES {
            let helped = self.helped.get();
            self.say("One more thing.");
            self.live_through();
            if self.the_newest_message_is_answered() {
                return;
            }
            if self.helped.get() == helped {
                break;
            }
        }
        let newest = self.sent.borrow().last().cloned();
        self.broke("a new message gets no answer", format!("{newest:?}"));
    }

    /// Whether the thread shows an answer to the last message sent, in a turn that completed.
    fn the_newest_message_is_answered(&self) -> bool {
        let seen = self.seen.borrow();
        let sent = self.sent.borrow();
        let Some(newest) = sent.last() else {
            return false;
        };
        let asked = seen.iter().rposition(
            |shown| matches!(&shown.event, Event::ContentSnapshot { text, .. } if text == newest),
        );
        let Some(asked) = asked else {
            return false;
        };
        let completed = seen[asked..].iter().any(|shown| {
            matches!(
                shown.event,
                Event::TurnCompleted {
                    state: TurnState::Completed,
                    ..
                }
            )
        });
        let thread = thread_of(seen.iter(), self.session.driver());
        let bodies = thread.order().iter().filter_map(|id| thread.get(id));
        let answered = bodies
            .map(|item| &item.body)
            .skip_while(|body| !matches!(body, Body::User { text, .. } if text == newest))
            .any(|body| matches!(body, Body::Assistant { text, .. } if !text.is_empty()));
        completed && answered
    }

    /// How many times `text` was written to an agent.
    fn deliveries(&self, text: &str) -> usize {
        let agents = self.launcher.agents.borrow();
        let messages = |agent: &Rc<AgentState>| {
            let messages = agent.messages.borrow();
            messages.iter().filter(|message| *message == text).count()
        };
        agents.iter().map(messages).sum()
    }

    /// Checks that each message of the user is in the thread once and went to an agent once.
    fn each_message_is_kept_and_sent_once(&self) {
        let stored = self.stored();
        let events = stored.iter().map(|(_, event)| event);
        let saved = thread_of(events, self.session.driver()).user_messages();
        for text in self.sent.borrow().iter() {
            let kept = saved.iter().filter(|message| *message == text).count();
            if kept != 1 {
                let seen = format!("{text:?} is saved {kept} times");
                self.broke("a message is not saved once", seen);
            }
            match self.deliveries(text) {
                0 => self.broke("no agent was sent a message", format!("{text:?}")),
                1 => {}
                times => self.broke(
                    "a message is sent twice",
                    format!("{text:?}, {times} times"),
                ),
            }
        }
    }

    /// Checks that a thread opened again shows what it showed before.
    fn the_saved_thread_is_the_shown_one(&self) {
        let driver = self.session.driver();
        let stored = self.stored();
        let saved = rows(&thread_of(stored.iter().map(|(_, event)| event), driver));
        let shown = rows(&thread_of(self.seen.borrow().iter(), driver));
        let most = saved.len().max(shown.len());
        if let Some(at) = (0..most).find(|at| saved.get(*at) != shown.get(*at)) {
            let (saved, shown) = (saved.get(at), shown.get(at));
            self.broke(
                "the saved thread is not the shown one",
                format!("row {at} is saved as {saved:?}, shown as {shown:?}"),
            );
        }
    }
}
