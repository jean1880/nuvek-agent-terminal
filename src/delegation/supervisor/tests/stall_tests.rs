//! A store writer that is slow is waited for, however long it takes; one that fails leaves
//! the tree in a state that matches what was stored.
use super::*;
use agent_core::delegation::authority::RevocationEvent;
use agent_kit::store_writer::WriterConfig;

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
        pump_until(|| sup.state.borrow().workers[w].pending.is_none()).await;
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
