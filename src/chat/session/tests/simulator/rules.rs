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

/// Whether the turn that `probe` began shows the agent's answer to it and then completed.
fn is_answered(seen: &[Envelope], probe: &str, driver: Driver) -> bool {
    let asks = |shown: &Envelope| matches!(&shown.event, Event::ContentSnapshot { text, .. } if text == probe);
    let Some(asked) = seen.iter().position(asks) else {
        return false;
    };
    let after = &seen[asked..];
    let end = after.iter().enumerate().find_map(|(at, shown)| {
        let Event::TurnCompleted { state, .. } = &shown.event else {
            return None;
        };
        Some((at, *state))
    });
    let Some((end, TurnState::Completed)) = end else {
        return false;
    };
    let thread = thread_of(after[..end].iter(), driver);
    let mut items = thread.order().iter().filter_map(|id| thread.get(id));
    items
        .any(|item| matches!(&item.body, Body::Assistant { text, .. } if *text == answer_to(probe)))
}

#[test]
fn an_answer_counts_only_in_the_completed_turn_of_its_message() {
    let text = |id: &str, kind: ItemKind, text: &str| {
        let (title, input, parent) = (String::new(), None, None);
        let started = Event::ItemStarted {
            kind,
            title,
            input,
            parent,
        };
        let text = text.to_owned();
        let stream = StreamKind::Assistant;
        [
            Envelope::new(started).item(id),
            Envelope::new(Event::ContentSnapshot { stream, text }).item(id),
        ]
    };
    let asked = text("1", ItemKind::UserMessage, "Hello");
    let answer = text("2", ItemKind::AssistantMessage, &answer_to("Hello"));
    let other = text("3", ItemKind::AssistantMessage, "Something else");
    let failed = [Envelope::turn_completed(TurnState::Failed, None)];
    let completed = [Envelope::turn_completed(TurnState::Completed, None)];
    let judged = |parts: &[&[Envelope]]| is_answered(&parts.concat(), "Hello", Driver::Claude);
    assert!(judged(&[&asked, &answer, &completed]));
    assert!(!judged(&[&asked, &answer]));
    assert!(!judged(&[&asked, &other, &completed]));
    assert!(!judged(&[&asked, &answer, &failed, &completed]));
    assert!(!judged(&[&asked, &failed, &answer, &completed]));
    assert!(!judged(&[&asked, &completed, &answer, &completed]));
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

    /// How the newest stored turn ended, and why.
    pub(in super::super) fn newest_turn_end(&self) -> Option<(TurnState, Option<String>)> {
        let mut stored = self.stored().into_iter().rev();
        stored.find_map(|(_, shown)| match shown.event {
            Event::TurnCompleted { state, error, .. } => Some((state, error)),
            _ => None,
        })
    }

    /// Ends an agent that did not answer Stop, and checks that the app says so before and after.
    pub(super) fn an_unanswered_stop_can_be_ended(&self) {
        if self.session.lifecycle().stop_asked.is_none() {
            give_up("Stop goes unanswered", "and the app does not say so");
        }
        self.session.end_unanswered();
        self.settle();
        let status = self.session.status();
        let ended = self.newest_turn_end();
        let said = matches!(&ended, Some((TurnState::Interrupted, Some(why))) if why.contains("had not answered Stop"));
        if status.alive || status.running_turn || !said {
            give_up(
                "ending an agent that did not answer Stop leaves its turn",
                format!(
                    "alive {}, in a turn {}, the last end {ended:?}",
                    status.alive, status.running_turn
                ),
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
        let mut probe = String::new();
        for _ in 0..MOST_TRIES {
            let before = (self.helped.get(), self.launches().len());
            probe = self.say("One more thing.");
            self.live_through();
            if is_answered(&self.seen.borrow(), &probe, self.session.driver()) {
                return;
            }
            if before == (self.helped.get(), self.launches().len()) {
                break;
            }
        }
        self.broke("a new message gets no answer", format!("{probe:?}"));
    }

    /// Checks that no card waits for the user once nothing is left to do.
    pub(super) fn no_card_is_open_at_rest(&self) {
        let open: Vec<String> = self.cards.borrow().open.keys().cloned().collect();
        if !open.is_empty() {
            self.broke("a card is open at rest", open.join(", "));
        }
    }

    /// How many times `text` was written to an agent.
    pub(in super::super) fn deliveries(&self, text: &str) -> usize {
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
