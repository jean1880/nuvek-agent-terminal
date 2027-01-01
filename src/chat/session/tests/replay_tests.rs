use super::simulator::Replay;
use super::*;
use std::os::fd::RawFd;

const APPROVED_EDIT: &str =
    include_str!("../../../../crates/agent-core/tests/fixtures/claude-turn-approval.ndjson");
const INTERRUPTED: &str =
    include_str!("../../../../crates/agent-core/tests/fixtures/claude-interrupt.ndjson");

/// Plays `recording` from start to end and returns its transcript.
fn replayed(recording: &str) -> String {
    in_loop(|ctx| {
        let replay = Replay::of_claude(ctx, recording);
        replay.play_to_end();
        assert!(replay.unexpected().is_empty(), "{:?}", replay.unexpected());
        assert!(!replay.session.status().running_turn);
        replay.transcript()
    })
}

/// How many of this process's open files are sockets.
fn open_sockets() -> usize {
    let is_socket = |fd: &RawFd| {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
        unsafe {
            libc::fstat(*fd, stat.as_mut_ptr()) == 0
                && stat.assume_init().st_mode & libc::S_IFMT == libc::S_IFSOCK
        }
    };
    (0..1024).filter(is_socket).count()
}

/// Whether this process has, or ever had, a child process.
fn had_a_child() -> bool {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    unsafe {
        let running = libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) != -1;
        let read = libc::getrusage(libc::RUSAGE_CHILDREN, usage.as_mut_ptr());
        assert_eq!(read, 0, "the children's usage");
        running || usage.assume_init().ru_maxrss != 0
    }
}

#[test]
fn the_probes_notice_a_child_process_and_a_socket() {
    assert!(!had_a_child());
    let sockets = open_sockets();
    let pair = std::os::unix::net::UnixStream::pair().expect("a socket pair");
    assert_eq!(open_sockets(), sockets + 2);
    drop(pair);
    let mut child = std::process::Command::new("true").spawn().expect("a child");
    assert!(child.wait().expect("its end").success());
    assert!(had_a_child());
}

#[test]
fn a_recorded_claude_turn_gives_the_same_transcript_on_100_runs() {
    let first = replayed(APPROVED_EDIT);
    for shown in [
        "Add a subtract(a, b) function to calc.py",
        "toolu_01FtAUGzxPrHFJZCNmbyLX9W",
        r#""decision":"allow""#,
        "Done. Added `subtract(a, b)` function to calc.py directly below `add`.",
    ] {
        assert!(first.contains(shown), "{shown} is missing from {first}");
    }
    for run in 2..=100 {
        assert_eq!(replayed(APPROVED_EDIT), first, "run {run}");
    }
}

#[test]
fn a_recorded_interrupt_is_replayed_under_the_sessions_own_request_id() {
    in_loop(|ctx| {
        let replay = Replay::of_claude(ctx, INTERRUPTED);
        replay.play_to_end();
        assert!(replay.unexpected().is_empty());
        assert!(!replay.session.status().running_turn);
        assert!(has(&replay.seen, |e| matches!(
            e,
            Event::TurnCompleted {
                state: TurnState::Interrupted,
                ..
            }
        )));
        assert_eq!(replay.clock.now(), Duration::from_millis(4277));
    });
}

#[test]
fn a_60_second_approval_deadline_passes_on_the_tests_clock() {
    const DEADLINE: Duration = Duration::from_secs(60);
    const TICK: Duration = Duration::from_millis(1);
    let started = std::time::Instant::now();
    in_loop(|ctx| {
        let replay = Replay::of_claude(ctx, APPROVED_EDIT);
        replay.session.inner.approval_deadline.set(DEADLINE);
        let prompt = replay.next_ask().expect("the prompt");
        replay.answer(&prompt);
        let approval = replay.next_ask().expect("the approval");
        let request = approval["response"]["request_id"]
            .as_str()
            .expect("its request");

        replay.advance(DEADLINE - TICK);
        assert_eq!(resolution(&replay.seen, request), None, "too early");
        replay.advance(TICK);
        assert_eq!(resolution(&replay.seen, request), Some(Decision::Deny));
        let denied = replay.unexpected();
        assert_eq!(denied.len(), 1, "{denied:?}");
        assert_eq!(denied[0]["response"]["response"]["behavior"], "deny");
    });
    assert!(started.elapsed() < DEADLINE, "the deadline took real time");
}

#[test]
fn an_unanswered_control_request_is_given_up_on_the_tests_clock() {
    in_loop(|ctx| {
        let replay = Replay::of_claude(ctx, APPROVED_EDIT);
        replay.next_ask().expect("the prompt");
        let reply: Rc<RefCell<Option<Result<serde_json::Value, String>>>> = Rc::default();
        let told = reply.clone();
        let control = Control::TaskOutput {
            task_id: "t1".into(),
        };
        replay.session.inner.control_for(
            control,
            Some(Box::new(move |answer| {
                *told.borrow_mut() = Some(answer);
            })),
        );
        replay.advance(REPLY_WAITS - Duration::from_millis(1));
        assert!(reply.borrow().is_none(), "too early");
        replay.advance(Duration::from_millis(1));
        assert!(matches!(&*reply.borrow(), Some(Err(why)) if why.contains("in time")));
    });
}

#[test]
fn the_real_clock_calls_back_straight_from_its_timer() {
    let ctx = glib::MainContext::default();
    let body = || {
        let called = Rc::new(Cell::new(false));
        let told = called.clone();
        Surroundings::default()
            .clock
            .call_after(Duration::from_millis(1), Box::new(move || told.set(true)));
        std::thread::sleep(Duration::from_millis(20));
        assert!(!called.get());
        ctx.iteration(false);
        assert!(called.get(), "it took more than one turn of the loop");
    };
    ctx.with_thread_default(body).expect("the default context");
}

#[test]
fn a_replay_starts_no_process_and_ends_with_no_socket_left_open_and_an_empty_home() {
    let sockets = open_sockets();
    in_loop(|ctx| {
        let replay = Replay::of_claude(ctx, APPROVED_EDIT);
        replay.play_to_end();
        let launches = replay.launches();
        assert_eq!(launches.len(), 1);
        assert_eq!(launches[0].argv[0], Replay::PROGRAM);
        assert!(!Path::new(Replay::PROGRAM).exists());
        let home = replay.home.path();
        assert!(launches[0]
            .env
            .contains(&("HOME".into(), home.to_string_lossy().into_owned())));
        assert!(replay.session.exit_watch().is_none());
        assert_eq!(std::fs::read_dir(home).expect("the home").count(), 0);
    });
    assert!(!had_a_child());
    assert_eq!(open_sockets(), sockets);
}
