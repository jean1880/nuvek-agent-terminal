use std::collections::{BTreeMap, HashSet};

use agent_core::adapter::{Action, Adapter, AdapterError, Command, OpenSession};
use agent_core::claude::ClaudeAdapter;
use agent_core::event::{Decision, Envelope, Event, ItemKind, ItemStatus, StreamKind, TurnState};
use agent_core::redact::stream::{Published, StreamKey, StreamSanitiser};
use agent_kit::store::scrub_envelope;
use serde_json::Value;

use crate::contract::{
    AskedOption, AskedQuestion, Outcome, RequestResult, RowKind, TextPart, ThreadEvent, Verdict,
};

/// What one step gives: events for the window and lines for the agent.
#[derive(Debug, Default, PartialEq)]
pub struct Step {
    pub events: Vec<ThreadEvent>,
    pub lines: Vec<String>,
}

/// Turns an agent's protocol into redacted window events, and the user's answers into protocol.
#[derive(Default)]
pub struct Translator {
    adapter: ClaudeAdapter,
    text: StreamSanitiser,
    streams: Vec<(StreamKey, TextPart)>,
    asked: HashSet<String>,
}

impl Translator {
    /// Returns the command line of a session.
    pub fn argv(&mut self, session: &OpenSession) -> Vec<String> {
        self.adapter.ask_every_command(true);
        self.adapter.bind_launch(session);
        self.adapter.argv(session)
    }

    /// Returns the lines the agent is sent first.
    pub fn handshake(&mut self) -> Vec<String> {
        self.adapter.handshake()
    }

    /// Takes one line the agent printed.
    pub fn line(&mut self, line: &str) -> Step {
        let events = self.adapter.feed(line);
        self.step(events, Vec::new())
    }

    /// Takes one line of the agent's error output.
    pub fn error_line(&mut self, line: &str) -> Step {
        let events = self.adapter.feed_stderr(line);
        self.step(events, Vec::new())
    }

    /// Takes the end of the agent's process.
    pub fn exited(&mut self, code: Option<i32>) -> Step {
        let events = self.adapter.on_exit(code);
        self.step(events, Vec::new())
    }

    /// Sends the user's message.
    pub fn prompt(&mut self, text: &str) -> Result<Step, AdapterError> {
        let actions = self.adapter.encode(Command::prompt(text))?;
        let mut step = self.step(Vec::new(), actions);
        let text = agent_core::redact::redact(text);
        step.events.insert(0, ThreadEvent::UserMessage { text });
        Ok(step)
    }

    /// Stops the running turn.
    pub fn interrupt(&mut self) -> Result<Step, AdapterError> {
        let actions = self.adapter.encode(Command::Interrupt)?;
        Ok(self.step(Vec::new(), actions))
    }

    /// Answers an approval the window was shown.
    pub fn approve(&mut self, request: &str, verdict: Verdict) -> Result<Step, AdapterError> {
        let (decision, result) = match verdict {
            Verdict::Allow => (Decision::Allow, RequestResult::Allowed),
            Verdict::Deny => (Decision::Deny, RequestResult::Denied),
        };
        let command = Command::Approve {
            request: request.to_owned(),
            decision,
            updated_input: None,
            message: None,
        };
        self.answer_with(request, command, result)
    }

    /// Answers a question the window was shown, by question text.
    pub fn answer(
        &mut self,
        request: &str,
        answers: BTreeMap<String, String>,
    ) -> Result<Step, AdapterError> {
        let command = Command::Answer {
            request: request.to_owned(),
            answers: answers
                .into_iter()
                .map(|(k, v)| (k, Value::String(v)))
                .collect(),
            annotations: None,
        };
        self.answer_with(request, command, RequestResult::Answered)
    }

    /// Sends an answer once, and only to a request that was shown and is still open.
    fn answer_with(
        &mut self,
        request: &str,
        command: Command,
        result: RequestResult,
    ) -> Result<Step, AdapterError> {
        if !self.asked.contains(request) {
            return Err(AdapterError::Invalid(
                "this request is no longer open".to_owned(),
            ));
        }
        let actions = self.adapter.encode(command)?;
        self.asked.remove(request);
        let mut step = self.step(Vec::new(), actions);
        step.events.insert(
            0,
            ThreadEvent::RequestClosed {
                request: request.to_owned(),
                result,
            },
        );
        Ok(step)
    }

    /// Gathers events, actions and whatever the adapter produced on its own.
    fn step(&mut self, envelopes: Vec<Envelope>, actions: Vec<Action>) -> Step {
        let outbox = self.adapter.drain_outbox();
        let mut step = Step::default();
        for envelope in envelopes.into_iter().chain(outbox.events) {
            self.publish(envelope, &mut step.events);
        }
        for action in actions.into_iter().chain(outbox.actions) {
            match action {
                Action::Write(lines) => step.lines.extend(lines),
                other => tracing::warn!(?other, "the agent asked for a step this app cannot do"),
            }
        }
        step
    }

    fn publish(&mut self, mut envelope: Envelope, out: &mut Vec<ThreadEvent>) {
        envelope.raw = None;
        let item = envelope.item.clone().unwrap_or_default();
        match &envelope.event {
            Event::ContentDelta { stream, text } => {
                let (key, part) = self.stream(&item, *stream);
                let shown = self.text.push(&key, text);
                say(&key, part, shown, out);
                return;
            }
            Event::ContentSnapshot { stream, text } => {
                let (key, part) = self.stream(&item, *stream);
                let shown = self.text.replace_snapshot(&key, text);
                say(&key, part, shown, out);
                return;
            }
            Event::ItemCompleted { .. } => self.finish(|key| key.item == item, out),
            Event::TurnCompleted { .. } | Event::SessionExited { .. } => self.finish(|_| true, out),
            _ => {}
        }
        match scrub_envelope(envelope) {
            Ok(safe) => out.extend(self.shown(safe)),
            Err(error) => {
                tracing::warn!(%error, "an event could not be redacted");
                out.push(ThreadEvent::Problem {
                    text: "An event was left out because it could not be checked for secrets."
                        .to_owned(),
                });
            }
        }
    }

    /// Returns a stream's key and part, remembering it as open.
    fn stream(&mut self, item: &str, stream: StreamKind) -> (StreamKey, TextPart) {
        let (name, part) = match stream {
            StreamKind::Assistant => ("assistant", TextPart::Body),
            StreamKind::Reasoning => ("reasoning", TextPart::Body),
            StreamKind::ToolInput => ("input", TextPart::Input),
            StreamKind::ToolOutput => ("output", TextPart::Output),
        };
        let key = StreamKey {
            item: item.to_owned(),
            stream: name.to_owned(),
            ..StreamKey::default()
        };
        if !self.streams.iter().any(|(open, _)| *open == key) {
            self.streams.push((key.clone(), part));
        }
        (key, part)
    }

    /// Ends the open streams that `ends` picks, showing the rest of their text.
    fn finish(&mut self, ends: impl Fn(&StreamKey) -> bool, out: &mut Vec<ThreadEvent>) {
        let (done, open) = std::mem::take(&mut self.streams)
            .into_iter()
            .partition(|(key, _)| ends(key));
        self.streams = open;
        for (key, part) in done {
            let shown = self.text.finish(&key);
            say(&key, part, shown, out);
        }
    }

    /// Returns what the window is shown of a redacted event.
    fn shown(&mut self, envelope: Envelope) -> Option<ThreadEvent> {
        let id = envelope.item.unwrap_or_default();
        let request = envelope.request.unwrap_or_default();
        Some(match envelope.event {
            Event::SessionStarted { model, .. } => ThreadEvent::Ready { model },
            Event::SessionExited { expected, .. } => ThreadEvent::Ended { expected },
            Event::TurnStarted { .. } => ThreadEvent::TurnStarted,
            Event::TurnCompleted { state, error, .. } => ThreadEvent::TurnEnded {
                outcome: match state {
                    TurnState::Completed => Outcome::Completed,
                    TurnState::Interrupted => Outcome::Interrupted,
                    TurnState::Failed => Outcome::Failed,
                },
                error,
            },
            Event::ItemStarted {
                kind: ItemKind::UserMessage,
                ..
            } => return None,
            Event::ItemStarted {
                kind, title, input, ..
            } => ThreadEvent::ItemStarted {
                id,
                kind: match kind {
                    ItemKind::AssistantMessage => RowKind::Message,
                    ItemKind::Reasoning => RowKind::Reasoning,
                    _ => RowKind::Tool,
                },
                title,
                input: input.as_ref().map(pretty),
            },
            Event::ItemCompleted {
                status,
                output,
                error,
            } => ThreadEvent::ItemEnded {
                id,
                outcome: match status {
                    ItemStatus::Completed => Outcome::Completed,
                    ItemStatus::Failed => Outcome::Failed,
                    ItemStatus::Declined => Outcome::Declined,
                    ItemStatus::Interrupted => Outcome::Interrupted,
                },
                output,
                error,
            },
            Event::ApprovalRequested {
                tool,
                title,
                input,
                reason,
                ..
            } => {
                self.asked.insert(request.clone());
                ThreadEvent::ApprovalAsked {
                    request,
                    tool,
                    title,
                    input: pretty(&input),
                    reason,
                }
            }
            Event::QuestionRequested { questions, .. } => {
                self.asked.insert(request.clone());
                ThreadEvent::QuestionAsked {
                    request,
                    questions: questions
                        .into_iter()
                        .map(|q| AskedQuestion {
                            header: q.header,
                            question: q.question,
                            options: q
                                .options
                                .into_iter()
                                .map(|o| AskedOption {
                                    label: o.label,
                                    description: o.description,
                                })
                                .collect(),
                            multi_select: q.multi_select,
                        })
                        .collect(),
                }
            }
            Event::ApprovalResolved { .. }
            | Event::ApprovalExpired
            | Event::QuestionResolved { .. } => {
                if !self.asked.remove(&request) {
                    return None;
                }
                ThreadEvent::RequestClosed {
                    request,
                    result: RequestResult::Withdrawn,
                }
            }
            Event::Notice { text } => ThreadEvent::Notice { text },
            Event::Error { message } => ThreadEvent::Problem { text: message },
            Event::RateLimited { resets_at, .. } => ThreadEvent::Problem {
                text: match resets_at {
                    Some(at) => format!("The usage limit is reached. It resets at {at}."),
                    None => "The usage limit is reached.".to_owned(),
                },
            },
            _ => return None,
        })
    }
}

/// Adds the text a stream made safe to show, if any.
fn say(key: &StreamKey, part: TextPart, shown: Published, out: &mut Vec<ThreadEvent>) {
    if shown.text.is_empty() && !shown.replace {
        return;
    }
    out.push(ThreadEvent::Text {
        id: agent_core::redact::redact(&key.item),
        part,
        text: shown.text,
        replace: shown.replace,
    });
}

/// Writes a tool's input for reading.
fn pretty(input: &Value) -> String {
    match input {
        Value::String(text) => text.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn printed(translator: &mut Translator, frame: Value) -> Vec<ThreadEvent> {
        translator.line(&frame.to_string()).events
    }

    fn approval(input: Value) -> Value {
        json!({"type": "control_request", "request_id": "r1", "request": {
            "subtype": "can_use_tool", "tool_name": "Bash", "tool_use_id": "t1", "input": input,
        }})
    }

    #[test]
    fn a_secret_in_an_approval_never_reaches_the_window() {
        let secret = concat!("ghp", "_abcdefghijklmnopqrstuvwxyz0123456789");
        let mut translator = Translator::default();
        let events = printed(
            &mut translator,
            approval(json!({"command": format!("curl -H 'Authorization: Bearer {secret}' x")})),
        );
        assert!(events
            .iter()
            .any(|e| matches!(e, ThreadEvent::ApprovalAsked { .. })));
        assert!(!serde_json::to_string(&events)
            .expect("json")
            .contains(secret));
    }

    #[test]
    fn a_secret_split_over_two_deltas_never_reaches_the_window() {
        let mut translator = Translator::default();
        let mut events = Vec::new();
        let parts = [
            concat!("the key is ghp", "_abcdefghijkl"),
            "mnopqrstuvwxyz0123456789 ok\n",
        ];
        for text in parts {
            let delta = Envelope::delta("m1", StreamKind::Assistant, text);
            events.extend(translator.step(vec![delta], Vec::new()).events);
        }
        let end = Envelope::item_completed("m1", ItemStatus::Completed, None, None);
        events.extend(translator.step(vec![end], Vec::new()).events);
        let shown = serde_json::to_string(&events).expect("json");
        assert!(shown.contains("the key is"), "{shown}");
        assert!(!shown.contains("abcdefghijkl"), "{shown}");
        assert!(!shown.contains("mnopqrstuvwxyz"), "{shown}");
    }

    #[test]
    fn an_approval_is_answered_once_and_only_when_it_was_asked() {
        let mut translator = Translator::default();
        assert!(translator.approve("r1", Verdict::Allow).is_err());
        printed(&mut translator, approval(json!({"command": "ls"})));
        let step = translator.approve("r1", Verdict::Deny).expect("answered");
        assert_eq!(step.lines.len(), 1);
        let line: Value = serde_json::from_str(&step.lines[0]).expect("json");
        assert_eq!(line["response"]["response"]["behavior"], "deny");
        assert!(translator.approve("r1", Verdict::Allow).is_err());
    }

    #[test]
    fn an_open_approval_is_withdrawn_when_the_agent_ends() {
        let mut translator = Translator::default();
        printed(&mut translator, approval(json!({"command": "ls"})));
        let events = translator.exited(Some(1)).events;
        assert!(events.contains(&ThreadEvent::RequestClosed {
            request: "r1".to_owned(),
            result: RequestResult::Withdrawn,
        }));
        assert!(translator.approve("r1", Verdict::Allow).is_err());
    }
}
