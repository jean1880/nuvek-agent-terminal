use super::faults::{chosen, Fault, FaultKind};
use super::simulator::{steps, Replay, Run};
use super::*;

const RECORDING: &str =
    include_str!("../../../../crates/agent-core/tests/fixtures/claude-turn-approval.ndjson");
const LAST_WORDS: &str = "Done. Added `subtract(a, b)` function to calc.py directly below `add`.";

/// The place of the first recorded line that holds every one of `words`.
fn step_of(words: &[&str]) -> usize {
    steps(RECORDING)
        .iter()
        .position(|step| words.iter().all(|word| step.line().contains(word)))
        .unwrap_or_else(|| panic!("no recorded line holds {words:?}"))
}

/// Runs the recording with one fault in the first start.
fn under(step: usize, kind: FaultKind) -> Run {
    let fault = Fault {
        launch: 0,
        step,
        kind,
    };
    Replay::run(RECORDING, &[fault]).expect("a run that settles")
}

/// Reads a number from the environment.
fn number(name: &str, otherwise: u64) -> u64 {
    match std::env::var(name) {
        Ok(text) => text.parse().unwrap_or_else(|_| panic!("{name}={text}")),
        Err(_) => otherwise,
    }
}

/// The `count` seeds from `first` on, which is at least one.
fn seeds(first: u64, count: u64) -> std::ops::Range<u64> {
    assert!(count > 0, "no seeds to run: FAULT_SEEDS is 0");
    first..first.checked_add(count).expect("seeds that exist")
}

/// Runs each of `seeds` on every core, and returns what went wrong under each failing one.
fn failures(seeds: std::ops::Range<u64>) -> Vec<String> {
    let steps = steps(RECORDING);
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
                match Replay::run(RECORDING, &faults) {
                    Ok(run) if run.fired.is_empty() => {
                        untouched.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Ok(_) => {}
                    Err(why) => {
                        let faults = serde_json::to_string(&faults).expect("the faults");
                        let failure = format!("seed {seed}: {why}\n  faults: {faults}");
                        eprintln!("{failure}");
                        failed.lock().expect("the failures").push(failure);
                    }
                }
            });
        }
    });
    let untouched = untouched.into_inner();
    eprintln!("no fault fired in {untouched} of the runs that passed, of seeds {seeds:?}");
    failed.into_inner().expect("the failures")
}

#[test]
fn a_session_settles_under_the_faults_of_each_seed() {
    let seeds = seeds(number("FAULT_FROM", 1), number("FAULT_SEEDS", 40));
    let failed = failures(seeds.clone());
    assert!(
        failed.is_empty(),
        "{} of seeds {seeds:?} failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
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
    assert!(failure.contains("stuck without a cause"), "{failure}");
}

#[test]
fn seeds_fire_every_fault() {
    let steps = steps(RECORDING);
    let all: Vec<Fault> = (1..=40)
        .filter_map(|seed| Replay::run(RECORDING, &chosen(seed, &steps)).ok())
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
    assert!(failure.contains("never settled"), "{failure}");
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
