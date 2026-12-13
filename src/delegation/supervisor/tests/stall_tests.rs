//! A store writer that is slow is waited for, however long it takes; one that fails leaves
//! the tree in a state that matches what was stored.
use super::super::super::publish::RunEnd;
use super::wake_tests::{release, root_session, settle, Root};
use super::*;
use crate::chat::ChatBackend;
use agent_core::delegation::authority::RevocationEvent;
use agent_core::delegation::ipc::CallOutcome;
use agent_core::delegation::lifecycle::RunState;
use agent_core::delegation::{Cursor, RunId};
use agent_core::event::TurnState;
use agent_kit::store_writer::WriterConfig;
use serde_json::json;

/// Longer than anything that once gave up on a write.
const STALL: Duration = Duration::from_secs(10);

/// [`harness`] with its store behind a writer thread.
fn queued_harness(config: WriterConfig) -> (tempfile::TempDir, Rc<Supervisor>, WorkerId) {
    TEST_WRITER.with(|w| w.set(Some(config)));
    harness()
}

/// Holds the writer for `time`: everything queued after this waits behind it.
fn stall(sup: &Rc<Supervisor>, time: Duration) {
    sup.services
        .handle
        .writer()
        .expect("writer")
        .write("stall", None, move |_| {
            std::thread::sleep(time);
            Ok(())
        })
        .expect("queued");
}

/// Waits out what a worker says on taking its task: a publication still on its way would be
/// refused by a queue a test then fills. A held turn then says nothing more.
async fn answered(sup: &Rc<Supervisor>, worker: &WorkerId) {
    pump_until(|| sup.state.borrow().workers[worker].pending.is_none()).await;
    glib::timeout_future(Duration::from_secs(1)).await;
    assert!(sup.services.handle.writer().unwrap().flush(STALL));
}

/// Two workers holding their turns, their tasks delivered.
async fn two_holding(sup: &Rc<Supervisor>, root: &WorkerId) -> (WorkerId, WorkerId) {
    let hold = |key: &str| {
        let mut request = spawn_request(key);
        request.task = "hold".into();
        request
    };
    let one = spawned(&sup.spawn_worker(root, hold("one")).await.unwrap());
    let other = spawned(&sup.spawn_worker(root, hold("other")).await.unwrap());
    for w in [&one, &other] {
        answered(sup, w).await;
    }
    (one, other)
}

fn stored_epoch(sup: &Rc<Supervisor>, root: &WorkerId) -> u64 {
    let row = sup
        .services
        .handle
        .reader()
        .delegation_root_of_worker(root)
        .unwrap()
        .unwrap();
    row.authority_epoch as u64
}

/// Waits out every revocation: the stopped process's own exit starts one more.
async fn settled(sup: &Rc<Supervisor>, root: &WorkerId) {
    pump_until(|| !sup.state.borrow().roots[root].revoking).await;
}

fn token_current(sup: &Rc<Supervisor>, worker: &WorkerId) -> bool {
    let state = sup.state.borrow();
    state.token_current(&state.workers[worker])
}

#[test]
fn a_close_whose_revocation_write_is_slow_keeps_the_tree_usable() {
    in_context(async {
        let (_dir, sup, root) = queued_harness(WriterConfig::default());
        let (closed, survivor) = two_holding(&sup, &root).await;
        let before = sup.epoch(&root).unwrap();
        stall(&sup, STALL);
        sup.revoke(&root, RevocationEvent::Close(closed.clone()))
            .await
            .expect("a slow commit is not a failed one");
        settled(&sup, &root).await;
        let after = sup.epoch(&root).expect("no revocation left pending");
        assert!(after > before);
        assert_eq!(after.0, stored_epoch(&sup, &root));
        assert!(!token_current(&sup, &closed));
        assert!(token_current(&sup, &survivor));
        sup.send_worker(
            &survivor,
            report_to_parent("still here", "after-slow-close"),
        )
        .await
        .expect("the surviving sibling is not stale");
        stop(&sup).await;
    });
}

#[test]
fn a_refused_revocation_write_settles_under_the_stored_epoch() {
    in_context(async {
        let config = WriterConfig {
            max_queued: 500,
            ..WriterConfig::default()
        };
        let (_dir, sup, root) = queued_harness(config);
        let (closed, survivor) = two_holding(&sup, &root).await;
        let writer = sup.services.handle.writer().unwrap().clone();
        assert!(writer.flush(STALL));
        stall(&sup, Duration::from_secs(1));
        while writer.write("fill the queue", None, |_| Ok(())).is_ok() {}
        let refused = sup
            .revoke(&root, RevocationEvent::Close(closed.clone()))
            .await
            .expect_err("the queue is full");
        assert_eq!(refused.code, ErrorCode::PersistenceFailed);
        settled(&sup, &root).await;
        let after = sup.epoch(&root).expect("no revocation left pending");
        assert_eq!(after.0, stored_epoch(&sup, &root));
        let row = sup
            .services
            .handle
            .reader()
            .delegation_worker(closed.as_str())
            .unwrap()
            .unwrap();
        assert_ne!(row.state, "closed", "the close was not committed");
        assert!(!token_current(&sup, &closed));
        assert!(token_current(&sup, &survivor));
        stop(&sup).await;
    });
}

#[test]
fn a_revocation_whose_outcome_is_unknown_drops_every_capability() {
    in_context(async {
        let (_dir, sup, root) = queued_harness(WriterConfig::default());
        connect(&sup, &root, ConnId(51)).await;
        let (closed, survivor) = two_holding(&sup, &root).await;
        // Nothing can be written, nor read back past the writer's barrier.
        sup.services.handle.writer().unwrap().shutdown(STALL);
        sup.revoke(&root, RevocationEvent::Close(closed.clone()))
            .await
            .expect_err("the writer is gone");
        settled(&sup, &root).await;
        for worker in [&root, &closed, &survivor] {
            assert!(
                sup.state.borrow().workers[worker].token.is_none(),
                "{worker}"
            );
        }
        stop(&sup).await;
    });
}

/// One worker holding its turn, its task delivered, and its run.
async fn one_holding(sup: &Rc<Supervisor>, root: &WorkerId) -> (WorkerId, RunId) {
    let mut request = spawn_request("holding");
    request.task = "hold".into();
    let worker = spawned(&sup.spawn_worker(root, request).await.unwrap());
    answered(sup, &worker).await;
    let run = sup.state.borrow().workers[&worker].run.clone().unwrap();
    (worker, run)
}

/// How many times `root` was told about `worker`.
fn told(root: &Root, worker: &WorkerId) -> usize {
    root.prompts().matches(&format!(", {worker})")).count()
}

/// Waits for `worker`'s run to end, then for anything still to be told, and checks its root
/// heard of it once and the worker was not failed (its turn's own end may say `failed`).
async fn ended_once(sup: &Rc<Supervisor>, root: &Root, worker: &WorkerId) {
    pump_until(|| sup.state.borrow().workers[worker].run.is_none()).await;
    pump_until(|| told(root, worker) >= 1).await;
    settle().await;
    assert_eq!(told(root, worker), 1, "{}", root.prompts());
    let state = sup.state.borrow();
    let w = &state.workers[worker];
    assert_eq!(w.row.delegation_reason, None);
}

fn done() -> RunEnd {
    RunEnd {
        result: Some("done".into()),
        ..RunEnd::default()
    }
}

#[test]
fn a_slow_write_at_a_runs_end_settles_it_and_wakes_the_root_once() {
    in_context(async {
        let (dir, sup, root) = queued_harness(WriterConfig::default());
        let r = root_session(&sup, dir.path(), &root).await;
        let (worker, run) = one_holding(&sup, &root).await;
        stall(&sup, STALL);
        sup.complete_run_with(&worker, TurnState::Completed, None, done());
        glib::timeout_future(STALL).await;
        ended_once(&sup, &r, &worker).await;
        assert_eq!(
            run_state(&sup, run.as_str()).as_deref(),
            Some("completed"),
            "the store"
        );
        stop(&sup).await;
    });
}

#[test]
fn a_slow_write_while_a_turn_is_published_wakes_the_root_once() {
    in_context(async {
        let (dir, sup, root) = queued_harness(WriterConfig::default());
        let r = root_session(&sup, dir.path(), &root).await;
        let hold = dir.path().join("hold-bootstrap");
        std::fs::write(&hold, "").unwrap();
        let worker = spawned(
            &sup.spawn_worker(&root, spawn_request("slow-publish"))
                .await
                .unwrap(),
        );
        let frames = dir.path().join("frames.ndjson");
        pump_until(|| std::fs::read_to_string(&frames).is_ok_and(|f| f.contains("startup check")))
            .await;
        stall(&sup, STALL);
        std::fs::remove_file(&hold).unwrap();
        glib::timeout_future(STALL).await;
        ended_once(&sup, &r, &worker).await;
        assert_eq!(sup.state.borrow().workers[&worker].row.state, "completed");
        stop(&sup).await;
    });
}

/// A turn ends while a cancel's completion of the same run is on its way, the writes landing
/// in either order: the run ends once, and the root hears of it once.
fn cancel_races_completion(turn_first: bool) {
    in_context(async {
        let (dir, sup, root) = queued_harness(WriterConfig::default());
        let r = root_session(&sup, dir.path(), &root).await;
        let (worker, _) = one_holding(&sup, &root).await;
        let session = sup.child_session(&worker).unwrap();
        let writer = sup.services.handle.writer().unwrap().clone();
        assert!(writer.flush(STALL));
        let pause = Duration::from_secs(2);
        stall(&sup, pause);
        if turn_first {
            session.interrupt_run();
            glib::timeout_future(pause / 4).await;
            sup.complete_run_with(&worker, TurnState::Interrupted, None, done());
        } else {
            sup.complete_run_with(&worker, TurnState::Interrupted, None, done());
            session.interrupt_run();
        }
        glib::timeout_future(pause).await;
        ended_once(&sup, &r, &worker).await;
        stop(&sup).await;
    });
}

#[test]
fn a_cancel_behind_the_turns_own_end_wakes_the_root_once() {
    cancel_races_completion(true);
}

#[test]
fn a_turns_own_end_behind_a_cancel_wakes_the_root_once() {
    cancel_races_completion(false);
}

#[test]
fn a_refused_completion_of_a_run_the_store_ended_does_not_fail_the_worker() {
    in_context(async {
        let config = WriterConfig {
            max_queued: 500,
            ..WriterConfig::default()
        };
        let (_dir, sup, root) = queued_harness(config);
        let (worker, run) = one_holding(&sup, &root).await;
        let writer = sup.services.handle.writer().unwrap().clone();
        assert!(writer.flush(STALL));
        let store = sup.services.handle.reader();
        store
            .advance_delegation_run(&run, RunState::Completed, None)
            .unwrap();
        stall(&sup, Duration::from_secs(1));
        while writer.write("fill the queue", None, |_| Ok(())).is_ok() {}
        sup.complete_run_with(&worker, TurnState::Interrupted, None, done());
        pump_until(|| sup.state.borrow().workers[&worker].run.is_none()).await;
        assert_eq!(
            sup.state.borrow().workers[&worker].row.delegation_reason,
            None,
            "the stored end was taken up"
        );
        assert_eq!(
            run_state(&sup, run.as_str()).as_deref(),
            Some("completed"),
            "left as stored"
        );
        stop(&sup).await;
    });
}

#[test]
fn a_cancel_whose_run_never_ends_stops_waiting_at_its_deadline() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let mut request = spawn_request("never-ends");
        request.task = "hold".into();
        let receipt = sup.spawn_worker(&root, request).await.unwrap();
        let worker = spawned(&receipt);
        pump_until(|| sup.state.borrow().workers[&worker].pending.is_none()).await;
        let run = sup.state.borrow().workers[&worker].run.clone().unwrap();
        let op = OperationId::parse(receipt["operation_id"].as_str().unwrap()).unwrap();
        let waiting = sup.confirm_cancel(op, vec![run.clone()], Duration::from_millis(100));
        glib::future_with_timeout(Duration::from_secs(5), waiting)
            .await
            .expect("the wait ends");
        assert_eq!(sup.state.borrow().workers[&worker].run.as_ref(), Some(&run));
        stop(&sup).await;
    });
}

/// A root busy with a turn of its own while its child finishes, so the news waits for it, and
/// bound to `conn` to read it itself.
async fn news_waiting(
    sup: &Rc<Supervisor>,
    dir: &std::path::Path,
    root: &WorkerId,
    conn: ConnId,
) -> (Root, WorkerId) {
    let r = root_session(sup, dir, root).await;
    connect(sup, root, conn).await;
    r.hold(true);
    r.session.send_prompt("busy with my own work");
    pump_until(|| r.prompts().contains("busy with my own work")).await;
    let worker = spawned(&sup.spawn_worker(root, spawn_request("news")).await.unwrap());
    pump_until(|| {
        sup.state
            .borrow()
            .wakes
            .get(root)
            .is_some_and(|q| q.pending() == 1)
    })
    .await;
    assert!(sup.services.handle.writer().unwrap().flush(STALL));
    (r, worker)
}

fn wait_for(worker: &WorkerId) -> ToolRequest {
    ToolRequest::Wait(WaitRequest {
        workers: Some(vec![worker.clone()]),
        timeout_ms: Some(1000),
        ..Default::default()
    })
}

/// The root's turn ends: it is then told what it was never shown.
async fn told_after_its_turn(sup: &Rc<Supervisor>, root: &Root, worker: &WorkerId) {
    release(sup, root).await;
    pump_until(|| told(root, worker) >= 1).await;
    settle().await;
    assert_eq!(told(root, worker), 1, "{}", root.prompts());
}

/// A wait is under way, its page not read yet, when `gone` happens.
fn wait_lost_while_reading(gone: fn(&Supervisor, ConnId, u64)) {
    in_context(async move {
        let (dir, sup, root) = queued_harness(WriterConfig::default());
        let conn = ConnId(61);
        let (r, worker) = news_waiting(&sup, dir.path(), &root, conn).await;
        let pause = Duration::from_secs(2);
        stall(&sup, pause);
        let waiting = glib::spawn_future_local({
            let (sup, request) = (sup.clone(), wait_for(&worker));
            async move { sup.call(conn, call(1, request)).await }
        });
        glib::timeout_future(pause / 4).await;
        gone(&sup, conn, 1);
        waiting.await.unwrap();
        // As a server that still wrote the answer would say.
        sup.delivered(conn, 1);
        told_after_its_turn(&sup, &r, &worker).await;
        r.session.shutdown(false);
        stop(&sup).await;
    });
}

#[test]
fn a_wait_cancelled_while_its_page_is_read_leaves_the_news_queued() {
    wait_lost_while_reading(|sup, conn, id| sup.cancel(conn, id));
}

#[test]
fn a_bridge_gone_while_its_page_is_read_leaves_the_news_queued() {
    wait_lost_while_reading(|sup, conn, _| sup.closed(conn));
}

#[test]
fn a_page_whose_result_was_never_written_leaves_the_news_queued() {
    in_context(async {
        let (dir, sup, root) = queued_harness(WriterConfig::default());
        let conn = ConnId(62);
        let (r, worker) = news_waiting(&sup, dir.path(), &root, conn).await;
        let answer = sup.call(conn, call(1, wait_for(&worker))).await;
        assert!(matches!(answer, CallOutcome::Ok(_)), "{answer:?}");
        sup.closed(conn);
        told_after_its_turn(&sup, &r, &worker).await;
        r.session.shutdown(false);
        stop(&sup).await;
    });
}

#[test]
fn a_page_whose_presented_mark_fails_leaves_the_news_queued() {
    in_context(async {
        let config = WriterConfig {
            max_queued: 500,
            ..WriterConfig::default()
        };
        let (dir, sup, root) = queued_harness(config);
        let conn = ConnId(63);
        let (r, worker) = news_waiting(&sup, dir.path(), &root, conn).await;
        let answer = sup.call(conn, call(1, wait_for(&worker))).await;
        assert!(matches!(answer, CallOutcome::Ok(_)), "{answer:?}");
        let writer = sup.services.handle.writer().unwrap().clone();
        stall(&sup, Duration::from_secs(1));
        while writer.write("fill the queue", None, |_| Ok(())).is_ok() {}
        sup.delivered(conn, 1);
        assert!(writer.flush(STALL));
        told_after_its_turn(&sup, &r, &worker).await;
        r.session.shutdown(false);
        stop(&sup).await;
    });
}

/// Holds the writer until the returned sender is used or dropped: its barrier never answers.
fn wedge(sup: &Rc<Supervisor>) -> std::sync::mpsc::Sender<()> {
    let (release, held) = std::sync::mpsc::channel();
    sup.services
        .handle
        .writer()
        .expect("writer")
        .write("wedge", None, move |_| {
            let _ = held.recv();
            Ok(())
        })
        .expect("queued");
    release
}

fn holds_token(sup: &Rc<Supervisor>, worker: &WorkerId) -> bool {
    sup.state.borrow().workers[worker].token.is_some()
}

#[test]
fn a_wait_on_a_wedged_store_returns_within_its_timeout() {
    in_context(async {
        let (_dir, sup, root) = queued_harness(WriterConfig::default());
        let conn = ConnId(71);
        connect(&sup, &root, conn).await;
        let (worker, _) = one_holding(&sup, &root).await;
        assert!(sup.services.handle.writer().unwrap().flush(STALL));
        let release = wedge(&sup);
        let request = ToolRequest::Wait(WaitRequest {
            workers: Some(vec![worker]),
            timeout_ms: Some(2000),
            ..Default::default()
        });
        let started = Instant::now();
        let answer = glib::future_with_timeout(STALL, sup.call(conn, call(1, request)))
            .await
            .expect("the wait ends");
        let took = started.elapsed();
        assert!(took < Duration::from_secs(4), "{took:?}");
        match answer {
            CallOutcome::Err(e) => assert_eq!(e.code, ErrorCode::PersistenceFailed, "{e:?}"),
            CallOutcome::Ok(v) => panic!("answered from a store it could not read: {v}"),
        }
        {
            let state = sup.state.borrow();
            assert!(state.waits.is_empty(), "the wait's slot is free");
            assert!(state.pages.is_empty());
        }
        release.send(()).unwrap();
        stop(&sup).await;
    });
}

/// A long run is never stopped for its length: its parent is told it is still running, and
/// told again while it goes on; once the run ends, nothing more is said of it.
#[test]
fn a_long_run_is_only_reported_to_its_parent_never_stopped() {
    in_context(async {
        let (dir, sup, root) = queued_harness(WriterConfig::default());
        let r = root_session(&sup, dir.path(), &root).await;
        sup.state.borrow_mut().run_check_in =
            Some((Duration::from_millis(300), Duration::from_millis(400)));
        let (worker, run) = one_holding(&sup, &root).await;
        let still = || r.prompts().matches("still running after").count();
        pump_until(|| still() >= 2).await;
        assert_eq!(
            sup.state.borrow().workers[&worker].run.as_ref(),
            Some(&run),
            "the run goes on"
        );
        let stored = run_state(&sup, run.as_str());
        assert!(
            matches!(stored.as_deref(), Some("reserved" | "running")),
            "the stored run is still open: {stored:?}"
        );

        sup.complete_run_with(&worker, TurnState::Completed, None, done());
        pump_until(|| sup.state.borrow().workers[&worker].run.is_none()).await;
        settle().await;
        let told = still();
        glib::timeout_future(Duration::from_millis(1200)).await;
        settle().await;
        assert_eq!(still(), told, "a late timer for an ended run says nothing");
        stop(&sup).await;
    });
}

/// An idle wait sleeps until something changes: its cancel ends it at once, and a message
/// committed in its tree ends the next one at once, though its timeout is far off.
#[test]
fn an_idle_wait_ends_at_its_cancel_or_a_commit_not_its_timeout() {
    in_context(async {
        let (_dir, sup, root) = queued_harness(WriterConfig::default());
        let conn = ConnId(72);
        connect(&sup, &root, conn).await;
        let (worker, _) = one_holding(&sup, &root).await;
        // Everything so far read, so the waits below start with nothing to show.
        let mut cursor = None;
        for id in 1.. {
            let page = tool(
                &sup,
                conn,
                id,
                ToolRequest::Wait(WaitRequest {
                    workers: Some(vec![worker.clone()]),
                    timeout_ms: Some(1),
                    after: cursor.clone(),
                    ..Default::default()
                }),
            )
            .await;
            cursor = Some(Cursor::parse(page["next_cursor"].as_str().unwrap()).unwrap());
            if page["timed_out"] == json!(true) {
                break;
            }
        }
        let wait = |id: u64| {
            let sup = sup.clone();
            let request = ToolRequest::Wait(WaitRequest {
                workers: Some(vec![worker.clone()]),
                timeout_ms: Some(30_000),
                after: cursor.clone(),
                ..Default::default()
            });
            glib::spawn_future_local(async move { sup.call(conn, call(id, request)).await })
        };
        let waiting = |id: u64| sup.state.borrow().waits.contains_key(&(conn, id));

        let cancelled = wait(100);
        pump_until(|| waiting(100)).await;
        glib::timeout_future(Duration::from_millis(200)).await;
        assert!(waiting(100), "an idle wait is still waiting");
        let started = Instant::now();
        sup.cancel(conn, 100);
        glib::future_with_timeout(Duration::from_secs(5), cancelled)
            .await
            .expect("the cancelled wait ends")
            .expect("joined");
        assert!(started.elapsed() < Duration::from_secs(2));

        let woken = wait(101);
        pump_until(|| waiting(101)).await;
        connect(&sup, &worker, ConnId(73)).await;
        let started = Instant::now();
        tool(
            &sup,
            ConnId(73),
            1,
            ToolRequest::Send(report_to_parent("done", "idle-wait-report")),
        )
        .await;
        let answer = glib::future_with_timeout(Duration::from_secs(5), woken)
            .await
            .expect("the wait ends at the commit")
            .expect("joined");
        assert!(started.elapsed() < Duration::from_secs(2));
        match answer {
            CallOutcome::Ok(page) => {
                assert_eq!(page["timed_out"], json!(false), "{page}");
                assert!(!page["messages"].as_array().unwrap().is_empty(), "{page}");
            }
            CallOutcome::Err(e) => panic!("{e:?}"),
        }
        stop(&sup).await;
    });
}

/// A queue so small a test can fill it, so that the next write is refused.
fn small_queue() -> WriterConfig {
    WriterConfig {
        max_queued: 500,
        ..WriterConfig::default()
    }
}

/// Wedges the writer behind a full queue: writes are refused and nothing can be read back.
fn wedge_full(sup: &Rc<Supervisor>) -> std::sync::mpsc::Sender<()> {
    let writer = sup.services.handle.writer().unwrap().clone();
    assert!(writer.flush(STALL));
    let release = wedge(sup);
    while writer.write("fill the queue", None, |_| Ok(())).is_ok() {}
    release
}

#[test]
fn a_failed_revocation_that_cannot_be_read_back_settles_and_drops_the_tree() {
    in_context(async {
        let (_dir, sup, root) = queued_harness(small_queue());
        connect(&sup, &root, ConnId(72)).await;
        let (closed, survivor) = two_holding(&sup, &root).await;
        let release = wedge_full(&sup);
        glib::future_with_timeout(
            STALL,
            sup.revoke(&root, RevocationEvent::Close(closed.clone())),
        )
        .await
        .expect("the revocation ends")
        .expect_err("the queue is full");
        settled(&sup, &root).await;
        for worker in [&root, &closed, &survivor] {
            assert!(!holds_token(&sup, worker), "{worker}");
        }
        release.send(()).unwrap();
        stop(&sup).await;
    });
}

#[test]
fn a_failed_completion_that_cannot_be_read_back_drops_the_tree() {
    in_context(async {
        let (_dir, sup, root) = queued_harness(small_queue());
        connect(&sup, &root, ConnId(73)).await;
        let (worker, _) = one_holding(&sup, &root).await;
        let release = wedge_full(&sup);
        sup.complete_run_with(&worker, TurnState::Completed, None, done());
        pump_until(|| !holds_token(&sup, &root)).await;
        assert_eq!(sup.state.borrow().workers[&worker].row.state, "failed");
        release.send(()).unwrap();
        stop(&sup).await;
    });
}

#[test]
fn a_revocation_write_unanswered_for_long_drops_the_tree_and_still_settles() {
    in_context(async {
        let (_dir, sup, root) = queued_harness(WriterConfig::default());
        connect(&sup, &root, ConnId(74)).await;
        let (closed, survivor) = two_holding(&sup, &root).await;
        sup.state.borrow_mut().revoke_wait = Some(Duration::from_millis(500));
        let before = sup.epoch(&root).unwrap();
        assert!(sup.services.handle.writer().unwrap().flush(STALL));
        TEST_REPORTS.with(|r| r.borrow_mut().clear());
        let release = wedge(&sup);
        let revoking = glib::spawn_future_local({
            let (sup, root) = (sup.clone(), root.clone());
            let event = RevocationEvent::Close(closed.clone());
            async move { sup.revoke(&root, event).await }
        });
        pump_until(|| !holds_token(&sup, &root)).await;
        assert!(!holds_token(&sup, &survivor));
        assert!(sup.state.borrow().roots[&root].revoking, "still waited for");
        // The stopped worker's own exit starts a revocation too, which may say so as well.
        let unsaved = || {
            TEST_REPORTS.with(|r| {
                r.borrow()
                    .iter()
                    .filter(|e| e.contains("still not saved"))
                    .count()
            })
        };
        glib::timeout_future(Duration::from_secs(1)).await;
        let said = unsaved();
        assert!((1..=2).contains(&said), "{said}");
        glib::timeout_future(Duration::from_secs(1)).await;
        assert_eq!(unsaved(), said, "once each, not repeated");
        release.send(()).unwrap();
        revoking.await.unwrap().expect("committed late");
        settled(&sup, &root).await;
        let after = sup.epoch(&root).expect("no revocation left pending");
        assert!(after > before);
        assert_eq!(after.0, stored_epoch(&sup, &root));
        stop(&sup).await;
    });
}

/// Drains existing events/messages for `worker` and returns the cursor past them.
async fn drain_worker_cursor(sup: &Rc<Supervisor>, conn: ConnId, worker: &WorkerId) -> Cursor {
    let mut cursor = None;
    for id in 1.. {
        let page = tool(
            sup,
            conn,
            id,
            ToolRequest::Wait(WaitRequest {
                workers: Some(vec![worker.clone()]),
                timeout_ms: Some(0),
                after: cursor.clone(),
                ..Default::default()
            }),
        )
        .await;
        cursor = Some(Cursor::parse(page["next_cursor"].as_str().unwrap()).unwrap());
        if page["timed_out"] == json!(true) {
            return cursor.unwrap();
        }
    }
    unreachable!()
}

#[test]
fn long_wait_returns_at_once_on_zero_and_on_change() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let conn = ConnId(80);
        connect(&sup, &root, conn).await;
        let receipt = sup
            .spawn_worker(&root, spawn_request("long-wait-change"))
            .await
            .unwrap();
        let worker = spawned(&receipt);
        pump_until(|| sup.state.borrow().workers[&worker].run.is_none()).await;

        let started = Instant::now();
        let cursor = drain_worker_cursor(&sup, conn, &worker).await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout_ms=0 returns at once"
        );

        let waiting = glib::spawn_future_local({
            let sup = sup.clone();
            let req = ToolRequest::Wait(WaitRequest {
                workers: Some(vec![worker.clone()]),
                timeout_ms: Some(86_400_000),
                after: Some(cursor),
                ..Default::default()
            });
            async move { sup.call(conn, call(200, req)).await }
        });
        pump_until(|| sup.state.borrow().waits.contains_key(&(conn, 200))).await;

        connect(&sup, &worker, ConnId(81)).await;
        let started = Instant::now();
        tool(
            &sup,
            ConnId(81),
            1,
            ToolRequest::Send(report_to_parent("done", "long-wait-report")),
        )
        .await;
        let answer = glib::future_with_timeout(Duration::from_secs(5), waiting)
            .await
            .expect("long wait wakes on change")
            .expect("joined");
        assert!(started.elapsed() < Duration::from_secs(2));
        match answer {
            CallOutcome::Ok(page) => {
                assert_eq!(page["timed_out"], json!(false), "{page}");
                assert!(!page["messages"].as_array().unwrap().is_empty(), "{page}");
            }
            CallOutcome::Err(e) => panic!("{e:?}"),
        }
        stop(&sup).await;
    });
}

#[test]
fn long_wait_returns_at_once_on_cancel() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let conn = ConnId(82);
        connect(&sup, &root, conn).await;
        let receipt = sup
            .spawn_worker(&root, spawn_request("long-wait-cancel"))
            .await
            .unwrap();
        let worker = spawned(&receipt);
        pump_until(|| sup.state.borrow().workers[&worker].run.is_none()).await;
        let cursor = drain_worker_cursor(&sup, conn, &worker).await;

        let waiting = glib::spawn_future_local({
            let sup = sup.clone();
            let req = ToolRequest::Wait(WaitRequest {
                workers: Some(vec![worker.clone()]),
                timeout_ms: Some(86_400_000),
                after: Some(cursor),
                ..Default::default()
            });
            async move { sup.call(conn, call(201, req)).await }
        });
        pump_until(|| sup.state.borrow().waits.contains_key(&(conn, 201))).await;

        let started = Instant::now();
        sup.cancel(conn, 201);
        let answer = glib::future_with_timeout(Duration::from_secs(5), waiting)
            .await
            .expect("long wait ends on cancel")
            .expect("joined");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(matches!(answer, CallOutcome::Ok(ref p) if p["timed_out"] == json!(false)));
        stop(&sup).await;
    });
}

#[test]
fn long_wait_returns_at_once_on_caller_disconnect() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let conn = ConnId(83);
        connect(&sup, &root, conn).await;
        let receipt = sup
            .spawn_worker(&root, spawn_request("long-wait-disconnect"))
            .await
            .unwrap();
        let worker = spawned(&receipt);
        pump_until(|| sup.state.borrow().workers[&worker].run.is_none()).await;
        let cursor = drain_worker_cursor(&sup, conn, &worker).await;

        let waiting = glib::spawn_future_local({
            let sup = sup.clone();
            let req = ToolRequest::Wait(WaitRequest {
                workers: Some(vec![worker.clone()]),
                timeout_ms: Some(86_400_000),
                after: Some(cursor),
                ..Default::default()
            });
            async move { sup.call(conn, call(202, req)).await }
        });
        pump_until(|| sup.state.borrow().waits.contains_key(&(conn, 202))).await;

        let started = Instant::now();
        sup.closed(conn);
        let answer = glib::future_with_timeout(Duration::from_secs(5), waiting)
            .await
            .expect("long wait ends on caller disconnect")
            .expect("joined");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(matches!(answer, CallOutcome::Ok(ref p) if p["timed_out"] == json!(false)));
        stop(&sup).await;
    });
}

#[test]
fn long_wait_returns_at_once_when_workers_close_or_are_revoked() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let conn = ConnId(84);
        connect(&sup, &root, conn).await;

        // Part 1: watched worker is closed.
        let r1 = sup
            .spawn_worker(&root, spawn_request("long-wait-close"))
            .await
            .unwrap();
        let w1 = spawned(&r1);
        pump_until(|| sup.state.borrow().workers[&w1].run.is_none()).await;
        let c1 = drain_worker_cursor(&sup, conn, &w1).await;

        let waiting_close = glib::spawn_future_local({
            let sup = sup.clone();
            let req = ToolRequest::Wait(WaitRequest {
                workers: Some(vec![w1.clone()]),
                timeout_ms: Some(86_400_000),
                after: Some(c1),
                ..Default::default()
            });
            async move { sup.call(conn, call(203, req)).await }
        });
        pump_until(|| sup.state.borrow().waits.contains_key(&(conn, 203))).await;

        let started = Instant::now();
        tool(
            &sup,
            conn,
            204,
            ToolRequest::Close(CloseRequest {
                worker_id: w1.clone(),
                expected_authority_epoch: None,
                idempotency_key: IdempotencyKey::parse("close-w1").unwrap(),
            }),
        )
        .await;
        let answer = glib::future_with_timeout(Duration::from_secs(5), waiting_close)
            .await
            .expect("long wait ends when watched worker closes")
            .expect("joined");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(matches!(answer, CallOutcome::Ok(ref p) if p["timed_out"] == json!(false)));

        // Part 2: sessionless watched worker is revoked without closing (RootStop).
        let r2 = sup
            .spawn_worker(&root, spawn_request("long-wait-revoke"))
            .await
            .unwrap();
        let w2 = spawned(&r2);
        pump_until(|| sup.state.borrow().workers[&w2].run.is_none()).await;
        // Drop the worker's live session so revocation emits no SessionExited event.
        sup.state
            .borrow_mut()
            .workers
            .get_mut(&w2)
            .unwrap()
            .generations
            .clear();
        let c2 = drain_worker_cursor(&sup, conn, &w2).await;

        let waiting_revoke = glib::spawn_future_local({
            let sup = sup.clone();
            let req = ToolRequest::Wait(WaitRequest {
                workers: Some(vec![w2.clone()]),
                timeout_ms: Some(86_400_000),
                after: Some(c2),
                ..Default::default()
            });
            async move { sup.call(conn, call(205, req)).await }
        });
        pump_until(|| sup.state.borrow().waits.contains_key(&(conn, 205))).await;

        let started = Instant::now();
        sup.revoke(&root, RevocationEvent::RootStop).await.unwrap();
        let answer = glib::future_with_timeout(Duration::from_secs(5), waiting_revoke)
            .await
            .expect("long wait ends when sessionless watched worker is revoked")
            .expect("joined");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(matches!(answer, CallOutcome::Ok(ref p) if p["timed_out"] == json!(false)));

        stop(&sup).await;
    });
}

#[test]
fn long_wait_with_u64_max_timeout_ends_on_cancel() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let conn = ConnId(85);
        connect(&sup, &root, conn).await;
        let receipt = sup
            .spawn_worker(&root, spawn_request("long-wait-u64-max"))
            .await
            .unwrap();
        let worker = spawned(&receipt);
        pump_until(|| sup.state.borrow().workers[&worker].run.is_none()).await;
        let cursor = drain_worker_cursor(&sup, conn, &worker).await;

        let waiting = glib::spawn_future_local({
            let sup = sup.clone();
            let req = ToolRequest::Wait(WaitRequest {
                workers: Some(vec![worker.clone()]),
                timeout_ms: Some(u64::MAX),
                after: Some(cursor),
                ..Default::default()
            });
            async move { sup.call(conn, call(206, req)).await }
        });
        pump_until(|| sup.state.borrow().waits.contains_key(&(conn, 206))).await;

        let started = Instant::now();
        sup.cancel(conn, 206);
        let answer = glib::future_with_timeout(Duration::from_secs(5), waiting)
            .await
            .expect("u64::MAX wait ends on cancel")
            .expect("joined");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(matches!(answer, CallOutcome::Ok(ref p) if p["timed_out"] == json!(false)));
        stop(&sup).await;
    });
}

#[test]
fn pending_wait_is_released_by_ipc_close_all() {
    use agent_core::delegation::ipc::{
        encode_frame, ApiRange, BridgeInfo, Call, Frame, FrameDecoder, Hello,
    };
    use agent_core::delegation::ToolName;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    in_context(async {
        let (_dir, sup, root) = harness();
        let server = crate::delegation::ipc::IpcServer::bind(
            &sup.rundir,
            sup.services.app_pid,
            sup.limits,
            sup.clone(),
        )
        .expect("bind delegation socket");
        let path = server.socket_path().to_owned();
        *sup.ipc.borrow_mut() = Some(server.clone());

        let receipt = sup
            .spawn_worker(&root, spawn_request("wait-close-all"))
            .await
            .unwrap();
        let worker = spawned(&receipt);
        pump_until(|| sup.state.borrow().workers[&worker].run.is_none()).await;

        let cap = CapabilityToken::from_random([0x99; 32]);
        let epoch = sup.epoch(&root).unwrap();
        {
            let mut state = sup.state.borrow_mut();
            let w = state.workers.get_mut(&root).unwrap();
            let generation = w.generation;
            w.token = Some(TokenSlot::new(
                epoch,
                generation,
                cap.clone(),
                Some(std::process::id()),
            ));
        }
        let mut stream = UnixStream::connect(&path).expect("connect root bridge");
        stream.set_nonblocking(true).unwrap();
        let hello = encode_frame(&Frame::Hello(Hello {
            api: ApiRange { min: 1, max: 1 },
            instance: sup.instance.clone(),
            cap,
            bridge: BridgeInfo {
                version: "test".into(),
                pid: std::process::id(),
            },
        }))
        .unwrap();
        stream.write_all(&hello).unwrap();
        let mut dec = FrameDecoder::new();
        let mut buf = [0u8; 4096];
        let mut welcomed = false;
        pump_until(|| {
            match stream.read(&mut buf) {
                Ok(n) if n > 0 => {
                    dec.push(&buf[..n]).unwrap();
                    if let Some(Ok(Frame::Welcome(_))) = dec.next_frame() {
                        welcomed = true;
                    }
                }
                Ok(_) => panic!("root bridge closed before welcome"),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("read root bridge: {e}"),
            }
            welcomed
        })
        .await;

        // Drain existing events on the socket so the long wait parks in `state.waits`.
        let mut cursor: Option<String> = None;
        for id in 1u64.. {
            let mut args = json!({"workers": [worker.as_str()], "timeout_ms": 0});
            if let Some(c) = &cursor {
                args["after"] = json!(c);
            }
            let frame = encode_frame(&Frame::Call(Call {
                id,
                tool: ToolName::CrossAgentWait,
                args,
                timeout_ms: 5_000,
                invocation: None,
            }))
            .unwrap();
            stream.write_all(&frame).unwrap();
            let mut page = None;
            pump_until(|| {
                match stream.read(&mut buf) {
                    Ok(n) if n > 0 => {
                        dec.push(&buf[..n]).unwrap();
                        if let Some(Ok(Frame::Result(res))) = dec.next_frame() {
                            if let CallOutcome::Ok(v) = res.outcome {
                                page = Some(v);
                            }
                        }
                    }
                    Ok(_) => panic!("root bridge closed while draining"),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => panic!("read drain page: {e}"),
                }
                page.is_some()
            })
            .await;
            let page = page.unwrap();
            cursor = page["next_cursor"].as_str().map(str::to_owned);
            if page["timed_out"] == json!(true) {
                break;
            }
        }

        let wait_call = encode_frame(&Frame::Call(Call {
            id: 99,
            tool: ToolName::CrossAgentWait,
            args: json!({
                "workers": [worker.as_str()],
                "timeout_ms": 86_400_000,
                "after": cursor.unwrap(),
            }),
            timeout_ms: 86_402_000,
            invocation: None,
        }))
        .unwrap();
        stream.write_all(&wait_call).unwrap();
        pump_until(|| sup.state.borrow().waits.len() == 1).await;

        let started = Instant::now();
        server.close_all(ToolError::new(
            ErrorCode::RuntimeUnavailable,
            "ipc server shutting down",
        ));
        pump_until(|| sup.state.borrow().waits.is_empty()).await;
        assert!(started.elapsed() < Duration::from_secs(2));

        let mut revoked = false;
        pump_until(|| {
            match stream.read(&mut buf) {
                Ok(n) if n > 0 => {
                    dec.push(&buf[..n]).unwrap();
                    while let Some(Ok(frame)) = dec.next_frame() {
                        if matches!(frame, Frame::Revoked { .. }) {
                            revoked = true;
                        }
                    }
                }
                Ok(_) => return true,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("read revoked frame: {e}"),
            }
            revoked
        })
        .await;
        assert!(
            revoked,
            "close_all sends Frame::Revoked to the waiting client"
        );
        drop(stream);
        stop(&sup).await;
    });
}
