use super::*;
use crate::chat::view::model::{Activity, Body, PendingInterruption, Transcript};
use crate::testutil::{in_loop, open_session, pump_until};
use agent_core::claude::ClaudeAdapter;
use agent_core::codex::CodexAdapter;
use serde_json::{json, Value};
use std::path::Path;

struct Fixture {
    dir: tempfile::TempDir,
    store: Rc<Store>,
    thread: String,
    model: Rc<RefCell<Transcript>>,
    seen: Rc<RefCell<Vec<Envelope>>>,
    completion_target: Cell<usize>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("fixture directory");
        let store = Rc::new(Store::open(&dir.path().join("threads.sqlite")).expect("store"));
        let thread = store
            .create_thread(&dir.path().to_string_lossy(), Some("synthetic recovery"))
            .expect("thread");
        Self {
            dir,
            store,
            thread,
            model: Rc::default(),
            seen: Rc::default(),
            completion_target: Cell::new(0),
        }
    }

    fn open(&self) -> OpenSession {
        let resume = self
            .store
            .provider_threads(&self.thread)
            .expect("providers")
            .last()
            .and_then(|provider| provider.native_id.clone());
        scripted_codex(self.dir.path(), Mode::Ask, resume)
    }

    fn session(&self) -> Rc<ChatSession> {
        self.session_observing(Rc::new(|_| {}))
    }

    fn session_observing(&self, observe: EnvelopeSink) -> Rc<ChatSession> {
        let model = self.model.clone();
        let seen = self.seen.clone();
        ChatSession::with_env(
            Box::new(CodexAdapter::new()),
            self.open(),
            self.store.clone(),
            self.thread.clone(),
            Rc::new(move |env| {
                model.borrow_mut().apply(env, Driver::Codex);
                seen.borrow_mut().push(env.clone());
                observe(env);
            }),
            minimal_env(self.dir.path()),
        )
    }

    fn frames(&self) -> Vec<Value> {
        recorded_frames(self.dir.path())
    }

    fn incoming(&self) -> Vec<Value> {
        self.frames()
            .into_iter()
            .filter(|line| line["dir"] == "in")
            .map(|line| line["frame"].clone())
            .collect()
    }

    fn completions(&self) -> usize {
        self.seen
            .borrow()
            .iter()
            .filter(|e| matches!(e.event, Event::TurnCompleted { .. }))
            .count()
    }

    fn prompt(&self, session: &ChatSession, text: &str) {
        self.completion_target.set(self.completions() + 1);
        session.send_prompt(text);
    }

    fn pending(&self) -> Option<String> {
        self.model.borrow().pending_interruption().map(|p| match p {
            PendingInterruption::Approval { request, .. }
            | PendingInterruption::Question { request, .. }
            | PendingInterruption::Form { request, .. } => request,
        })
    }

    fn wait(&self, ctx: &glib::MainContext, description: &str, condition: impl FnMut() -> bool) {
        assert!(
            pump_until(ctx, 5, condition),
            "{description}; synthetic frames: {:?}; events: {:?}",
            self.frames(),
            self.seen.borrow()
        );
    }

    fn wait_pending(&self, ctx: &glib::MainContext) -> String {
        self.wait(ctx, "awaiting request", || self.pending().is_some());
        self.pending().expect("request")
    }

    fn wait_finished(&self, ctx: &glib::MainContext) {
        self.wait(ctx, "turn completion", || {
            self.completions() >= self.completion_target.get()
                && self.model.borrow().activity(false) == Activity::Finished
        });
    }

    fn approval_rows(&self) -> usize {
        let model = self.model.borrow();
        model
            .order()
            .iter()
            .filter(|id| {
                matches!(
                    model.get(id).map(|item| &item.body),
                    Some(Body::Approval(_))
                )
            })
            .count()
    }
}

/// Builds the scripted Codex app-server session in `dir`.
pub(super) fn scripted_codex(dir: &Path, mode: Mode, resume: Option<String>) -> OpenSession {
    let dir_text = dir.to_string_lossy().into_owned();
    OpenSession {
        model: Some("synthetic-model".into()),
        mode,
        resume,
        ..open_session(
            "/usr/bin/python3",
            vec![
                "-I".into(),
                format!(
                    "{}/tests/support/scripted_codex.py",
                    env!("CARGO_MANIFEST_DIR")
                ),
                dir_text.clone(),
            ],
            dir_text,
        )
    }
}

/// Every frame the scripted app-server in `dir` recorded, in order.
pub(super) fn recorded_frames(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(dir.join("frames.ndjson"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// A private environment for a fake process: no inherited variable reaches it.
pub(super) fn minimal_env(dir: &Path) -> LaunchEnv {
    LaunchEnv {
        unset: std::env::vars_os()
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect(),
        env: vec![
            ("HOME".into(), dir.to_string_lossy().into_owned()),
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("LC_ALL".into(), "C".into()),
        ],
    }
}

#[test]
fn scripted_reconnect_reused_typed_ids_are_answerable_and_history_is_inert() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let mut session = fixture.session();
        let mut requests = Vec::new();
        for round in 0..4 {
            if round == 3 {
                session.shutdown(false);
                let mut replay = Transcript::new();
                for (_, event) in fixture
                    .store
                    .events(&fixture.thread, None, 10_000)
                    .expect("history")
                {
                    replay.apply(&event, Driver::Codex);
                }
                replay.settle_stale();
                assert!(
                    replay.pending_interruption().is_none(),
                    "history cannot answer"
                );
                *fixture.model.borrow_mut() = replay;
                session = fixture.session();
            } else if round > 0 {
                session.reload_session();
            }
            fixture.prompt(&session, if round == 3 { "strings" } else { "approvals" });
            for wire_id in 0..4 {
                let request = fixture.wait_pending(ctx);
                assert!(
                    !requests.contains(&request),
                    "fresh native turn/item identity"
                );
                assert_eq!(
                    fixture.model.borrow().activity(true),
                    Activity::NeedsApproval
                );
                assert_eq!(
                    fixture.approval_rows(),
                    requests.len() + 1,
                    "duplicates add no card"
                );
                assert!(session.status().running_turn);
                if let Some(old) = requests.first() {
                    let replies_before = fixture
                        .incoming()
                        .iter()
                        .filter(|f| f.get("result").is_some())
                        .count();
                    session.respond_approval(old, Decision::Allow);
                    assert_eq!(fixture.pending().as_deref(), Some(request.as_str()));
                    assert_eq!(
                        fixture
                            .incoming()
                            .iter()
                            .filter(|f| f.get("result").is_some())
                            .count(),
                        replies_before
                    );
                }
                session.respond_approval(&request, Decision::Allow);
                let expected = if round == 3 {
                    json!(wire_id.to_string())
                } else {
                    json!(wire_id)
                };
                fixture.wait(ctx, "typed response reaches process", || {
                    fixture.incoming().iter().any(|f| {
                        f["id"] == expected
                            && f["result"] == json!({"decision": "accept"})
                            && fixture.frames().iter().any(|line| {
                                line["connection"] == round + 1
                                    && line["dir"] == "in"
                                    && line["frame"] == *f
                            })
                    })
                });
                requests.push(request);
            }
            fixture.wait_finished(ctx);
            assert_eq!(
                fixture.approval_rows(),
                requests.len(),
                "settled duplicate adds no card"
            );
            assert!(!session.status().running_turn);
        }
        assert_eq!(
            fixture
                .incoming()
                .iter()
                .filter(|f| f["method"] == "thread/resume")
                .count(),
            3
        );
        assert_eq!(
            fixture
                .store
                .provider_threads(&fixture.thread)
                .expect("providers")
                .len(),
            1
        );
        session.shutdown(false);
    });
}

#[test]
fn scripted_pending_cancel_question_and_retry_do_not_accept_stale_answers() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let session = fixture.session();
        fixture.prompt(&session, "pending");
        let old = fixture.wait_pending(ctx);
        session.interrupt();
        fixture.wait(ctx, "interrupt expires approval", || {
            fixture.pending().is_none() && !session.status().running_turn
        });
        assert!(fixture
            .seen
            .borrow()
            .iter()
            .any(|e| matches!(e.event, Event::ApprovalExpired)));
        fixture.prompt(&session, "question");
        let question = fixture.wait_pending(ctx);
        assert_eq!(fixture.model.borrow().activity(true), Activity::NeedsAnswer);
        session.respond_approval(&old, Decision::Allow);
        assert_eq!(fixture.pending().as_deref(), Some(question.as_str()));
        fixture.model.borrow_mut().mark_questions_sent(&question);
        session.answer_questions(&question, json!({"Continue?": "Yes"}), None);
        fixture.wait_finished(ctx);
        assert!(fixture
            .incoming()
            .iter()
            .any(|f| f["id"] == 0
                && f["result"] == json!({"answers": {"choice": {"answers": ["Yes"]}}})));
        fixture.prompt(&session, "pending");
        let current = fixture.wait_pending(ctx);
        assert_ne!(old, current);
        session.respond_approval(&current, Decision::Deny);
        fixture.wait_finished(ctx);
        assert!(fixture
            .incoming()
            .iter()
            .any(|f| f["result"] == json!({"decision": "decline"})));
        assert_eq!(
            fixture
                .store
                .transcript_messages(&fixture.thread)
                .expect("messages")
                .iter()
                .filter(|message| message.role == "user")
                .count(),
            3
        );
        session.shutdown(false);
    });
}

#[test]
fn scripted_execution_errors_and_disconnects_preserve_history_and_can_retry() {
    in_loop(|ctx| {
        for scenario in [
            "denied",
            "ssh-error",
            "disconnect-command",
            "disconnect-approval",
        ] {
            let fixture = Fixture::new();
            let session = fixture.session();
            fixture.prompt(&session, scenario);
            fixture.wait(ctx, scenario, || {
                fixture.model.borrow().activity(false) == Activity::Failed
            });
            assert!(!session.status().running_turn);
            assert!(fixture.pending().is_none(), "dead approval must expire");
            let model = fixture.model.borrow();
            assert!(
                model.order().iter().any(|id| matches!(
                    model.get(id).map(|i| &i.body),
                    Some(Body::TurnError { .. })
                )),
                "visible error for {scenario}"
            );
            drop(model);
            if scenario.starts_with("disconnect") {
                fixture.wait(ctx, "process exit", || !session.status().alive);
            }
            fixture.prompt(&session, "success");
            fixture.wait_finished(ctx);
            assert!(session.status().alive);
            assert_eq!(
                fixture
                    .store
                    .transcript_messages(&fixture.thread)
                    .expect("messages")
                    .iter()
                    .filter(|message| message.role == "user")
                    .count(),
                2
            );
            session.shutdown(false);
        }
    });
}

#[test]
fn scripted_reload_rejects_previous_process_frames_and_adopts_deferred_mode_next_turn() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let session = fixture.session();
        fixture.prompt(&session, "pending");
        let old = fixture.wait_pending(ctx);
        session.set_mode(Mode::AcceptEdits);
        assert_eq!(
            session.status().mode,
            Mode::Ask,
            "active policy remains effective"
        );
        assert!(fixture.seen.borrow().iter().any(|e| matches!(
            e.event,
            Event::ModeChangeDeferred {
                requested: Mode::AcceptEdits,
                effective: Mode::Ask
            }
        )));
        session.respond_approval(&old, Decision::Deny);
        fixture.wait_finished(ctx);
        let old_generation = session.inner.generation.get();
        session.reload_session();
        let before = fixture.seen.borrow().len();
        session.inner.on_line(old_generation, r#"{"method":"turn/started","params":{"threadId":"fixture-thread","turn":{"id":"stale"}}}"#, false);
        session
            .inner
            .on_line(old_generation, "late stderr must not enter history", true);
        session.inner.on_exit(old_generation, Some(99));
        assert_eq!(fixture.seen.borrow().len(), before);
        assert!(session.status().alive);
        fixture.prompt(&session, "success");
        fixture.wait_finished(ctx);
        let starts: Vec<Value> = fixture
            .incoming()
            .into_iter()
            .filter(|f| f["method"] == "turn/start")
            .collect();
        assert_eq!(starts[0]["params"]["approvalPolicy"], "untrusted");
        assert_eq!(starts[0]["params"]["sandboxPolicy"]["type"], "readOnly");
        assert_eq!(starts[1]["params"]["approvalPolicy"], "untrusted");
        assert_eq!(
            starts[1]["params"]["sandboxPolicy"]["type"],
            "workspaceWrite"
        );
        assert_eq!(session.status().mode, Mode::AcceptEdits);
        session.shutdown(false);
    });
}

#[test]
fn scripted_busy_model_switch_resumes_with_the_selected_model_and_continues_once() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let session = fixture.session();
        fixture.prompt(&session, "pending");
        let old_request = fixture.wait_pending(ctx);
        let old_generation = session.inner.generation.get();
        std::fs::write(fixture.dir.path().join("startup-model"), "synthetic-model")
            .expect("reported startup model");
        session.switch(
            Driver::Codex,
            Some("synthetic-new-model".into()),
            Some("high".into()),
        );
        fixture.wait(ctx, "continued replacement turn", || {
            fixture.model.borrow().activity(false) == Activity::Finished
                && session.status().model.as_deref() == Some("synthetic-new-model")
        });
        assert!(session.inner.generation.get() > old_generation);
        assert!(session.status().pending_model.is_none());
        assert_eq!(session.status().effort.as_deref(), Some("high"));
        assert!(fixture.pending().is_none(), "old approval expired");
        let before = fixture.seen.borrow().len();
        session.inner.on_line(
            old_generation,
            r#"{"method":"turn/started","params":{"turn":{"model":"synthetic-model"}}}"#,
            false,
        );
        assert_eq!(
            fixture.seen.borrow().len(),
            before,
            "old process cannot replace the selected model"
        );
        session.respond_approval(&old_request, Decision::Allow);
        let incoming = fixture.incoming();
        let resumes: Vec<_> = incoming
            .iter()
            .filter(|f| f["method"] == "thread/resume")
            .collect();
        assert_eq!(resumes.len(), 1);
        assert_eq!(resumes[0]["params"]["threadId"], "fixture-thread");
        assert_eq!(resumes[0]["params"]["model"], "synthetic-new-model");
        let turns: Vec<_> = incoming
            .iter()
            .filter(|f| f["method"] == "turn/start")
            .collect();
        assert_eq!(
            turns.len(),
            2,
            "original turn plus exactly one continuation"
        );
        assert_eq!(turns[1]["params"]["model"], "synthetic-new-model");
        assert_eq!(turns[1]["params"]["effort"], "high");
        let continued = turns[1]["params"]["input"][0]["text"]
            .as_str()
            .expect("continuation");
        assert!(continued.contains("Continue the unfinished task"));
        assert!(
            continued.contains("pending"),
            "unfinished original request is carried"
        );
        assert!(fixture.seen.borrow().iter().any(|e| matches!(
            e.event,
            Event::TurnCompleted {
                state: TurnState::Interrupted,
                ..
            }
        )));
        session.shutdown(false);
    });
}

#[test]
fn scripted_spawn_failure_reports_an_error_and_retry_keeps_the_user_history() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let mut open = fixture.open();
        open.program = fixture
            .dir
            .path()
            .join("missing-provider")
            .to_string_lossy()
            .into_owned();
        let seen = fixture.seen.clone();
        let model = fixture.model.clone();
        let session = ChatSession::with_env(
            Box::new(CodexAdapter::new()),
            open,
            fixture.store.clone(),
            fixture.thread.clone(),
            Rc::new(move |event| {
                model.borrow_mut().apply(event, Driver::Codex);
                seen.borrow_mut().push(event.clone());
            }),
            minimal_env(fixture.dir.path()),
        );
        assert!(!session.status().alive);
        assert!(fixture
            .seen
            .borrow()
            .iter()
            .any(|e| matches!(e.event, Event::Error { .. })));
        fixture.prompt(&session, "success");
        assert!(!session.status().alive);
        *session.inner.open.borrow_mut() = fixture.open();
        session.reload_session();
        fixture.wait_finished(ctx);
        assert!(session.status().alive);
        assert_eq!(
            fixture
                .store
                .transcript_messages(&fixture.thread)
                .expect("history")[0]
                .text,
            "success"
        );
        session.shutdown(false);
    });
}

#[test]
fn scripted_codex_claude_codex_switch_routes_replies_and_recovers_a_failed_switch() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let session = fixture.session();
        fixture.prompt(&session, "pending");
        let old = fixture.wait_pending(ctx);
        let old_generation = session.inner.generation.get();
        let fail_claude = Rc::new(Cell::new(true));
        let fail = fail_claude.clone();
        let open = fixture.open();
        let env = minimal_env(fixture.dir.path());
        session.set_adapter_factory(Rc::new(move |driver, _| {
            let mut args = open.extra_args.clone();
            if driver == Driver::Claude {
                args.push("--claude".into());
            }
            Ok(AgentLaunch {
                server: None,
                free: false,
                profile: None,
                adapter: if driver == Driver::Claude {
                    Box::new(ClaudeAdapter::new())
                } else {
                    Box::new(CodexAdapter::new())
                },
                program: if driver == Driver::Claude && fail.get() {
                    "/no/synthetic-provider".into()
                } else {
                    open.program.clone()
                },
                extra_args: args,
                default_model: Some(
                    if driver == Driver::Claude {
                        "synthetic-claude"
                    } else {
                        "synthetic-model"
                    }
                    .into(),
                ),
                default_effort: None,
                env: env.clone(),
            })
        }));
        session.switch(Driver::Claude, None, None);
        fixture.wait(ctx, "failed switch rolls back", || {
            session.status().driver == Driver::Codex
                && session.status().alive
                && fixture
                    .frames()
                    .iter()
                    .any(|f| f["connection"] == 2 && f["frame"]["method"] == "thread/resume")
        });
        assert!(fixture
            .seen
            .borrow()
            .iter()
            .any(|e| matches!(&e.event, Event::Error { message } if message.contains("Back on"))));
        fail_claude.set(false);
        session.switch(Driver::Claude, None, None);
        fixture.wait(ctx, "alternate provider starts", || fixture.seen.borrow().iter().any(|e| matches!(&e.event, Event::SessionStarted { native_id, .. } if native_id == "fixture-claude")));
        assert_eq!(session.status().driver, Driver::Claude);
        fixture.prompt(&session, "continue in Claude");
        fixture.wait_finished(ctx);
        assert!(fixture.frames().iter().any(|f| f["connection"] == 3
            && f["dir"] == "in"
            && f["frame"]["type"] == "user"
            && f["frame"]["message"]["content"]
                .as_str()
                .is_some_and(|s| s.contains("continue in Claude"))));
        session.switch(Driver::Codex, None, None);
        fixture.prompt(&session, "pending");
        let current = fixture.wait_pending(ctx);
        let before = fixture.seen.borrow().len();
        session.inner.on_line(old_generation, r#"{"method":"turn/completed","params":{"threadId":"fixture-thread","turn":{"id":"old","status":"failed"}}}"#, false);
        session.inner.on_exit(old_generation, Some(17));
        assert_eq!(fixture.seen.borrow().len(), before);
        session.respond_approval(&old, Decision::Allow);
        assert_eq!(fixture.pending().as_deref(), Some(current.as_str()));
        session.respond_approval(&current, Decision::Allow);
        fixture.wait_finished(ctx);
        assert_eq!(session.status().driver, Driver::Codex);
        assert_eq!(session.status().mode, Mode::Ask);
        assert!(fixture.frames().iter().any(|f| f["connection"] == 4
            && f["dir"] == "in"
            && f["frame"]["result"] == json!({"decision": "accept"})));
        session.shutdown(false);
    });
}

/// Checks that a failed busy switch to another profile sends nothing into the old turn.
#[test]
fn a_failed_busy_switch_to_another_profile_sends_nothing_into_the_old_turn() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let session = fixture.session();
        fixture.prompt(&session, "pending");
        let pending = fixture.wait_pending(ctx);
        session.set_adapter_factory(Rc::new(|_, _| Err("The other profile is off.".into())));
        session.switch_to(
            Driver::Codex,
            SwitchTarget {
                profile: "other".into(),
                label: "Other".into(),
            },
            None,
            None,
        );
        fixture.wait(ctx, "the switch is refused", || {
            fixture
                .seen
                .borrow()
                .iter()
                .any(|e| matches!(&e.event, Event::Error { message } if message.contains("is off")))
        });
        let until = std::time::Instant::now() + Duration::from_millis(200);
        pump_until(ctx, 1, || std::time::Instant::now() > until);
        assert_eq!(session.status().driver, Driver::Codex);
        assert!(session.status().alive);
        assert!(session.inner.switch_continuation.borrow().is_none());
        let continued = fixture
            .incoming()
            .iter()
            .any(|f| f.to_string().contains("Continue the unfinished task"));
        assert!(!continued, "no continuation went to the old process");
        session.respond_approval(&pending, Decision::Allow);
        fixture.wait_finished(ctx);
        session.shutdown(false);
    });
}

/// Checks that resuming with no rollout continues in a new Codex thread.
#[test]
fn scripted_resume_with_no_rollout_continues_in_a_new_codex_thread() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let pt = fixture
            .store
            .add_provider_thread(&fixture.thread, "codex", "synthetic-model")
            .expect("provider thread");
        fixture
            .store
            .set_active_provider_thread(&fixture.thread, &pt)
            .expect("active");
        fixture
            .store
            .set_native_id(&pt, "stale-thread")
            .expect("stale id");
        fixture
            .store
            .append_user_message(&fixture.thread, Some(&pt), "remember the blue door")
            .expect("history");
        let native = || {
            fixture
                .store
                .provider_threads(&fixture.thread)
                .expect("providers")
                .into_iter()
                .find(|p| p.id == pt)
                .and_then(|p| p.native_id)
        };

        let session = fixture.session();
        fixture.wait(ctx, "the new Codex thread", || {
            session.inner.state.borrow().native_id.as_deref() == Some("fixture-thread")
        });
        assert!(fixture.seen.borrow().iter().any(|e| matches!(&e.event,
            Event::Notice { text } if text.contains("new Codex session"))));
        assert!(!fixture
            .seen
            .borrow()
            .iter()
            .any(|e| matches!(e.event, Event::Error { .. })));
        assert_eq!(
            native().as_deref(),
            Some("stale-thread"),
            "provisional until a turn completes"
        );

        fixture.prompt(&session, "success");
        fixture.wait_finished(ctx);
        let incoming = fixture.incoming();
        let methods: Vec<&str> = incoming
            .iter()
            .filter_map(|f| f["method"].as_str())
            .filter(|m| m.starts_with("thread/") || *m == "turn/start")
            .collect();
        assert_eq!(methods, ["thread/resume", "thread/start", "turn/start"]);
        let turn = incoming
            .iter()
            .find(|f| f["method"] == "turn/start")
            .expect("turn");
        assert_eq!(turn["params"]["threadId"], "fixture-thread");
        let text = turn["params"]["input"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(text.starts_with("Context handoff (HANDOFF-"), "{text}");
        assert!(text.contains("remember the blue door"), "{text}");
        assert!(text.ends_with("\nsuccess"), "{text}");
        assert_eq!(native().as_deref(), Some("fixture-thread"));
        session.shutdown(false);
    });
}

/// Checks that an accepted answer moves a question card to answered.
#[test]
fn scripted_an_accepted_answer_moves_the_question_card_to_answered() {
    use crate::chat::view::model::QuestionState;
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let session = fixture.session();
        let state = |request: &str| {
            let model = fixture.model.borrow();
            model
                .order()
                .iter()
                .find_map(|id| match model.get(id).map(|i| &i.body) {
                    Some(Body::Question(q)) if q.request == request => Some(q.state),
                    _ => None,
                })
        };
        fixture.prompt(&session, "question");
        let question = fixture.wait_pending(ctx);
        fixture.model.borrow_mut().mark_questions_sent(&question);
        assert_eq!(state(&question), Some(QuestionState::Sent));
        session.answer_questions("no-such-question", json!({"Continue?": "Yes"}), None);
        assert_eq!(state(&question), Some(QuestionState::Sent));
        session.answer_questions(&question, json!({"Continue?": "Yes"}), None);
        assert_eq!(state(&question), Some(QuestionState::Answered));
        assert!(fixture
            .seen
            .borrow()
            .iter()
            .any(|e| e.request.as_deref() == Some(question.as_str())
                && e.event == Event::QuestionResolved { answered: true }));
        fixture.wait_finished(ctx);
        assert_eq!(state(&question), Some(QuestionState::Answered));
        session.shutdown(false);
    });
}

/// Checks that a mid-turn message steers the running Codex turn.
#[test]
fn scripted_a_message_mid_turn_steers_the_running_codex_turn() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let session = fixture.session();
        fixture.prompt(&session, "approval");
        let request = fixture.wait_pending(ctx);
        let user_rows = |fixture: &Fixture| -> Vec<(String, bool)> {
            let model = fixture.model.borrow();
            model
                .order()
                .iter()
                .filter_map(|id| match model.get(id).map(|i| &i.body) {
                    Some(Body::User { text, queued, .. }) => Some((text.clone(), *queued)),
                    _ => None,
                })
                .collect()
        };

        session.steer_prompt("also check the tests");
        fixture.wait(ctx, "the steer reaches the running turn", || {
            fixture.dir.path().join("steered").exists()
        });
        let steers: Vec<Value> = fixture
            .incoming()
            .into_iter()
            .filter(|f| f["method"] == "turn/steer")
            .collect();
        assert_eq!(steers.len(), 1, "{steers:?}");
        assert_eq!(
            steers[0]["params"]["input"][0]["text"],
            "also check the tests"
        );
        let starts = fixture
            .incoming()
            .iter()
            .filter(|f| f["method"] == "turn/start")
            .count();
        assert_eq!(starts, 1, "no second turn");
        assert_eq!(
            user_rows(&fixture).last(),
            Some(&("also check the tests".to_owned(), false)),
            "shown as sent, not queued"
        );

        session.steer_prompt("/review");
        assert_eq!(
            user_rows(&fixture).last(),
            Some(&("/review".to_owned(), true)),
            "queued"
        );
        assert_eq!(
            fixture
                .incoming()
                .iter()
                .filter(|f| f["method"] == "turn/steer")
                .count(),
            1,
            "a slash command is never steered"
        );

        session.respond_approval(&request, Decision::Allow);
        fixture.wait_finished(ctx);
        session.shutdown(false);
    });
}

/// Checks that a turn with an item confirms the new Codex thread.
#[test]
fn scripted_a_turn_with_an_item_confirms_the_new_codex_thread() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let pt = fixture
            .store
            .add_provider_thread(&fixture.thread, "codex", "synthetic-model")
            .expect("provider thread");
        fixture
            .store
            .set_active_provider_thread(&fixture.thread, &pt)
            .expect("active");
        fixture
            .store
            .set_native_id(&pt, "stale-thread")
            .expect("stale id");
        let native = || {
            fixture
                .store
                .provider_threads(&fixture.thread)
                .expect("providers")
                .into_iter()
                .find(|p| p.id == pt)
                .and_then(|p| p.native_id)
        };
        let session = fixture.session();
        fixture.wait(ctx, "the new Codex thread", || {
            session.inner.state.borrow().native_id.as_deref() == Some("fixture-thread")
        });
        assert_eq!(native().as_deref(), Some("stale-thread"));
        session.send_prompt("disconnect-command");
        fixture.wait(ctx, "the process dies mid-command", || {
            !session.status().alive
        });
        assert!(!fixture.seen.borrow().iter().any(|e| matches!(
            e.event,
            Event::TurnCompleted {
                state: TurnState::Completed,
                ..
            }
        )));
        assert_eq!(native().as_deref(), Some("fixture-thread"));
        session.shutdown(false);
    });
}

/// The latest Codex permission card the view received: request, options and input.
fn permission_card(seen: &RefCell<Vec<Envelope>>) -> Option<(String, Vec<Decision>, Value)> {
    seen.borrow().iter().rev().find_map(|e| match &e.event {
        Event::ApprovalRequested {
            tool,
            options,
            input,
            ..
        } if tool == agent_core::codex::PERMISSIONS_TOOL => {
            Some((e.request.clone()?, options.clone(), input.clone()))
        }
        _ => None,
    })
}

fn notices(seen: &RefCell<Vec<Envelope>>, needle: &str) -> usize {
    seen.borrow()
        .iter()
        .filter(|e| matches!(&e.event, Event::Notice { text } if text.contains(needle)))
        .count()
}

impl Fixture {
    fn results(&self) -> Vec<Value> {
        self.incoming()
            .into_iter()
            .filter_map(|f| f.get("result").cloned())
            .collect()
    }

    fn wait_card(&self, ctx: &glib::MainContext) -> (String, Vec<Decision>, Value) {
        self.wait(ctx, "permission card", || {
            permission_card(&self.seen).is_some()
        });
        permission_card(&self.seen).expect("card")
    }

    fn no_rules(&self, session: &ChatSession) {
        assert!(session.inner.session_rules.borrow().rules.is_empty());
        assert!(session.inner.pending_rules.borrow().is_empty());
    }
}

#[test]
fn scripted_a_sensitive_permission_request_never_offers_or_sends_a_session_grant() {
    in_loop(|ctx| {
        for (permissions, says) in [
            (
                json!({"fileSystem": {"entries": [{"access": "write",
                    "path": {"type": "special", "value": {"kind": "root"}}}]}}),
                "the whole filesystem",
            ),
            (json!({"fileSystem": {"write": [".git/hooks"]}}), ".git"),
        ] {
            let fixture = Fixture::new();
            let session = fixture.session();
            fixture.prompt(&session, &format!("permissions:{permissions}"));
            let (request, options, input) = fixture.wait_card(ctx);
            assert_eq!(options, [Decision::Allow, Decision::Deny, Decision::Cancel]);
            assert_eq!(input["session_allowed"], false);
            assert!(
                input["warning"].as_str().is_some_and(|w| w.contains(says)),
                "{input}"
            );
            for refused in [Decision::AllowForSession, Decision::AllowAlways] {
                session.respond_approval(&request, refused);
                assert!(fixture.results().is_empty(), "{refused:?} sent nothing");
            }
            assert_eq!(
                notices(&fixture.seen, "Allow for session is not available"),
                1
            );
            assert_eq!(notices(&fixture.seen, "cannot be always allowed"), 1);
            session.respond_approval(&request, Decision::Allow);
            fixture.wait_finished(ctx);
            let results = fixture.results();
            assert_eq!(results.len(), 1);
            assert_eq!(results[0]["scope"], "turn");
            assert!(results[0]["permissions"]["fileSystem"].is_object());
            assert!(fixture.seen.borrow().iter().any(|e| e.request.as_deref()
                == Some(request.as_str())
                && e.event
                    == Event::ApprovalResolved {
                        decision: Decision::Allow
                    }));
            assert_eq!(notices(&fixture.seen, "extra access"), 0);
            fixture.no_rules(&session);
            session.shutdown(false);
        }
    });
}

#[test]
fn dangerous_permissive_mode_grants_codex_permissions_as_shown() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let session = fixture.session();
        let outside = tempfile::tempdir().expect("resolved target");
        std::os::unix::fs::symlink(outside.path(), fixture.dir.path().join("build")).expect("link");
        session.set_mode(Mode::Bypass);
        fixture.prompt(
            &session,
            r#"permissions:{"fileSystem":{"write":["build"]},"network":{"enabled":true}}"#,
        );
        fixture.wait_finished(ctx);
        let real = std::fs::canonicalize(outside.path()).expect("real");
        assert_eq!(
            fixture.results(),
            [json!({"scope": "turn", "permissions": {
                "fileSystem": {"write": [real]}, "network": {"enabled": true}
            }})]
        );
        assert!(fixture.seen.borrow().iter().all(|e| !matches!(
            e.event,
            Event::ApprovalRequested { .. } | Event::ApprovalResolved { .. }
        )));
        assert!(session.inner.codex_permissions.borrow().is_empty());
        session.shutdown(false);
    });
}

#[test]
fn dangerous_permissive_mode_never_persists_a_permission_grant() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let session = fixture.session();
        *session.inner.saved_rules.borrow_mut() = Some(crate::always_allow::StoreCache::new(
            fixture.dir.path().join(crate::always_allow::FILE_NAME),
        ));
        session.set_mode(Mode::Bypass);
        fixture.prompt(
            &session,
            r#"permissions:{"fileSystem":{"write":["build"]}}"#,
        );
        fixture.wait_finished(ctx);
        assert_eq!(fixture.results()[0]["scope"], "turn");
        fixture.no_rules(&session);
        assert!(session.inner.codex_grants.borrow().is_empty());
        assert!(session.inner.codex_grant_paths.borrow().is_empty());
        assert!(
            session.inner.codex_turn_grant_paths.borrow().is_empty(),
            "turn ended"
        );
        assert_eq!(notices(&fixture.seen, "extra access"), 0);
        assert!(!fixture
            .dir
            .path()
            .join(crate::always_allow::FILE_NAME)
            .exists());
        let events = session
            .inner
            .store
            .reader()
            .events(&fixture.thread, None, 10_000)
            .expect("events");
        assert!(!events.iter().any(|(_, e)| matches!(
            e.event,
            Event::ApprovalResolved {
                decision: Decision::AllowAlways | Decision::AllowForSession
            }
        )));
        session.shutdown(false);
    });
}

#[test]
fn dangerous_permissive_mode_permission_request_asks_after_bypass_is_left_mid_turn() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let slot: Rc<RefCell<std::rc::Weak<ChatSession>>> = Rc::default();
        let callback = slot.clone();
        let session = fixture.session_observing(Rc::new(move |env| {
            if matches!(env.event, Event::TurnStarted { .. }) {
                callback
                    .borrow()
                    .upgrade()
                    .expect("session")
                    .set_mode(Mode::Ask);
            }
        }));
        *slot.borrow_mut() = Rc::downgrade(&session);
        session.set_mode(Mode::Bypass);
        fixture.prompt(&session, r#"permissions:{"network":{"enabled":true}}"#);
        let (request, options, _) = fixture.wait_card(ctx);
        assert_eq!(
            session.status().mode,
            Mode::Bypass,
            "Codex retains this turn's mode"
        );
        assert_eq!(session.inner.wanted_mode.get(), Mode::Ask);
        assert_eq!(fixture.model.borrow().pending_mode, Some(Mode::Ask));
        settle(ctx);
        assert!(
            fixture.results().is_empty(),
            "the new request needs an answer"
        );
        assert!(!session.inner.codex_permissions.borrow()[&request].checking);
        assert!(options.contains(&Decision::Allow));
        session.respond_approval(&request, Decision::Allow);
        fixture.wait_finished(ctx);
        assert_eq!(
            fixture.results(),
            [json!({"scope": "turn", "permissions": {
                "network": {"enabled": true}
            }})]
        );
        fixture.no_rules(&session);
        session.shutdown(false);
    });
}

#[test]
fn dangerous_permissive_mode_checks_sensitive_and_unrenderable_permissions() {
    in_loop(|ctx| {
        for permissions in [
            json!({"fileSystem": {"write": [".git/hooks"]}}),
            json!({"fileSystem": {"entries": [{"access": "write",
                "path": {"type": "special", "value": {"kind": "root"}}}]}}),
        ] {
            let fixture = Fixture::new();
            let session = fixture.session();
            session.set_mode(Mode::Bypass);
            fixture.prompt(&session, &format!("permissions:{permissions}"));
            fixture.wait_finished(ctx);
            assert!(permission_card(&fixture.seen).is_none());
            assert_eq!(fixture.results()[0]["scope"], "turn");
            fixture.no_rules(&session);
            session.shutdown(false);
        }
        for permissions in [
            json!({"unknown": true}),
            json!({"fileSystem": {"write": ["/secret/password=super-sensitive-value/file"]}}),
        ] {
            let fixture = Fixture::new();
            let session = fixture.session();
            session.set_mode(Mode::Bypass);
            fixture.prompt(&session, &format!("permissions:{permissions}"));
            let (request, options, _) = fixture.wait_card(ctx);
            settle(ctx);
            assert!(!options.contains(&Decision::Allow));
            assert!(fixture.results().is_empty());
            session.respond_approval(&request, Decision::Deny);
            fixture.wait_finished(ctx);
            assert_eq!(fixture.results(), [json!({"permissions": {}})]);
            session.shutdown(false);
        }
    });
}

#[test]
fn scripted_a_session_grant_is_announced_and_outlives_a_mode_change_until_restart() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let session = fixture.session();
        fixture.prompt(
            &session,
            r#"permissions:{"fileSystem":{"write":["build"]},"network":{"enabled":true}}"#,
        );
        let (request, options, input) = fixture.wait_card(ctx);
        assert_eq!(
            options,
            [
                Decision::Allow,
                Decision::AllowForSession,
                Decision::Deny,
                Decision::Cancel
            ]
        );
        let build = format!("{}/build", fixture.dir.path().display());
        assert_eq!(input["entries"][0]["target"]["path"], build.as_str());
        session.respond_approval(&request, Decision::AllowForSession);
        fixture.wait_finished(ctx);
        assert_eq!(
            fixture.results(),
            [json!({"scope": "session", "permissions": {
                "fileSystem": {"write": [build]}, "network": {"enabled": true}}})]
        );
        assert_eq!(
            notices(
                &fixture.seen,
                &format!("Codex has extra access for this session: write to {build} and use the network. It lasts until this thread's Codex session restarts.")
            ),
            1
        );
        fixture.no_rules(&session);
        session.set_mode(Mode::AcceptEdits);
        assert_eq!(notices(&fixture.seen, "still applies in the new mode"), 1);
        session.set_mode(Mode::AcceptEdits);
        assert_eq!(
            notices(&fixture.seen, "still applies"),
            1,
            "no change, no notice"
        );
        session.reload_session();
        session.set_mode(Mode::Ask);
        assert_eq!(notices(&fixture.seen, "still applies"), 1);
        session.shutdown(false);
    });
}

#[test]
fn scripted_stop_turn_on_a_permission_request_grants_nothing_and_interrupts() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let session = fixture.session();
        fixture.prompt(&session, r#"permissions:{"network":{"enabled":true}}"#);
        let (request, ..) = fixture.wait_card(ctx);
        session.respond_approval(&request, Decision::Cancel);
        fixture.wait(ctx, "interrupt", || {
            fixture
                .incoming()
                .iter()
                .any(|f| f["method"] == "turn/interrupt")
        });
        assert_eq!(fixture.results(), [json!({"permissions": {}})]);
        fixture.wait_finished(ctx);
        session.shutdown(false);
    });
}

#[test]
fn scripted_forms_answer_through_the_adapter_and_a_link_with_a_secret_is_declined() {
    use agent_core::form::{Form, FormAction};
    in_loop(|ctx| {
        let form_request = |fixture: &Fixture| {
            fixture.seen.borrow().iter().find_map(|e| match &e.event {
                Event::FormRequested { form, .. } => Some((e.request.clone()?, form.clone())),
                _ => None,
            })
        };
        let resolved = |fixture: &Fixture| {
            fixture
                .seen
                .borrow()
                .iter()
                .filter(|e| matches!(e.event, Event::FormResolved { .. }))
                .count()
        };

        let token = format!("ghp_{}", "a1B2c3D4e5".repeat(4));
        let fixture = Fixture::new();
        let session = fixture.session();
        fixture.prompt(
            &session,
            &format!(
                r#"form:{{"mode":"url","url":"https://example.com/cb?code={token}","elicitationId":"e1"}}"#
            ),
        );
        fixture.wait_finished(ctx);
        assert_eq!(fixture.results(), [json!({"action": "decline"})]);
        assert!(form_request(&fixture).is_none(), "no card");
        assert_eq!(
            notices(&fixture.seen, "Open it yourself only if you trust it"),
            1
        );
        assert!(!fixture
            .seen
            .borrow()
            .iter()
            .any(|e| serde_json::to_string(e)
                .unwrap_or_default()
                .contains(&token)));
        session.shutdown(false);

        let fixture = Fixture::new();
        let session = fixture.session();
        fixture.prompt(
            &session,
            r#"form:{"mode":"url","url":"https://example.com/login","elicitationId":"e2"}"#,
        );
        fixture.wait(ctx, "link card", || form_request(&fixture).is_some());
        let (request, form) = form_request(&fixture).expect("card");
        assert!(matches!(form, Form::Link { .. }));
        session.respond_form(&request, FormAction::Accept, None);
        fixture.wait_finished(ctx);
        assert_eq!(fixture.results(), [json!({"action": "accept"})]);
        assert_eq!(resolved(&fixture), 1);
        session.shutdown(false);

        let fixture = Fixture::new();
        let session = fixture.session();
        fixture.prompt(
            &session,
            r#"form:{"mode":"form","requestedSchema":{"type":"object","required":["name"],"properties":{"name":{"type":"string"}}}}"#,
        );
        fixture.wait(ctx, "form card", || form_request(&fixture).is_some());
        let (request, _) = form_request(&fixture).expect("card");
        session.respond_form(&request, FormAction::Accept, Some(json!({})));
        assert!(fixture.results().is_empty());
        assert_eq!(resolved(&fixture), 0);
        session.respond_form(&request, FormAction::Accept, Some(json!({"name": "Ada"})));
        fixture.wait_finished(ctx);
        assert_eq!(
            fixture.results(),
            [json!({"action": "accept", "content": {"name": "Ada"}})]
        );
        assert_eq!(resolved(&fixture), 1);
        session.shutdown(false);
    });
}

/// Checks that a symlinked target is shown resolved and never session-granted.
#[test]
fn scripted_a_symlinked_target_is_shown_resolved_and_never_session_granted() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let outside = tempfile::tempdir().expect("outside");
        std::os::unix::fs::symlink(outside.path(), fixture.dir.path().join("out"))
            .expect("symlink");
        let session = fixture.session();
        fixture.prompt(&session, r#"permissions:{"fileSystem":{"write":["out"]}}"#);
        let (request, options, input) = fixture.wait_card(ctx);
        assert_eq!(options, [Decision::Allow, Decision::Deny, Decision::Cancel]);
        let real = std::fs::canonicalize(outside.path()).expect("real");
        assert_eq!(
            input["entries"][0]["target"]["resolved"],
            real.to_string_lossy().as_ref()
        );
        assert_eq!(input["session_allowed"], false);
        assert!(input["warning"]
            .as_str()
            .is_some_and(|w| w.contains("outside the project")));
        session.respond_approval(&request, Decision::AllowForSession);
        assert!(fixture.results().is_empty());
        session.respond_approval(&request, Decision::Allow);
        fixture.wait_finished(ctx);
        assert_eq!(
            fixture.results(),
            [json!({"scope": "turn", "permissions": {"fileSystem": {"write": [real]}}})]
        );
        session.shutdown(false);
    });
}

/// A Codex permission frame for the fixture's running turn, fed straight to the session.
fn permission_line(fixture: &Fixture, id: u64) -> String {
    json!({"id": id, "method": "item/permissions/requestApproval", "params": {
        "threadId": "fixture-thread", "turnId": "connection-1-turn-1", "itemId": format!("p{id}"),
        "startedAtMs": 1, "cwd": fixture.dir.path(), "permissions": {"network": {"enabled": true}},
    }})
    .to_string()
}

fn permission_cards(fixture: &Fixture) -> usize {
    fixture
        .seen
        .borrow()
        .iter()
        .filter(|e| {
            matches!(&e.event, Event::ApprovalRequested { tool, .. }
            if tool == agent_core::codex::PERMISSIONS_TOOL)
        })
        .count()
}

/// Lets every held check finish.
fn settle(ctx: &glib::MainContext) {
    pump_until(ctx, 1, || false);
}

/// Checks that a held permission card never outlives its request.
#[test]
fn scripted_a_held_permission_card_never_outlives_its_request() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let session = fixture.session();
        fixture.prompt(&session, "pending");
        fixture.wait_pending(ctx);
        let generation = session.inner.generation.get();
        session
            .inner
            .on_line(generation, &permission_line(&fixture, 900), false);
        session.inner.on_line(
            generation,
            r#"{"method":"serverRequest/resolved","params":{"threadId":"fixture-thread","requestId":900}}"#,
            false,
        );
        settle(ctx);
        assert_eq!(permission_cards(&fixture), 0, "expired while held");
        assert!(session.inner.held_permissions.borrow().is_empty());
        session.shutdown(false);

        let fixture = Fixture::new();
        let session = fixture.session();
        fixture.prompt(&session, "pending");
        fixture.wait_pending(ctx);
        let generation = session.inner.generation.get();
        session
            .inner
            .on_line(generation, &permission_line(&fixture, 901), false);
        session.shutdown(false);
        settle(ctx);
        assert_eq!(
            permission_cards(&fixture),
            0,
            "the process ended while held"
        );

        let fixture = Fixture::new();
        let session = fixture.session();
        fixture.prompt(&session, "pending");
        fixture.wait_pending(ctx);
        let generation = session.inner.generation.get();
        for _ in 0..2 {
            session
                .inner
                .on_line(generation, &permission_line(&fixture, 902), false);
        }
        settle(ctx);
        assert_eq!(permission_cards(&fixture), 1);
        session
            .inner
            .on_line(generation, &permission_line(&fixture, 902), false);
        settle(ctx);
        assert_eq!(
            permission_cards(&fixture),
            1,
            "a shown card is not shown twice"
        );
        session.shutdown(false);
    });
}

/// Checks that a permission request that takes over another's id is the one shown.
#[test]
fn scripted_a_replaced_permission_request_is_never_the_one_shown() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let session = fixture.session();
        fixture.prompt(&session, "pending");
        fixture.wait_pending(ctx);
        let generation = session.inner.generation.get();
        let feed = |line: &str| session.inner.on_line(generation, line, false);
        let first = permission_line(&fixture, 903);
        let other = first.replace("\"network\":{\"enabled\":true}", "\"fileSystem\":{}");
        assert_ne!(first, other);
        feed(&first);
        feed(&other);
        settle(ctx);
        assert_eq!(permission_cards(&fixture), 1);
        let shows = |text: &str| {
            let cards = session.inner.codex_permissions.borrow();
            let mut cards = cards.values();
            let only = cards.next().filter(|_| cards.next().is_none());
            only.is_some_and(|card| format!("{:?}", card.original.event).contains(text))
        };
        assert!(shows("fileSystem"), "the later request");
        feed(&first);
        settle(ctx);
        assert_eq!(permission_cards(&fixture), 2);
        assert!(shows("network"), "the card on screen was replaced");
        session.shutdown(false);
    });
}

/// Checks that a card shown again after a new check ends when its request id is reused.
#[test]
fn scripted_a_card_shown_again_ends_when_its_request_id_is_reused() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let session = fixture.session();
        fixture.prompt(&session, "pending");
        fixture.wait_pending(ctx);
        let generation = session.inner.generation.get();
        let feed = |line: &str| session.inner.on_line(generation, line, false);
        let ended = |id: &str| {
            let seen = fixture.seen.borrow();
            let of_card = |e: &&Envelope| e.request.as_deref() == Some(id);
            let mut of_card = seen.iter().filter(of_card);
            of_card.any(|e| e.event == Event::ApprovalExpired)
        };
        let network = permission_line(&fixture, 904);
        let build = json!({"fileSystem": {"write": [fixture.dir.path().join("build")]}});
        let writes = network.replace("{\"network\":{\"enabled\":true}}", &build.to_string());
        assert_ne!(network, writes);
        feed(&writes);
        let (first, ..) = fixture.wait_card(ctx);
        let outside = tempfile::tempdir().expect("outside");
        std::os::unix::fs::symlink(outside.path(), fixture.dir.path().join("build")).expect("link");
        session.respond_approval(&first, Decision::Allow);
        fixture.wait(ctx, "the card shown again", || {
            permission_card(&fixture.seen).is_some_and(|(id, ..)| id != first)
        });
        let (again, ..) = permission_card(&fixture.seen).expect("card");

        feed(&network);
        assert!(ended(&again), "the card on screen was replaced");
        session.respond_approval(&again, Decision::Allow);
        session.respond_approval(&first, Decision::Allow);
        settle(ctx);
        assert!(fixture.results().is_empty(), "nothing was sent");
        assert_eq!(permission_cards(&fixture), 3);

        fixture.seen.borrow_mut().clear();
        feed(&writes);
        assert!(ended(&first), "the third request took the id over again");
        session.respond_approval(&first, Decision::Allow);
        settle(ctx);
        assert!(fixture.results().is_empty(), "nothing was sent");
        assert_eq!(permission_cards(&fixture), 1);
        session.shutdown(false);
    });
}

/// Checks that an answer still being checked never reaches a request that took the id over.
#[test]
fn scripted_an_answer_under_check_never_reaches_the_next_request() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let session = fixture.session();
        fixture.prompt(&session, "pending");
        fixture.wait_pending(ctx);
        let generation = session.inner.generation.get();
        let feed = |line: &str| session.inner.on_line(generation, line, false);
        let first = permission_line(&fixture, 905);
        feed(&first);
        let (card, ..) = fixture.wait_card(ctx);
        session.respond_approval(&card, Decision::Allow);
        let env = session.inner.codex_permissions.borrow()[&card].clone();
        session.inner.codex_permissions.borrow_mut().remove(&card);
        let verdict = Some(env.verdict.clone());
        session
            .inner
            .show_codex_permissions(&env.original, &card, verdict, None);
        settle(ctx);
        assert!(fixture.results().is_empty(), "nothing was sent");
        session.shutdown(false);
    });
}

/// Checks that a permission check never answers a later request with the same id and input.
#[test]
fn scripted_a_permission_check_answers_only_its_own_request() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let session = fixture.session();
        fixture.prompt(&session, "pending");
        fixture.wait_pending(ctx);
        let inner = &session.inner;
        let generation = inner.generation.get();
        let build = json!({"fileSystem": {"write": [fixture.dir.path().join("build")]}});
        let line = permission_line(&fixture, 907)
            .replace("{\"network\":{\"enabled\":true}}", &build.to_string());
        inner.on_line(generation, &line, false);
        let (card, options, _) = fixture.wait_card(ctx);
        assert!(options.contains(&Decision::AllowForSession));
        let asked = inner.codex_permissions.borrow()[&card].original.clone();
        let end = || inner.emit(Envelope::new(Event::ApprovalExpired).request(card.as_str()));
        end();
        fixture.seen.borrow_mut().clear();

        inner.dispatch_envelopes(generation, vec![asked.clone()]);
        while ctx.iteration(false) {}
        std::thread::sleep(std::time::Duration::from_millis(400));
        end();
        let outside = tempfile::tempdir().expect("outside");
        std::os::unix::fs::symlink(outside.path(), fixture.dir.path().join("build")).expect("link");
        inner.dispatch_envelopes(generation, vec![asked]);
        let (_, options, _) = fixture.wait_card(ctx);
        assert!(
            !options.contains(&Decision::AllowForSession),
            "judged as the disk is now"
        );
        session.shutdown(false);
    });
}

/// Checks that a stop or a turn's end cancels an Allow that is still being checked.
#[test]
fn scripted_a_stop_cancels_an_answer_under_check() {
    in_loop(|ctx| {
        for stop in [true, false] {
            let fixture = Fixture::new();
            let session = fixture.session();
            fixture.prompt(&session, "pending");
            fixture.wait_pending(ctx);
            let inner = &session.inner;
            let generation = inner.generation.get();
            inner.on_line(generation, &permission_line(&fixture, 908), false);
            let (card, ..) = fixture.wait_card(ctx);
            session.respond_approval(&card, Decision::AllowForSession);
            assert!(inner.codex_permissions.borrow()[&card].checking);
            if stop {
                inner.command(Command::Interrupt);
            } else {
                let ended = Envelope::new(Event::TurnCompleted {
                    state: TurnState::Completed,
                    usage: None,
                    cost_usd: None,
                    error: None,
                    model: None,
                    billing: None,
                });
                inner.dispatch_envelopes(generation, vec![ended]);
            }
            settle(ctx);
            assert!(inner.codex_grants.borrow().is_empty(), "stop: {stop}");
            assert!(inner.codex_permissions.borrow().is_empty());
            let granted = fixture.results().iter().any(|r| r["scope"] == "session");
            assert!(!granted, "{:?}", fixture.results());
            assert!(!fixture.seen.borrow().iter().any(|e| {
                matches!(
                    e.event,
                    Event::ApprovalResolved {
                        decision: Decision::Allow | Decision::AllowForSession
                    }
                )
            }));
            session.shutdown(false);
        }
    });
}

/// Checks that a question, a stop and a turn's end each end a permission request still held.
#[test]
fn scripted_a_held_permission_request_ends_with_its_id_or_turn() {
    in_loop(|ctx| {
        let question = Event::QuestionRequested {
            questions: Vec::new(),
            source: agent_core::event::QuestionSource::Agent,
        };
        let ended = Envelope::new(Event::TurnCompleted {
            state: TurnState::Completed,
            usage: None,
            cost_usd: None,
            error: None,
            model: None,
            billing: None,
        });
        for how in ["question", "stop", "end"] {
            let fixture = Fixture::new();
            let session = fixture.session();
            fixture.prompt(&session, "pending");
            fixture.wait_pending(ctx);
            let inner = &session.inner;
            let generation = inner.generation.get();
            inner.on_line(generation, &permission_line(&fixture, 906), false);
            assert_eq!(inner.held_permissions.borrow().len(), 1);
            let held = inner.held_permissions.borrow().keys().next().cloned();
            let asked = Envelope {
                request: held,
                ..Envelope::new(question.clone())
            };
            match how {
                "question" => inner.dispatch_envelopes(generation, vec![asked]),
                "stop" => {
                    inner.command(Command::Interrupt);
                }
                _ => inner.dispatch_envelopes(generation, vec![ended.clone()]),
            }
            assert!(inner.held_permissions.borrow().is_empty(), "{how}");
            settle(ctx);
            assert_eq!(permission_cards(&fixture), 0, "{how}");
            session.shutdown(false);
        }
    });
}

/// Checks that a request that changed while waiting is shown again, not sent.
#[test]
fn scripted_a_request_that_changed_while_waiting_is_shown_again_not_sent() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        let session = fixture.session();
        fixture.prompt(
            &session,
            r#"permissions:{"fileSystem":{"write":["build"]}}"#,
        );
        let (request, options, _) = fixture.wait_card(ctx);
        assert!(options.contains(&Decision::AllowForSession));
        let outside = tempfile::tempdir().expect("outside");
        std::os::unix::fs::symlink(outside.path(), fixture.dir.path().join("build"))
            .expect("swap the name for a link");
        session.respond_approval(&request, Decision::AllowForSession);
        fixture.wait(ctx, "the card shown again", || {
            permission_card(&fixture.seen).is_some_and(|(r, ..)| r != request)
        });
        assert!(fixture.results().is_empty(), "nothing was sent");
        assert!(fixture
            .seen
            .borrow()
            .iter()
            .any(|e| e.request.as_deref() == Some(request.as_str())
                && e.event == Event::ApprovalExpired));
        let (again, options, input) = permission_card(&fixture.seen).expect("card");
        assert!(!options.contains(&Decision::AllowForSession));
        assert!(input["warning"]
            .as_str()
            .is_some_and(|w| w.starts_with(super::CHECK_CHANGED)));
        session.respond_approval(&again, Decision::Allow);
        fixture.wait_finished(ctx);
        let real = std::fs::canonicalize(outside.path()).expect("real");
        assert_eq!(
            fixture.results(),
            [json!({"scope": "turn", "permissions": {"fileSystem": {"write": [real]}}})]
        );
        assert!(fixture
            .seen
            .borrow()
            .iter()
            .any(|e| e.request.as_deref() == Some(again.as_str())
                && e.event
                    == Event::ApprovalResolved {
                        decision: Decision::Allow
                    }));
        session.shutdown(false);
    });
}

/// Checks that a check outliving its deadline vouches for nothing.
#[test]
fn a_disk_check_past_its_deadline_vouches_for_nothing() {
    in_loop(|ctx| {
        let slow = super::run_permission_check(
            || {
                std::thread::sleep(std::time::Duration::from_millis(300));
                super::codex_policy::Verdict::default()
            },
            std::time::Duration::from_millis(30),
        );
        assert_eq!(ctx.block_on(slow), None);
        let fast = super::run_permission_check(
            super::codex_policy::Verdict::default,
            std::time::Duration::from_secs(3),
        );
        assert!(ctx.block_on(fast).is_some());
    });
}

/// Checks that a new sub-folder does not hold back an Allow.
#[test]
fn scripted_a_new_sub_folder_does_not_hold_back_an_allow() {
    in_loop(|ctx| {
        let fixture = Fixture::new();
        std::fs::create_dir_all(fixture.dir.path().join("build")).expect("build");
        let session = fixture.session();
        fixture.prompt(
            &session,
            r#"permissions:{"fileSystem":{"write":["build"]}}"#,
        );
        let (request, options, _) = fixture.wait_card(ctx);
        assert!(options.contains(&Decision::AllowForSession));
        std::fs::create_dir_all(fixture.dir.path().join("build/sub")).expect("sub");
        session.respond_approval(&request, Decision::AllowForSession);
        fixture.wait_finished(ctx);
        assert_eq!(fixture.results().len(), 1);
        assert_eq!(fixture.results()[0]["scope"], "session");
        session.shutdown(false);
    });
}
