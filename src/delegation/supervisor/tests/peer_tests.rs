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

/// Blocker fix: if the root reads the recipient's page before a queued peer wake fires,
/// `wake_shown` deduplicates it via `Shown::Event(seq)` on the recipient and no second wake runs.
#[test]
fn peer_wake_is_deduplicated_when_root_reads_recipient_page_first() {
    in_context(async {
        let (dir, sup, root) = harness();
        let r = root_session(&sup, dir.path(), &root).await;
        connect(&sup, &root, ConnId(71)).await;
        let sib_a = spawn_idle(&sup, &root, plan_spawn("sib-a", "dd-a", "work")).await;
        let sib_b = spawn_idle(&sup, &root, plan_spawn("sib-b", "dd-b", "work")).await;
        pump_until(|| !r.session.status().running_turn && r.prompts().contains("sib-b")).await;
        settle().await;
        pump_until(|| !r.session.status().running_turn).await;

        // Hold the root busy while sib_a sends to sib_b.
        r.hold(true);
        r.session.send_prompt("root busy reading");
        pump_until(|| r.prompts().contains("root busy reading")).await;
        let receipt = sup
            .send_worker(
                &sib_a,
                peer_send(
                    &sib_b,
                    MessageKind::Report,
                    "already read on b",
                    Delivery::NextTurn,
                    "dd-msg",
                ),
            )
            .await
            .expect("peer send");
        let op = receipt["operation_id"].as_str().unwrap().to_owned();
        pump_until(|| dispatch(&sup, &op) == "confirmed").await;

        // Root reads sib_b's page before the wake fires.
        let page = tool(
            &sup,
            ConnId(71),
            1,
            ToolRequest::Read(ReadRequest {
                target: Some(sib_b.clone()),
                ..Default::default()
            }),
        )
        .await;
        assert!(
            page.to_string().contains("already read on b"),
            "root's read of sib_b must include the peer message: {page:#}"
        );

        // Releasing the root must NOT wake it again with the already-read message.
        release(&sup, &r).await;
        settle().await;
        assert!(
            !r.prompts().contains("already read on b"),
            "deduplicated peer wake must not fire: {}",
            r.prompts()
        );

        r.session.shutdown(false);
        stop(&sup).await;
    });
}

/// Root -> grandchild is classified as `ParentToChild` (a root instruction): succeeds for
/// `instruction`, refuses `report`, obeys the root's mode ceiling, and produces no peer wake.
#[test]
fn root_can_instruct_grandchild_without_peer_wake() {
    in_context(async {
        let (dir, sup, root) = harness();
        let r = root_session(&sup, dir.path(), &root).await;
        let child = spawn_idle(&sup, &root, plan_spawn("child", "rg-c", "work")).await;
        let grand = spawn_idle(&sup, &child, plan_spawn("grand", "rg-g", "work")).await;
        pump_until(|| !r.session.status().running_turn && r.prompts().contains("child")).await;
        settle().await;
        pump_until(|| !r.session.status().running_turn).await;

        // Root -> grandchild with `report` is refused InvalidArgument (ParentToChild only allows
        // instruction/reply).
        let bad = sup
            .send_worker(
                &root,
                peer_send(
                    &grand,
                    MessageKind::Report,
                    "not allowed",
                    Delivery::NextTurn,
                    "rg-bad",
                ),
            )
            .await
            .expect_err("root -> grandchild report refused");
        assert_eq!(bad.code, ErrorCode::InvalidArgument);

        // Root -> grandchild with `instruction` succeeds and does NOT wake the root.
        let ok = sup
            .send_worker(
                &root,
                peer_send(
                    &grand,
                    MessageKind::Instruction,
                    "direct root instruction to grandchild",
                    Delivery::NextTurn,
                    "rg-ok",
                ),
            )
            .await
            .expect("root -> grandchild instruction allowed");
        let op = ok["operation_id"].as_str().unwrap().to_owned();
        pump_until(|| dispatch(&sup, &op) == "confirmed").await;
        settle().await;
        assert!(
            !r.prompts()
                .contains("direct root instruction to grandchild"),
            "root must not be peer-woken for its own instruction"
        );

        r.session.shutdown(false);
        stop(&sup).await;
    });
}

/// Declared capabilities cannot be laundered via a peer `instruction`: a sender that may not
/// edit cannot instruct an edit-capable sibling, at acceptance or at dispatch, while `question`
/// is judged by mode ceiling only and an `instruction` to a covered sibling succeeds.
#[test]
fn peer_instruction_enforces_declared_capabilities_at_acceptance_and_dispatch() {
    use agent_core::delegation::authority::Capability;
    in_context(async {
        let (dir, sup, root) = harness();
        agent_kit::test_support::init_repo_at(dir.path(), &[("README.md", b"x\n")]);

        let mut net_req = ask_spawn("net-only", "cap-net", "work");
        net_req.capabilities = Some(vec![Capability::Network]);
        let net_only = spawn_idle(&sup, &root, net_req).await;

        let mut net2_req = ask_spawn("net-peer", "cap-net2", "work");
        net2_req.capabilities = Some(vec![Capability::Network]);
        let net_peer = spawn_idle(&sup, &root, net2_req).await;

        // Default Ask worker (no declared capabilities -> effective [Edit, Exec, Network]).
        let can_edit = spawn_idle(&sup, &root, ask_spawn("can-edit", "cap-edit", "work")).await;

        // Acceptance: net_only -> can_edit instruction is refused AuthorityDenied.
        let denied = sup
            .send_worker(
                &net_only,
                peer_send(
                    &can_edit,
                    MessageKind::Instruction,
                    "please edit main.rs",
                    Delivery::NextTurn,
                    "cap-deny",
                ),
            )
            .await
            .expect_err("cannot launder edit capability via peer instruction");
        assert_eq!(denied.code, ErrorCode::AuthorityDenied);

        // Acceptance: net_only -> can_edit question is allowed (mode ceiling only).
        let q = sup
            .send_worker(
                &net_only,
                peer_send(
                    &can_edit,
                    MessageKind::Question,
                    "which file owns this?",
                    Delivery::NextTurn,
                    "cap-q",
                ),
            )
            .await
            .expect("peer question allowed under mode ceiling");
        let q_op = q["operation_id"].as_str().unwrap().to_owned();
        pump_until(|| dispatch(&sup, &q_op) == "confirmed").await;

        // Acceptance: net_only -> net_peer instruction is allowed (capabilities covered).
        let ok = sup
            .send_worker(
                &net_only,
                peer_send(
                    &net_peer,
                    MessageKind::Instruction,
                    "fetch the docs",
                    Delivery::NextTurn,
                    "cap-ok",
                ),
            )
            .await
            .expect("covered peer instruction allowed");
        let ok_op = ok["operation_id"].as_str().unwrap().to_owned();
        pump_until(|| dispatch(&sup, &ok_op) == "confirmed").await;

        // Dispatch-time check: dispatch_check also refuses net_only -> can_edit Peer Instruction.
        let epoch = sup.epoch(&net_only).unwrap();
        let peer_inst = crate::delegation::seam::InputSource::Message {
            id: agent_core::delegation::MessageId::from_suffix(&"c".repeat(32)).unwrap(),
            kind: MessageKind::Instruction,
            direction: agent_core::delegation::mailbox::Direction::Peer,
        };
        let disp_err = sup
            .dispatch_check(&net_only, &can_edit, epoch, None, Some(&peer_inst))
            .expect_err("dispatch_check must enforce peer capability ceiling");
        assert_eq!(disp_err.code, ErrorCode::AuthorityDenied);

        stop(&sup).await;
    });
}

/// A non-root parent is not woken for peer messages to its child, but sees them on
/// `cross_agent_read` for that child.
#[test]
fn non_root_parent_sees_peer_message_to_its_child_on_read_without_waking_root() {
    in_context(async {
        let (dir, sup, root) = harness();
        let r = root_session(&sup, dir.path(), &root).await;
        let sib_a = spawn_idle(&sup, &root, plan_spawn("sib-a", "nrp-a", "work")).await;
        let sib_b = spawn_idle(&sup, &root, plan_spawn("sib-b", "nrp-b", "work")).await;
        let cousin_a = spawn_idle(&sup, &sib_a, plan_spawn("cousin-a", "nrp-ca", "work")).await;
        let cousin_b = spawn_idle(&sup, &sib_b, plan_spawn("cousin-b", "nrp-cb", "work")).await;
        pump_until(|| !r.session.status().running_turn && r.prompts().contains("sib-b")).await;
        settle().await;
        pump_until(|| !r.session.status().running_turn).await;

        let receipt = sup
            .send_worker(
                &cousin_a,
                peer_send(
                    &cousin_b,
                    MessageKind::Report,
                    "cousin handoff note",
                    Delivery::NextTurn,
                    "nrp-msg",
                ),
            )
            .await
            .expect("cousin send");
        let op = receipt["operation_id"].as_str().unwrap().to_owned();
        pump_until(|| dispatch(&sup, &op) == "confirmed").await;

        // Non-root parent sib_b reads cousin_b's page and sees cousin_a's message.
        connect(&sup, &sib_b, ConnId(72)).await;
        let page = tool(
            &sup,
            ConnId(72),
            1,
            ToolRequest::Read(ReadRequest {
                target: Some(cousin_b.clone()),
                ..Default::default()
            }),
        )
        .await;
        assert!(
            page.to_string().contains("cousin handoff note"),
            "non-root parent must see peer message to its child: {page:#}"
        );

        // Root is NOT woken because cousin_b's parent is sib_b, not root.
        settle().await;
        assert!(
            !r.prompts().contains("cousin handoff note"),
            "root must not be woken for a peer message whose recipient's parent is non-root"
        );

        r.session.shutdown(false);
        stop(&sup).await;
    });
}

/// NITs: sending to a closed recipient is refused `WorkerClosed`; a queued peer wake whose sender
/// closes before the wake fires still frames and delivers cleanly with the sender's identity.
#[test]
fn closed_recipient_is_refused_and_wake_survives_sender_close() {
    in_context(async {
        let (dir, sup, root) = harness();
        let r = root_session(&sup, dir.path(), &root).await;
        let sib_a = spawn_idle(&sup, &root, plan_spawn("sib-a", "cl-a", "work")).await;
        let sib_b = spawn_idle(&sup, &root, plan_spawn("sib-b", "cl-b", "work")).await;
        let sib_c = spawn_idle(&sup, &root, plan_spawn("sib-c", "cl-c", "work")).await;
        pump_until(|| !r.session.status().running_turn && r.prompts().contains("sib-c")).await;
        settle().await;
        pump_until(|| !r.session.status().running_turn).await;

        // Hold root busy, send sib_a -> sib_b so a peer wake is queued, then close sib_a before
        // releasing root: the queued wake still delivers cleanly with sib_a's name and id.
        r.hold(true);
        r.session.send_prompt("root busy while sender closes");
        pump_until(|| r.prompts().contains("root busy while sender closes")).await;
        let receipt = sup
            .send_worker(
                &sib_a,
                peer_send(
                    &sib_b,
                    MessageKind::Report,
                    "before sender closed",
                    Delivery::NextTurn,
                    "cl-msg",
                ),
            )
            .await
            .expect("peer send");
        let op = receipt["operation_id"].as_str().unwrap().to_owned();
        pump_until(|| dispatch(&sup, &op) == "confirmed").await;

        sup.close_worker_call(&root, close_req(&sib_a, "close-sender-after-wake"))
            .await
            .unwrap();
        settled(&sup, &root).await;

        release(&sup, &r).await;
        pump_until(|| r.prompts().contains("before sender closed")).await;
        assert!(
            r.prompts()
                .contains(&format!("Sub-agent sib-a (claude · synthetic-model, {sib_a}) sent sib-b ({sib_b}) a message.")),
            "{}",
            r.prompts()
        );

        // Sending to a closed recipient (sib_a) from sib_c is refused WorkerClosed.
        let closed_err = sup
            .send_worker(
                &sib_c,
                peer_send(
                    &sib_a,
                    MessageKind::Question,
                    "are you there?",
                    Delivery::NextTurn,
                    "cl-closed",
                ),
            )
            .await
            .expect_err("send to closed recipient refused");
        assert_eq!(closed_err.code, ErrorCode::WorkerClosed);

        r.session.shutdown(false);
        stop(&sup).await;
    });
}
