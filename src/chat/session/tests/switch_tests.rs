use super::*;
use agent_kit::store_writer::StoreWriter;

struct Slow {
    _tmp: tempfile::TempDir,
    writer: StoreWriter,
    session: Rc<ChatSession>,
    seen: Seen,
    log: Log,
    new_log: Log,
}

/// A thread on `old` over a queued store, whose factory makes fake agents.
fn slow(old: Driver) -> Slow {
    slow_with(old, |_, _| {})
}

/// Builds a [`slow`] setup on a thread that `seed` fills first.
fn slow_with(old: Driver, seed: impl FnOnce(&Store, &ThreadId)) -> Slow {
    let tmp = tempfile::tempdir().expect("tmp");
    let path = tmp.path().join("threads.sqlite");
    let store = Rc::new(Store::open(&path).expect("store"));
    let thread = fresh(&store, "/w");
    seed(&store, &thread);
    let writer = StoreWriter::spawn(&path).expect("writer");
    let handle = StoreHandle::Queued {
        reader: store,
        writer: writer.clone(),
    };
    let log: Log = Rc::default();
    let new_log: Log = Rc::default();
    let open = if old == Driver::Claude {
        open_on("sonnet")
    } else {
        OpenSession {
            model: Some("gemini-pro".into()),
            mode: Mode::Plan,
            ..open_session("unused", Vec::new(), "/")
        }
    };
    let (session, seen) = harness(FakeAdapter::boxed(old, &log), open, &handle, &thread);
    let factory_log = new_log.clone();
    session.set_adapter_factory(Rc::new(move |d, _| {
        launch_of(FakeAdapter::boxed(d, &factory_log))
    }));
    Slow {
        _tmp: tmp,
        writer,
        session,
        seen,
        log,
        new_log,
    }
}

impl Slow {
    /// Keeps the writer busy for `ms` with a write queued before anything that follows.
    fn hold_writer(&self, ms: u64) {
        self.writer
            .write("a slow write", None, move |_| {
                std::thread::sleep(Duration::from_millis(ms));
                Ok(())
            })
            .expect("queued");
    }

    fn cancelled_notice(&self) -> bool {
        has(&self.seen, |e| {
            matches!(e, Event::Notice { text }
                if text.starts_with("The switch to Claude was cancelled, so 1 message written \
                                     for it was not sent."))
        })
    }

    fn sent_anywhere(&self, needle: &str) -> bool {
        prompts(&self.log)
            .iter()
            .chain(prompts(&self.new_log).iter())
            .any(|p| p.contains(needle))
    }
}

/// How a switch still waiting for the writer is overtaken, in the tests below.
#[derive(Debug, Clone, Copy)]
enum Overtaken {
    Stop,
    StopTurn,
}

/// Tests that a dropped switch holds the messages written for its new agent.
#[test]
fn a_dropped_switch_holds_the_messages_written_for_its_new_agent_and_says_so() {
    for how in [Overtaken::Stop, Overtaken::StopTurn] {
        in_loop(|ctx| {
            let s = slow(Driver::Agy);
            s.hold_writer(800);
            s.session.switch(Driver::Claude, Some("opus".into()), None);
            s.session.send_prompt("for Claude");
            assert!(!s.sent_anywhere("for Claude"), "it waits for the switch");
            match how {
                Overtaken::Stop => ChatBackend::interrupt(&*s.session),
                Overtaken::StopTurn => {
                    s.session.inner.stopped_from_card();
                    s.session.inner.command(Command::Interrupt);
                }
            }
            assert!(s.cancelled_notice(), "the user is told ({how:?})");
            assert!(
                !pump_until(ctx, 2, || s.sent_anywhere("for Claude")),
                "a message for Claude was sent ({how:?})"
            );
            assert_eq!(s.session.status().driver, Driver::Agy, "{how:?}");
            assert_eq!(s.session.inner.queued_prompts.borrow().len(), 1, "{how:?}");
            s.session.send_prompt("and this");
            assert!(
                pump_until(ctx, 5, || prompts(&s.log)
                    .first()
                    .is_some_and(|p| p.contains("for Claude"))),
                "the held message never went once the user sent again ({how:?}): {:?}",
                prompts(&s.log)
            );
            let queued_or_sent = s
                .session
                .inner
                .queued_prompts
                .borrow()
                .iter()
                .any(|q| q.text == "and this")
                || s.sent_anywhere("and this");
            assert!(queued_or_sent, "{how:?}");
            assert!(prompts(&s.new_log).is_empty(), "{how:?}");
            s.session.shutdown(false);
        });
    }
}

/// Tests that taking the held message back ends the hold.
#[test]
fn taking_the_held_message_back_ends_the_hold() {
    in_loop(|ctx| {
        let s = slow(Driver::Agy);
        s.hold_writer(300);
        s.session.switch(Driver::Claude, Some("opus".into()), None);
        s.session.send_prompt("for Claude");
        ChatBackend::interrupt(&*s.session);
        assert!(s.cancelled_notice());
        let taken = s.session.pop_queued_prompt().expect("held");
        assert_eq!(taken.1, "for Claude");
        s.session.send_prompt("something else");
        assert!(pump_until(ctx, 5, || s.sent_anywhere("something else")));
        assert!(!pump_until(ctx, 1, || s.sent_anywhere("for Claude")));
        s.session.shutdown(false);
    });
}

/// Tests that a busy switch whose turn ended meanwhile sends no continuation.
#[test]
fn a_busy_switch_whose_turn_ended_meanwhile_sends_no_continuation() {
    for old in [Driver::Claude, Driver::Agy] {
        in_loop(|ctx| {
            let s = slow(old);
            s.session.send_prompt("the task");
            assert!(s.session.status().running_turn);
            s.hold_writer(500);
            s.session.switch(Driver::Claude, Some("opus".into()), None);
            s.session.inner.emit(Envelope::new(Event::TurnCompleted {
                state: TurnState::Completed,
                error: None,
                usage: None,
                cost_usd: None,
                model: None,
                billing: None,
            }));
            assert!(!s.session.status().running_turn);
            let switched = || {
                if old == Driver::Claude {
                    s.session.inner.open.borrow().model.as_deref() == Some("opus")
                        || s.session.status().pending_model.as_deref() == Some("opus")
                } else {
                    s.session.status().driver == Driver::Claude
                }
            };
            assert!(pump_until(ctx, 5, switched), "no switch ({old:?})");
            pump_until(ctx, 1, || false);
            assert!(
                !s.sent_anywhere("Continue the unfinished task"),
                "a finished turn was continued ({old:?}): {:?} / {:?}",
                prompts(&s.log),
                prompts(&s.new_log)
            );
            s.session.shutdown(false);
        });
    }
}

/// Tests that a stop drops a switch continuation still armed.
#[test]
fn a_stop_drops_a_switch_continuation_still_armed() {
    in_loop(|ctx| {
        let s = slow(Driver::Claude);
        s.session.send_prompt("the task");
        assert!(s.session.status().running_turn);
        s.session.inner.rebinding.set(true);
        s.session.inner.arm_switch_continuation(7, Driver::Claude);
        s.session.inner.handoff_prepared(7);
        s.session.inner.rebinding.set(false);
        assert!(s.session.inner.switch_continuation.borrow().is_some());
        ChatBackend::interrupt(&*s.session);
        end_turn(&s.session);
        assert!(s.session.inner.switch_continuation.borrow().is_none());
        s.session.inner.rebind_ready();
        pump_until(ctx, 1, || false);
        assert!(
            !s.sent_anywhere("Continue the unfinished task"),
            "{:?}",
            prompts(&s.log)
        );
        assert!(s.session.inner.stopped_by_user.get(), "still stopped");
        s.session.shutdown(false);
    });
}

/// Tests that a stop that drops a switch continuation never sends what it carried.
#[test]
fn a_stop_that_drops_a_switch_continuation_never_sends_what_it_carried() {
    in_loop(|ctx| {
        let s = slow(Driver::Claude);
        s.session.send_prompt("the task");
        assert!(s.session.status().running_turn);
        s.session
            .inner
            .carried_unsent
            .borrow_mut()
            .push(crate::chat::session::QueuedPrompt {
                item_id: "carried-1".into(),
                text: "the carried message".into(),
                images: Vec::new(),
                stored: true,
                for_switch: false,
                typed: false,
                may_run: false,
                shell: Vec::new(),
                steer: None,
            });
        s.session.inner.rebinding.set(true);
        s.session.inner.arm_switch_continuation(7, Driver::Claude);
        s.session.inner.handoff_prepared(7);
        s.session.inner.rebinding.set(false);
        ChatBackend::interrupt(&*s.session);
        end_turn(&s.session);
        pump_until(ctx, 1, || false);
        assert!(
            !s.sent_anywhere("the carried message"),
            "sent unasked after a Stop: {:?}",
            prompts(&s.log)
        );
        assert_eq!(s.session.inner.queued_prompts.borrow().len(), 1, "kept");
        assert!(
            has(
                &s.seen,
                |e| matches!(e, Event::Notice { text } if text.contains("not sent"))
            ),
            "the hold is not said"
        );
        assert!(
            has(&s.seen, |e| matches!(e, Event::Notice { text }
                if text.contains("send the queue to the agent this thread runs now"))),
            "the running agent is named as if it were another"
        );
        s.session.shutdown(false);
    });
}

fn failed_notice(s: &Slow) -> bool {
    has(&s.seen, |e| {
        matches!(e, Event::Notice { text }
            if text.starts_with("The switch to Claude failed, so 1 message written for it was \
                                 not sent."))
    })
}

/// How a switch to another agent fails once it has waited.
#[derive(Debug, Clone, Copy)]
enum Failure {
    Read,
    Factory,
}

/// Tests that a failed switch never sends the new agent's messages to the old one.
#[test]
fn a_failed_switch_never_sends_the_messages_written_for_its_new_agent_to_the_old_one() {
    use agent_kit::store_writer::Shutdown;
    for how in [Failure::Read, Failure::Factory] {
        in_loop(|ctx| {
            let s = slow(Driver::Agy);
            s.session.confirm_mode(Mode::Bypass);
            match how {
                Failure::Read => {
                    assert_eq!(s.writer.shutdown(Duration::from_secs(5)), Shutdown::Drained);
                }
                Failure::Factory => {
                    s.session
                        .set_adapter_factory(Rc::new(|_, _| Err("Claude is not ready".into())));
                    s.hold_writer(300);
                }
            }
            s.session.switch(Driver::Claude, Some("opus".into()), None);
            s.session.send_prompt("for Claude");
            assert!(
                pump_until(ctx, 5, || failed_notice(&s)),
                "the user is not told ({how:?})"
            );
            assert!(
                !pump_until(ctx, 1, || s.sent_anywhere("for Claude")),
                "a message for Claude went to agy ({how:?})"
            );
            assert_eq!(s.session.status().driver, Driver::Agy, "{how:?}");
            assert_eq!(s.session.inner.queued_prompts.borrow().len(), 1, "{how:?}");
            s.session.shutdown(false);
        });
    }
}

/// Tests that a stale confirmation never releases a failed switch's messages.
#[test]
fn a_stale_confirmation_never_releases_a_failed_switchs_messages() {
    in_loop(|ctx| {
        let s = slow(Driver::Agy);
        s.session.send_prompt("the task");
        assert!(s.session.status().running_turn);
        s.session.inner.switch_confirming.set(Some(Driver::Codex));
        s.session
            .set_adapter_factory(Rc::new(|_, _| Err("Claude is not ready".into())));
        s.hold_writer(300);
        s.session.switch(Driver::Claude, Some("opus".into()), None);
        s.session.queue_prompt("for Claude");
        assert!(pump_until(ctx, 5, || failed_notice(&s)), "not told");
        end_turn(&s.session);
        assert!(
            !pump_until(ctx, 1, || s.sent_anywhere("for Claude")),
            "a message for Claude went to agy"
        );
        assert!(s.session.inner.switch_confirming.get().is_none());
        assert!(!has(&s.seen, |e| matches!(e, Event::Notice { text }
            if text.contains("goes first when the agent next starts"))));
        s.session.shutdown(false);
    });
}

/// Tests that messages given back behind a held one are said to be held.
#[test]
fn messages_given_back_behind_a_held_one_are_said_to_be_held() {
    in_loop(|_| {
        let s = slow(Driver::Agy);
        let prompt = |text: &str, for_switch: bool| QueuedPrompt {
            item_id: format!("item-{text}"),
            text: text.into(),
            images: Vec::new(),
            stored: true,
            for_switch,
            typed: false,
            may_run: false,
            shell: Vec::new(),
            steer: None,
        };
        s.session
            .inner
            .queued_prompts
            .borrow_mut()
            .push_back(prompt("for the new agent", true));
        s.session
            .inner
            .keep_unsent_prompts(vec![prompt("given back", false)]);
        assert!(!has(&s.seen, |e| matches!(e, Event::Notice { text }
            if text.contains("next starts"))));
        assert!(notice_starting(
            &s.seen,
            "The switch to the new agent did not go ahead, so 1 message written for it was not \
             sent."
        ));
        assert!(s.session.inner.switch_held.get());
        s.session.shutdown(false);
    });
}

/// Tests that a busy same-agent switch whose read fails holds or sends on the new model.
#[test]
fn a_busy_same_agent_switch_whose_read_fails_holds_or_sends_on_the_new_model() {
    use agent_kit::store_writer::Shutdown;
    for turn_ends_first in [false, true] {
        in_loop(|ctx| {
            let s = slow(Driver::Claude);
            s.session.send_prompt("the task");
            assert!(s.session.status().running_turn);
            assert_eq!(s.writer.shutdown(Duration::from_secs(5)), Shutdown::Drained);
            s.session.switch(Driver::Claude, Some("opus".into()), None);
            s.session.send_prompt("for opus");
            let end_turn = || {
                s.session.inner.emit(Envelope::new(Event::TurnCompleted {
                    state: TurnState::Completed,
                    error: None,
                    usage: None,
                    cost_usd: None,
                    model: None,
                    billing: None,
                }));
            };
            if turn_ends_first {
                end_turn();
                let set_then_sent = || {
                    let log = s.log.borrow();
                    let set = log.iter().position(
                        |c| matches!(c, Command::SetModel { model, .. } if model == "opus"),
                    );
                    let sent = log.iter().position(
                        |c| matches!(c, Command::Prompt { text, .. } if text.contains("for opus")),
                    );
                    matches!((set, sent), (Some(a), Some(b)) if a < b)
                };
                assert!(
                    pump_until(ctx, 5, set_then_sent),
                    "not sent on the new model: {:?}",
                    s.log.borrow()
                );
            } else {
                assert!(pump_until(ctx, 5, || failed_notice(&s)), "not told");
                end_turn();
                assert!(
                    !pump_until(ctx, 1, || s.sent_anywhere("for opus")),
                    "sent on the old model"
                );
                assert_eq!(s.session.inner.queued_prompts.borrow().len(), 1);
            }
            assert!(!s.sent_anywhere("Continue the unfinished task"));
            s.session.shutdown(false);
        });
    }
}

/// Tests that a switch on a long thread never holds the main loop.
#[test]
fn a_switch_on_a_long_thread_never_holds_the_main_loop() {
    in_loop(|ctx| {
        let s = slow_with(Driver::Agy, |store, thread| {
            let pt = pt_of(store, thread);
            let line = "a long line of earlier work in this thread ".repeat(12);
            store
                .atomically(|st| {
                    for i in 0..6000 {
                        st.append_user_message(thread, Some(&pt), &format!("{i}: {line}"))?;
                    }
                    Ok(())
                })
                .expect("seed");
        });
        let started = std::time::Instant::now();
        s.session.switch(Driver::Claude, Some("opus".into()), None);
        let mut longest = started.elapsed();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while s.session.status().driver != Driver::Claude {
            assert!(
                std::time::Instant::now() < deadline,
                "the switch never ended"
            );
            let at = std::time::Instant::now();
            ctx.iteration(false);
            longest = longest.max(at.elapsed());
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            longest < Duration::from_millis(150),
            "a main-loop step of the switch took {longest:?}"
        );
        s.session.shutdown(false);
    });
}

fn steered(log: &Log, needle: &str) -> bool {
    log.borrow()
        .iter()
        .any(|c| matches!(c, Command::Steer { text, .. } if text.contains(needle)))
}

fn end_turn(session: &ChatSession) {
    session.inner.emit(Envelope::new(Event::TurnCompleted {
        state: TurnState::Completed,
        error: None,
        usage: None,
        cost_usd: None,
        model: None,
        billing: None,
    }));
}

fn notice_starting(seen: &Seen, start: &str) -> bool {
    has(
        seen,
        |e| matches!(e, Event::Notice { text } if text.starts_with(start)),
    )
}

/// Tests that a message steered while a switch waits never reaches the outgoing agent.
#[test]
fn a_message_steered_while_a_switch_waits_never_reaches_the_outgoing_agent() {
    for fails in [false, true] {
        in_loop(|ctx| {
            let s = slow(Driver::Claude);
            s.session.confirm_mode(Mode::Bypass);
            ChatBackend::send_prompt(&*s.session, "the task");
            assert!(s.session.status().running_turn);
            if fails {
                s.session
                    .set_adapter_factory(Rc::new(|_, _| Err("agy is not ready".into())));
            }
            s.hold_writer(300);
            s.session
                .switch(Driver::Agy, Some("gemini-flash".into()), None);
            ChatBackend::steer_prompt(&*s.session, "for agy");
            assert!(
                !steered(&s.log, "for agy"),
                "steered into Claude (fails: {fails})"
            );
            if !fails {
                ChatBackend::interrupt(&*s.session);
            }
            let start = if fails {
                "The switch to Antigravity failed, so 1 message"
            } else {
                "The switch to Antigravity was cancelled, so 1 message"
            };
            let label = Driver::Agy.info().long_label;
            let start = start.replace("Antigravity", label);
            assert!(
                pump_until(ctx, 5, || notice_starting(&s.seen, &start)),
                "not held (fails: {fails})"
            );
            end_turn(&s.session);
            assert!(!pump_until(ctx, 1, || steered(&s.log, "for agy")
                || prompts(&s.log).iter().any(|p| p.contains("for agy"))));
            assert!(s.session.has_unsent_held(), "a close would lose it");
            s.session.shutdown(false);
        });
    }
}

/// Tests that a message queued while a switch waits is held if the switch does not happen.
#[test]
fn a_message_queued_while_a_switch_waits_is_held_if_the_switch_does_not_happen() {
    use agent_kit::store_writer::Shutdown;
    for same_agent in [false, true] {
        in_loop(|ctx| {
            let s = slow(if same_agent {
                Driver::Claude
            } else {
                Driver::Agy
            });
            ChatBackend::send_prompt(&*s.session, "the task");
            assert!(s.session.status().running_turn);
            if same_agent {
                assert_eq!(s.writer.shutdown(Duration::from_secs(5)), Shutdown::Drained);
                s.session.switch(Driver::Claude, Some("opus".into()), None);
            } else {
                s.hold_writer(300);
                s.session.switch(Driver::Claude, Some("opus".into()), None);
            }
            ChatBackend::queue_prompt(&*s.session, "for the new one");
            if same_agent {
                assert!(
                    pump_until(ctx, 5, || failed_notice(&s)),
                    "a failed model switch did not hold it"
                );
            } else {
                ChatBackend::interrupt(&*s.session);
                assert!(s.cancelled_notice(), "a cancelled switch did not hold it");
            }
            end_turn(&s.session);
            assert!(
                !pump_until(ctx, 1, || s.sent_anywhere("for the new one")),
                "the old agent got it when its turn ended (same agent: {same_agent})"
            );
            s.session.shutdown(false);
        });
    }
}

/// Tests that a switch whose new agent cannot spawn holds what was written for it.
#[test]
fn a_switch_whose_new_agent_cannot_spawn_holds_what_was_written_for_it() {
    in_loop(|ctx| {
        let s = slow(Driver::Agy);
        let new_log = s.new_log.clone();
        s.session.set_adapter_factory(Rc::new(move |d, _| {
            launch_of(FakeAdapter::unspawnable(d, &new_log))
        }));
        s.hold_writer(300);
        s.session.switch(Driver::Claude, Some("opus".into()), None);
        ChatBackend::send_prompt(&*s.session, "for Claude");
        assert!(
            pump_until(ctx, 5, || failed_notice(&s)),
            "the rollback was taken for a switch that went ahead"
        );
        assert_eq!(s.session.status().driver, Driver::Agy, "rolled back");
        assert!(
            !pump_until(ctx, 1, || s.sent_anywhere("for Claude")),
            "drained to agy: {:?}",
            prompts(&s.log)
        );
        s.session.shutdown(false);
    });
}

/// Tests that held messages block a silent close and a steer releases them.
#[test]
fn held_messages_block_a_silent_close_and_a_steer_releases_them() {
    in_loop(|ctx| {
        let s = slow(Driver::Claude);
        ChatBackend::send_prompt(&*s.session, "the task");
        s.hold_writer(300);
        s.session
            .switch(Driver::Agy, Some("gemini-flash".into()), None);
        ChatBackend::queue_prompt(&*s.session, "written for agy");
        assert!(s.session.has_unsent_held(), "unsent while the switch waits");
        ChatBackend::interrupt(&*s.session);
        assert!(s.session.has_unsent_held(), "held after the cancel");
        ChatBackend::steer_prompt(&*s.session, "carry on");
        assert!(steered(&s.log, "carry on"));
        assert!(s.session.has_unsent_held(), "released, but still unsent");
        end_turn(&s.session);
        assert!(
            pump_until(ctx, 5, || s.sent_anywhere("written for agy")),
            "the released message never went"
        );
        assert!(!s.session.has_unsent_held());
        s.session.shutdown(false);
    });
}

/// Tests that a close drops a waiting switch without a notice.
#[test]
fn a_close_drops_a_waiting_switch_without_a_notice() {
    in_loop(|ctx| {
        let s = slow(Driver::Agy);
        s.hold_writer(300);
        s.session.switch(Driver::Claude, Some("opus".into()), None);
        ChatBackend::send_prompt(&*s.session, "for Claude");
        ChatBackend::queue_prompt(&*s.session, "and this");
        s.session.shutdown(false);
        pump_until(ctx, 1, || false);
        assert!(
            !notice_starting(&s.seen, "The switch to Claude"),
            "a close posted a cancelled-switch notice"
        );
        assert!(!s.sent_anywhere("for Claude"));
    });
}

/// Tests that a move to another server of the same agent is a new process on it.
#[test]
fn a_move_to_another_server_of_the_same_agent_is_a_new_process_on_it() {
    in_loop(|ctx| {
        let s = slow(Driver::Claude);
        let asked: Rc<RefCell<Vec<Option<String>>>> = Rc::default();
        let (asked_in, factory_log) = (asked.clone(), s.new_log.clone());
        s.session.set_adapter_factory(Rc::new(move |d, profile| {
            asked_in.borrow_mut().push(profile.map(str::to_owned));
            launch_of(FakeAdapter::boxed(d, &factory_log)).map(|mut launch| {
                launch.profile = profile.map(str::to_owned);
                launch
            })
        }));
        s.session.switch_to(
            Driver::Claude,
            crate::chat::session::SwitchTarget {
                profile: "p-gateway".into(),
                label: "Claude on Gateway".into(),
            },
            Some("qwen3-coder".into()),
            None,
        );
        assert!(
            pump_until(ctx, 5, || !asked.borrow().is_empty()),
            "no new process"
        );
        assert_eq!(*asked.borrow(), [Some("p-gateway".to_owned())]);
        assert_eq!(
            s.session.launched_profile().as_deref(),
            Some("p-gateway"),
            "the running process says what it was launched on"
        );
        assert!(has(&s.seen, |e| matches!(e, Event::Notice { text }
            if text.starts_with("Switched to Claude on Gateway"))));
        assert_eq!(s.session.status().driver, Driver::Claude);
        s.session.switch(Driver::Claude, Some("other".into()), None);
        pump_until(ctx, 1, || false);
        assert_eq!(asked.borrow().len(), 1);
        s.session.shutdown(false);
    });
}

/// Tests that a move to a server that cannot start returns to the thread's own profile.
#[test]
fn a_move_to_a_server_that_cannot_start_returns_to_the_threads_own_profile() {
    in_loop(|ctx| {
        let s = slow(Driver::Claude);
        let asked: Rc<RefCell<Vec<Option<String>>>> = Rc::default();
        let (asked_in, factory_log) = (asked.clone(), s.new_log.clone());
        s.session.set_adapter_factory(Rc::new(move |d, profile| {
            asked_in.borrow_mut().push(profile.map(str::to_owned));
            match profile {
                Some(p) => launch_of(FakeAdapter::unspawnable(d, &factory_log)).map(|mut l| {
                    l.profile = Some(p.to_owned());
                    l
                }),
                None => launch_of(FakeAdapter::boxed(d, &factory_log)),
            }
        }));
        s.session.switch_to(
            Driver::Claude,
            crate::chat::session::SwitchTarget {
                profile: "p-offline".into(),
                label: "Claude on Offline".into(),
            },
            Some("qwen3-coder".into()),
            None,
        );
        assert!(
            pump_until(ctx, 5, || asked.borrow().len() >= 2),
            "never rolled back: {:?}",
            asked.borrow()
        );
        assert_eq!(*asked.borrow(), [Some("p-offline".to_owned()), None]);
        assert_eq!(
            s.session.launched_profile(),
            None,
            "back on the thread's own: nothing the window could commit"
        );
        s.session.shutdown(false);
    });
}

/// Tests that a move whose key file cannot be written rolls back to the running agent.
#[test]
fn a_move_whose_key_file_cannot_be_written_rolls_back_to_the_running_agent() {
    in_loop(|ctx| {
        crate::agent_proc::TEST_KEY_ROOT
            .with(|r| *r.borrow_mut() = Some(Err("no runtime directory in this test".into())));
        let s = slow(Driver::Codex);
        let asked: Rc<RefCell<Vec<Option<String>>>> = Rc::default();
        let (asked_in, factory_log) = (asked.clone(), s.new_log.clone());
        s.session.set_adapter_factory(Rc::new(move |d, profile| {
            asked_in.borrow_mut().push(profile.map(str::to_owned));
            launch_of(FakeAdapter::boxed(d, &factory_log)).map(|mut launch| {
                if let Some(p) = profile {
                    launch.profile = Some(p.to_owned());
                    launch.env.env.push((
                        agent_core::provider::CLAUDE_KEY_VAR.into(),
                        "k-secret".into(),
                    ));
                }
                launch
            })
        }));
        s.session.switch_to(
            Driver::Claude,
            crate::chat::session::SwitchTarget {
                profile: "p-keyed".into(),
                label: "Claude on Gateway".into(),
            },
            Some("qwen3-coder".into()),
            None,
        );
        assert!(
            pump_until(ctx, 5, || asked.borrow().len() >= 2),
            "never rolled back: {:?}",
            asked.borrow()
        );
        assert_eq!(*asked.borrow(), [Some("p-keyed".to_owned()), None]);
        assert!(
            pump_until(ctx, 5, || s.session.status().driver == Driver::Codex
                && s.session
                    .inner
                    .proc
                    .borrow()
                    .as_ref()
                    .is_some_and(|p| p.is_alive())),
            "the previous agent is not up again"
        );
        assert!(has(
            &s.seen,
            |e| matches!(e, Event::Notice { text } | Event::Error { message: text }
            if text.contains("no runtime directory"))
        ));
        crate::agent_proc::TEST_KEY_ROOT.with(|r| *r.borrow_mut() = None);
        s.session.shutdown(false);
    });
}

/// Tests that a refused move leaves the running process on its own profile.
#[test]
fn a_refused_move_leaves_the_running_process_launched_on_its_own_profile() {
    in_loop(|ctx| {
        let s = slow(Driver::Local);
        let factory_log = s.new_log.clone();
        s.session
            .set_adapter_factory(Rc::new(move |d, profile| match profile {
                Some("p-c") => Err("p-c has no key".into()),
                _ => launch_of(FakeAdapter::boxed(d, &factory_log)).map(|mut launch| {
                    launch.profile = profile.map(str::to_owned);
                    launch
                }),
            }));
        let target = |profile: &str| crate::chat::session::SwitchTarget {
            profile: profile.into(),
            label: format!("Local Model Server on {profile}"),
        };
        s.session
            .switch_to(Driver::Local, target("p-b"), Some("qwen3:8b".into()), None);
        assert!(pump_until(ctx, 5, || s
            .session
            .launched_profile()
            .is_some()));
        assert_eq!(s.session.launched_profile().as_deref(), Some("p-b"));
        s.session
            .switch_to(Driver::Local, target("p-c"), Some("gemma3".into()), None);
        pump_until(ctx, 1, || false);
        assert_eq!(
            s.session.launched_profile().as_deref(),
            Some("p-b"),
            "the refused move to C changed nothing"
        );
        s.session.shutdown(false);
    });
}

/// Tests that a failed move rolls back onto the previous process's profile.
#[test]
fn a_failed_move_rolls_back_onto_the_profile_the_previous_process_ran_on() {
    in_loop(|ctx| {
        let s = slow(Driver::Local);
        let asked: Rc<RefCell<Vec<Option<String>>>> = Rc::default();
        let (asked_in, factory_log) = (asked.clone(), s.new_log.clone());
        s.session.set_adapter_factory(Rc::new(move |d, profile| {
            asked_in.borrow_mut().push(profile.map(str::to_owned));
            let adapter = if profile == Some("p-c") {
                FakeAdapter::unspawnable(d, &factory_log)
            } else {
                FakeAdapter::boxed(d, &factory_log)
            };
            launch_of(adapter).map(|mut launch| {
                launch.profile = profile.map(str::to_owned);
                launch
            })
        }));
        let target = |profile: &str| crate::chat::session::SwitchTarget {
            profile: profile.into(),
            label: format!("Local Model Server on {profile}"),
        };
        s.session
            .switch_to(Driver::Local, target("p-b"), Some("qwen3:8b".into()), None);
        assert!(pump_until(ctx, 5, || s
            .session
            .launched_profile()
            .is_some()));
        s.session
            .switch_to(Driver::Local, target("p-c"), Some("gemma3".into()), None);
        assert!(
            pump_until(ctx, 5, || asked.borrow().len() >= 3),
            "never rolled back: {:?}",
            asked.borrow()
        );
        assert_eq!(
            *asked.borrow(),
            [
                Some("p-b".to_owned()),
                Some("p-c".to_owned()),
                Some("p-b".to_owned())
            ]
        );
        assert_eq!(s.session.launched_profile().as_deref(), Some("p-b"));
        s.session.shutdown(false);
    });
}
