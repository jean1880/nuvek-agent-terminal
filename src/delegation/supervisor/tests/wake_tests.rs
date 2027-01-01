use super::root_tests::{root_session, Root};
use super::*;
use crate::chat::ChatBackend;
use agent_core::delegation::mailbox::MessageKind;
use agent_core::delegation::wake::WakePolicy;

mod wake_rules;

/// Starts a worker of `parent` on `task`, waking it as `wake` says.
async fn start(
    sup: &Rc<Supervisor>,
    parent: &WorkerId,
    task: &str,
    wake: Option<WakePolicy>,
    key: &str,
) -> WorkerId {
    let mut request = spawn_request(key);
    request.task = task.into();
    request.wake = wake;
    let worker = spawned(&sup.spawn_worker(parent, request).await.unwrap());
    pump_until(|| {
        let state = sup.state.borrow();
        let w = &state.workers[&worker];
        w.row.state == "running" || w.last_run.is_some()
    })
    .await;
    worker
}

/// Sends `kind` from `worker` to its parent.
async fn tell(sup: &Rc<Supervisor>, worker: &WorkerId, kind: MessageKind, key: &str) {
    let message = send_request(Target::Parent, "about the work", kind, key);
    sup.send_worker(worker, message).await.unwrap();
}

/// How many messages `parent` has not read.
fn unread(sup: &Rc<Supervisor>, parent: &WorkerId) -> u64 {
    let inbox = sup.services.handle.reader().delegation_inbox(parent, &[]);
    inbox.unwrap().unread.total
}

/// Waits until every look asked for so far is over, then looks once more.
async fn look(sup: &Rc<Supervisor>, parent: &WorkerId) {
    pump_until(|| !sup.state.borrow().wakes.contains(parent)).await;
    sup.wake_if_due(parent).await;
}

/// Checks that `root` has been woken `times` in all, and that nothing more wakes it.
async fn woken(sup: &Rc<Supervisor>, root: &WorkerId, r: &Root, times: usize, what: &str) {
    pump_until(|| r.wakes().len() >= times && r.idle()).await;
    look(sup, root).await;
    pump_until(|| r.idle()).await;
    look(sup, root).await;
    assert_eq!(r.wakes().len(), times, "{what}: {:#?}", r.wakes());
    assert_eq!(r.woken_notices(), times, "{what}");
}

#[test]
fn each_setting_wakes_an_idle_root_for_its_own_messages() {
    for (wake, finish, needs) in [
        (Some(WakePolicy::All), 1, 1),
        (Some(WakePolicy::NeedsMe), 0, 1),
        (None, 0, 1),
        (Some(WakePolicy::None), 0, 0),
    ] {
        in_context(async move {
            let (dir, sup, root) = harness();
            let r = root_session(&sup, dir.path(), &root).await;
            let mut times = 0;
            let case = |what: &str| format!("{what} under {wake:?}");

            let done = start(&sup, &root, "do it", wake, "done").await;
            pump_until(|| unread(&sup, &root) == 1).await;
            pump_until(|| sup.state.borrow().workers[&done].run.is_none()).await;
            times += finish;
            woken(&sup, &root, &r, times, &case("a finish")).await;

            let busy = start(&sup, &root, "hold", wake, "busy").await;
            tell(&sup, &busy, MessageKind::Report, "progress").await;
            woken(&sup, &root, &r, times, &case("a progress report")).await;
            tell(&sup, &busy, MessageKind::Question, "question").await;
            times += needs;
            woken(&sup, &root, &r, times, &case("a question")).await;
            tell(&sup, &busy, MessageKind::Blocked, "blocked").await;
            times += needs;
            woken(&sup, &root, &r, times, &case("a block")).await;

            start(&sup, &root, "[fail: it broke]", wake, "broke").await;
            pump_until(|| unread(&sup, &root) == 5).await;
            times += needs;
            woken(&sup, &root, &r, times, &case("a failure")).await;
            start(&sup, &root, "[fail: usage limit reached]", wake, "spent").await;
            pump_until(|| unread(&sup, &root) == 6).await;
            times += needs;
            woken(&sup, &root, &r, times, &case("a usage limit")).await;
            start(&sup, &root, "[die]", wake, "dies").await;
            pump_until(|| unread(&sup, &root) == 7).await;
            pump_until(|| !sup.state.borrow().roots[&root].revoking).await;
            times += needs;
            woken(&sup, &root, &r, times, &case("a dead process")).await;
            if let Some(last) = r.wakes().last() {
                assert!(last.contains("7 unread messages"), "{last}");
                assert!(last.contains("1 question from"), "{last}");
                assert!(!last.contains("about the work"), "a body was sent: {last}");
            }
            r.session.shutdown(false);
            stop(&sup).await;
        });
    }
}

#[test]
fn what_arrives_while_the_root_is_busy_wakes_it_once_after_its_turn() {
    in_context(async {
        let (dir, sup, root) = harness();
        let r = root_session(&sup, dir.path(), &root).await;
        r.hold();
        r.session.send_prompt("a long task");
        pump_until(|| r.user_turns() == 1).await;
        start(&sup, &root, "do it", Some(WakePolicy::All), "one").await;
        start(&sup, &root, "do it", Some(WakePolicy::All), "two").await;
        let asks = start(&sup, &root, "hold", None, "asks").await;
        tell(&sup, &asks, MessageKind::Question, "question").await;
        pump_until(|| unread(&sup, &root) == 3).await;
        look(&sup, &root).await;
        assert_eq!(r.user_turns(), 1, "nothing goes into a running turn");
        r.release();
        woken(&sup, &root, &r, 1, "three messages, one turn").await;
        assert!(
            r.wakes()[0].contains("3 unread messages"),
            "{:?}",
            r.wakes()
        );
        r.session.shutdown(false);
        stop(&sup).await;
    });
}

#[test]
fn what_the_root_read_in_its_turn_wakes_nobody() {
    in_context(async {
        let (dir, sup, root) = harness();
        let r = root_session(&sup, dir.path(), &root).await;
        connect(&sup, &root, ConnId(71)).await;
        let asks = start(&sup, &root, "hold", None, "asks").await;
        r.hold();
        r.session.send_prompt("a long task");
        pump_until(|| r.user_turns() == 1).await;
        tell(&sup, &asks, MessageKind::Question, "question").await;
        let read = ToolRequest::Read(ReadRequest::default());
        tool(&sup, ConnId(71), 1, read).await;
        pump_until(|| unread(&sup, &root) == 0).await;
        r.release();
        pump_until(|| r.idle()).await;
        woken(&sup, &root, &r, 0, "already read").await;
        r.session.shutdown(false);
        stop(&sup).await;
    });
}

#[test]
fn a_setting_changed_before_the_wake_is_sent_decides_it() {
    in_context(async {
        let (dir, sup, root) = harness();
        let r = root_session(&sup, dir.path(), &root).await;
        let asks = start(&sup, &root, "hold", Some(WakePolicy::All), "asks").await;
        let set = |wake, key: &str| {
            let mut r = instruction(&asks, "carry on", key);
            r.wake = Some(wake);
            r
        };
        let gate = Rc::new(std::cell::Cell::new(true));
        sup.state.borrow_mut().hold_wake = Some(gate.clone());
        tell(&sup, &asks, MessageKind::Question, "question").await;
        pump_until(|| sup.state.borrow().wakes.is_empty()).await;
        sup.send_worker(&root, set(WakePolicy::None, "quiet"))
            .await
            .unwrap();
        gate.set(false);
        woken(&sup, &root, &r, 0, "switched to none meanwhile").await;
        assert_eq!(unread(&sup, &root), 1, "it still counts");

        sup.send_worker(&root, set(WakePolicy::NeedsMe, "again"))
            .await
            .unwrap();
        sup.wake_parents();
        woken(&sup, &root, &r, 1, "switched back").await;
        r.session.shutdown(false);
        stop(&sup).await;
    });
}

#[test]
fn a_stopped_root_is_woken_only_after_the_user_speaks() {
    in_context(async {
        let (dir, sup, root) = harness();
        let r = root_session(&sup, dir.path(), &root).await;
        let asks = start(&sup, &root, "hold", None, "asks").await;
        r.session.interrupt();
        tell(&sup, &asks, MessageKind::Question, "question").await;
        look(&sup, &root).await;
        assert_eq!(r.user_turns(), 0, "the user stopped it");
        r.session.send_prompt("go on");
        pump_until(|| r.wakes().len() == 1).await;
        woken(&sup, &root, &r, 1, "after the user's own turn").await;
        assert_eq!(r.user_turns(), 2);
        r.session.shutdown(false);
        stop(&sup).await;
    });
}

#[test]
fn a_root_waiting_for_its_limit_is_woken_once_it_works_again() {
    in_context(async {
        let (dir, sup, root) = harness();
        let r = root_session(&sup, dir.path(), &root).await;
        let asks = start(&sup, &root, "hold", None, "asks").await;
        r.session.set_limit_wait(true);
        tell(&sup, &asks, MessageKind::Question, "question").await;
        look(&sup, &root).await;
        assert_eq!(r.user_turns(), 0, "it waits for its limit");
        r.session.continue_after_limit();
        r.session.set_limit_wait(false);
        pump_until(|| r.user_turns() == 2).await;
        assert!(r.wakes()[0].contains("usage limit has reset"));
        assert!(r.wakes()[1].contains("1 unread message"));
        r.session.shutdown(false);
        stop(&sup).await;
    });
}

/// Checks that a look held since before the root read its messages starts no turn.
#[test]
fn a_look_that_began_before_the_messages_were_read_wakes_nobody() {
    in_context(async {
        let (dir, sup, root) = harness();
        let r = root_session(&sup, dir.path(), &root).await;
        connect(&sup, &root, ConnId(72)).await;
        let asks = start(&sup, &root, "hold", None, "asks").await;
        r.hold();
        r.session.send_prompt("a long task");
        pump_until(|| r.user_turns() == 1).await;
        let gate = Rc::new(std::cell::Cell::new(true));
        sup.state.borrow_mut().hold_wake = Some(gate.clone());
        tell(&sup, &asks, MessageKind::Question, "question").await;
        pump_until(|| Rc::strong_count(&gate) == 3).await;
        sup.state.borrow_mut().hold_wake = None;
        let read = ToolRequest::Read(ReadRequest::default());
        tool(&sup, ConnId(72), 1, read).await;
        pump_until(|| unread(&sup, &root) == 0).await;
        r.release();
        pump_until(|| r.idle()).await;
        look(&sup, &root).await;
        assert_eq!(r.user_turns(), 1, "the later look found nothing");
        gate.set(false);
        pump_until(|| Rc::strong_count(&gate) == 1).await;
        woken(&sup, &root, &r, 0, "the earlier look is stale").await;
        r.session.shutdown(false);
        stop(&sup).await;
    });
}

/// Checks that a stop, a setting or a read while a worker's process is prepared ends its wake.
#[test]
fn a_worker_is_not_woken_for_what_changed_while_its_process_was_prepared() {
    for change in ["stop", "setting", "read", "nothing"] {
        in_context(async move {
            let (dir, sup, root) = harness();
            let r = root_session(&sup, dir.path(), &root).await;
            let lead = start(&sup, &root, "do it", None, "lead").await;
            let hand = start(&sup, &lead, "do it", None, "hand").await;
            for w in [&lead, &hand] {
                pump_until(|| sup.state.borrow().workers[w].row.state == "completed").await;
            }
            let session = sup.state.borrow().workers[&lead].session().unwrap();
            session.shutdown(true);
            pump_until(|| sup.state.borrow().workers[&lead].generations.is_empty()).await;
            pump_until(|| !sup.state.borrow().roots[&root].revoking).await;
            let gate = Rc::new(std::cell::Cell::new(true));
            sup.state.borrow_mut().hold_wake_delivery = Some(gate.clone());
            tell(&sup, &hand, MessageKind::Question, "question").await;
            pump_until(|| sup.state.borrow().workers[&lead].dispatching).await;
            match change {
                "stop" => r.session.interrupt(),
                "setting" => {
                    let mut quiet = instruction(&hand, "carry on", "quiet");
                    quiet.wake = Some(WakePolicy::None);
                    sup.send_worker(&lead, quiet).await.unwrap();
                }
                "read" => {
                    let reader = sup.services.handle.reader();
                    let inbox = reader.delegation_inbox(&lead, &[]).unwrap();
                    let ids: Vec<_> = inbox
                        .unread
                        .messages
                        .into_iter()
                        .map(|m| m.message_id)
                        .collect();
                    reader.mark_delegation_presented(&lead, &ids).unwrap();
                    sup.notify_reports(&lead);
                }
                _ => {}
            }
            gate.set(false);
            pump_until(|| !sup.state.borrow().workers[&lead].dispatching).await;
            if change == "nothing" {
                pump_until(|| worker_wakes(dir.path()) == 1).await;
            } else {
                look(&sup, &lead).await;
                pump_until(|| !sup.state.borrow().workers[&lead].dispatching).await;
                look(&sup, &lead).await;
                assert_eq!(worker_wakes(dir.path()), 0, "{change}");
                assert!(sup.state.borrow().workers[&lead].run.is_none(), "{change}");
            }
            r.session.shutdown(false);
            stop(&sup).await;
        });
    }
}

/// Checks that a root its limit stopped, waiting for nothing, is left alone until the user speaks.
#[test]
fn a_root_stopped_by_its_limit_is_not_woken_until_the_user_speaks() {
    in_context(async {
        let (dir, sup, root) = harness();
        let r = root_session(&sup, dir.path(), &root).await;
        let asks = start(&sup, &root, "hold", None, "asks").await;
        r.limit(true);
        r.session.send_prompt("a long task");
        pump_until(|| r.user_turns() == 1 && r.idle()).await;
        tell(&sup, &asks, MessageKind::Question, "question").await;
        look(&sup, &root).await;
        assert_eq!(r.user_turns(), 1, "its limit still holds");
        assert_eq!(unread(&sup, &root), 1);
        r.limit(false);
        r.session.send_prompt("go on");
        woken(&sup, &root, &r, 1, "after the user's own turn").await;
        r.session.shutdown(false);
        stop(&sup).await;
    });
}

#[test]
fn a_root_closed_while_its_messages_are_read_is_left_alone() {
    in_context(async {
        let (dir, sup, root) = harness();
        let r = root_session(&sup, dir.path(), &root).await;
        let asks = start(&sup, &root, "hold", None, "asks").await;
        let gate = Rc::new(std::cell::Cell::new(true));
        sup.state.borrow_mut().hold_wake = Some(gate.clone());
        tell(&sup, &asks, MessageKind::Question, "question").await;
        pump_until(|| sup.state.borrow().wakes.is_empty()).await;
        let thread = sup.state.borrow().roots[&root].row.root_thread_id.clone();
        sup.root_closing(&thread);
        gate.set(false);
        look(&sup, &root).await;
        assert_eq!(r.user_turns(), 0);
        assert_eq!(r.woken_notices(), 0);
        r.session.shutdown(false);
        stop(&sup).await;
    });
}

#[test]
fn a_thread_that_is_not_open_is_woken_when_it_opens() {
    in_context(async {
        let (dir, sup, root) = harness();
        let asks = start(&sup, &root, "hold", None, "asks").await;
        tell(&sup, &asks, MessageKind::Question, "question").await;
        look(&sup, &root).await;
        assert_eq!(sup.state.borrow().workers[&root].row.woken_seq, 0);
        let r = root_session(&sup, dir.path(), &root).await;
        woken(&sup, &root, &r, 1, "read again from the store").await;
        let stored = sup.services.handle.reader();
        let row = stored.delegation_worker(root.as_str()).unwrap().unwrap();
        assert!(row.woken_seq > 0, "a restart does not wake it again");
        r.session.shutdown(false);
        stop(&sup).await;
    });
}

/// The wake prompts the scripted workers were sent.
fn worker_wakes(dir: &std::path::Path) -> usize {
    let frames = std::fs::read_to_string(dir.join("frames.ndjson")).unwrap_or_default();
    let sent = frames.lines().filter(|l| l.contains("\"dir\": \"in\""));
    sent.filter(|l| l.contains("from your workers")).count()
}

#[test]
fn a_worker_is_woken_by_its_own_child_after_its_run_and_reports_what_it_did() {
    in_context(async {
        let (dir, sup, root) = harness();
        let r = root_session(&sup, dir.path(), &root).await;
        let lead = start(&sup, &root, "[until go]", None, "lead").await;
        let hand = start(&sup, &lead, "hold", None, "hand").await;
        tell(&sup, &hand, MessageKind::Question, "question").await;
        look(&sup, &lead).await;
        assert_eq!(worker_wakes(dir.path()), 0, "its run goes on");
        std::fs::write(dir.path().join("go"), "").unwrap();
        pump_until(|| unread(&sup, &root) == 2).await;
        pump_until(|| sup.state.borrow().workers[&lead].run.is_none()).await;
        look(&sup, &lead).await;
        look(&sup, &lead).await;
        assert_eq!(worker_wakes(dir.path()), 1);
        assert_eq!(
            unread(&sup, &root),
            2,
            "its task and what it did when woken"
        );
        let stored = sup.services.handle.reader();
        let row = stored.delegation_worker(lead.as_str()).unwrap().unwrap();
        assert!(row.woken_seq > 0);
        woken(&sup, &root, &r, 0, "the root asked for no finishes").await;
        r.session.shutdown(false);
        stop(&sup).await;
    });
}

#[test]
fn a_cancelled_worker_and_one_under_a_stopped_root_are_not_woken() {
    in_context(async {
        let (dir, sup, root) = harness();
        let r = root_session(&sup, dir.path(), &root).await;
        let lead = start(&sup, &root, "hold", None, "lead").await;
        let hand = start(&sup, &lead, "do it", None, "hand").await;
        pump_until(|| sup.state.borrow().workers[&hand].run.is_none()).await;
        let run = sup.state.borrow().workers[&lead].run.clone().unwrap();
        sup.cancel_bound_run(&lead, &run, "Delegated run cancelled");
        pump_until(|| sup.state.borrow().workers[&lead].run.is_none()).await;
        tell(&sup, &hand, MessageKind::Question, "question").await;
        look(&sup, &lead).await;
        assert_eq!(worker_wakes(dir.path()), 0, "cancelled");

        let idle = start(&sup, &root, "do it", None, "idle").await;
        let help = start(&sup, &idle, "do it", None, "help").await;
        for w in [&idle, &help] {
            pump_until(|| sup.state.borrow().workers[w].row.state == "completed").await;
        }
        r.session.interrupt();
        tell(&sup, &help, MessageKind::Question, "help").await;
        look(&sup, &idle).await;
        assert_eq!(worker_wakes(dir.path()), 0, "the user stopped the thread");
        r.session.shutdown(false);
        stop(&sup).await;
    });
}

#[test]
fn a_wake_that_was_overtaken_is_tried_again_and_a_failed_one_is_not() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let source = crate::delegation::seam::InputSource::Wake {
            notice: "woken".into(),
            seq: 9,
            moves: 0,
        };
        let seq = || sup.state.borrow().workers[&root].row.woken_seq;
        for (code, left) in [
            (ErrorCode::ProviderUnavailable, 9),
            (ErrorCode::StaleEpoch, 8),
        ] {
            let set = |w: &mut WorkerRt| w.row.woken_seq = 9;
            set(sup.state.borrow_mut().workers.get_mut(&root).unwrap());
            sup.wake_undelivered(&root, &source, &error(code, "refused"));
            assert_eq!(seq(), left);
        }
        stop(&sup).await;
    });
}
