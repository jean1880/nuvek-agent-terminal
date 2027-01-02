use super::*;
use agent_core::delegation::mailbox::MAX_RESULT_PARTS;
use agent_core::delegation::MessageId;
use agent_core::event::{Envelope, Event};

/// An operation's stored dispatch state.
fn dispatch(sup: &Rc<Supervisor>, op: &str) -> String {
    sup.services
        .handle
        .reader()
        .delegation_operation(op)
        .unwrap()
        .unwrap()
        .dispatch_state
}

/// Returns a message's stored row.
fn message(sup: &Rc<Supervisor>, id: &str) -> agent_kit::store::delegation::MessageRow {
    sup.services
        .handle
        .reader()
        .delegation_message(id)
        .unwrap()
        .unwrap()
}

/// A child whose task turn stays open.
async fn spawn_holding(sup: &Rc<Supervisor>, root: &WorkerId, key: &str) -> WorkerId {
    let mut request = spawn_request(key);
    request.task = "hold".into();
    let worker = spawned(&sup.spawn_worker(root, request).await.unwrap());
    pump_until(|| sup.state.borrow().workers[&worker].row.state == "running").await;
    worker
}

/// A child that ran its task and is idle, its process up.
async fn spawn_idle(sup: &Rc<Supervisor>, root: &WorkerId, key: &str) -> WorkerId {
    let worker = spawned(&sup.spawn_worker(root, spawn_request(key)).await.unwrap());
    pump_until(|| {
        let state = sup.state.borrow();
        let w = &state.workers[&worker];
        w.row.state == "completed" && w.run.is_none()
    })
    .await;
    worker
}

async fn settled(sup: &Rc<Supervisor>, root: &WorkerId) {
    pump_until(|| !sup.state.borrow().roots[root].revoking).await;
}

fn close_request(worker: &WorkerId, key: &str) -> CloseRequest {
    CloseRequest {
        worker_id: worker.clone(),
        expected_authority_epoch: None,
        idempotency_key: IdempotencyKey::parse(key).unwrap(),
    }
}

/// How a sibling is lost.
#[derive(Clone, Copy, Debug)]
enum Loss {
    Close,
    FailureExit,
}

async fn lose(sup: &Rc<Supervisor>, root: &WorkerId, worker: &WorkerId, loss: Loss) {
    match loss {
        Loss::Close => {
            sup.close_worker_call(root, close_request(worker, "lose-sibling"))
                .await
                .unwrap();
        }
        Loss::FailureExit => sup.fail_worker(
            worker,
            error(ErrorCode::ProviderUnavailable, "the sibling's agent failed"),
        ),
    }
    settled(sup, root).await;
}

/// The refusal a Codex run gives a steer it cannot take, for the control tagged `tag`.
fn refusal(tag: &str) -> Envelope {
    let mut env = Envelope::new(Event::ControlResult {
        ok: None,
        error: Some("no active turn to steer".into()),
    });
    env.request = Some(tag.to_owned());
    env
}

/// A refused `auto` steer falls back to the next turn.
#[test]
fn a_refused_auto_steer_is_delivered_on_the_next_turn() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let worker = spawn_holding(&sup, &root, "steer-busy").await;
        let first = sup.state.borrow().workers[&worker].run.clone().unwrap();
        let mut request = instruction(&worker, "after the refusal", "steer-auto");
        request.delivery = Delivery::Auto;
        let receipt = sup.send_worker(&root, request).await.unwrap();
        let op = receipt["operation_id"].as_str().unwrap().to_owned();
        let id = receipt["message_id"].as_str().unwrap().to_owned();
        assert!(
            sup.state.borrow().controls.contains_key(&op),
            "written live, awaiting its outcome"
        );
        sup.delivery_control(&worker, &refusal(&op));
        pump_until(|| dispatch(&sup, &op) == "confirmed").await;
        let row = message(&sup, &id);
        assert_eq!(row.delivery_state, "provider_confirmed");
        let reached = row.recipient_run_id.expect("the run it was delivered in");
        assert_ne!(reached, first.as_str(), "delivered on the next turn");
        let run = sup
            .services
            .handle
            .reader()
            .delegation_run(&reached)
            .unwrap()
            .unwrap();
        assert_eq!(run.worker_id, worker.as_str());
        stop(&sup).await;
    });
}

/// Checks that a refused `this_run` steer has no next turn.
#[test]
fn a_refused_strict_steer_still_fails() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let worker = spawn_holding(&sup, &root, "strict-busy").await;
        let mut request = instruction(&worker, "now or never", "steer-strict");
        request.delivery = Delivery::ThisRun;
        let receipt = sup.send_worker(&root, request).await.unwrap();
        let op = receipt["operation_id"].as_str().unwrap().to_owned();
        let id = receipt["message_id"].as_str().unwrap().to_owned();
        sup.delivery_control(&worker, &refusal(&op));
        pump_until(|| dispatch(&sup, &op) == "failed").await;
        let stored = sup
            .services
            .handle
            .reader()
            .delegation_operation(&op)
            .unwrap()
            .unwrap();
        assert!(stored
            .error_json
            .unwrap()
            .contains("strict steer was refused"));
        assert_eq!(message(&sup, &id).delivery_state, "failed");
        assert!(sup
            .state
            .borrow()
            .deferred
            .get(&worker)
            .is_none_or(|q| q.is_empty()));
        stop(&sup).await;
    });
}

/// Checks that an `auto` message whose run ends during acceptance goes to the next turn.
#[test]
fn an_auto_send_whose_run_ends_during_its_acceptance_waits_for_the_next_turn() {
    in_context(async {
        let (dir, sup, root) = harness();
        let worker = spawn_holding(&sup, &root, "auto-ended").await;
        let first = sup.state.borrow().workers[&worker].run.clone().unwrap();
        let hold = Rc::new(std::cell::Cell::new(true));
        sup.state.borrow_mut().hold_send_accept = Some(hold.clone());
        let receipt: Rc<RefCell<Option<Result<Value, ToolError>>>> = Rc::default();
        {
            let (sup, worker, root, slot) =
                (sup.clone(), worker.clone(), root.clone(), receipt.clone());
            glib::spawn_future_local(async move {
                let mut request = instruction(&worker, "AUTO_AFTER_END", "auto-ended-send");
                request.delivery = Delivery::Auto;
                *slot.borrow_mut() = Some(sup.send_worker(&root, request).await);
            });
        }
        pump_until(|| sup.state.borrow().delivery_holds.contains_key(&worker)).await;
        let session = sup.state.borrow().workers[&worker].session().unwrap();
        assert!(session.interrupt_run());
        pump_until(|| sup.state.borrow().workers[&worker].run.is_none()).await;
        hold.set(false);
        pump_until(|| receipt.borrow().is_some()).await;
        let receipt = receipt.borrow_mut().take().unwrap().expect("accepted");
        let op = receipt["operation_id"].as_str().unwrap().to_owned();
        let id = receipt["message_id"].as_str().unwrap().to_owned();
        pump_until(|| dispatch(&sup, &op) == "confirmed").await;
        let row = message(&sup, &id);
        assert_eq!(row.delivery_state, "provider_confirmed");
        let reached = row.recipient_run_id.expect("the run it was delivered in");
        assert_ne!(reached, first.as_str(), "delivered on the next turn");
        let frames = std::fs::read_to_string(dir.path().join("frames.ndjson")).unwrap();
        assert_eq!(
            frames.matches("AUTO_AFTER_END").count(),
            2,
            "written once, echoed once"
        );
        stop(&sup).await;
    });
}

/// A follow-up run reserved under an epoch that moved on is refused as stale.
#[test]
fn a_follow_up_reserved_under_a_stale_epoch_is_refused_as_stale() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let worker = spawn_idle(&sup, &root, "stale-follow-up").await;
        let current = sup.epoch(&root).unwrap();
        let entry = crate::delegation::deferred::Delivery {
            worker: worker.clone(),
            input: crate::delegation::seam::DelegatedInput {
                operation: OperationId::from_suffix(&"5".repeat(32)).unwrap(),
                epoch: agent_core::delegation::AuthorityEpoch(current.0 + 1),
                source: crate::delegation::seam::InputSource::Message {
                    id: MessageId::from_suffix(&"5".repeat(32)).unwrap(),
                    kind: agent_core::delegation::mailbox::MessageKind::Instruction,
                    direction: agent_core::delegation::mailbox::Direction::ParentToChild,
                },
                from: root.clone(),
                from_label: "root".into(),
                text: "later".into(),
                plan: agent_core::delegation::mailbox::DeliveryPlan::StartTurn,
                tag: "stale".into(),
            },
            policy: Delivery::NextTurn,
            reserved: true,
        };
        let e = sup.reserve_run(&entry).await.expect_err("stale");
        assert_eq!(e.code, ErrorCode::StaleEpoch, "{e:?}");
        assert!(sup.state.borrow().workers[&worker].run.is_none());
        stop(&sup).await;
    });
}

/// Checks that a cancel accepted during a sibling's revocation goes out under the new epoch.
#[test]
fn a_cancel_accepted_during_a_siblings_revocation_still_cancels() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let worker = spawn_holding(&sup, &root, "cancel-revoking").await;
        let hold = Rc::new(std::cell::Cell::new(true));
        sup.state.borrow_mut().hold_cancel_accept = Some(hold.clone());
        let result: Rc<RefCell<Option<Result<Value, ToolError>>>> = Rc::default();
        {
            let (sup, worker, root, slot) =
                (sup.clone(), worker.clone(), root.clone(), result.clone());
            glib::spawn_future_local(async move {
                let r = sup
                    .cancel_worker_call(&root, cancel_request(&worker, "cancel-revoking"))
                    .await;
                *slot.borrow_mut() = Some(r);
            });
        }
        glib::timeout_future(Duration::from_millis(30)).await;
        sup.state
            .borrow_mut()
            .roots
            .get_mut(&root)
            .unwrap()
            .revoking = true;
        hold.set(false);
        glib::timeout_future(Duration::from_millis(100)).await;
        assert!(result.borrow().is_none(), "it waits for the revocation");
        sup.state
            .borrow_mut()
            .roots
            .get_mut(&root)
            .unwrap()
            .revoking = false;
        pump_until(|| result.borrow().is_some()).await;
        let receipt = result.borrow_mut().take().unwrap().expect("cancelled");
        let op = receipt["operation_id"].as_str().unwrap().to_owned();
        pump_until(|| {
            sup.state.borrow().workers[&worker].run.is_none() && dispatch(&sup, &op) == "confirmed"
        })
        .await;
        stop(&sup).await;
    });
}

/// A binding staged for `worker` that has not launched.
fn plant_staged(sup: &Rc<Supervisor>, worker: &WorkerId) {
    let binding = PreparedBinding {
        worker: worker.clone(),
        generation: ProcessGeneration(99),
        token: CapabilityToken::from_random([5; 32]),
        launch: crate::delegation::seam::LaunchBinding {
            open: None,
            env: Vec::new(),
            argv_tail: Vec::new(),
        },
        overlay: None,
        child_mcp: agent_core::delegation::launch::ChildMcpGrants::default(),
        notices: Vec::new(),
    };
    sup.state
        .borrow_mut()
        .workers
        .get_mut(worker)
        .unwrap()
        .staged = Some(binding);
}

/// Sends accepted during dispatch are delivered in order.
#[test]
fn sends_during_dispatch_wait_in_order() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let worker = spawn_idle(&sup, &root, "dispatching").await;
        sup.state
            .borrow_mut()
            .workers
            .get_mut(&worker)
            .unwrap()
            .dispatching = true;
        let first = sup
            .send_worker(&root, instruction(&worker, "first", "dispatch-first"))
            .await
            .unwrap();
        let second = sup
            .send_worker(&root, instruction(&worker, "second", "dispatch-second"))
            .await
            .unwrap();
        let first_op = first["operation_id"].as_str().unwrap();
        let second_op = second["operation_id"].as_str().unwrap();
        {
            let state = sup.state.borrow();
            let queue = &state.deferred[&worker];
            assert_eq!(queue.len(), 2);
            assert_eq!(queue[0].input.operation.as_str(), first_op);
            assert_eq!(queue[1].input.operation.as_str(), second_op);
        }
        sup.state
            .borrow_mut()
            .workers
            .get_mut(&worker)
            .unwrap()
            .dispatching = false;
        sup.drain_deferred(&worker);
        pump_until(|| dispatch(&sup, first_op) == "confirmed").await;
        pump_until(|| dispatch(&sup, second_op) == "confirmed").await;
        stop(&sup).await;
    });
}

/// A queued send reports failure to its sender if its worker is lost before delivery.
#[test]
fn sends_queued_during_dispatch_fail_when_the_worker_is_lost() {
    for loss in [Loss::Close, Loss::FailureExit] {
        in_context(async {
            let (_dir, sup, root) = harness();
            let worker = spawn_idle(&sup, &root, "dispatch-loss").await;
            sup.state
                .borrow_mut()
                .workers
                .get_mut(&worker)
                .unwrap()
                .dispatching = true;
            let request = instruction(&worker, "never delivered", "dispatch-loss-send");
            let receipt = sup.send_worker(&root, request.clone()).await.unwrap();
            let op = receipt["operation_id"].as_str().unwrap().to_owned();
            assert_eq!(dispatch(&sup, &op), "accepted");
            assert_eq!(sup.state.borrow().deferred[&worker].len(), 1);

            lose(&sup, &root, &worker, loss).await;
            pump_until(|| dispatch(&sup, &op) == "failed").await;
            let error = sup.send_worker(&root, request).await.unwrap_err();
            assert_eq!(
                error.code,
                match loss {
                    Loss::Close => ErrorCode::WorkerClosed,
                    Loss::FailureExit => ErrorCode::StaleEpoch,
                },
                "{loss:?}: the sender can read the stored failure"
            );
            pump_until(|| !lost_notices(&sup, &root, &worker).is_empty()).await;
            glib::timeout_future(Duration::from_millis(100)).await;
            assert_eq!(lost_notices(&sup, &root, &worker).len(), 1, "{loss:?}");
            stop(&sup).await;
        });
    }
}

/// A busy sibling's queued next-turn instruction and a starting sibling.
#[test]
fn queued_and_starting_work_of_siblings_survives_a_close_and_a_failure_exit() {
    for loss in [Loss::Close, Loss::FailureExit] {
        in_context(async {
            let (dir, sup, root) = harness();
            let busy = spawn_holding(&sup, &root, "busy").await;
            let queued = sup
                .send_worker(&root, instruction(&busy, "queued for later", "queued"))
                .await
                .unwrap();
            let queued_op = queued["operation_id"].as_str().unwrap().to_owned();
            let queued_id = queued["message_id"].as_str().unwrap().to_owned();
            assert_eq!(sup.state.borrow().deferred[&busy].len(), 1);
            let lost = spawn_idle(&sup, &root, "lost").await;
            std::fs::write(dir.path().join("hold-bootstrap"), "").unwrap();
            let starting = spawned(
                &sup.spawn_worker(&root, spawn_request("starting"))
                    .await
                    .unwrap(),
            );
            pump_until(|| {
                let state = sup.state.borrow();
                let w = &state.workers[&starting];
                w.session.is_some() && w.pending.is_some()
            })
            .await;
            plant_staged(&sup, &busy);
            let before = sup.epoch(&root).unwrap();
            lose(&sup, &root, &lost, loss).await;
            let now = sup.epoch(&root).unwrap();
            assert!(now > before, "{loss:?} bumps the epoch");
            {
                let state = sup.state.borrow();
                let entries = &state.deferred[&busy];
                assert_eq!(
                    entries.len(),
                    1,
                    "{loss:?}: the queued instruction survives"
                );
                assert_eq!(
                    entries[0].input.epoch, now,
                    "{loss:?}: moved to the new epoch"
                );
                assert!(
                    state.workers[&busy].staged.is_some(),
                    "{loss:?}: a sibling's staged launch survives"
                );
                assert_eq!(
                    state.workers[&starting].pending.as_ref().unwrap().epoch,
                    now,
                    "{loss:?}: the starting sibling's task moved to the new epoch"
                );
            }
            assert_eq!(message(&sup, &queued_id).delivery_state, "queued_next_turn");
            assert_eq!(dispatch(&sup, &queued_op), "accepted");
            sup.state
                .borrow_mut()
                .workers
                .get_mut(&busy)
                .unwrap()
                .staged = None;
            std::fs::remove_file(dir.path().join("hold-bootstrap")).unwrap();
            pump_until(|| {
                let state = sup.state.borrow();
                let w = &state.workers[&starting];
                assert_ne!(
                    w.row.state, "failed",
                    "{loss:?}: {:?}",
                    w.row.delegation_reason
                );
                w.row.state == "completed"
            })
            .await;
            let run = sup.state.borrow().workers[&busy].run.clone().unwrap();
            sup.cancel_bound_run(&busy, &run, "Delegated run cancelled");
            pump_until(|| dispatch(&sup, &queued_op) == "confirmed").await;
            assert_eq!(
                message(&sup, &queued_id).delivery_state,
                "provider_confirmed"
            );
            stop(&sup).await;
        });
    }
}

/// A compromised bridge's exit fences that worker.
#[test]
fn a_compromise_exit_fences_its_worker_and_leaves_siblings_queued_work() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let busy = spawn_holding(&sup, &root, "compromise-busy").await;
        let queued = sup
            .send_worker(
                &root,
                instruction(&busy, "still wanted", "compromise-queued"),
            )
            .await
            .unwrap();
        let queued_id = queued["message_id"].as_str().unwrap().to_owned();
        let lost = spawn_idle(&sup, &root, "compromised").await;
        connect(&sup, &lost, ConnId(71)).await;
        let lost_epoch = sup.epoch(&root).unwrap();
        sup.begin_revoke(&root, RevocationEvent::GenerationExited(lost.clone()));
        settled(&sup, &root).await;
        {
            let state = sup.state.borrow();
            assert!(state.workers[&lost].token.is_none(), "its token is killed");
            assert!(
                state.fences[&lost] >= lost_epoch,
                "its in-flight work is fenced"
            );
            assert_eq!(state.deferred[&busy].len(), 1);
        }
        assert!(
            sup.epoch_for(&lost, lost_epoch).is_err(),
            "work it captured before is void"
        );
        assert!(
            sup.epoch_for(&busy, lost_epoch).is_ok(),
            "a sibling's moves on to the new epoch"
        );
        assert_eq!(message(&sup, &queued_id).delivery_state, "queued_next_turn");
        stop(&sup).await;
    });
}

/// A Stop and a mode restriction still cancel queued work across the whole tree.
#[test]
fn a_stop_and_a_mode_restriction_still_cancel_queued_work_tree_wide() {
    for restrict in [false, true] {
        in_context(async {
            let (_dir, sup, root) = harness();
            let busy = spawn_holding(&sup, &root, "tree-busy").await;
            let queued = sup
                .send_worker(
                    &root,
                    instruction(&busy, "cancelled with the tree", "tree-queued"),
                )
                .await
                .unwrap();
            let op = queued["operation_id"].as_str().unwrap().to_owned();
            let id = queued["message_id"].as_str().unwrap().to_owned();
            if restrict {
                sup.revoke(
                    &root,
                    RevocationEvent::RootRestriction {
                        new_mode: Mode::Plan,
                    },
                )
                .await
                .unwrap();
            } else {
                let thread = sup.state.borrow().roots[&root].row.root_thread_id.clone();
                sup.root_stop(&thread);
                settled(&sup, &root).await;
            }
            assert!(
                sup.state
                    .borrow()
                    .deferred
                    .get(&busy)
                    .is_none_or(|q| q.is_empty()),
                "restrict={restrict}"
            );
            pump_until(|| message(&sup, &id).delivery_state == "cancelled").await;
            assert_eq!(dispatch(&sup, &op), "failed");
            stop(&sup).await;
        });
    }
}

/// A spawn whose binding is being prepared while a sibling is closed starts and runs its task.
#[test]
fn a_sibling_closed_during_binding_preparation_leaves_the_launch_going() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let sibling = spawn_idle(&sup, &root, "prep-sibling").await;
        let mut spawn = Box::pin(sup.spawn_worker(&root, spawn_request("prep-launch")));
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(spawn.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        let worker = sup
            .state
            .borrow()
            .workers
            .keys()
            .find(|id| *id != &root && *id != &sibling)
            .unwrap()
            .clone();
        assert!(
            sup.state.borrow().workers[&worker].session.is_none(),
            "still preparing"
        );
        lose(&sup, &root, &sibling, Loss::Close).await;
        spawn.await.unwrap();
        pump_until(|| {
            let state = sup.state.borrow();
            let w = &state.workers[&worker];
            assert_ne!(w.row.state, "failed", "{:?}", w.row.delegation_reason);
            w.row.state == "completed"
        })
        .await;
        stop(&sup).await;
    });
}

/// Checks that an agy launch checked while a sibling closes moves its token to the new epoch.
#[test]
fn a_sibling_closed_during_the_launch_proof_leaves_the_launch_allowed() {
    for own in [false, true] {
        in_context(async {
            let (dir, sup, root) = harness();
            configure_agy(&sup, dir.path());
            let sibling = spawn_idle(&sup, &root, "proof-sibling").await;
            let worker = spawn_idle(&sup, &root, "proof-launch").await;
            let epoch = sup.epoch(&root).unwrap();
            {
                let mut state = sup.state.borrow_mut();
                let w = state.workers.get_mut(&worker).unwrap();
                w.driver = Driver::Agy;
                w.token = Some(TokenSlot::new(
                    epoch,
                    ProcessGeneration(7),
                    CapabilityToken::from_random([6; 32]),
                    None,
                ));
            }
            let facts = crate::delegation::seam::DelegationLaunchFacts {
                generation: ProcessGeneration(7),
                argv: vec!["agy".into()],
                physical_cwd: dir.path().to_owned(),
                effective_home: Some(dir.path().to_owned()),
                config_redirect_vars: vec![],
            };
            let hooks = crate::delegation::attest::Hooks {
                supervisor: Rc::downgrade(&sup),
                worker: worker.clone(),
            };
            let mut proof = hooks.before_spawn(facts);
            std::future::poll_fn(|cx| {
                assert!(std::future::Future::poll(proof.as_mut(), cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            let closed = if own { &worker } else { &sibling };
            lose(&sup, &root, closed, Loss::Close).await;
            let verdict = proof.await;
            if own {
                assert!(verdict.is_err(), "its own close refuses the launch");
            } else {
                assert_eq!(verdict, Ok(()), "a sibling's close does not");
                let state = sup.state.borrow();
                assert_eq!(
                    state.workers[&worker].token.as_ref().unwrap().epoch,
                    state.roots[&root].row.epoch()
                );
            }
            stop(&sup).await;
        });
    }
}

/// An instruction already taken off the queue for dispatch.
#[test]
fn a_sibling_closed_during_dispatch_leaves_the_delivery_going() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let sibling = spawn_idle(&sup, &root, "dispatch-sibling").await;
        let worker = spawn_idle(&sup, &root, "dispatch-target").await;
        let session = sup.child_session(&worker).unwrap();
        session.shutdown(true);
        pump_until(|| sup.state.borrow().workers[&worker].generations.is_empty()).await;
        settled(&sup, &root).await;
        let receipt = sup
            .send_worker(&root, instruction(&worker, "start again", "dispatch-send"))
            .await
            .unwrap();
        let op = receipt["operation_id"].as_str().unwrap().to_owned();
        assert!(
            sup.state
                .borrow()
                .deferred
                .get(&worker)
                .is_none_or(|q| q.is_empty()),
            "taken off the queue for dispatch"
        );
        assert!(sup.state.borrow().workers[&worker].dispatching);
        lose(&sup, &root, &sibling, Loss::Close).await;
        pump_until(|| {
            let state = dispatch(&sup, &op);
            assert_ne!(state, "failed", "the delivery was failed");
            state == "confirmed"
        })
        .await;
        stop(&sup).await;
    });
}

/// A retry after the epoch moved on gets what its first attempt did.
#[test]
fn a_retry_after_an_epoch_bump_replays_its_receipt_through_the_supervisor() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let first = sup
            .spawn_worker(&root, spawn_request("replayed"))
            .await
            .unwrap();
        let worker = spawned(&first);
        pump_until(|| sup.state.borrow().workers[&worker].run.is_none()).await;
        let old = sup.epoch(&root).unwrap();
        let sibling = spawn_idle(&sup, &root, "bump").await;
        lose(&sup, &root, &sibling, Loss::Close).await;
        assert!(sup.epoch(&root).unwrap() > old);
        let mut stale = spawn_request("replayed");
        stale.expected_authority_epoch = Some(old.0);
        for retry in [spawn_request("replayed"), stale] {
            let again = sup.spawn_worker(&root, retry).await.unwrap();
            assert_eq!(again["operation_id"], first["operation_id"]);
            assert_eq!(again["worker_id"], first["worker_id"]);
            assert_eq!(again["replayed"], true);
        }
        let mut changed = spawn_request("replayed");
        changed.task = "a different task".into();
        assert_eq!(
            sup.spawn_worker(&root, changed).await.unwrap_err().code,
            ErrorCode::IdempotencyConflict
        );
        let mut unused = spawn_request("never-used");
        unused.expected_authority_epoch = Some(old.0);
        assert_eq!(
            sup.spawn_worker(&root, unused).await.unwrap_err().code,
            ErrorCode::StaleEpoch
        );
        stop(&sup).await;
    });
}

/// The reports `worker` sent `root`, read back through the root's mailbox pages.
async fn read_reports(sup: &Rc<Supervisor>, conn: ConnId, worker: &WorkerId) -> Vec<String> {
    let mut out = Vec::new();
    let mut after = None;
    for id in 1..64 {
        let page = tool(
            sup,
            conn,
            id,
            ToolRequest::Read(ReadRequest {
                after: after.clone(),
                ..Default::default()
            }),
        )
        .await;
        let messages = page["messages"].as_array().cloned().unwrap_or_default();
        for m in &messages {
            if m["from"] == worker.as_str() && m["kind"] == "report" {
                out.push(m["text"].as_str().unwrap().to_owned());
            }
        }
        if messages.is_empty() && page["events"].as_array().is_none_or(|e| e.is_empty()) {
            break;
        }
        after = Some(
            agent_core::delegation::Cursor::parse(page["next_cursor"].as_str().unwrap()).unwrap(),
        );
    }
    out
}

/// The text a part carries without its header.
fn part_body(part: &str) -> &str {
    part.strip_prefix("[part ")
        .and_then(|rest| rest.split_once("]\n"))
        .map_or(part, |(_, text)| text)
}

/// A long answer reaches the parent whole, in parts it can page through.
#[test]
fn a_long_answer_is_read_back_in_full_from_its_parts() {
    in_context(async {
        let (dir, sup, root) = harness();
        connect(&sup, &root, ConnId(72)).await;
        let cap = sup.limits.max_message_bytes as usize;
        let answer: String = "Résumé — 日本語 🦀 answer line.\n".repeat(cap * 3 / 40 + 20);
        assert!(answer.len() > cap * 3);
        std::fs::write(dir.path().join("task-result"), &answer).unwrap();
        let worker = spawn_idle(&sup, &root, "long-answer").await;
        let parts = read_reports(&sup, ConnId(72), &worker).await;
        assert!(
            parts.len() > 1 && parts.len() <= MAX_RESULT_PARTS,
            "{} parts",
            parts.len()
        );
        for (i, part) in parts.iter().enumerate() {
            assert!(part.len() <= cap, "part {} is {} bytes", i + 1, part.len());
            assert!(part.starts_with(&format!("[part {}/{}]", i + 1, parts.len())));
        }
        let rebuilt: String = parts.iter().map(|p| part_body(p)).collect();
        assert_eq!(rebuilt.trim_end(), answer.trim_end(), "read back in full");
        stop(&sup).await;
    });
}

/// Checks that an answer past eight parts is cut and every part is within the cap.
#[test]
fn an_answer_past_eight_parts_is_cut() {
    in_context(async {
        let (_dir, sup, _root) = harness();
        let cap = sup.limits.max_message_bytes as usize;
        let answer = "é".repeat(cap * 5);
        let parts = crate::delegation::publish::result_messages(&sup, &answer, 0);
        assert_eq!(parts.len(), MAX_RESULT_PARTS);
        for part in &parts {
            assert!(part.len() <= cap, "{} bytes", part.len());
        }
        assert!(parts[0].contains("were cut"));
        stop(&sup).await;
    });
}

/// Only messages to a child are requeued.
#[test]
fn a_childs_report_is_never_requeued() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let worker = spawn_idle(&sup, &root, "report-child").await;
        connect(&sup, &worker, ConnId(73)).await;
        let report = tool(
            &sup,
            ConnId(73),
            1,
            ToolRequest::Send(report_to_parent("for the parent", "report-key")),
        )
        .await;
        let id = MessageId::parse(report["message_id"].as_str().unwrap()).unwrap();
        let before = message(&sup, id.as_str());
        assert!(sup
            .services
            .handle
            .reader()
            .requeue_refused_delegation_steer(&id)
            .is_err());
        assert_eq!(message(&sup, id.as_str()), before);
        assert_eq!(before.kind, "report");
        stop(&sup).await;
    });
}

/// How many startup checks the fake child has been sent so far.
fn startup_checks(dir: &std::path::Path) -> usize {
    std::fs::read_to_string(dir.join("frames.ndjson"))
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains("\"dir\": \"in\"") && l.contains("startup check"))
        .count()
}

/// The delivery's own target exits.
#[test]
fn a_targets_own_exit_during_preparation_fails_the_delivery() {
    in_context(async {
        let (dir, sup, root) = harness();
        let worker = spawn_idle(&sup, &root, "own-exit").await;
        let session = sup.child_session(&worker).unwrap();
        session.shutdown(true);
        pump_until(|| sup.state.borrow().workers[&worker].generations.is_empty()).await;
        settled(&sup, &root).await;
        let checks = startup_checks(dir.path());
        let receipt = sup
            .send_worker(&root, instruction(&worker, "start again", "own-exit-send"))
            .await
            .unwrap();
        let op = receipt["operation_id"].as_str().unwrap().to_owned();
        assert!(sup.state.borrow().workers[&worker].dispatching);
        sup.begin_revoke(&root, RevocationEvent::GenerationExited(worker.clone()));
        settled(&sup, &root).await;
        pump_until(|| dispatch(&sup, &op) == "failed").await;
        pump_until(|| !sup.state.borrow().workers[&worker].dispatching).await;
        glib::timeout_future(Duration::from_millis(300)).await;
        assert!(
            sup.state.borrow().workers[&worker].generations.is_empty(),
            "no process was started for a delivery its target's exit revoked"
        );
        assert_eq!(startup_checks(dir.path()), checks);
        stop(&sup).await;
    });
}

/// A stopped worker started again has the same deadline as a first start.
#[test]
fn a_worker_started_again_fails_at_the_startup_deadline() {
    in_context(async {
        let (dir, sup, root) = harness();
        let worker = spawn_idle(&sup, &root, "restart-deadline").await;
        sup.child_session(&worker).unwrap().shutdown(true);
        pump_until(|| sup.state.borrow().workers[&worker].generations.is_empty()).await;
        settled(&sup, &root).await;
        sup.state.borrow_mut().startup_deadline = Some(Duration::from_millis(500));
        std::fs::write(dir.path().join("hold-bootstrap"), "").unwrap();
        let receipt = sup
            .send_worker(&root, instruction(&worker, "start again", "restart-send"))
            .await
            .unwrap();
        let op = receipt["operation_id"].as_str().unwrap().to_owned();
        pump_until(|| dispatch(&sup, &op) == "failed").await;
        pump_until(|| sup.state.borrow().workers[&worker].row.state == "failed").await;
        assert!(sup.state.borrow().workers[&worker]
            .row
            .delegation_reason
            .as_deref()
            .is_some_and(|r| r.contains("in time")));
        stop(&sup).await;
    });
}

/// Checks that a follow-up whose delivery fails ends its reserved run in memory.
#[test]
fn an_undelivered_follow_up_ends_its_run_failed_and_records_it() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let worker = spawn_idle(&sup, &root, "undelivered").await;
        assert!(
            sup.state.borrow().run_started.is_empty(),
            "the task's run ended"
        );
        let entry = crate::delegation::deferred::Delivery {
            worker: worker.clone(),
            input: crate::delegation::seam::DelegatedInput {
                operation: OperationId::from_suffix(&"6".repeat(32)).unwrap(),
                epoch: sup.epoch(&root).unwrap(),
                source: crate::delegation::seam::InputSource::Message {
                    id: MessageId::from_suffix(&"6".repeat(32)).unwrap(),
                    kind: agent_core::delegation::mailbox::MessageKind::Instruction,
                    direction: agent_core::delegation::mailbox::Direction::ParentToChild,
                },
                from: root.clone(),
                from_label: "root".into(),
                text: "later".into(),
                plan: agent_core::delegation::mailbox::DeliveryPlan::StartTurn,
                tag: "undelivered".into(),
            },
            policy: Delivery::NextTurn,
            reserved: true,
        };
        let run = sup
            .reserve_run(&entry)
            .await
            .expect("reserved")
            .expect("a fresh run");
        assert!(sup.state.borrow().run_started.contains_key(&run));
        sup.fail_reserved_delivery(&entry, run.clone());
        {
            let state = sup.state.borrow();
            assert!(state.workers[&worker].run.is_none());
            assert!(
                !state.run_started.contains_key(&run),
                "its start was taken by its record"
            );
        }
        stop(&sup).await;
    });
}

/// A cancel that finds the task still pending.
#[test]
fn a_cancel_with_the_task_still_pending_keeps_its_completion() {
    in_context(async {
        let (dir, sup, root) = harness();
        std::fs::write(dir.path().join("hold-bootstrap"), "").unwrap();
        let receipt = sup
            .spawn_worker(&root, spawn_request("pending-cancel"))
            .await
            .unwrap();
        let worker = spawned(&receipt);
        let run = RunId::parse(receipt["run_id"].as_str().unwrap()).unwrap();
        pump_until(|| startup_checks(dir.path()) > 0).await;
        assert!(sup.state.borrow().workers[&worker].pending.is_some());
        sup.cancel_bound_run(&worker, &run, "Delegated run cancelled");
        pump_until(|| {
            run_state(&sup, run.as_str()).is_some_and(|s| s != "reserved" && s != "starting")
        })
        .await;
        let ended = sup
            .services
            .handle
            .reader()
            .delegation_run(run.as_str())
            .unwrap()
            .unwrap();
        assert_eq!(ended.state, "interrupted");
        assert_eq!(ended.terminal_reason.as_deref(), Some("cancelled"));
        let op = receipt["operation_id"].as_str().unwrap();
        pump_until(|| dispatch(&sup, op) == "failed").await;
        connect(&sup, &root, ConnId(74)).await;
        let page = tool(
            &sup,
            ConnId(74),
            1,
            ToolRequest::Read(ReadRequest {
                target: Some(worker.clone()),
                ..Default::default()
            }),
        )
        .await;
        assert!(
            page["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["kind"] == "report"
                    && m["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("Cancelled before its turn started"))),
            "the parent's report: {page:#}"
        );
        pump_until(|| sup.state.borrow().workers[&worker].generations.is_empty()).await;
        {
            let state = sup.state.borrow();
            let w = &state.workers[&worker];
            assert_ne!(w.row.state, "failed", "{:?}", w.row.delegation_reason);
            assert!(w.row.delegation_reason.is_none());
        }
        std::fs::remove_file(dir.path().join("hold-bootstrap")).unwrap();
        stop(&sup).await;
    });
}

/// A busy worker's steer, sent as a Codex run takes it.
async fn steer_in_flight(
    sup: &Rc<Supervisor>,
    root: &WorkerId,
    policy: Delivery,
    key: &str,
) -> (WorkerId, RunId, String, String) {
    let worker = spawn_holding(sup, root, &format!("{key}-busy")).await;
    let run = sup.state.borrow().workers[&worker].run.clone().unwrap();
    let mut request = instruction(&worker, "steer it", key);
    if policy == Delivery::Auto {
        request.delivery = Delivery::Auto;
    }
    let driver = std::mem::replace(
        &mut sup
            .state
            .borrow_mut()
            .workers
            .get_mut(&worker)
            .unwrap()
            .driver,
        Driver::Agy,
    );
    let receipt = sup.send_worker(root, request).await.unwrap();
    sup.state
        .borrow_mut()
        .workers
        .get_mut(&worker)
        .unwrap()
        .driver = driver;
    let op = receipt["operation_id"].as_str().unwrap().to_owned();
    let id = receipt["message_id"].as_str().unwrap().to_owned();
    let mut entry = sup
        .state
        .borrow_mut()
        .deferred
        .get_mut(&worker)
        .unwrap()
        .pop_front()
        .unwrap();
    let store = sup.services.handle.reader();
    store
        .reserve_delegation_dispatch(&entry.input.operation)
        .unwrap()
        .unwrap();
    store
        .record_delegation_dispatch(
            &entry.input.operation,
            &agent_kit::store::delegation_typed::DispatchFact::Submitted,
        )
        .unwrap();
    entry.input.plan = agent_core::delegation::mailbox::DeliveryPlan::SteerNow(run.clone());
    entry.policy = policy;
    entry.reserved = true;
    sup.state
        .borrow_mut()
        .controls
        .insert(format!("{key}-tag"), entry);
    (worker, run, op, id)
}

/// A steer refused only after its turn ended is still requeued and delivered next turn.
#[test]
fn a_refusal_after_the_turn_ended_still_requeues_the_steer() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let (worker, run, op, id) = steer_in_flight(&sup, &root, Delivery::Auto, "late").await;
        sup.cancel_bound_run(&worker, &run, "Delegated run cancelled");
        pump_until(|| sup.state.borrow().workers[&worker].run.is_none()).await;
        assert!(
            sup.state.borrow().controls.contains_key("late-tag"),
            "the steer's correlation outlived its turn"
        );
        sup.delivery_control(&worker, &refusal("late-tag"));
        pump_until(|| dispatch(&sup, &op) == "confirmed").await;
        let row = message(&sup, &id);
        assert_eq!(row.delivery_state, "provider_confirmed");
        assert_ne!(row.recipient_run_id.as_deref(), Some(run.as_str()));
        stop(&sup).await;
    });
}

/// A refused steer that cannot be requeued fails, and what was queued behind it still goes.
#[test]
fn a_steer_that_cannot_be_requeued_lets_the_next_entry_through() {
    in_context(async {
        let (dir, sup, root) = harness();
        let (worker, run, op, id) =
            steer_in_flight(&sup, &root, Delivery::Auto, "requeue-fails").await;
        sup.cancel_bound_run(&worker, &run, "Delegated run cancelled");
        pump_until(|| sup.state.borrow().workers[&worker].run.is_none()).await;
        sup.state.borrow_mut().workers.get_mut(&worker).unwrap().run =
            Some(RunId::parse("r_heldBehind1").unwrap());
        let behind = sup
            .send_worker(&root, instruction(&worker, "QUEUED_BEHIND", "behind"))
            .await
            .unwrap();
        sup.state.borrow_mut().workers.get_mut(&worker).unwrap().run = None;
        assert_eq!(sup.state.borrow().deferred[&worker].len(), 1);
        sup.services
            .handle
            .reader()
            .record_delegation_delivery(
                &MessageId::parse(&id).unwrap(),
                agent_core::delegation::mailbox::DeliveryState::ProviderConfirmed,
                None,
            )
            .unwrap();
        sup.delivery_control(&worker, &refusal("requeue-fails-tag"));
        pump_until(|| dispatch(&sup, &op) == "failed").await;
        let behind = behind["operation_id"].as_str().unwrap().to_owned();
        pump_until(|| {
            dispatch(&sup, &behind) == "confirmed"
                && std::fs::read_to_string(dir.path().join("frames.ndjson"))
                    .unwrap()
                    .contains("QUEUED_BEHIND")
        })
        .await;
        stop(&sup).await;
    });
}

/// How many times the fake child was handed the steered text.
fn steered(dir: &std::path::Path) -> usize {
    std::fs::read_to_string(dir.join("frames.ndjson"))
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains("\"dir\": \"in\"") && l.contains("steer it"))
        .count()
}

/// The answer a run gives a steer it took, for the control tagged `tag`.
fn acceptance(tag: &str) -> Envelope {
    let mut env = Envelope::new(Event::ControlResult {
        ok: Some(serde_json::Value::Null),
        error: None,
    });
    env.request = Some(tag.to_owned());
    env
}

/// A steer whose answer is overdue.
async fn overdue_steer(
    sup: &Rc<Supervisor>,
    root: &WorkerId,
    policy: Delivery,
) -> (WorkerId, RunId, String, String) {
    sup.state.borrow_mut().steer_settle = Some(Duration::from_millis(100));
    let (worker, run, op, id) = steer_in_flight(sup, root, policy, "silent").await;
    sup.arm_steer_settle(&worker, "silent-tag".into());
    pump_until(|| dispatch(sup, &op) == "unknown").await;
    assert_eq!(message(sup, &id).delivery_state, "unknown");
    assert!(!sup.state.borrow().controls.contains_key("silent-tag"));
    (worker, run, op, id)
}

/// Checks that an overdue steer is unknown, not delivered again.
#[test]
fn an_overdue_steer_is_unknown_and_a_late_acceptance_confirms_it_once() {
    in_context(async {
        let (dir, sup, root) = harness();
        let (worker, run, op, id) = overdue_steer(&sup, &root, Delivery::Auto).await;
        sup.cancel_bound_run(&worker, &run, "Delegated run cancelled");
        pump_until(|| sup.state.borrow().workers[&worker].run.is_none()).await;
        glib::timeout_future(Duration::from_millis(300)).await;
        assert_eq!(steered(dir.path()), 0, "never sent again on a guess");
        assert_eq!(dispatch(&sup, &op), "unknown");
        sup.delivery_control(&worker, &acceptance("silent-tag"));
        pump_until(|| dispatch(&sup, &op) == "confirmed").await;
        let row = message(&sup, &id);
        assert_eq!(row.delivery_state, "provider_confirmed");
        assert_eq!(row.recipient_run_id.as_deref(), Some(run.as_str()));
        glib::timeout_future(Duration::from_millis(200)).await;
        assert_eq!(
            steered(dir.path()),
            0,
            "delivered once: by the steer itself"
        );
        stop(&sup).await;
    });
}

/// Checks that a late refusal proves the overdue steer was not delivered.
#[test]
fn a_late_refusal_requeues_an_overdue_steer_once_under_a_new_correlation() {
    in_context(async {
        let (dir, sup, root) = harness();
        let (worker, run, op, id) = overdue_steer(&sup, &root, Delivery::Auto).await;
        sup.delivery_control(&worker, &refusal("silent-tag"));
        pump_until(|| {
            sup.state
                .borrow()
                .deferred
                .get(&worker)
                .is_some_and(|q| q.len() == 1)
        })
        .await;
        let tag = sup.state.borrow().deferred[&worker][0].input.tag.clone();
        assert_ne!(tag, "silent-tag");
        assert_ne!(tag, op, "the new attempt has its own correlation");
        assert_eq!(dispatch(&sup, &op), "accepted");
        sup.delivery_control(&worker, &refusal("silent-tag"));
        sup.delivery_control(&worker, &acceptance("silent-tag"));
        sup.cancel_bound_run(&worker, &run, "Delegated run cancelled");
        pump_until(|| dispatch(&sup, &op) == "confirmed").await;
        assert_eq!(message(&sup, &id).delivery_state, "provider_confirmed");
        glib::timeout_future(Duration::from_millis(200)).await;
        assert_eq!(steered(dir.path()), 1, "requeued and delivered once");
        stop(&sup).await;
    });
}

/// Checks that an overdue steer with no reply is no longer waited for.
#[test]
fn an_overdue_steer_with_no_answer_at_all_stops_holding_its_worker() {
    in_context(async {
        let (dir, sup, root) = harness();
        let (worker, _run, op, _id) = overdue_steer(&sup, &root, Delivery::Auto).await;
        assert!(sup
            .state
            .borrow()
            .late_steers
            .iter()
            .any(|(_, e)| e.worker == worker));
        pump_until(|| {
            !sup.state
                .borrow()
                .late_steers
                .iter()
                .any(|(_, e)| e.worker == worker)
        })
        .await;
        assert_eq!(dispatch(&sup, &op), "unknown");
        assert_eq!(steered(dir.path()), 0, "never sent again on a guess");
        stop(&sup).await;
    });
}

/// A strict steer whose answer is overdue stays unknown, whatever comes late.
#[test]
fn an_overdue_strict_steer_stays_unknown() {
    in_context(async {
        let (dir, sup, root) = harness();
        let (worker, _run, op, _id) = overdue_steer(&sup, &root, Delivery::ThisRun).await;
        sup.delivery_control(&worker, &refusal("silent-tag"));
        glib::timeout_future(Duration::from_millis(200)).await;
        assert_eq!(dispatch(&sup, &op), "unknown");
        assert_eq!(steered(dir.path()), 0);
        stop(&sup).await;
    });
}

/// A cancel with the task still pending while an instruction waits for the worker.
#[test]
fn a_pending_cancel_never_stops_the_newer_work_it_leaves_queued() {
    in_context(async {
        let (dir, sup, root) = harness();
        std::fs::write(dir.path().join("hold-bootstrap"), "").unwrap();
        let receipt = sup
            .spawn_worker(&root, spawn_request("pending-queued"))
            .await
            .unwrap();
        let worker = spawned(&receipt);
        let run = RunId::parse(receipt["run_id"].as_str().unwrap()).unwrap();
        pump_until(|| startup_checks(dir.path()) > 0).await;
        let queued = sup
            .send_worker(
                &root,
                instruction(&worker, "after the cancel", "pending-queued-send"),
            )
            .await
            .unwrap();
        let queued_op = queued["operation_id"].as_str().unwrap().to_owned();
        assert_eq!(sup.state.borrow().deferred[&worker].len(), 1);
        let cancelled_generation = sup.state.borrow().workers[&worker].generation;
        sup.cancel_bound_run(&worker, &run, "Delegated run cancelled");
        std::fs::remove_file(dir.path().join("hold-bootstrap")).unwrap();
        pump_until(|| dispatch(&sup, &queued_op) == "confirmed").await;
        let ended = sup
            .services
            .handle
            .reader()
            .delegation_run(run.as_str())
            .unwrap()
            .unwrap();
        assert_eq!(ended.state, "interrupted");
        assert_eq!(ended.terminal_reason.as_deref(), Some("cancelled"));
        glib::timeout_future(Duration::from_millis(300)).await;
        {
            let state = sup.state.borrow();
            let w = &state.workers[&worker];
            assert!(
                w.generation > cancelled_generation,
                "it ran on a fresh generation"
            );
            assert!(
                !w.generations.is_empty(),
                "the newer session was not stopped"
            );
            assert!(
                w.readback.ready && !w.readback.failed,
                "nor its startup check muted"
            );
            assert_ne!(w.row.state, "failed", "{:?}", w.row.delegation_reason);
        }
        stop(&sup).await;
    });
}

/// A worker's committed turn reaches the window's hook.
#[test]
fn a_committed_worker_turn_reaches_the_window() {
    use crate::delegation::seam::ChildPublish;
    let heard: Rc<RefCell<Vec<Event>>> = Rc::default();
    let into = heard.clone();
    TEST_COMMITTED.with(|c| {
        *c.borrow_mut() = Some(Rc::new(move |e: &Event| into.borrow_mut().push(e.clone())));
    });
    in_context(async {
        let (_dir, sup, root) = harness();
        let worker = spawn_idle(&sup, &root, "metered").await;
        let publisher =
            crate::delegation::publish::Publisher::new(Rc::downgrade(&sup), worker.clone());
        let end = Envelope::new(Event::TurnCompleted {
            state: agent_core::event::TurnState::Completed,
            usage: None,
            cost_usd: Some(0.25),
            error: None,
            model: Some("synthetic-model".into()),
            billing: Some(agent_core::spend::Billing::Metered),
        });
        publisher.persist("t", None, &end);
        let mut waited = 0;
        while waited < 100 && !heard.borrow().contains(&end.event) {
            gtk4::glib::timeout_future(Duration::from_millis(50)).await;
            waited += 1;
        }
        assert!(
            heard.borrow().contains(&end.event),
            "the committed turn was not heard: {:?}",
            heard.borrow()
        );
        stop(&sup).await;
    });
}

/// A worker started on a profile free to run stamps its turns free.
#[test]
fn a_worker_on_a_free_profile_stamps_its_turns_free() {
    let heard: Rc<RefCell<Vec<Event>>> = Rc::default();
    let into = heard.clone();
    TEST_COMMITTED.with(|c| {
        *c.borrow_mut() = Some(Rc::new(move |e: &Event| into.borrow_mut().push(e.clone())));
    });
    in_context(async {
        let (dir, sup, root) = harness();
        std::fs::write(dir.path().join("free-profile"), "").unwrap();
        let _worker = spawn_idle(&sup, &root, "free").await;
        let kinds: Vec<Option<agent_core::spend::Billing>> = heard
            .borrow()
            .iter()
            .filter_map(|e| match e {
                Event::TurnCompleted { billing, .. } => Some(*billing),
                _ => None,
            })
            .collect();
        assert!(!kinds.is_empty(), "no turn was committed");
        assert!(
            kinds
                .iter()
                .all(|b| *b == Some(agent_core::spend::Billing::Free)),
            "{kinds:?}"
        );
        stop(&sup).await;
    });
}

/// Checks that an image stored after the next run began is recorded in the run it came in.
#[test]
fn a_late_image_is_recorded_in_the_run_it_came_in() {
    use crate::delegation::seam::ChildPublish;
    in_context(async {
        let (_dir, sup, root) = harness();
        let worker = spawn_idle(&sup, &root, "late-image").await;
        let publisher =
            crate::delegation::publish::Publisher::new(Rc::downgrade(&sup), worker.clone());
        let origin = ChildPublish::scope(&publisher).expect("scope");
        assert!(origin.run.is_some());
        let thread = {
            let mut state = sup.state.borrow_mut();
            let w = state.workers.get_mut(&worker).expect("worker");
            w.run = Some(RunId::parse("r_laterRunAA").expect("run"));
            w.row.backing_thread_id.clone().expect("thread")
        };
        assert_ne!(ChildPublish::scope(&publisher), Some(origin.clone()));
        let image = Envelope::new(Event::Attachments { refs: Vec::new() }).item("card");
        publisher.persist_in(&origin, "t", None, &image);
        let mut link = None;
        for _ in 0..100 {
            let store = sup.services.handle.reader();
            link = store
                .events(&thread, None, 1024)
                .expect("events")
                .into_iter()
                .find(|(_, e)| matches!(e.event, Event::Attachments { .. }))
                .and_then(|(seq, _)| {
                    store
                        .delegation_event_links(seq)
                        .expect("links")
                        .into_iter()
                        .find(|l| l.worker_id == worker.as_str())
                });
            if link.is_some() {
                break;
            }
            gtk4::glib::timeout_future(Duration::from_millis(20)).await;
        }
        let link = link.expect("the image was stored with its link");
        assert_eq!(
            link.run_id.as_deref(),
            origin.run.as_ref().map(RunId::as_str)
        );
        assert_eq!(link.process_generation, origin.generation.0 as i64);
        sup.state
            .borrow_mut()
            .workers
            .get_mut(&worker)
            .expect("worker")
            .run = None;
        stop(&sup).await;
    });
}

/// Checks that two items held by the stream sanitiser are released in the order they began.
#[test]
fn items_released_at_the_turns_end_keep_their_order() {
    use crate::delegation::seam::ChildPublish;
    in_context(async {
        let (_dir, sup, root) = harness();
        let worker = spawn_idle(&sup, &root, "order").await;
        let generation = sup.state.borrow().workers[&worker].generation;
        let publisher =
            crate::delegation::publish::Publisher::new(Rc::downgrade(&sup), worker.clone());
        publisher.persist(
            "t",
            None,
            &Envelope::new(Event::TurnStarted {
                model: Some("synthetic-model".into()),
            }),
        );
        for (item, text) in [("first", "alpha"), ("second", "beta"), ("first", " one")] {
            let mut env = Envelope::new(Event::ContentDelta {
                stream: agent_core::event::StreamKind::Assistant,
                text: text.into(),
            });
            env.item = Some(item.into());
            if let Some(out) = publisher.publish(generation, env) {
                publisher.persist("t", None, &out);
            }
        }
        let end = Envelope::new(Event::TurnCompleted {
            state: agent_core::event::TurnState::Completed,
            usage: None,
            cost_usd: None,
            error: None,
            model: None,
            billing: None,
        });
        let _ = publisher.publish(generation, end);
        assert_eq!(publisher.result_so_far(), "beta");
        stop(&sup).await;
    });
}

/// Checks that a snapshot replaces only its own item's text.
#[test]
fn a_snapshot_replaces_only_its_own_items_text() {
    use crate::delegation::publish::RunResult;
    let mut result = RunResult::default();
    result.accumulate(Some("m:0"), "first draft", true, 1024);
    result.accumulate(Some("m:1"), "second ", false, 1024);
    result.accumulate(Some("m:1"), "item", false, 1024);
    result.accumulate(Some("m:0"), "first, healed", true, 1024);
    let whole = ("first, healed\n\nsecond item".into(), 0);
    assert_eq!(result.take(Driver::Claude), whole);
    assert_eq!(result.take(Driver::Claude), (String::new(), 0));
}

/// What the parent of a `driver` worker is sent after `said`.
fn final_reply(driver: Driver, said: &[Envelope]) -> String {
    use agent_core::event::StreamKind;
    let mut result = crate::delegation::publish::RunResult::default();
    for env in said {
        result.observe(env);
        if let Event::ContentDelta { stream, text } | Event::ContentSnapshot { stream, text } =
            &env.event
        {
            let whole = matches!(env.event, Event::ContentSnapshot { .. });
            if *stream == StreamKind::Assistant {
                result.accumulate(env.item.as_deref(), text, whole, 1024);
            }
        }
    }
    result.take(driver).0
}

/// Feeds raw lines to an adapter and returns the events.
fn fed(adapter: &mut dyn agent_core::adapter::Adapter, lines: &[Value]) -> Vec<Envelope> {
    let lines = lines.iter().map(Value::to_string);
    lines.flat_map(|l| adapter.feed(&l)).collect()
}

/// Checks that commentary right before a Claude reply is left out and each of its blocks is kept.
#[test]
fn a_claude_result_is_its_last_message_whole() {
    use serde_json::json;
    let say = |id: &str, uuid: &str, content: Value| {
        json!({"type": "assistant", "uuid": uuid, "message": {"id": id, "role": "assistant",
               "model": "m", "content": content}})
    };
    let text = |t: &str| json!({"type": "text", "text": t});
    let mut lines = vec![
        say("msg_a", "u1", json!([text("Let me look.")])),
        say("msg_b", "u2", json!([text("Almost there.")])),
        say("msg_c", "u3", json!([text("Done.")])),
        say("msg_c", "u4", json!([text("Two files changed.")])),
    ];
    let mut adapter = agent_core::claude::ClaudeAdapter::new();
    let said = fed(&mut adapter, &lines);
    let last = "Done.\n\nTwo files changed.";
    assert_eq!(final_reply(Driver::Claude, &said), last);
    let read = json!({"type": "tool_use", "id": "t1", "name": "Read", "input": {"file_path": "f"}});
    lines.push(say("msg_d", "u5", json!([read])));
    let mut nested = say("msg_e", "u6", json!([text("a sub-agent's words")]));
    nested["parent_tool_use_id"] = json!("t1");
    lines.push(nested);
    let said = fed(&mut agent_core::claude::ClaudeAdapter::new(), &lines);
    assert_eq!(final_reply(Driver::Claude, &said), last);
}

/// Checks that an agy result is its last response step.
#[test]
fn an_agy_result_is_its_last_response() {
    use serde_json::json;
    let step = |index: u64, text: &str| {
        json!({"event": "step_update", "step_update": {"state": "DONE", "step_index": index,
               "step_type": "agent_response", "text_delta": text,
               "conversation_id": "11111111-aaaa"}})
    };
    let lines = [step(3, "Let me look."), step(4, "Two files changed.")];
    let said = fed(&mut agent_core::agy::AgyAdapter::default(), &lines);
    assert_eq!(final_reply(Driver::Agy, &said), "Two files changed.");
}

/// Checks that a Codex result is the message marked final, else its last one.
#[test]
fn a_codex_result_is_its_final_answer() {
    use agent_core::event::{ItemStatus, MessagePhase, StreamKind};
    let say = |id: &str, text: &str, phase| {
        let mut done = Envelope::item_completed(id, ItemStatus::Completed, None, None);
        done.phase = phase;
        [Envelope::snapshot(id, StreamKind::Assistant, text), done]
    };
    let (aside, answer) = (
        Some(MessagePhase::Commentary),
        Some(MessagePhase::FinalAnswer),
    );
    let marked = [
        say("m1", "Let me look.", aside),
        say("m2", "Two files changed.", answer),
        say("m3", "Cleaning up.", aside),
    ];
    assert_eq!(
        final_reply(Driver::Codex, &marked.concat()),
        "Two files changed."
    );
    let bare = [say("m1", "Let me look.", None), say("m2", "Done.", None)];
    assert_eq!(final_reply(Driver::Codex, &bare.concat()), "Done.");
    let only = [
        say("m1", "Let me look.", aside),
        say("m2", "Stopped.", aside),
    ];
    assert_eq!(final_reply(Driver::Codex, &only.concat()), "Stopped.");
}

/// Checks that a Local result is its last reply.
#[test]
fn a_local_result_is_its_last_reply() {
    use agent_core::event::StreamKind;
    let said = [
        Envelope::delta("assistant-1", StreamKind::Assistant, "Let me look."),
        Envelope::delta("assistant-2", StreamKind::Assistant, "Two files "),
        Envelope::delta("assistant-2", StreamKind::Assistant, "changed."),
    ];
    assert_eq!(final_reply(Driver::Local, &said), "Two files changed.");
}

/// Long commentary never crowds out the end of a run.
#[test]
fn a_long_commentary_never_crowds_out_the_final_reply() {
    use crate::delegation::publish::RunResult;
    let mut result = RunResult::default();
    for i in 0..50 {
        result.accumulate(Some(&format!("c{i}")), &"chatter ".repeat(10), true, 200);
    }
    result.accumulate(Some("end"), "the final reply", true, 200);
    assert_eq!(result.take(Driver::Codex), ("the final reply".into(), 0));
    for word in 0..500 {
        result.accumulate(Some("long"), &format!("w{word} "), false, 200);
    }
    let (text, cut) = result.take(Driver::Codex);
    assert!(text.ends_with("w498 w499 "), "{text}");
    assert!(
        text.len() <= 400 && cut > 0,
        "{} kept, {cut} cut",
        text.len()
    );
    assert!(text.starts_with(' '), "it starts at a word: {text:?}");
}

/// Each run's result starts at its turn.
#[test]
fn a_runs_result_starts_with_its_turn() {
    use crate::delegation::seam::ChildPublish;
    in_context(async {
        let (_dir, sup, root) = harness();
        let worker = spawn_idle(&sup, &root, "reset").await;
        let publisher = crate::delegation::publish::Publisher::new(Rc::downgrade(&sup), worker);
        let mut snapshot = Envelope::new(Event::ContentSnapshot {
            stream: agent_core::event::StreamKind::Assistant,
            text: "left from a cancelled run".into(),
        });
        snapshot.item = Some("a".into());
        publisher.persist("t", None, &snapshot);
        assert_eq!(publisher.result_so_far(), "left from a cancelled run");
        publisher.persist(
            "t",
            None,
            &Envelope::new(Event::TurnStarted {
                model: Some("synthetic-model".into()),
            }),
        );
        assert_eq!(publisher.result_so_far(), "");
        stop(&sup).await;
    });
}

/// A secret straddling the result's bound is redacted whole before the cut.
#[test]
fn a_secret_at_the_results_bound_is_redacted_before_it_is_cut() {
    use crate::delegation::publish::{result_bound, result_messages, RunResult, RESULT_LOOKAHEAD};
    in_context(async {
        let (_dir, sup, _root) = harness();
        let bound = result_bound(&sup);
        let secret = format!("{}_{}", "ghp", "Ab3D".repeat(9));
        for words in [1, 3] {
            let text = format!("start {secret} {}", "x".repeat(bound * words - 8));
            let mut result = RunResult::default();
            result.accumulate(None, &text, false, bound + RESULT_LOOKAHEAD);
            let (whole, cut) = result.take(Driver::Codex);
            let parts = result_messages(&sup, &whole, cut);
            assert!(
                parts.iter().all(|p| !p.contains("Ab3D")),
                "a piece of the secret survived the cut"
            );
        }
        stop(&sup).await;
    });
}

/// An idle worker in its own worktree whose process has ended.
async fn ended_isolated(
    sup: &Rc<Supervisor>,
    root: &WorkerId,
    dir: &std::path::Path,
    key: &str,
) -> (WorkerId, crate::delegation::WorktreeLease) {
    if !dir.join(".git").exists() {
        agent_kit::test_support::init_repo_at(dir, &[("README.md", b"x\n")]);
    }
    sup.state.borrow_mut().workers.get_mut(root).unwrap().mode = Mode::AcceptEdits;
    let mut request = spawn_request(key);
    request.task_mode = TaskMode::AcceptEdits;
    request.workspace = WorkspaceRequest::IsolatedWorktree { base: None };
    let worker = spawned(&sup.spawn_worker(root, request).await.unwrap());
    pump_until(|| {
        let state = sup.state.borrow();
        let w = &state.workers[&worker];
        assert_ne!(w.row.state, "failed", "{:?}", w.row.delegation_reason);
        w.row.state == "completed" && w.run.is_none()
    })
    .await;
    sup.child_session(&worker).unwrap().shutdown(true);
    pump_until(|| sup.state.borrow().workers[&worker].generations.is_empty()).await;
    settled(sup, root).await;
    let lease = sup.state.borrow().child_specs[&worker].lease.clone();
    (worker, lease.expect("its own worktree"))
}

/// The lost-message notices `worker` left for `to`.
fn lost_notices(sup: &Rc<Supervisor>, to: &WorkerId, worker: &WorkerId) -> Vec<String> {
    super::report_tests::left_for(sup, to, worker)
        .into_iter()
        .filter(|(kind, text)| kind == "failure" && text.contains("could not be delivered"))
        .map(|(_, text)| text)
        .collect()
}

/// A worker that changed branch and lost its process starts again where it was left.
#[test]
fn a_worker_off_its_branch_starts_again_for_a_message() {
    use agent_kit::test_support::git;
    for away in [&["-b", "other"][..], &["--detach"][..]] {
        in_context(async {
            let (dir, sup, root) = harness();
            let (worker, lease) = ended_isolated(&sup, &root, dir.path(), "moved").await;
            let own = git(&lease.worktree, &["rev-parse", &lease.branch]);
            git(&lease.worktree, &[&["checkout", "-q"][..], away].concat());
            git(
                &lease.worktree,
                &["commit", "-q", "--allow-empty", "-m", "elsewhere"],
            );
            let head = git(&lease.worktree, &["rev-parse", "HEAD"]);
            let receipt = sup
                .send_worker(&root, instruction(&worker, "go on", "moved-send"))
                .await
                .unwrap();
            let op = receipt["operation_id"].as_str().unwrap().to_owned();
            pump_until(|| {
                let state = dispatch(&sup, &op);
                assert_ne!(state, "failed", "{away:?}");
                state == "confirmed"
            })
            .await;
            assert_eq!(git(&lease.worktree, &["rev-parse", "HEAD"]), head);
            assert_eq!(git(&lease.worktree, &["rev-parse", &lease.branch]), own);
            assert!(lost_notices(&sup, &root, &worker).is_empty());
            stop(&sup).await;
        });
    }
}

/// A restart that is refused tells whoever sent the message why, once, and nobody else.
#[test]
fn a_refused_restart_is_reported_once_to_the_sender() {
    in_context(async {
        let (dir, sup, root) = harness();
        let (peer, _) = ended_isolated(&sup, &root, dir.path(), "refused-peer").await;
        let (worker, lease) = ended_isolated(&sup, &root, dir.path(), "refused").await;
        std::fs::remove_file(lease.worktree.join(".git")).unwrap();
        for (from, other, key) in [(&root, &peer, "from-root"), (&peer, &root, "from-peer")] {
            let before = lost_notices(&sup, other, &worker).len();
            let request = instruction(&worker, "go on", key);
            let receipt = sup.send_worker(from, request).await.unwrap();
            assert_eq!(receipt["delivery"], "queued_next_turn");
            let op = receipt["operation_id"].as_str().unwrap().to_owned();
            pump_until(|| dispatch(&sup, &op) == "failed").await;
            pump_until(|| !lost_notices(&sup, from, &worker).is_empty()).await;
            glib::timeout_future(Duration::from_millis(200)).await;
            let told = lost_notices(&sup, from, &worker);
            assert_eq!(told.len(), 1, "{told:?}");
            assert!(told[0].contains("worktree"), "{told:?}");
            assert_eq!(lost_notices(&sup, other, &worker).len(), before);
        }
        stop(&sup).await;
    });
}

/// A message whose target exits while it is being accepted is reported, not dropped.
#[test]
fn a_send_accepted_while_its_targets_exit_is_saved_is_reported() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let worker = spawn_idle(&sup, &root, "raced").await;
        sup.child_session(&worker).unwrap().shutdown(true);
        pump_until(|| sup.state.borrow().workers[&worker].generations.is_empty()).await;
        settled(&sup, &root).await;
        let hold = Rc::new(std::cell::Cell::new(true));
        sup.state.borrow_mut().hold_send_accept = Some(hold.clone());
        let receipt: Rc<RefCell<Option<Result<Value, ToolError>>>> = Rc::default();
        {
            let (sup, worker, root, slot) =
                (sup.clone(), worker.clone(), root.clone(), receipt.clone());
            glib::spawn_future_local(async move {
                let request = instruction(&worker, "go on", "raced-send");
                *slot.borrow_mut() = Some(sup.send_worker(&root, request).await);
            });
        }
        pump_until(|| sup.state.borrow().delivery_holds.contains_key(&worker)).await;
        glib::timeout_future(Duration::from_millis(50)).await;
        sup.begin_revoke(&root, RevocationEvent::GenerationExited(worker.clone()));
        hold.set(false);
        pump_until(|| receipt.borrow().is_some()).await;
        receipt.borrow_mut().take().unwrap().expect("accepted");
        pump_until(|| !lost_notices(&sup, &root, &worker).is_empty()).await;
        glib::timeout_future(Duration::from_millis(200)).await;
        let told = lost_notices(&sup, &root, &worker);
        assert_eq!(told.len(), 1, "{told:?}");
        stop(&sup).await;
    });
}

/// A worktree swapped for another worker's while its launch is prepared starts no agent.
#[test]
fn a_worktree_swapped_during_preparation_is_not_launched_in() {
    in_context(async {
        let (dir, sup, root) = harness();
        let (_, peer) = ended_isolated(&sup, &root, dir.path(), "swap-peer").await;
        let (worker, lease) = ended_isolated(&sup, &root, dir.path(), "swap").await;
        let checks = startup_checks(dir.path());
        let hold = Rc::new(std::cell::Cell::new(true));
        sup.state.borrow_mut().hold_checked_launch = Some(hold.clone());
        let receipt = sup
            .send_worker(&root, instruction(&worker, "go on", "swap-send"))
            .await
            .unwrap();
        glib::timeout_future(Duration::from_millis(300)).await;
        std::fs::copy(peer.worktree.join(".git"), lease.worktree.join(".git")).unwrap();
        hold.set(false);
        let op = receipt["operation_id"].as_str().unwrap().to_owned();
        pump_until(|| dispatch(&sup, &op) == "failed").await;
        pump_until(|| !lost_notices(&sup, &root, &worker).is_empty()).await;
        assert!(lost_notices(&sup, &root, &worker)[0].contains("its own git folder"));
        assert_eq!(startup_checks(dir.path()), checks, "no process was started");
        stop(&sup).await;
    });
}

/// A worktree's git folder is recorded when it is made, and for an older record at its next start.
#[test]
fn a_worktrees_git_folder_is_recorded() {
    in_context(async {
        let (dir, sup, root) = harness();
        let (worker, lease) = ended_isolated(&sup, &root, dir.path(), "recorded").await;
        let admin = lease.admin.clone().expect("known");
        let stored = |sup: &Rc<Supervisor>| {
            let row = sup
                .services
                .handle
                .reader()
                .delegation_worker(worker.as_str());
            let launch = row.unwrap().unwrap().launch_json;
            serde_json::from_str::<Value>(&launch).unwrap()["worktree_admin"].clone()
        };
        assert_eq!(stored(&sup), admin.to_str().unwrap());
        sup.services
            .handle
            .reader()
            .set_delegation_worktree_admin(worker.as_str(), std::path::Path::new("old"))
            .unwrap();
        let forget = |sup: &Rc<Supervisor>| {
            let mut state = sup.state.borrow_mut();
            let spec = state.child_specs.get_mut(&worker).unwrap();
            spec.lease.as_mut().unwrap().admin = None;
        };
        forget(&sup);
        sup.recheck_lease(&worker).await.unwrap();
        pump_until(|| stored(&sup) == admin.to_str().unwrap()).await;
        let held = sup.state.borrow().child_specs[&worker].lease.clone();
        assert_eq!(held.unwrap().admin, Some(admin));
        stop(&sup).await;
    });
}

/// After a restart of the app, a worktree is held to the git folder on record, not to what it says now.
#[test]
fn a_swapped_worktree_is_refused_after_the_app_restarts() {
    in_context(async {
        TEST_WRITER.with(|w| w.set(Some(Default::default())));
        let (dir, old, root) = harness();
        let (_, peer) = ended_isolated(&old, &root, dir.path(), "reopen-peer").await;
        let (worker, lease) = ended_isolated(&old, &root, dir.path(), "reopen").await;
        let admin = lease.admin.clone().expect("recorded");
        let thread = old.state.borrow().roots[&root].row.root_thread_id.clone();
        let mut services = old.services.clone();
        let profile = (services.profiles)().remove(0);
        stop(&old).await;
        drop(old);
        let path = services.store_path.clone().expect("a file");
        services.handle = agent_kit::store_writer::StoreHandle::Queued {
            reader: Rc::new(Store::open(&path).unwrap()),
            writer: agent_kit::store_writer::StoreWriter::spawn(&path).unwrap(),
        };
        let sup = Supervisor::start(services, Limits::default(), Rc::new(Verified))
            .await
            .unwrap();
        let root = sup.prepare_root(&thread, &profile, Driver::Claude).await;
        assert!(root.is_some());
        let held = sup.state.borrow().child_specs[&worker].lease.clone();
        assert_eq!(held.unwrap().admin.as_ref(), Some(&admin));
        sup.recheck_lease(&worker).await.expect("as it was made");
        let link = lease.worktree.join(".git");
        let theirs = peer.admin.clone().expect("recorded");
        std::fs::copy(peer.worktree.join(".git"), &link).unwrap();
        std::fs::write(theirs.join("gitdir"), format!("{}\n", link.display())).unwrap();
        std::fs::write(admin.join("gitdir"), "/nowhere/.git\n").unwrap();
        let listed = agent_kit::worktree::listed_admin(&lease.source_repo, &lease.worktree);
        assert_eq!(listed, Ok(theirs), "the list alone would take the other");
        let refused = sup.recheck_lease(&worker).await.expect_err("swapped");
        assert!(refused.message.contains("its own git folder"));
        stop(&sup).await;
    });
}
