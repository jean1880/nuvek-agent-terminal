use super::faults::{chosen, Fault, FaultKind};
use super::simulator::{keep_panics, panics_elsewhere, steps, Replay, Run, Step};
use super::*;
use crate::testutil::seeds::{fewest, number, Failure};
use serde_json::json;

const RECORDING: &str =
    include_str!("../../../../crates/agent-core/tests/fixtures/claude-turn-approval.ndjson");
const LAST_WORDS: &str = "Done. Added `subtract(a, b)` function to calc.py directly below `add`.";
const STOPPED_BEFORE_THE_CODEX_THREAD_STARTS: [u64; 24] = [
    235, 278, 735, 880, 991, 1370, 1409, 1548, 1579, 1597, 1779, 1923, 1982, 2052, 2085, 2461,
    2587, 3135, 3260, 3366, 4301, 4380, 4674, 4876,
];

/// The place of the first recorded line that holds every one of `words`.
fn step_of(words: &[&str]) -> usize {
    steps(RECORDING)
        .iter()
        .position(|step| words.iter().all(|word| step.line().contains(word)))
        .unwrap_or_else(|| panic!("no recorded line holds {words:?}"))
}

/// Runs the recording with one fault in the first start.
fn under(step: usize, kind: FaultKind) -> Run {
    played(RECORDING, step, kind)
}

/// Runs `recording` with one fault in the first start, and checks that it fired and broke no rule.
fn played(recording: &str, step: usize, kind: FaultKind) -> Run {
    let fault = Fault {
        launch: 0,
        step,
        kind,
    };
    let run = Replay::run(recording, std::slice::from_ref(&fault)).expect("a run that settles");
    assert_eq!(run.fired, [fault]);
    assert_eq!(run.unknown(&[]), None);
    run
}

/// The recorded Codex turn, asking for a command the app checks before it shows the card.
pub(super) fn codex_recording() -> String {
    include_str!("../../../../crates/agent-core/tests/fixtures/codex-synthetic-turn.ndjson")
        .replace("ls -la", "git status")
}

/// The `count` seeds from `first` on, which is at least one.
fn seeds(first: u64, count: u64) -> std::ops::Range<u64> {
    assert!(count > 0, "no seeds to run: FAULT_SEEDS is 0");
    first..first.checked_add(count).expect("seeds that exist")
}

/// The exact failures known of a seed.
type Known = fn(u64) -> &'static [&'static str];

/// Runs each of `seeds` on every core, and returns the fewest faults each needs to fail unknown.
fn failures(recording: &str, seeds: std::ops::Range<u64>, known: Known) -> Vec<String> {
    let steps = steps(recording);
    let next = std::sync::atomic::AtomicU64::new(seeds.start);
    let untouched = std::sync::atomic::AtomicU64::new(0);
    let failed = std::sync::Mutex::new(Vec::new());
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    std::thread::scope(|scope| {
        for _ in 0..cores {
            scope.spawn(|| loop {
                let seed = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if seed >= seeds.end {
                    return;
                }
                let faults = chosen(seed, &steps);
                let judged = |faults: &[Fault]| -> Result<Run, Failure> {
                    let run = Replay::run(recording, faults)?;
                    let unknown = run.unknown(known(seed)).cloned();
                    unknown.map_or(Ok(run), Err)
                };
                match judged(&faults) {
                    Ok(run) if run.fired.is_empty() => {
                        untouched.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Ok(_) => {}
                    Err(why) => {
                        let all = faults.len();
                        let again = |faults: &[Fault]| judged(faults).map(|_| ());
                        let (faults, why) = fewest(faults, why, again);
                        let few = faults.len();
                        let faults = serde_json::to_string(&faults).expect("the faults");
                        let failure =
                            format!("seed {seed}: {why}\n  {few} of its {all} faults: {faults}");
                        eprintln!("{failure}");
                        failed.lock().expect("the failures").push(failure);
                    }
                }
            });
        }
    });
    let untouched = untouched.into_inner();
    eprintln!("no fault fired in {untouched} of the runs that passed, of seeds {seeds:?}");
    let mut failed = failed.into_inner().expect("the failures");
    let elsewhere = panics_elsewhere().into_iter();
    failed.extend(elsewhere.map(|panic| format!("a worker thread panicked: {panic}")));
    failed
}

/// Checks that `recording` under the faults of each seed breaks no rule but as `known`.
fn keeps_every_rule(recording: &str, known: Known) {
    let seeds = seeds(number("FAULT_FROM", 1), number("FAULT_SEEDS", 40));
    let failed = failures(recording, seeds.clone(), known);
    assert!(
        failed.is_empty(),
        "{} of seeds {seeds:?} failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

#[test]
fn a_claude_session_keeps_every_rule_under_the_faults_of_each_seed() {
    keeps_every_rule(RECORDING, |_| &[]);
}

#[test]
fn a_codex_session_keeps_every_rule_under_the_faults_of_each_seed() {
    keeps_every_rule(&codex_recording(), |_| &[]);
}

#[test]
fn a_message_sent_before_the_codex_thread_starts_outlives_a_restart() {
    let codex = codex_recording();
    let steps = steps(&codex);
    for seed in STOPPED_BEFORE_THE_CODEX_THREAD_STARTS {
        let run = Replay::run(&codex, &chosen(seed, &steps)).expect("a run that settles");
        assert_eq!(run.unknown(&[]), None, "seed {seed}");
    }
}

/// Calls `body` with a Claude and a Codex session whose agent hangs in the middle of its turn.
fn with_hung_agents(body: impl Fn(&Replay)) {
    let codex = codex_recording();
    let codex_step = place(&codex, |step| step.line().contains("summaryTextDelta"));
    for (recording, step) in [(RECORDING, step_of(&["text_delta"])), (&codex, codex_step)] {
        let hang = Fault {
            launch: 0,
            step,
            kind: FaultKind::Hang,
        };
        in_loop(|ctx| {
            let replay = Replay::with_faults(ctx, recording, &[hang]);
            replay.play_until_silent();
            assert!(replay.session.status().running_turn);
            assert_eq!(replay.session.lifecycle().stop_asked, None);
            body(&replay);
        });
    }
}

#[test]
fn an_agent_that_does_not_answer_stop_runs_until_the_user_ends_it() {
    with_hung_agents(|replay| {
        let asked = || replay.session.lifecycle().stop_asked;
        replay.session.interrupt();
        replay.settle();
        let first = asked();
        assert!(first.is_some(), "the app says that Stop was asked for");
        replay.session.interrupt();
        assert_eq!(asked(), first, "a second Stop keeps the time of the first");
        replay.advance(Duration::from_secs(60 * 60 * 24 * 30));
        let status = replay.session.status();
        assert!(status.alive && status.running_turn, "the app ends nothing");
        assert_eq!(replay.launches().len(), 1);
        assert_eq!(asked(), first);

        replay.session.end_unanswered();
        replay.settle();
        let status = replay.session.status();
        assert!(!status.alive && !status.running_turn);
        assert_eq!(asked(), None);
        let agent = replay.session.driver().info().label;
        let why = format!("You ended {agent} because it had not answered Stop.");
        let end = Some((TurnState::Interrupted, Some(why)));
        assert_eq!(replay.newest_turn_end(), end);
        replay.advance(Duration::from_secs(60 * 60));
        assert_eq!(replay.launches().len(), 1, "nothing starts it again");
    });
}

#[test]
fn a_command_the_user_runs_neither_answers_a_stop_nor_ends_with_the_agent() {
    with_hung_agents(|replay| {
        let session = &replay.session;
        let asked = || session.lifecycle().stop_asked;
        session.interrupt();
        replay.settle();
        let first = asked();
        assert!(first.is_some());
        session.inner.open.borrow_mut().cwd = "/".to_owned();
        session.run_shell_line("echo quick").expect("started");
        session.run_shell_line("sleep 600").expect("started");
        let one_ended = || {
            replay.settle();
            session.shell_watches().len() == 1
        };
        assert!(pump_until(&glib::MainContext::default(), 20, one_ended));
        assert_eq!(asked(), first, "the agent is still to answer");
        session.end_unanswered();
        replay.settle();
        assert!(!session.status().alive && asked().is_none());
        assert!(session.shell_line_running(), "it is the user's, not its");
        session.shutdown(false);
        assert!(!session.shell_line_running());
    });
}

#[test]
fn a_message_after_an_unanswered_stop_goes_on_in_the_same_conversation() {
    with_hung_agents(|replay| {
        replay.session.interrupt();
        replay.session.end_unanswered();
        let native = replay.session.inner.state.borrow().native_id.clone();
        assert!(native.is_some());
        let text = replay.say("Go on.");
        replay.play_to_end();
        assert_eq!(replay.launches().len(), 2);
        assert_eq!(replay.session.inner.open.borrow().resume, native);
        assert_eq!(replay.session.inner.state.borrow().native_id, native);
        assert_eq!(replay.deliveries(&text), 1);
        let end = replay.newest_turn_end();
        assert_eq!(end, Some((TurnState::Completed, None)));
    });
}

#[test]
fn only_the_answer_to_a_stop_takes_it_back() {
    in_loop(|ctx| {
        let hang = Fault {
            launch: 0,
            step: step_of(&["text_delta"]),
            kind: FaultKind::Hang,
        };
        let replay = Replay::with_faults(ctx, RECORDING, &[hang]);
        replay.play_until_silent();
        replay.session.interrupt();
        let asked = || replay.session.lifecycle().stop_asked.is_some();
        let request = replay.session.inner.adapter.borrow().interrupt_request();
        let request = request.expect("the id of the interrupt");
        let answer = |id: &str| {
            let (ok, error) = (None, Some("not now".to_owned()));
            let answer = Envelope::new(Event::ControlResult { ok, error });
            replay.session.inner.emit(answer.request(id));
        };
        answer("another-request");
        assert!(asked());
        answer(&request);
        assert!(!asked());
        replay.session.end_unanswered();
        replay.settle();
        assert!(
            replay.session.status().alive,
            "an agent that answered is not ended"
        );
    });
}

#[test]
fn an_answer_to_stop_takes_it_back_while_the_turn_goes_on() {
    for refused in [false, true] {
        with_hung_agents(|replay| {
            replay.session.interrupt();
            replay.settle();
            assert!(replay.session.lifecycle().stop_asked.is_some());
            let mut answer = replay.answer_to_stop();
            if refused && answer["id"].is_number() {
                answer = json!({"id": answer["id"], "error": {"code": -32600, "message": "no"}});
            } else if refused {
                answer["response"]["subtype"] = json!("error");
                answer["response"]["error"] = json!("no");
            }
            replay.print(&answer.to_string());
            assert_eq!(replay.session.lifecycle().stop_asked, None, "{answer}");
            let status = replay.session.status();
            assert!(status.alive && status.running_turn);
        });
    }
}

#[test]
fn a_late_answer_to_an_older_stop_leaves_a_stop_from_a_card_unanswered() {
    in_loop(|ctx| {
        let hang = Fault {
            launch: 0,
            step: step_of(&["text_delta"]),
            kind: FaultKind::Hang,
        };
        let replay = Replay::with_faults(ctx, RECORDING, &[hang]);
        replay.play_until_silent();
        let asked = || replay.session.lifecycle().stop_asked.is_some();
        replay.session.interrupt();
        replay.settle();
        let late = replay.answer_to_stop();
        let ended =
            json!({"type": "result", "subtype": "error_during_execution", "is_error": true});
        replay.print(&ended.to_string());
        assert!(!asked() && !replay.session.status().running_turn);

        replay.say("Go on.");
        let recorded = steps(RECORDING);
        replay.print(&recorded[step_of(&["\"subtype\":\"init\""])].line());
        let card = json!({"type": "control_request", "request_id": "card", "request": {
            "subtype": "can_use_tool", "tool_name": "Edit", "tool_use_id": "edit",
            "input": {"file_path": "/work/repo/calc.py", "old_string": "a", "new_string": "b"}}});
        replay.print(&card.to_string());
        assert!(replay.session.status().running_turn && !asked());
        replay.session.respond_approval("card", Decision::Cancel);
        replay.settle();
        assert!(asked());
        replay.print(&late.to_string());
        assert!(asked(), "the answer was to the older Stop");
        replay.print(&ended.to_string());
        assert!(!asked());
    });
}

/// The first step of `recording` that `fits`.
fn place(recording: &str, fits: impl Fn(&Step) -> bool) -> usize {
    let place = steps(recording).iter().position(fits);
    place.expect("a recorded step that fits")
}

/// The lines of `recording` up to the first that holds `word`.
fn up_to(recording: &str, word: &str) -> String {
    let last = recording.lines().position(|line| line.contains(word));
    let count = last.expect("a recorded line that holds the word") + 1;
    let kept: Vec<&str> = recording.lines().take(count).collect();
    kept.join("\n")
}

#[test]
fn stop_ends_the_turn_of_an_agent_that_answers() {
    let claude = up_to(RECORDING, "text_delta");
    let codex = up_to(&codex_recording(), "summaryTextDelta");
    for recording in [claude, codex] {
        in_loop(|ctx| {
            let replay = Replay::of_claude(ctx, &recording);
            replay.play_to_end();
            assert!(replay.session.status().running_turn);
            replay.session.interrupt();
            assert!(replay.session.lifecycle().stop_asked.is_some());
            replay.settle();
            assert_eq!(replay.session.lifecycle().stop_asked, None);
            assert!(!replay.session.status().running_turn);
            let ended = r#""state":"interrupted""#;
            assert!(replay.transcript().contains(ended));
        });
    }
}

#[test]
fn a_message_codex_refuses_is_held_and_sent_once_it_starts_again() {
    let codex = codex_recording();
    let step = place(&codex, |step| step.line().contains("forkedFromId"));
    let run = played(&codex, step, FaultKind::RefusedStart);
    assert_eq!(run.launches, 2);
    assert!(run.transcript.contains("One file: a.txt."));
}

#[test]
fn a_card_shown_when_codex_ends_is_taken_back() {
    let codex = codex_recording();
    let step = place(&codex, Step::expects_an_answer);
    let run = played(
        &codex,
        step,
        FaultKind::ExitAfter {
            by_ms: 1,
            code: None,
        },
    );
    let of_the_first = |event: &str| {
        let mut shown = run.transcript.lines();
        shown.any(|line| line.contains(event) && !line.contains("launch-1"))
    };
    assert!(of_the_first("approval_requested"), "{}", run.transcript);
    assert!(of_the_first("approval_expired"), "{}", run.transcript);
}

#[test]
fn a_recorded_codex_turn_is_played_to_its_end() {
    let run = Replay::run(&codex_recording(), &[]).expect("a run that settles");
    assert_eq!(run.launches, 1);
    assert!(run.transcript.contains("One file: a.txt."));
    assert!(run.transcript.contains(r#""decision":"allow""#));
}

#[test]
fn a_panic_on_a_worker_thread_is_not_lost() {
    keep_panics();
    let worker = std::thread::spawn(|| panic!("on a worker thread"));
    assert!(worker.join().is_err());
    let panics = panics_elsewhere();
    assert_eq!(panics.len(), 1);
    assert!(panics[0].name.ends_with("on a worker thread"), "{panics:?}");
}

#[test]
fn a_seed_and_its_list_of_faults_each_give_the_same_run() {
    let steps = steps(RECORDING);
    for seed in 1..=10 {
        let faults = chosen(seed, &steps);
        assert_eq!(chosen(seed, &steps), faults);
        let written = serde_json::to_string(&faults).expect("the faults");
        let read: Vec<Fault> = serde_json::from_str(&written).expect("the faults again");
        let run = Replay::run(RECORDING, &faults);
        assert_eq!(Replay::run(RECORDING, &read), run, "seed {seed}: {written}");
    }
}

#[test]
#[should_panic(expected = "no seeds to run")]
fn an_empty_range_of_seeds_is_refused() {
    seeds(1, 0);
}

#[test]
fn a_turn_that_never_ends_without_a_fault_is_a_failure() {
    let cut: Vec<&str> = RECORDING
        .lines()
        .filter(|line| !line.contains(r#""type":"result""#))
        .collect();
    assert!(cut.len() < RECORDING.lines().count());
    let failure = Replay::run(&cut.join("\n"), &[]).expect_err("a stuck session");
    assert_eq!(failure.name, "stuck without a cause", "{failure}");
}

#[test]
fn seeds_fire_every_fault() {
    let codex = codex_recording();
    let all: Vec<Fault> = [RECORDING, &codex]
        .into_iter()
        .flat_map(|recording| {
            let steps = steps(recording);
            (1..=40).filter_map(move |seed| Replay::run(recording, &chosen(seed, &steps)).ok())
        })
        .flat_map(|run| run.fired)
        .collect();
    assert!(all.iter().any(|fault| fault.launch > 0));
    let reached = |fits: &dyn Fn(&FaultKind) -> bool| all.iter().any(|fault| fits(&fault.kind));
    assert!(reached(&|k| matches!(
        k,
        FaultKind::Exit { printed: 0, .. }
    )));
    assert!(reached(&|k| matches!(
        k,
        FaultKind::Exit { printed: 1.., .. }
    )));
    assert!(reached(&|k| matches!(k, FaultKind::Hang)));
    assert!(reached(&|k| matches!(k, FaultKind::LateAnswer { .. })));
    assert!(reached(&|k| matches!(k, FaultKind::LateReply { .. })));
    assert!(reached(&|k| matches!(k, FaultKind::SlowCheck { .. })));
    assert!(reached(&|k| matches!(k, FaultKind::Swap)));
    assert!(reached(&|k| matches!(
        k,
        FaultKind::StdinStops { closed: true }
    )));
    assert!(reached(&|k| matches!(
        k,
        FaultKind::StdinStops { closed: false }
    )));
}

#[test]
fn a_process_that_ends_in_the_middle_of_a_line_is_started_again() {
    let step = step_of(&["text_delta"]);
    let code = Some(1);
    let run = under(step, FaultKind::Exit { printed: 30, code });
    assert_eq!(run.launches, 2);
    assert!(run.transcript.contains("starting it again in 2 s"));
    assert!(run.transcript.contains(LAST_WORDS));
}

#[test]
fn a_process_that_stops_answering_leaves_the_user_a_way_on() {
    let run = under(step_of(&["text_delta"]), FaultKind::Hang);
    assert_eq!(run.launches, 2);
    assert!(run.transcript.contains(LAST_WORDS));
}

#[test]
fn an_approval_answered_after_its_deadline_stays_denied() {
    let step = step_of(&["control_response", r#""behavior":"allow""#]);
    let run = under(step, FaultKind::LateAnswer { by_ms: 1 });
    assert!(run.took > DEFAULT_DEADLINE);
    let of_the_late_one = |decision: &str| {
        run.transcript.lines().any(|event| {
            event.contains(r#""request":"db5b803e-b2b5-4786-b647-34c4702d90f0""#)
                && event.contains(&format!(r#""decision":"{decision}""#))
        })
    };
    assert!(of_the_late_one("deny"), "{}", run.transcript);
    assert!(!of_the_late_one("allow"), "{}", run.transcript);
}

#[test]
fn a_reply_after_its_timeout_reaches_nobody_twice() {
    let run = under(step_of(&["text_delta"]), FaultKind::LateReply { by_ms: 1 });
    assert!(run.took > REPLY_WAITS);
    assert_eq!(run.replies.len(), 1);
    assert!(run.replies[0].is_err(), "{:?}", run.replies);
    assert!(!run.transcript.contains("a late reply"));
    assert!(run.transcript.contains(LAST_WORDS));
}

#[test]
fn two_events_can_arrive_in_the_other_order() {
    let usual = Replay::run(RECORDING, &[]).expect("a run that settles");
    let swapped = under(step_of(&["text_delta"]), FaultKind::Swap);
    assert_eq!(swapped.launches, 1);
    assert_ne!(swapped.transcript, usual.transcript);
}

#[test]
fn a_process_that_stops_reading_fails_the_turn_or_waits_for_the_user() {
    let step = step_of(&[r#""subtype":"init""#]);
    let closed = under(step, FaultKind::StdinStops { closed: true });
    assert_eq!(closed.launches, 2);
    assert!(closed.transcript.contains("Could not send to the agent"));
    let unread = under(step, FaultKind::StdinStops { closed: false });
    assert_eq!(unread.launches, 2);
    assert!(!unread.transcript.contains("Could not send to the agent"));
    for run in [closed, unread] {
        assert!(run.transcript.contains(LAST_WORDS));
    }
}

#[test]
fn a_run_that_never_settles_is_a_failure() {
    let hangs: Vec<Fault> = (0..100)
        .map(|launch| Fault {
            launch,
            step: 1,
            kind: FaultKind::Hang,
        })
        .collect();
    let failure = Replay::run(RECORDING, &hangs).expect_err("no end");
    assert!(failure.name.contains("never settled"), "{failure}");
}

#[test]
#[should_panic(expected = "a task panicked")]
fn a_panic_in_a_task_of_the_main_loop_is_not_lost() {
    in_loop(|ctx| {
        let replay = Replay::of_claude(ctx, RECORDING);
        glib::spawn_future_local(async { panic!("inside a task") });
        replay.settle();
    });
}
