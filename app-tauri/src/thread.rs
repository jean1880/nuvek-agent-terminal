use std::collections::BTreeMap;

use agent_core::adapter::{AdapterError, Mode, OpenSession};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

use crate::contract::{ThreadEvent, Verdict};
use crate::process::{AgentProcess, Printed};
use crate::replay;
use crate::translate::{Step, Translator};

/// What the user asks of the thread.
#[derive(Debug)]
pub enum Ask {
    Prompt(String),
    Approve {
        request: String,
        verdict: Verdict,
    },
    Answer {
        request: String,
        answers: BTreeMap<String, String>,
    },
    Interrupt,
}

/// Where a thread's events come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Claude { program: String, folder: String },
    Recording { text: String },
}

/// Starts a thread on an operating system thread of its own; dropping the sender ends it.
pub fn open(
    source: Source,
    show: impl Fn(ThreadEvent) + Send + 'static,
) -> Result<UnboundedSender<Ask>, String> {
    let (ask, asked) = unbounded_channel();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("could not start the thread: {e}"))?;
    std::thread::Builder::new()
        .name("agent-thread".to_owned())
        .spawn(move || runtime.block_on(run(source, asked, show)))
        .map_err(|e| format!("could not start the thread: {e}"))?;
    Ok(ask)
}

/// Runs a thread to its end.
async fn run(source: Source, asked: UnboundedReceiver<Ask>, show: impl Fn(ThreadEvent)) {
    match source {
        Source::Claude { program, folder } => {
            show(ThreadEvent::Opened {
                folder: agent_core::redact::redact(&folder),
                replay: false,
            });
            if let Err(why) = live(program, folder, asked, &show).await {
                show(ThreadEvent::Problem {
                    text: agent_core::redact::redact(&why),
                });
                show(ThreadEvent::Ended { expected: false });
            }
        }
        Source::Recording { text } => {
            show(ThreadEvent::Opened {
                folder: String::new(),
                replay: true,
            });
            replay::play(&text, asked, replay::Pace::Recorded, &show).await;
        }
    }
}

/// Carries a live agent's events to the window and the user's answers back.
async fn live(
    program: String,
    folder: String,
    mut asked: UnboundedReceiver<Ask>,
    show: &impl Fn(ThreadEvent),
) -> Result<(), String> {
    let session = OpenSession {
        program,
        extra_args: Vec::new(),
        cwd: folder.clone(),
        model: None,
        effort: None,
        mode: Mode::Ask,
        resume: None,
        new_session_id: None,
        forced_permissive: false,
        delegation: None,
    };
    let mut translator = Translator::default();
    let mut agent = AgentProcess::start(&translator.argv(&session), &folder)?;
    agent.write(&translator.handshake()).await?;
    loop {
        let step = tokio::select! {
            printed = agent.next() => match printed {
                Some(Printed::Line(line)) => translator.line(&line),
                Some(Printed::ErrorLine(line)) => translator.error_line(&line),
                Some(Printed::TooLong) => {
                    show(ThreadEvent::Problem {
                        text: "A line from the agent was too long and was left out.".to_owned(),
                    });
                    continue;
                }
                None => {
                    let code = agent.wait().await;
                    end(translator.exited(code), show);
                    return Ok(());
                }
            },
            ask = asked.recv() => match ask {
                Some(ask) => match take(&mut translator, ask) {
                    Ok(step) => step,
                    Err(why) => {
                        show(ThreadEvent::Problem { text: why.to_string() });
                        continue;
                    }
                },
                None => {
                    agent.stop().await;
                    return Ok(());
                }
            },
        };
        step.events.into_iter().for_each(show);
        if let Err(why) = agent.write(&step.lines).await {
            show(ThreadEvent::Problem { text: why });
            let code = agent.stop().await;
            end(translator.exited(code), show);
            return Ok(());
        }
    }
}

/// Shows the last events of an agent, always with its end.
fn end(step: Step, show: &impl Fn(ThreadEvent)) {
    let told = step
        .events
        .iter()
        .any(|e| matches!(e, ThreadEvent::Ended { .. }));
    step.events.into_iter().for_each(show);
    if !told {
        show(ThreadEvent::Ended { expected: false });
    }
}

/// Gives the translator what the user asked.
pub fn take(translator: &mut Translator, ask: Ask) -> Result<Step, AdapterError> {
    match ask {
        Ask::Prompt(text) => translator.prompt(&text),
        Ask::Approve { request, verdict } => translator.approve(&request, verdict),
        Ask::Answer { request, answers } => translator.answer(&request, answers),
        Ask::Interrupt => translator.interrupt(),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc;
    use std::time::Duration;

    const FAKE: &str = r#"#!/bin/sh
read handshake
read prompt
echo '{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"t1","input":{"command":"ls"}}}'
read answer
case "$answer" in *'"behavior":"allow"'*) echo 'fatal: it was allowed' >&2 ;; esac
"#;

    #[test]
    fn a_live_agent_is_prompted_approved_and_ended() {
        let folder = tempfile::tempdir().expect("a folder");
        let program = folder.path().join("fake-claude");
        std::fs::write(&program, FAKE).expect("written");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).expect("mode");
        let (tell, told) = mpsc::channel();
        let ask = open(
            Source::Claude {
                program: program.to_string_lossy().into_owned(),
                folder: folder.path().to_string_lossy().into_owned(),
            },
            move |event| {
                let _ = tell.send(event);
            },
        )
        .expect("opened");
        ask.send(Ask::Prompt("go".to_owned())).expect("sent");
        let mut seen = Vec::new();
        loop {
            let event = told
                .recv_timeout(Duration::from_secs(20))
                .expect("an event");
            if let ThreadEvent::ApprovalAsked { request, .. } = &event {
                ask.send(Ask::Approve {
                    request: request.clone(),
                    verdict: Verdict::Allow,
                })
                .expect("sent");
            }
            let last = matches!(event, ThreadEvent::Ended { .. });
            seen.push(event);
            if last {
                break;
            }
        }
        assert!(seen.contains(&ThreadEvent::UserMessage { text: "go".into() }));
        assert!(seen.contains(&ThreadEvent::Problem {
            text: "fatal: it was allowed".into()
        }));
    }

    #[test]
    fn a_missing_agent_is_reported() {
        let (tell, told) = mpsc::channel();
        let _ask = open(
            Source::Claude {
                program: "/nonexistent/claude".to_owned(),
                folder: "/".to_owned(),
            },
            move |event| {
                let _ = tell.send(event);
            },
        )
        .expect("opened");
        let seen: Vec<_> = told.iter().collect();
        assert!(
            matches!(&seen[1], ThreadEvent::Problem { text } if text.contains("could not start"))
        );
        assert_eq!(seen.last(), Some(&ThreadEvent::Ended { expected: false }));
    }
}
