use super::fault_tests::codex_recording;
use super::simulator::Replay;
use super::*;

/// Ends the agent's process with `code`.
fn end(session: &ChatSession, code: Option<i32>) {
    let generation = session.inner.generation.get();
    session.inner.on_exit(generation, code);
}

/// The messages that wait in the thread's queue.
fn waiting(session: &ChatSession) -> Vec<String> {
    let queue = session.inner.queued_prompts.borrow();
    queue.iter().map(|queued| queued.text.clone()).collect()
}

/// Whether the chat says that `count` messages are kept.
fn says_kept(seen: &Seen, count: usize) -> bool {
    let start = match count {
        1 => "Your message did not reach the agent.".to_owned(),
        _ => format!("Your {count} messages did not reach the agent."),
    };
    has(
        seen,
        |event| matches!(event, Event::Notice { text } if text.starts_with(&start)),
    )
}

/// Runs `test` on a Codex session whose thread has not started.
fn before_the_thread(test: impl FnOnce(&Replay)) {
    in_loop(|ctx| {
        let codex = codex_recording();
        let replay = Replay::of_claude(ctx, &codex);
        replay.settle();
        test(&replay);
    });
}

#[test]
fn messages_codex_never_got_go_once_and_in_order_after_a_crash() {
    before_the_thread(|replay| {
        replay.session.send_prompt("one");
        replay.session.steer_prompt("two");
        end(&replay.session, Some(1));
        assert_eq!(waiting(&replay.session), ["one", "two"]);
        assert!(says_kept(&replay.seen, 2));
        replay.advance(Duration::from_secs(3));
        assert_eq!(replay.launches().len(), 2);
        assert_eq!(waiting(&replay.session), ["two"]);
        assert_eq!((replay.deliveries("one"), replay.deliveries("two")), (1, 0));
        replay.play_to_end();
        replay.settle();
        assert_eq!((replay.deliveries("one"), replay.deliveries("two")), (1, 1));
        assert!(waiting(&replay.session).is_empty());
    });
}

#[test]
fn a_command_result_goes_once_with_the_message_codex_never_got() {
    use agent_core::shell_line::{message_with_results, unsent_results};
    before_the_thread(|replay| {
        let session = &replay.session;
        session.inner.open.borrow_mut().cwd = "/".to_owned();
        session.run_shell_line("echo seen").expect("started");
        let ended = || {
            replay.settle();
            !session.shell_line_running()
        };
        assert!(pump_until(&glib::MainContext::default(), 20, ended));
        let owed = || {
            let stored = replay.stored();
            unsent_results(stored.iter().map(|(_, event)| event))
        };
        let results = owed();
        assert_eq!(results.len(), 1);
        let told = message_with_results(&results, "one");
        session.send_input(&PromptInput::typed("one"));
        end(session, Some(1));
        assert_eq!(waiting(session), ["one"]);
        assert_eq!((replay.deliveries(&told), owed().len()), (0, 1));
        replay.advance(Duration::from_secs(3));
        replay.play_to_end();
        replay.settle();
        assert_eq!(replay.launches().len(), 2);
        assert_eq!((replay.deliveries(&told), replay.deliveries("one")), (1, 0));
        assert!(owed().is_empty(), "the turn took it");
    });
}

#[test]
fn a_message_codex_never_got_goes_once_after_a_restart_by_the_user() {
    before_the_thread(|replay| {
        replay.session.send_prompt("one");
        replay.session.reload_session();
        replay.play_to_end();
        assert_eq!(replay.launches().len(), 2);
        assert_eq!(replay.deliveries("one"), 1);
        assert!(waiting(&replay.session).is_empty());
    });
}

#[test]
fn a_message_codex_got_is_not_sent_again() {
    before_the_thread(|replay| {
        replay.session.send_prompt("one");
        replay.advance(Duration::from_secs(1));
        assert_eq!(replay.deliveries("one"), 1);
        end(&replay.session, Some(1));
        assert!(waiting(&replay.session).is_empty());
        replay.advance(Duration::from_secs(3));
        assert_eq!(replay.launches().len(), 2);
        assert_eq!(replay.deliveries("one"), 1);
    });
}

#[test]
fn a_message_that_cannot_be_sent_waits_and_can_be_taken_back() {
    for stopped in [false, true] {
        before_the_thread(|replay| {
            let input = PromptInput {
                text: "one".into(),
                images: vec![staged('a')],
                typed: false,
                may_run: false,
            };
            replay.session.send_input(&input);
            if stopped {
                replay.session.interrupt();
            }
            end(&replay.session, Some(i32::from(stopped)));
            replay.advance(Duration::from_secs(60));
            assert_eq!(replay.launches().len(), 1);
            assert!(says_kept(&replay.seen, 1));
            let (_, back) = replay.session.pop_queued_input().expect("the message");
            assert_eq!((back.text.as_str(), back.images.len()), ("one", 1));
            replay.session.send_prompt("another");
            replay.play_to_end();
            assert_eq!(replay.deliveries("one"), 0);
            assert_eq!(replay.deliveries("another"), 1);
        });
    }
}

#[test]
fn a_message_waits_when_codex_refuses_to_start_its_thread() {
    before_the_thread(|replay| {
        replay.session.send_prompt("one");
        let refusal = r#"{"id":2,"error":{"message":"not now"}}"#;
        let generation = replay.session.inner.generation.get();
        replay.session.inner.on_line(generation, refusal, false);
        assert_eq!(waiting(&replay.session), ["one"]);
        assert!(says_kept(&replay.seen, 1));
        assert!(!replay.session.status().running_turn);
        replay.session.reload_session();
        replay.play_to_end();
        assert_eq!(replay.deliveries("one"), 1);
    });
}

#[test]
fn a_prompt_of_the_app_is_not_lost_beside_a_message_of_the_user() {
    before_the_thread(|replay| {
        assert!(replay.session.inner.dispatch_in_flight("own", None, &[]));
        replay.session.steer_prompt("one");
        end(&replay.session, Some(1));
        replay.advance(Duration::from_secs(3));
        assert_eq!((replay.deliveries("own"), replay.deliveries("one")), (1, 1));
        end(&replay.session, Some(1));
        assert!(waiting(&replay.session).is_empty());
    });
}

#[test]
fn a_switch_carries_a_message_codex_never_got_and_gives_it_back_if_it_fails() {
    in_loop(|ctx| {
        let codex = codex_recording();
        let replay = Replay::of_claude(ctx, &codex);
        let session = &replay.session;
        let log: Log = Rc::default();
        let factory_log = log.clone();
        session.set_adapter_factory(Rc::new(move |driver, _| {
            launch_of(FakeAdapter::writing_with_open_turn(driver, &factory_log))
        }));
        replay.settle();
        session.send_prompt("one");
        session.switch(Driver::Claude, Some("sonnet".into()), None);
        assert!(pump_until(ctx, 5, || !prompts(&log).is_empty()));
        let sent = prompts(&log);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].contains("one"), "{sent:?}");
        assert!(waiting(session).is_empty());
        end(session, Some(1));
        assert_eq!(session.status().driver, Driver::Codex);
        let back = waiting(session);
        assert_eq!(back.iter().filter(|text| *text == "one").count(), 1);
    });
}

/// The saved notices about messages that did not reach the agent.
fn saved_notices(replay: &Replay) -> Vec<String> {
    let notices = replay
        .stored()
        .into_iter()
        .filter_map(|(_, saved)| match saved.event {
            Event::Notice { text } if text.contains("did not reach the agent") => Some(text),
            _ => None,
        });
    notices.collect()
}

#[test]
fn a_close_before_the_thread_starts_says_the_messages_were_not_kept() {
    for (messages, said) in [
        (
            vec!["one"],
            "Your message did not reach the agent, and was not kept when the thread closed. Send \
             it again.",
        ),
        (
            vec!["one", "two"],
            "Your 2 messages did not reach the agent, and were not kept when the thread closed. \
             Send them again.",
        ),
    ] {
        before_the_thread(|replay| {
            for message in &messages {
                replay.session.steer_prompt(message);
            }
            replay.session.shutdown(false);
            assert_eq!(saved_notices(replay), [said]);
            replay.session.shutdown(false);
            assert_eq!(saved_notices(replay), [said]);
        });
    }
}

#[test]
fn a_kept_message_makes_a_close_ask_and_the_closed_thread_takes_the_promise_back() {
    before_the_thread(|replay| {
        assert!(!replay.session.has_unsent_held());
        replay.session.send_prompt("one");
        replay.session.interrupt();
        end(&replay.session, Some(1));
        assert!(!replay.session.status().running_turn);
        assert!(replay.session.has_unsent_held());
        replay.session.shutdown(false);
        let notices = saved_notices(replay);
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(notices[0].contains("It is kept"), "{notices:?}");
        assert!(notices[1].contains("was not kept"), "{notices:?}");
    });
}

#[test]
fn a_message_taken_back_leaves_nothing_to_ask_or_say_at_a_close() {
    before_the_thread(|replay| {
        replay.session.send_prompt("one");
        replay.session.interrupt();
        end(&replay.session, Some(1));
        assert!(replay.session.pop_queued_input().is_some());
        assert!(!replay.session.has_unsent_held());
        replay.session.shutdown(false);
        assert_eq!(saved_notices(replay).len(), 1);
    });
}
