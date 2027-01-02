use std::time::Duration;

use serde_json::Value;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::contract::{ThreadEvent, Verdict};
use crate::thread::Ask;
use crate::translate::Translator;

/// How a recording's pauses and answers are played.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pace {
    Recorded,
    AtOnce,
}

/// One line of a recording.
struct Recorded {
    sent: bool,
    at: u64,
    frame: Value,
}

/// Reads a recording, leaving out lines that are not part of the protocol.
fn read(text: &str) -> Vec<Recorded> {
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|mut line| {
            let sent = match line["dir"].as_str()? {
                "in" => true,
                "out" => false,
                _ => return None,
            };
            Some(Recorded {
                sent,
                at: line["t_ms"].as_u64().unwrap_or(0),
                frame: line["frame"].take(),
            })
        })
        .collect()
}

/// Plays a recorded Claude session, waiting for the user wherever it was answered.
pub async fn play(
    text: &str,
    mut asked: UnboundedReceiver<Ask>,
    pace: Pace,
    show: &impl Fn(ThreadEvent),
) {
    let mut translator = Translator::default();
    let mut last = 0;
    for step in read(text) {
        if pace == Pace::Recorded && !step.sent {
            tokio::time::sleep(Duration::from_millis(step.at.saturating_sub(last))).await;
        }
        last = step.at;
        if asked.is_closed() && pace == Pace::Recorded {
            return;
        }
        if !step.sent {
            let line = step.frame.to_string();
            translator.line(&line).events.into_iter().for_each(show);
            continue;
        }
        let played = match step.frame["type"].as_str() {
            Some("control_request") => match step.frame["request"]["subtype"].as_str() {
                Some("initialize") => {
                    translator.handshake();
                    continue;
                }
                Some("interrupt") => translator.interrupt(),
                _ => continue,
            },
            Some("user") => match step.frame["message"]["content"].as_str() {
                Some(text) => translator.prompt(text),
                None => continue,
            },
            Some("control_response") => {
                let response = &step.frame["response"];
                let request = response["request_id"].as_str().unwrap_or_default();
                let allowed = response["response"]["behavior"] == "allow";
                if pace == Pace::Recorded && !answered(&mut asked, request, allowed, show).await {
                    return;
                }
                let verdict = if allowed {
                    Verdict::Allow
                } else {
                    Verdict::Deny
                };
                translator.approve(request, verdict)
            }
            _ => continue,
        };
        match played {
            Ok(step) => step.events.into_iter().for_each(show),
            Err(why) => tracing::warn!(%why, "a recorded step was not played"),
        }
    }
    show(ThreadEvent::Notice {
        text: "The recording has ended.".to_owned(),
    });
    show(ThreadEvent::Ended { expected: true });
}

/// Waits for the user's answer to `request`; false when the thread was closed instead.
async fn answered(
    asked: &mut UnboundedReceiver<Ask>,
    request: &str,
    allowed: bool,
    show: &impl Fn(ThreadEvent),
) -> bool {
    while let Some(ask) = asked.recv().await {
        let Ask::Approve {
            request: given,
            verdict,
        } = ask
        else {
            continue;
        };
        if given != request {
            continue;
        }
        if (verdict == Verdict::Allow) != allowed {
            let recorded = if allowed { "allowed" } else { "denied" };
            show(ThreadEvent::Notice {
                text: format!("In this recording the request was {recorded}, so it goes on so."),
            });
        }
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{Outcome, RequestResult, RowKind};
    use std::cell::RefCell;

    const APPROVED_EDIT: &str =
        include_str!("../../crates/agent-core/tests/fixtures/claude-turn-approval.ndjson");
    const INTERRUPTED: &str =
        include_str!("../../crates/agent-core/tests/fixtures/claude-interrupt.ndjson");

    /// Plays a recording without its pauses and returns what the window would be told.
    async fn played(text: &str) -> Vec<ThreadEvent> {
        let (_ask, asked) = tokio::sync::mpsc::unbounded_channel();
        let seen = RefCell::new(Vec::new());
        play(text, asked, Pace::AtOnce, &|e| seen.borrow_mut().push(e)).await;
        seen.into_inner()
    }

    /// The text each message row ends up with.
    fn messages(events: &[ThreadEvent]) -> Vec<String> {
        let mut rows: Vec<(String, String)> = Vec::new();
        for event in events {
            match event {
                ThreadEvent::ItemStarted {
                    id,
                    kind: RowKind::Message,
                    ..
                } => rows.push((id.clone(), String::new())),
                ThreadEvent::Text {
                    id, text, replace, ..
                } => {
                    if let Some((_, shown)) = rows.iter_mut().find(|(row, _)| row == id) {
                        if *replace {
                            shown.clear();
                        }
                        shown.push_str(text);
                    }
                }
                _ => {}
            }
        }
        rows.into_iter().map(|(_, text)| text).collect()
    }

    #[tokio::test]
    async fn a_recorded_turn_shows_its_prompt_approval_and_reply() {
        let events = played(APPROVED_EDIT).await;
        assert!(events.iter().any(|e| matches!(
            e, ThreadEvent::UserMessage { text } if text.starts_with("Add a subtract(a, b)"))));
        let asked = events
            .iter()
            .filter(|e| matches!(e, ThreadEvent::ApprovalAsked { .. }))
            .count();
        assert_eq!(asked, 1);
        assert!(events.iter().any(|e| matches!(
            e,
            ThreadEvent::RequestClosed {
                result: RequestResult::Allowed,
                ..
            }
        )));
        let replies = messages(&events);
        let reply = "Done. Added `subtract(a, b)` function to calc.py directly below `add`.";
        assert_eq!(
            replies.iter().filter(|r| r.contains(reply)).count(),
            1,
            "{replies:?}"
        );
        assert!(events.iter().any(|e| matches!(
            e,
            ThreadEvent::TurnEnded {
                outcome: Outcome::Completed,
                ..
            }
        )));
        assert_eq!(events.last(), Some(&ThreadEvent::Ended { expected: true }));
    }

    #[tokio::test]
    async fn a_recorded_interrupt_ends_its_turn_as_interrupted() {
        let events = played(INTERRUPTED).await;
        assert!(events.iter().any(|e| matches!(
            e,
            ThreadEvent::TurnEnded {
                outcome: Outcome::Interrupted,
                ..
            }
        )));
    }

    #[tokio::test(start_paused = true)]
    async fn a_recording_waits_for_the_users_answer() {
        let (ask, asked) = tokio::sync::mpsc::unbounded_channel();
        let seen = RefCell::new(Vec::new());
        let show = |event: ThreadEvent| {
            if let ThreadEvent::ApprovalAsked { request, .. } = &event {
                let request = request.clone();
                ask.send(Ask::Approve {
                    request,
                    verdict: Verdict::Deny,
                })
                .expect("sent");
            }
            seen.borrow_mut().push(event);
        };
        play(APPROVED_EDIT, asked, Pace::Recorded, &show).await;
        let seen = seen.borrow();
        assert!(seen.iter().any(|e| matches!(
            e, ThreadEvent::Notice { text } if text.contains("was allowed"))));
        assert_eq!(seen.last(), Some(&ThreadEvent::Ended { expected: true }));
    }
}
