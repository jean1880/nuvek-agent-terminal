//! Peer messaging between workers under one root: siblings, cousins, cross-root refusal,
//! mode-ceiling enforcement, recipient-parent wake, activity-panel `spoke` pulse, and
//! late/missing/orphaned failure cases (recipient closes while queued, sender revoked before
//! delivery, parent wake dropped after parent stopped).
use super::wake_tests::{release, root_session, settle};
use super::*;
use crate::chat::ChatBackend;
use agent_core::delegation::mailbox::MessageKind;
use agent_core::delegation::wire::Target;

fn dispatch(sup: &Rc<Supervisor>, op: &str) -> String {
    sup.services
        .handle
        .reader()
        .delegation_operation(op)
        .unwrap()
        .unwrap()
        .dispatch_state
}

fn message(sup: &Rc<Supervisor>, id: &str) -> agent_kit::store::delegation::MessageRow {
    sup.services
        .handle
        .reader()
        .delegation_message(id)
        .unwrap()
        .unwrap()
}

fn peer_send(
    target: &WorkerId,
    kind: MessageKind,
    text: &str,
    delivery: Delivery,
    key: &str,
) -> SendRequest {
    SendRequest {
        target: Target::Worker(target.clone()),
        text: text.into(),
        kind,
        reply_to: None,
        delivery,
        expected_run_id: None,
        expected_authority_epoch: None,
        idempotency_key: IdempotencyKey::parse(key).unwrap(),
    }
}

fn plan_spawn(name: &str, key: &str, task: &str) -> SpawnRequest {
    let mut r = spawn_request(key);
    r.name = name.into();
    r.task = task.into();
    r.task_mode = TaskMode::Plan;
    r.workspace = WorkspaceRequest::SharedReadOnly;
    r
}

fn ask_spawn(name: &str, key: &str, task: &str) -> SpawnRequest {
    let mut r = spawn_request(key);
    r.name = name.into();
    r.task = task.into();
    r.task_mode = TaskMode::Ask;
    r.workspace = WorkspaceRequest::IsolatedWorktree { base: None };
    r
}

async fn spawn_idle(sup: &Rc<Supervisor>, parent: &WorkerId, r: SpawnRequest) -> WorkerId {
    let worker = spawned(&sup.spawn_worker(parent, r).await.unwrap());
    pump_until(|| {
        let state = sup.state.borrow();
        let w = &state.workers[&worker];
        w.row.state == "completed" && w.run.is_none()
    })
    .await;
    worker
}

async fn spawn_holding(sup: &Rc<Supervisor>, parent: &WorkerId, name: &str, key: &str) -> WorkerId {
    let worker = spawned(
        &sup.spawn_worker(parent, plan_spawn(name, key, "hold"))
            .await
            .unwrap(),
    );
    pump_until(|| sup.state.borrow().workers[&worker].row.state == "running").await;
    worker
}

async fn settled(sup: &Rc<Supervisor>, root: &WorkerId) {
    pump_until(|| !sup.state.borrow().roots[root].revoking).await;
}

fn close_req(worker: &WorkerId, key: &str) -> CloseRequest {
    CloseRequest {
        worker_id: worker.clone(),
        expected_authority_epoch: None,
        idempotency_key: IdempotencyKey::parse(key).unwrap(),
    }
}

struct SpokeRecorder {
    seen: Rc<RefCell<Vec<(WorkerId, WorkerId)>>>,
}

impl WorkerSubscriber for SpokeRecorder {
    fn scoped(&self, _env: &agent_core::delegation::scope::ScopedEnvelope) {}
    fn registry(&self, _root_thread: &str, _workers: &[WorkerSummary]) {}
    fn spoke(&self, from: &WorkerId, to: &WorkerId) {
        self.seen.borrow_mut().push((from.clone(), to.clone()));
    }
}

/// Criterion 1 & 2: siblings and cousins under the same root can message each other; sending to
/// self or to a worker under another root is refused `not_found`.
#[test]
fn peer_send_works_for_siblings_and_cousins_and_refuses_self_and_other_root() {
    in_context(async {
        let (dir, sup, root_a) = harness();
        let sib_a = spawn_idle(&sup, &root_a, plan_spawn("sib-a", "sa", "work")).await;
        let sib_b = spawn_idle(&sup, &root_a, plan_spawn("sib-b", "sb", "work")).await;
        let cousin_a = spawn_idle(&sup, &sib_a, plan_spawn("cousin-a", "ca", "work")).await;
        let cousin_b = spawn_idle(&sup, &sib_b, plan_spawn("cousin-b", "cb", "work")).await;

        // Sibling -> sibling.
        let receipt = sup
            .send_worker(
                &sib_a,
                peer_send(
                    &sib_b,
                    MessageKind::Question,
                    "ready to merge?",
                    Delivery::NextTurn,
                    "sib-ab",
                ),
            )
            .await
            .expect("sibling send");
        let op = receipt["operation_id"].as_str().unwrap().to_owned();
        let msg_id = receipt["message_id"].as_str().unwrap().to_owned();
        pump_until(|| dispatch(&sup, &op) == "confirmed").await;
        assert_eq!(message(&sup, &msg_id).delivery_state, "provider_confirmed");

        // Cousin -> cousin (both Plan, different parents, same root).
        let receipt = sup
            .send_worker(
                &cousin_a,
                peer_send(
                    &cousin_b,
                    MessageKind::Report,
                    "schema is ready",
                    Delivery::NextTurn,
                    "cousin-ab",
                ),
            )
            .await
            .expect("cousin send");
        let op = receipt["operation_id"].as_str().unwrap().to_owned();
        pump_until(|| dispatch(&sup, &op) == "confirmed").await;

        // Sending to self -> NotFound.
        let self_err = sup
            .send_worker(
                &sib_a,
                peer_send(
                    &sib_a,
                    MessageKind::Question,
                    "myself",
                    Delivery::NextTurn,
                    "self-1",
                ),
            )
            .await
            .expect_err("self-send refused");
        assert_eq!(self_err.code, ErrorCode::NotFound);

        // Non-direct-child sending directly to the root -> NotFound.
        let root_err = sup
            .send_worker(
                &cousin_a,
                peer_send(
                    &root_a,
                    MessageKind::Report,
                    "skip parent",
                    Delivery::NextTurn,
                    "root-1",
                ),
            )
            .await
            .expect_err("grandchild -> root refused");
        assert_eq!(root_err.code, ErrorCode::NotFound);

        // Sending to a worker under another root -> NotFound.
        let (_, root_b) = insert_root(&sup, dir.path(), "other root", "other", None);
        let other_worker = spawn_idle(&sup, &root_b, plan_spawn("other-w", "ow", "work")).await;
        let cross_err = sup
            .send_worker(
                &sib_a,
                peer_send(
                    &other_worker,
                    MessageKind::Question,
                    "hi other root",
                    Delivery::NextTurn,
                    "cross-1",
                ),
            )
            .await
            .expect_err("cross-root refused");
        assert_eq!(cross_err.code, ErrorCode::NotFound);

        stop(&sup).await;
    });
}

/// Criterion 3: a sibling send uses the sender's mode as its ceiling; a Plan worker cannot
/// message a writing sibling, while Plan -> Plan and Ask -> Plan succeed.
#[test]
fn peer_send_enforces_sender_mode_ceiling() {
    in_context(async {
        let (dir, sup, root) = harness();
        agent_kit::test_support::init_repo_at(dir.path(), &[("README.md", b"x\n")]);
        let planner_a = spawn_idle(&sup, &root, plan_spawn("planner-a", "pa", "work")).await;
        let planner_b = spawn_idle(&sup, &root, plan_spawn("planner-b", "pb", "work")).await;
        let writer = spawn_idle(&sup, &root, ask_spawn("writer", "wr", "work")).await;

        // Plan -> Ask (writing sibling): refused AuthorityDenied for every kind.
        for (i, kind) in [
            MessageKind::Instruction,
            MessageKind::Question,
            MessageKind::Report,
            MessageKind::Reply,
        ]
        .into_iter()
        .enumerate()
        {
            let err = sup
                .send_worker(
                    &planner_a,
                    peer_send(
                        &writer,
                        kind,
                        "edit this file",
                        Delivery::NextTurn,
                        &format!("deny-{i}"),
                    ),
                )
                .await
                .expect_err("plan cannot message writer");
            assert_eq!(err.code, ErrorCode::AuthorityDenied, "{kind:?}");
        }

        // Plan -> Plan: allowed.
        let r1 = sup
            .send_worker(
                &planner_a,
                peer_send(
                    &planner_b,
                    MessageKind::Question,
                    "what did you find?",
                    Delivery::NextTurn,
                    "pp-ok",
                ),
            )
            .await
            .expect("plan -> plan allowed");
        let op1 = r1["operation_id"].as_str().unwrap().to_owned();
        pump_until(|| dispatch(&sup, &op1) == "confirmed").await;

        // Ask -> Plan: allowed.
        let r2 = sup
            .send_worker(
                &writer,
                peer_send(
                    &planner_a,
                    MessageKind::Instruction,
                    "check this diff",
                    Delivery::NextTurn,
                    "wp-ok",
                ),
            )
            .await
            .expect("ask -> plan allowed");
        let op2 = r2["operation_id"].as_str().unwrap().to_owned();
        pump_until(|| dispatch(&sup, &op2) == "confirmed").await;

        stop(&sup).await;
    });
}

/// Criterion 4: a sibling message wakes the recipient's parent (the root) via the existing wake
/// path, redacting secrets before cutting to `WAKE_BUDGET`, and emits `WorkerSubscriber::spoke`.
#[test]
fn peer_send_wakes_recipient_parent_redacted_and_notifies_spoke() {
    in_context(async {
        let (dir, sup, root) = harness();
        let r = root_session(&sup, dir.path(), &root).await;
        let root_thread = sup.state.borrow().roots[&root].row.root_thread_id.clone();
        let seen_spoke: Rc<RefCell<Vec<(WorkerId, WorkerId)>>> = Rc::default();
        let sub: Rc<dyn WorkerSubscriber> = Rc::new(SpokeRecorder {
            seen: seen_spoke.clone(),
        });
        sup.subscribe(&root_thread, Rc::downgrade(&sub));

        let sib_a = spawn_idle(&sup, &root, plan_spawn("sib-a", "w-sa", "work")).await;
        let sib_b = spawn_idle(&sup, &root, plan_spawn("sib-b", "w-sb", "work")).await;
        // Wait for spawn-completion wakes to finish so we isolate the peer-message wake.
        pump_until(|| !r.session.status().running_turn && r.prompts().contains("sib-b")).await;
        settle().await;
        pump_until(|| !r.session.status().running_turn).await;

        let secret = format!("ghp_{}", "S".repeat(36));
        let receipt = sup
            .send_worker(
                &sib_a,
                peer_send(
                    &sib_b,
                    MessageKind::Report,
                    &format!("coordinated update; secret {secret}"),
                    Delivery::NextTurn,
                    "peer-wake",
                ),
            )
            .await
            .expect("peer send");
        let op = receipt["operation_id"].as_str().unwrap().to_owned();
        pump_until(|| dispatch(&sup, &op) == "confirmed").await;

        // `WorkerSubscriber::spoke` saw (sib_a, sib_b).
        assert!(
            seen_spoke
                .borrow()
                .contains(&(sib_a.clone(), sib_b.clone())),
            "spoke must fire for peer message: {:?}",
            seen_spoke.borrow()
        );

        // Recipient's parent (the root) is woken with the redacted message naming both workers.
        pump_until(|| r.prompts().contains("coordinated update")).await;
        let prompts = r.prompts();
        assert!(
            prompts.contains(&format!("sent sib-b ({sib_b}) a message.")),
            "{prompts}"
        );
        assert!(!prompts.contains(&secret), "secret must be redacted");
        assert!(
            !prompts.contains("ghp_SSSS"),
            "secret prefix must be redacted"
        );

        r.session.shutdown(false);
        stop(&sup).await;
    });
}

/// Criterion 5 & 6 (late/missing/orphaned): if the recipient closes while a sibling message is
/// queued, the operation fails and the message is cancelled.
#[test]
fn peer_send_fails_when_recipient_closes_while_queued() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let sib_a = spawn_idle(&sup, &root, plan_spawn("sib-a", "rc-a", "work")).await;
        let sib_b = spawn_holding(&sup, &root, "sib-b", "rc-b").await;

        let receipt = sup
            .send_worker(
                &sib_a,
                peer_send(
                    &sib_b,
                    MessageKind::Instruction,
                    "after your turn",
                    Delivery::NextTurn,
                    "rc-msg",
                ),
            )
            .await
            .expect("queued");
        let op = receipt["operation_id"].as_str().unwrap().to_owned();
        let msg_id = receipt["message_id"].as_str().unwrap().to_owned();
        assert_eq!(sup.state.borrow().deferred[&sib_b].len(), 1);

        // Recipient closes while the message is queued.
        sup.close_worker_call(&root, close_req(&sib_b, "close-b"))
            .await
            .unwrap();
        settled(&sup, &root).await;

        assert_eq!(dispatch(&sup, &op), "failed");
        assert_eq!(message(&sup, &msg_id).delivery_state, "cancelled");
        assert!(!sup.state.borrow().deferred.contains_key(&sib_b));

        stop(&sup).await;
    });
}

/// Criterion 5 & 6 (late/missing/orphaned): if the sender is revoked/closed before delivery,
/// its queued sibling message is cancelled and fails rather than being delivered when the
/// recipient becomes idle, while a surviving sibling's queued message still delivers.
#[test]
fn peer_send_fails_when_sender_revoked_before_delivery() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let sib_a = spawn_idle(&sup, &root, plan_spawn("sib-a", "sr-a", "work")).await;
        let sib_c = spawn_idle(&sup, &root, plan_spawn("sib-c", "sr-c", "work")).await;
        let sib_b = spawn_holding(&sup, &root, "sib-b", "sr-b").await;

        let r_ab = sup
            .send_worker(
                &sib_a,
                peer_send(
                    &sib_b,
                    MessageKind::Instruction,
                    "from revoked a",
                    Delivery::NextTurn,
                    "sr-ab",
                ),
            )
            .await
            .expect("queued ab");
        let op_ab = r_ab["operation_id"].as_str().unwrap().to_owned();
        let msg_ab = r_ab["message_id"].as_str().unwrap().to_owned();

        let r_cb = sup
            .send_worker(
                &sib_c,
                peer_send(
                    &sib_b,
                    MessageKind::Instruction,
                    "from surviving c",
                    Delivery::NextTurn,
                    "sr-cb",
                ),
            )
            .await
            .expect("queued cb");
        let op_cb = r_cb["operation_id"].as_str().unwrap().to_owned();
        assert_eq!(sup.state.borrow().deferred[&sib_b].len(), 2);

        // Sender A is closed before delivery.
        sup.close_worker_call(&root, close_req(&sib_a, "close-a"))
            .await
            .unwrap();
        settled(&sup, &root).await;

        assert_eq!(dispatch(&sup, &op_ab), "failed");
        assert_eq!(message(&sup, &msg_ab).delivery_state, "cancelled");
        assert_eq!(sup.state.borrow().deferred[&sib_b].len(), 1);

        // Cancel B's holding run so B drains its deferred queue: only C's message delivers.
        let run_b = sup.state.borrow().workers[&sib_b].run.clone();
        sup.cancel_worker_call(
            &root,
            CancelRequest {
                worker_id: sib_b.clone(),
                expected_run_id: run_b,
                expected_authority_epoch: None,
                idempotency_key: IdempotencyKey::parse("cancel-b").unwrap(),
            },
        )
        .await
        .unwrap();
        pump_until(|| dispatch(&sup, &op_cb) == "confirmed").await;
        assert_eq!(dispatch(&sup, &op_ab), "failed");

        stop(&sup).await;
    });
}

/// Criterion 6 (late/missing/orphaned): if the recipient's parent (the root) stopped before a
/// peer wake fires, the wake is dropped per the existing stop rule.
#[test]
fn peer_send_wake_is_dropped_after_parent_stopped() {
    in_context(async {
        let (dir, sup, root) = harness();
        let r = root_session(&sup, dir.path(), &root).await;
        let root_thread = sup.state.borrow().roots[&root].row.root_thread_id.clone();
        let sib_a = spawn_idle(&sup, &root, plan_spawn("sib-a", "ps-a", "work")).await;
        let sib_b = spawn_idle(&sup, &root, plan_spawn("sib-b", "ps-b", "work")).await;
        pump_until(|| !r.session.status().running_turn && r.prompts().contains("sib-b")).await;
        settle().await;
        pump_until(|| !r.session.status().running_turn).await;

        // Hold the root in a running turn, send a sibling message so its wake is queued,
        // then stop the root before the turn releases: the queued peer wake must be dropped.
        r.hold(true);
        r.session.send_prompt("root busy");
        pump_until(|| r.prompts().contains("root busy")).await;
        let receipt = sup
            .send_worker(
                &sib_a,
                peer_send(
                    &sib_b,
                    MessageKind::Report,
                    "queued before stop",
                    Delivery::NextTurn,
                    "ps-q",
                ),
            )
            .await
            .expect("peer send");
        let op = receipt["operation_id"].as_str().unwrap().to_owned();
        pump_until(|| dispatch(&sup, &op) == "confirmed").await;

        sup.root_stop(&root_thread);
        release(&sup, &r).await;
        settle().await;
        assert!(
            !r.prompts().contains("queued before stop"),
            "stopped root must not be woken by a peer wake queued before stop: {}",
            r.prompts()
        );

        // A late peer wake arriving after the stop is also dropped.
        sup.queue_peer_wake(
            &sib_a,
            &sib_b,
            "late peer message after stop",
            agent_core::delegation::wake::Shown::Message(
                agent_core::delegation::MessageId::from_suffix(&"9".repeat(32)).unwrap(),
            ),
        );
        settle().await;
        assert!(
            !r.prompts().contains("late peer message after stop"),
            "stopped root must not be woken by peer message after stop: {}",
            r.prompts()
        );
        assert_eq!(
            sup.state
                .borrow()
                .wakes
                .get(&root)
                .map_or(0, |q| q.pending()),
            0
        );

        r.session.shutdown(false);
        stop(&sup).await;
    });
}
