use super::*;
use agent_core::shell_line::{unsent_results, CLOSED, LABEL, STOPPED};
use agent_kit::shell_run::{ShellEnd, ShellOutcome};

const WAIT: u64 = 30;
const FENCE: &str = "0123456789abcdef0123456789abcdef";

struct Bench {
    dir: tempfile::TempDir,
    store: Rc<Store>,
    thread: ThreadId,
    session: Rc<ChatSession>,
    seen: Seen,
    log: Log,
}

impl Bench {
    fn new() -> Self {
        let log: Log = Rc::default();
        Self::on(
            FakeAdapter::writing_with_open_turn(Driver::Claude, &log),
            log,
            LaunchEnv::default(),
        )
    }

    fn on(adapter: Box<dyn Adapter>, log: Log, env: LaunchEnv) -> Self {
        let dir = tempfile::tempdir().expect("tmp");
        let cwd = dir.path().to_string_lossy().into_owned();
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &cwd);
        let (sink, seen) = make_sink();
        let open = OpenSession {
            model: Some("m1".into()),
            ..open_session("/bin/true", Vec::new(), cwd)
        };
        let session =
            ChatSession::with_env(adapter, open, store.clone(), thread.clone(), sink, env);
        let factory_log = log.clone();
        session.set_adapter_factory(Rc::new(move |d, _| {
            launch_of(FakeAdapter::writing_with_open_turn(d, &factory_log))
        }));
        Self {
            dir,
            store,
            thread,
            session,
            seen,
            log,
        }
    }

    /// Starts a shell line and returns its item.
    fn start(&self, command: &str) -> String {
        self.session.run_shell_line(command).expect("started");
        let seen = self.seen.borrow();
        let mark = seen
            .iter()
            .rfind(|e| matches!(e.event, Event::ShellLine { sent: false }))
            .expect("marked");
        mark.item.clone().expect("an item")
    }

    fn settle(&self, ctx: &glib::MainContext) {
        assert!(
            pump_until(ctx, WAIT, || !self.session.shell_line_running()),
            "the command never ended"
        );
    }

    fn run(&self, ctx: &glib::MainContext, command: &str) -> String {
        let id = self.start(command);
        self.settle(ctx);
        id
    }

    fn turn(&self, state: TurnState) {
        let inner = &self.session.inner;
        inner.emit(Envelope::new(Event::TurnStarted { model: None }));
        inner.emit(Envelope::turn_completed(state, None));
    }

    fn sent(&self) -> Vec<String> {
        prompts(&self.log)
    }

    /// How often the output `text` was given to the agent under the label.
    fn told(&self, text: &str) -> usize {
        self.sent()
            .iter()
            .filter(|p| p.contains(LABEL))
            .map(|p| p.matches(&format!("\n{text}\n[")).count())
            .sum()
    }

    fn events(&self) -> Vec<Envelope> {
        let events = self.store.events(&self.thread, None, 10_000);
        events
            .expect("events")
            .into_iter()
            .map(|(_, e)| e)
            .collect()
    }

    fn ends(&self, id: &str) -> Vec<(ItemStatus, Option<String>, Option<String>)> {
        self.events()
            .into_iter()
            .filter(|e| e.item.as_deref() == Some(id))
            .filter_map(|e| match e.event {
                Event::ItemCompleted {
                    status,
                    output,
                    error,
                } => Some((status, output, error)),
                _ => None,
            })
            .collect()
    }

    fn user_messages(&self) -> Vec<String> {
        let messages = self.store.transcript_messages(&self.thread);
        messages
            .expect("messages")
            .into_iter()
            .filter(|m| m.role == "user")
            .map(|m| m.text)
            .collect()
    }
}

fn typed(text: &str) -> PromptInput {
    PromptInput::typed(text)
}

/// Returns a fifo a command writes to once it is up, and what it wrote.
fn gate(dir: &Path) -> impl FnOnce() -> String {
    let path = dir.join("gate");
    let made = std::process::Command::new("mkfifo").arg(&path).status();
    assert!(made.expect("mkfifo").success());
    move || std::fs::read_to_string(path).expect("gate")
}

fn gone(pid: &str) -> bool {
    match std::fs::read_to_string(format!("/proc/{}/stat", pid.trim())) {
        Ok(stat) => stat.contains(") Z "),
        Err(_) => true,
    }
}

#[test]
fn a_shell_line_starts_no_turn_and_rides_on_the_next_message_once() {
    in_loop(|ctx| {
        let b = Bench::new();
        let generation = b.session.inner.generation.get();
        let id = b.run(ctx, "echo \"one $PWD\"; echo two >&2; exit 3");
        let here = b.dir.path().canonicalize().expect("dir");
        let output = format!("one {}\ntwo", here.display());
        assert!(b.sent().is_empty(), "nothing reached the agent");
        assert_eq!(b.session.inner.generation.get(), generation, "no new agent");
        assert!(!b.session.status().running_turn);
        assert!(!has(&b.seen, |e| matches!(
            e,
            Event::ApprovalRequested { .. } | Event::TurnStarted { .. }
        )));
        assert_eq!(
            b.ends(&id),
            [(
                ItemStatus::Failed,
                Some(output.clone()),
                Some("exit code 3".to_owned())
            )]
        );
        let shown = b.seen.borrow().iter().any(|e| {
            e.item.as_deref() == Some(id.as_str())
                && matches!(&e.event, Event::ItemStarted { kind: ItemKind::Command, input: Some(i), .. }
                    if i["command"].as_str().is_some_and(|c| c.ends_with("exit 3")))
        });
        assert!(shown, "the command itself is in the transcript");

        b.session.send_input(&typed("/compact keep it"));
        assert_eq!(b.sent(), ["/compact keep it"], "a command takes nothing");
        b.session.send_input(&typed("why did it fail?"));
        let last = b.sent().pop().expect("sent");
        assert!(last.starts_with(LABEL), "{last}");
        assert!(last.contains("exit 3\none "), "{last}");
        assert!(last.contains("\n[exit code 3]"), "{last}");
        assert!(last.ends_with("\n\nwhy did it fail?"), "{last}");
        assert_eq!(
            b.user_messages().last().map(String::as_str),
            Some("why did it fail?"),
            "the stored message is what was typed"
        );
        assert_eq!(unsent_results(&b.events()).len(), 1, "not confirmed yet");
        b.turn(TurnState::Completed);
        assert!(unsent_results(&b.events()).is_empty());
        b.session.send_input(&typed("and now?"));
        assert_eq!(b.sent().last().map(String::as_str), Some("and now?"));
        assert_eq!(b.told(&output), 1);
        b.session.shutdown(false);
    });
}

#[test]
fn a_shell_line_during_a_turn_waits_for_a_queued_message_and_survives_its_recall() {
    in_loop(|ctx| {
        let b = Bench::new();
        b.session.send_input(&typed("first"));
        b.session
            .inner
            .emit(Envelope::new(Event::TurnStarted { model: None }));
        b.run(ctx, "echo mid-turn");
        assert_eq!(b.sent(), ["first"], "the running turn is left alone");
        assert!(b.session.status().running_turn);
        b.session.queue_input(&typed("second"));
        assert!(b.session.pop_queued_input().is_some());
        assert_eq!(b.session.inner.unsent_shell_items().len(), 1);
        b.session.queue_input(&typed("third"));
        turn_completed(&b.session, TurnState::Completed);
        assert!(b.sent().last().is_some_and(|p| p.ends_with("\n\nthird")));
        assert_eq!(b.told("mid-turn"), 1);
        b.turn(TurnState::Completed);
        b.session.send_input(&typed("fourth"));
        assert_eq!(b.told("mid-turn"), 1);
        b.session.shutdown(false);
    });
}

fn turn_completed(session: &ChatSession, state: TurnState) {
    session.inner.emit(Envelope::turn_completed(state, None));
}

#[test]
fn a_steer_carries_a_result_and_a_refused_one_keeps_it_for_the_queue() {
    for refuse in [false, true] {
        in_loop(|ctx| {
            let log: Log = Rc::default();
            let adapter = Box::new(FakeAdapter {
                open_turn: true,
                write_commands: true,
                refuse_steer: refuse,
                ..*FakeAdapter::unboxed(Driver::Claude, &log)
            });
            let b = Bench::on(adapter, log, LaunchEnv::default());
            b.session.send_input(&typed("first"));
            b.session
                .inner
                .emit(Envelope::new(Event::TurnStarted { model: None }));
            b.run(ctx, "echo steered");
            b.session.steer_input(&typed("look at that"));
            let steers: Vec<String> = b
                .log
                .borrow()
                .iter()
                .filter_map(|c| match c {
                    Command::Steer { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(steers.len(), 1);
            assert!(steers[0].contains("\nsteered\n") && steers[0].ends_with("look at that"));
            turn_completed(&b.session, TurnState::Completed);
            assert_eq!(b.told("steered"), usize::from(refuse), "{:?}", b.sent());
            b.turn(TurnState::Completed);
            b.session.send_input(&typed("next"));
            assert_eq!(b.told("steered"), usize::from(refuse));
            assert!(unsent_results(&b.events()).is_empty());
            b.session.shutdown(false);
        });
    }
}

/// Starts a turn and steers it with the result of a line that prints `kept`.
fn steer_a_result(ctx: &glib::MainContext, confirm_steer: bool) -> (Bench, Option<String>) {
    let log: Log = Rc::default();
    let adapter = Box::new(FakeAdapter {
        open_turn: true,
        write_commands: true,
        confirm_steer,
        ..*FakeAdapter::unboxed(Driver::Claude, &log)
    });
    let b = Bench::on(adapter, log, LaunchEnv::default());
    b.session.send_input(&typed("first"));
    b.session
        .inner
        .emit(Envelope::new(Event::TurnStarted { model: None }));
    b.run(ctx, "echo kept");
    b.session.steer_input(&typed("look"));
    let tag = b.log.borrow().iter().find_map(|c| match c {
        Command::Steer { text, tag, .. } => {
            assert!(text.contains("\nkept\n"), "{text}");
            Some(tag.clone())
        }
        _ => None,
    });
    let tag = tag.expect("steered");
    (b, tag)
}

#[test]
fn a_steered_result_is_owed_until_the_agent_answers_for_it() {
    #[derive(Debug, PartialEq)]
    enum Fate {
        Taken,
        Refused,
        Died,
    }
    for fate in [Fate::Taken, Fate::Refused, Fate::Died] {
        in_loop(|ctx| {
            let (b, tag) = steer_a_result(ctx, true);
            let tag = tag.expect("the agent is asked to answer");
            turn_completed(&b.session, TurnState::Completed);
            assert_eq!(unsent_results(&b.events()).len(), 1, "no answer yet");
            assert_eq!(b.session.inner.unsent_shell_items().len(), 1);
            let inner = &b.session.inner;
            let answer = |error: Option<String>| {
                inner.emit(Envelope::new(Event::ControlResult { ok: None, error }).request(&*tag));
            };
            match fate {
                Fate::Taken => answer(None),
                Fate::Refused => answer(Some("no turn".to_owned())),
                Fate::Died => inner.on_exit(inner.generation.get(), Some(1)),
            }
            let owed = usize::from(fate != Fate::Taken);
            assert_eq!(
                unsent_results(&b.events()).len(),
                owed,
                "{fate:?}, reopened"
            );
            assert_eq!(b.session.inner.unsent_shell_items().len(), owed);
            b.session.send_input(&typed("next"));
            assert_eq!(b.told("kept"), owed, "{fate:?}");
            b.turn(TurnState::Completed);
            b.session.send_input(&typed("and then"));
            assert_eq!(b.told("kept"), owed, "{fate:?}, only once more");
            assert!(unsent_results(&b.events()).is_empty());
            b.session.shutdown(false);
        });
    }
}

#[test]
fn a_steered_result_an_interrupted_turn_may_have_missed_is_told_again() {
    in_loop(|ctx| {
        let (b, tag) = steer_a_result(ctx, false);
        assert_eq!(tag, None, "this agent never answers");
        assert_eq!(unsent_results(&b.events()).len(), 1);
        turn_completed(&b.session, TurnState::Interrupted);
        assert_eq!(unsent_results(&b.events()).len(), 1);
        b.session.send_input(&typed("next"));
        assert_eq!(b.told("kept"), 1);
        b.session.shutdown(false);
    });
}

#[test]
fn text_the_app_sends_never_runs_and_never_carries_a_result() {
    in_loop(|ctx| {
        let b = Bench::new();
        b.run(ctx, "echo waiting");
        let line = "! touch ran";
        b.session.send_prompt(line);
        b.turn(TurnState::Completed);
        b.session.send_input(&PromptInput::text(line));
        b.session.queue_prompt(line);
        b.turn(TurnState::Completed);
        b.turn(TurnState::Completed);
        b.session.send_input(&typed(line));
        b.turn(TurnState::Completed);
        let sent = b.sent();
        assert_eq!(sent[..3], [line, line, line], "forwarded as text");
        assert!(sent[3].ends_with(line));
        assert_eq!(b.told("waiting"), 1, "only the typed one carries it");
        assert!(!b.session.shell_line_running());
        assert!(!b.dir.path().join("ran").exists());
        let lines = b.events().into_iter();
        let marks = lines.filter(|e| matches!(e.event, Event::ShellLine { sent: false }));
        assert_eq!(marks.count(), 1);
        b.session.shutdown(false);
    });
}

#[test]
fn a_result_and_a_handoff_ride_together_once() {
    in_loop(|ctx| {
        let b = Bench::new();
        b.session.restore_handoff(Handoff {
            summary: "EARLIER-CONTEXT".into(),
            fence: FENCE.into(),
            carried: 1,
            total: 1,
        });
        b.run(ctx, "echo together");
        b.session.send_input(&typed("go on"));
        let sent = b.sent();
        assert!(sent[0].contains("EARLIER-CONTEXT"), "{}", sent[0]);
        assert!(sent[0].ends_with("\n\ngo on"));
        assert_eq!(b.told("together"), 1);
        b.session
            .inner
            .emit(Envelope::new(Event::TurnStarted { model: None }));
        assert!(b.session.inner.shell.in_flight.borrow().is_empty());
        b.session.shutdown(false);
    });
}

#[test]
fn a_switch_tells_the_new_agent_of_a_result_only_once() {
    in_loop(|ctx| {
        let b = Bench::new();
        b.session.send_input(&typed("first"));
        b.turn(TurnState::Completed);
        b.run(ctx, "echo switched");
        b.session.switch(Driver::Codex, Some("other".into()), None);
        assert!(pump_until(ctx, WAIT, || b.session.status().driver == Driver::Codex));
        b.session.send_input(&typed("carry on"));
        let last = b.sent().pop().expect("sent");
        assert!(last.ends_with("carry on"), "{last}");
        assert!(last.contains("first"), "the history came along: {last}");
        assert_eq!(last.matches("echo switched").count(), 1, "{last}");
        assert_eq!(b.told("switched"), 1);
        b.session.shutdown(false);
    });
}

#[test]
fn a_result_no_turn_took_comes_back_and_a_dead_agent_still_runs_lines() {
    in_loop(|ctx| {
        let b = Bench::new();
        b.run(ctx, "echo early");
        b.session.send_input(&typed("lost"));
        assert_eq!(b.told("early"), 1);
        let inner = &b.session.inner;
        inner.on_exit(inner.generation.get(), Some(1));
        assert!(!b.session.status().alive);
        b.run(ctx, "echo stopped-agent");
        assert!(!b.session.status().alive, "a line starts no agent");
        b.session.send_input(&typed("again"));
        assert_eq!(b.told("early"), 2, "the first never began its turn");
        assert_eq!(b.told("stopped-agent"), 1);
        inner.emit(Envelope::new(Event::TurnStarted { model: None }));
        inner.on_exit(inner.generation.get(), Some(1));
        b.session.send_input(&typed("once more"));
        assert_eq!((b.told("early"), b.told("stopped-agent")), (2, 1));
        b.session.shutdown(false);
    });
}

#[test]
fn an_agent_that_cannot_start_loses_no_result() {
    in_loop(|ctx| {
        let log: Log = Rc::default();
        let adapter = FakeAdapter::unspawnable(Driver::Claude, &log);
        let b = Bench::on(adapter, log, LaunchEnv::default());
        let id = b.run(ctx, "echo kept");
        b.session.send_input(&typed("hello"));
        assert!(pump_until(ctx, WAIT, || b
            .session
            .inner
            .starting
            .borrow()
            .is_none()));
        assert!(!b.session.status().alive);
        assert!(b.session.inner.unsent_shell_items().contains(&id));
        assert_eq!(unsent_results(&b.events()).len(), 1);
        b.session.shutdown(false);
    });
}

#[test]
fn stopping_a_line_ends_its_children_and_says_so() {
    in_loop(|ctx| {
        let b = Bench::new();
        let up = gate(b.dir.path());
        let id = b.start("echo begun; sleep 600 & echo $! > gate; wait");
        let child = up();
        b.session.stop_shell_line("another");
        assert!(b.session.shell_line_running());
        b.session.stop_shell_line(&id);
        b.settle(ctx);
        assert!(pump_until(ctx, WAIT, || gone(&child)));
        assert_eq!(
            b.ends(&id),
            [(
                ItemStatus::Interrupted,
                Some("begun".to_owned()),
                Some(STOPPED.to_owned())
            )]
        );
        b.session.send_input(&typed("so?"));
        assert_eq!(b.told("begun"), 1);
        assert!(b.sent()[0].contains(STOPPED));
        b.session.shutdown(false);
    });
}

#[test]
fn closing_the_thread_ends_a_line_and_late_output_changes_nothing() {
    in_loop(|ctx| {
        let b = Bench::new();
        let up = gate(b.dir.path());
        let id = b.start("echo $$ > gate; exec sleep 600");
        let leader = up();
        b.session.shutdown(false);
        assert!(!b.session.shell_line_running());
        assert!(pump_until(ctx, WAIT, || gone(&leader)));
        let closed = [(ItemStatus::Interrupted, None, Some(CLOSED.to_owned()))];
        assert_eq!(b.ends(&id), closed);
        let late = ShellOutcome {
            output: "late".into(),
            earlier: Default::default(),
            end: ShellEnd::Exited(0),
        };
        let shown = b.seen.borrow().len();
        b.session.inner.finish_shell_line(&id, Some(late));
        assert_eq!(b.ends(&id), closed);
        assert_eq!(b.seen.borrow().len(), shown);
        assert!(b.session.run_shell_line("true").is_err(), "it is closed");
        assert_eq!(unsent_results(&b.events()).len(), 1, "for the next opening");
    });
}

#[test]
fn a_closed_threads_line_is_followed_until_it_is_dead() {
    use crate::agent_proc::StopPhase;
    in_loop(|ctx| {
        let b = Bench::new();
        let up = gate(b.dir.path());
        b.start("trap '' TERM; echo $$ > gate; while :; do sleep 600; done");
        let leader = up();
        let watch = b.session.shell_watches().pop().expect("a watch");
        let phases: Rc<RefCell<Vec<StopPhase>>> = Rc::default();
        let (seen, followed) = (phases.clone(), watch.clone());
        watch.connect_changed(move || seen.borrow_mut().push(followed.phase()));
        b.session.shutdown(false);
        assert!(b.session.shell_watches().is_empty());
        assert_eq!(watch.phase(), StopPhase::Stopping);
        assert!(!gone(&leader));
        watch.kill_now();
        assert!(pump_until(ctx, WAIT, || watch.phase() == StopPhase::Exited));
        assert!(gone(&leader));
        assert_eq!(*phases.borrow(), [StopPhase::Killing, StopPhase::Exited]);
    });
}

#[test]
fn a_reopened_thread_still_owes_its_results_until_a_turn_takes_them() {
    in_loop(|ctx| {
        let b = Bench::new();
        b.run(ctx, "echo reopened");
        b.session.shutdown(false);
        let (again, _) = harness(
            FakeAdapter::writing_with_open_turn(Driver::Claude, &b.log),
            open_on("m1"),
            &b.store,
            &b.thread,
        );
        again.restore_shell_results(unsent_results(&b.events()));
        again.send_input(&typed("hello again"));
        assert_eq!(b.told("reopened"), 1);
        again
            .inner
            .emit(Envelope::new(Event::TurnStarted { model: None }));
        assert!(unsent_results(&b.events()).is_empty());
        again.shutdown(false);
    });
}

#[test]
fn a_line_gets_the_agents_environment_without_the_apps_secrets() {
    in_loop(|ctx| {
        use agent_core::provider::CLAUDE_KEY_VAR;
        for name in agent_core::delegation::env::STRIP_ON_SPAWN {
            std::env::set_var(name, "app-secret");
        }
        std::env::set_var("SHELL_LINE_CLEARED", "inherited");
        let log: Log = Rc::default();
        let env = LaunchEnv {
            env: vec![
                ("SHELL_LINE_PROFILE".into(), "from-profile".into()),
                (CLAUDE_KEY_VAR.into(), "server-key-value".into()),
                ("SHELL_LINE_COPY".into(), "server-key-value".into()),
            ],
            unset: vec!["SHELL_LINE_CLEARED".into()],
        };
        let b = Bench::on(FakeAdapter::boxed(Driver::Claude, &log), log, env);
        let id = b.run(
            ctx,
            "env | grep -E 'SHELL_LINE|AGENT_TERMINAL|secret|server-key'",
        );
        let [(_, Some(output), None)] = &b.ends(&id)[..] else {
            panic!("{:?}", b.ends(&id));
        };
        assert!(
            output.contains("SHELL_LINE_PROFILE=from-profile"),
            "{output}"
        );
        for gone in ["app-secret", "server-key", "SHELL_LINE_CLEARED"] {
            let leaked = output.lines().any(|l| l.contains(gone));
            assert!(!leaked, "{gone}: {output}");
        }
        for name in agent_core::delegation::env::STRIP_ON_SPAWN {
            assert!(!output.contains(name), "{name}: {output}");
        }
        b.session.shutdown(false);
    });
}

#[test]
fn a_secret_in_a_failure_is_masked_before_it_is_stored_shown_or_sent() {
    in_loop(|ctx| {
        let secret = format!("ghp_{}", "a1B2c3D4e5".repeat(4));
        let b = Bench::new();
        let folder = format!("/nonexistent/{secret}/\u{1b}[31mred\nline");
        b.session.inner.open.borrow_mut().cwd = folder;
        let id = b.run(ctx, "true");
        b.session.send_input(&typed("hello"));
        let (status, _, error) = b.ends(&id).pop().expect("ended");
        let error = error.expect("a reason");
        assert_eq!(status, ItemStatus::Failed);
        let shown = serde_json::to_string(&*b.seen.borrow()).expect("json");
        for place in [&error, &shown, &b.sent()[0]] {
            assert!(place.contains("the thread's folder"), "{place}");
            assert!(!place.contains(&secret), "{place}");
            assert!(!place.contains('\u{1b}') && !place.contains("u001b"));
        }
        assert!(!error.contains('\n'), "{error:?}");
        b.session.shutdown(false);
    });
}

#[test]
fn a_queued_command_the_next_agent_lacks_waits_and_is_never_sent_as_words() {
    in_loop(|ctx| {
        let b = Bench::new();
        b.session.send_input(&typed("first"));
        let inner = &b.session.inner;
        inner.emit(Envelope::new(Event::TurnStarted { model: None }));
        b.session.queue_input(&typed("/compact notes"));
        b.session.queue_input(&typed("plain after"));
        b.session.switch(Driver::Local, Some("other".into()), None);
        let sent = |text: &str| b.sent().iter().any(|p| p.contains(text));
        let drained = || {
            if b.session.status().driver == Driver::Local && b.session.status().running_turn {
                b.turn(TurnState::Completed);
            }
            sent("plain after")
        };
        assert!(pump_until(ctx, WAIT, drained), "{:?}", b.sent());
        assert!(!b.sent().iter().any(|p| p.ends_with("/compact notes")));
        let told = || {
            let seen = b.seen.borrow();
            let named = |e: &&Envelope| {
                matches!(&e.event, Event::Notice { text }
                if text.contains("has no command /compact"))
            };
            seen.iter().filter(named).count()
        };
        assert_eq!(told(), 1);
        b.turn(TurnState::Completed);
        assert_eq!(told(), 1, "told once");
        let (_, back) = b.session.pop_queued_input().expect("still queued");
        assert_eq!(back.text, "/compact notes");
        b.session.shutdown(false);
    });
}

#[test]
fn a_secret_is_masked_before_it_is_stored_shown_or_sent() {
    in_loop(|ctx| {
        let secret = format!("ghp_{}", "a1B2c3D4e5".repeat(4));
        let b = Bench::new();
        b.run(ctx, &format!("echo 'key {secret}'"));
        b.session.send_input(&typed("hello"));
        let stored = serde_json::to_string(&b.events()).expect("json");
        let shown = serde_json::to_string(&*b.seen.borrow()).expect("json");
        for place in [&stored, &shown, &b.sent()[0]] {
            assert!(
                place.contains("key ") && !place.contains(&secret),
                "{place}"
            );
        }
        b.session.shutdown(false);
    });
}
