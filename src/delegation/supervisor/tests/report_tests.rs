use super::*;

/// Starts a worker on `task` and returns it.
async fn start(sup: &Rc<Supervisor>, root: &WorkerId, key: &str, task: &str) -> WorkerId {
    let mut request = spawn_request(key);
    request.task = task.into();
    spawned(&sup.spawn_worker(root, request).await.unwrap())
}

/// The messages `worker` left for `to`, as kind and text.
pub(super) fn left_for(
    sup: &Rc<Supervisor>,
    to: &WorkerId,
    worker: &WorkerId,
) -> Vec<(String, String)> {
    let root = sup.state.borrow().workers[to].root.clone();
    let page = sup
        .services
        .handle
        .reader()
        .read_delegation_page(&agent_kit::store::delegation_typed::PageQuery {
            root_worker: root,
            filter: agent_core::delegation::page::PageFilter {
                caller: to.clone(),
                target: None,
                workers: Vec::new(),
                mailbox: true,
                messages_only: false,
            },
            scope: vec![worker.clone()],
            after: None,
            order: None,
            mark_read: false,
            max_events: 500,
            max_bytes: 262_144,
            snapshot: None,
            ack: None,
            budget: 786_432,
        })
        .unwrap()
        .unwrap();
    page.page["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["to"] == to.as_str() && m["from"] == worker.as_str())
        .map(|m| {
            (
                m["kind"].as_str().unwrap().to_owned(),
                m["text"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// A finished run leaves one report, the final reply alone.
#[test]
fn a_finished_run_leaves_one_report() {
    in_context(async {
        let (dir, sup, root) = harness();
        std::fs::write(dir.path().join("task-result"), "All done.").unwrap();
        let worker = start(&sup, &root, "finish", "do it").await;
        pump_until(|| !left_for(&sup, &root, &worker).is_empty()).await;
        pump_until(|| sup.state.borrow().workers[&worker].run.is_none()).await;
        assert_eq!(
            left_for(&sup, &root, &worker),
            vec![("report".to_owned(), "All done.".to_owned())]
        );
        stop(&sup).await;
    });
}

/// A failed run and a run its usage limit ended each leave one failure saying so.
#[test]
fn a_failed_run_leaves_one_failure_that_says_why() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let broke = start(&sup, &root, "broke", "[fail: the server hung up]").await;
        let spent = start(&sup, &root, "spent", "[fail: usage limit reached]").await;
        for worker in [&broke, &spent] {
            pump_until(|| sup.state.borrow().workers[worker].told_run.is_some()).await;
            pump_until(|| sup.state.borrow().workers[worker].run.is_none()).await;
            pump_until(|| !left_for(&sup, &root, worker).is_empty()).await;
        }
        let left = left_for(&sup, &root, &broke);
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0].0, "failure");
        assert!(left[0].1.contains("the server hung up"), "{left:?}");
        let left = left_for(&sup, &root, &spent);
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0].0, "failure");
        assert!(left[0].1.contains("reached its usage limit"), "{left:?}");
        stop(&sup).await;
    });
}

/// A process that dies in its run leaves one failure, and none is added when it goes.
#[test]
fn a_process_that_dies_leaves_one_failure() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let worker = start(&sup, &root, "dies", "[die]").await;
        pump_until(|| !left_for(&sup, &root, &worker).is_empty()).await;
        pump_until(|| sup.state.borrow().workers[&worker].generations.is_empty()).await;
        pump_until(|| !sup.state.borrow().roots[&root].revoking).await;
        let left = left_for(&sup, &root, &worker);
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0].0, "failure", "{left:?}");
        stop(&sup).await;
    });
}

/// A worker the root closes leaves no failure.
#[test]
fn a_closed_worker_leaves_no_failure() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let worker = start(&sup, &root, "closed", "hold").await;
        pump_until(|| sup.state.borrow().workers[&worker].row.state == "running").await;
        sup.close_worker_call(
            &root,
            CloseRequest {
                worker_id: worker.clone(),
                expected_authority_epoch: None,
                idempotency_key: IdempotencyKey::parse("close").unwrap(),
            },
        )
        .await
        .unwrap();
        pump_until(|| sup.state.borrow().workers[&worker].generations.is_empty()).await;
        pump_until(|| !sup.state.borrow().roots[&root].revoking).await;
        let left = left_for(&sup, &root, &worker);
        assert!(left.iter().all(|(kind, _)| kind == "report"), "{left:?}");
        stop(&sup).await;
    });
}
