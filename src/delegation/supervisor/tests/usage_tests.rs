//! A worker's token usage as `cross_agent_list` and `cross_agent_read` report it.
use super::*;
use crate::chat::ChatBackend;
use serde_json::json;

/// Turns of `worker` the store has seen end.
fn turns(sup: &Rc<Supervisor>, worker: &WorkerId) -> u64 {
    sup.services
        .handle
        .reader()
        .delegation_worker_usage(worker.as_str())
        .expect("usage")
        .expect("a supervised worker")
        .turns
}

async fn settled(sup: &Rc<Supervisor>, worker: &WorkerId, at_least: u64) {
    pump_until(|| {
        let state = sup.state.borrow();
        let w = &state.workers[worker];
        assert_ne!(w.row.state, "failed", "{:?}", w.row.delegation_reason);
        w.row.state == "completed"
            && w.run.is_none()
            && w.pending.is_none()
            && !w.dispatching
            && w.session().is_none_or(|s| !s.status().running_turn)
            && turns(sup, worker) >= at_least
    })
    .await;
}

/// The worker's `list` entry, `read` snapshot and `read` events of completed turns.
async fn reported(
    sup: &Rc<Supervisor>,
    conn: ConnId,
    id: u64,
    worker: &WorkerId,
) -> (Value, Value, Vec<Value>) {
    let listed = tool(sup, conn, id, ToolRequest::List(Default::default())).await;
    let entry = listed["workers"][0]["usage"].clone();
    let read = tool(
        sup,
        conn,
        id + 1,
        ToolRequest::Read(ReadRequest {
            target: Some(worker.clone()),
            ..Default::default()
        }),
    )
    .await;
    let events = read["events"]
        .as_array()
        .expect("events")
        .iter()
        .filter(|e| e["summary"] == "turn completed")
        .map(|e| e["usage"].clone())
        .collect();
    (entry, read["snapshot"]["usage"].clone(), events)
}

#[test]
fn a_resumed_workers_turns_are_summed_in_list_and_read() {
    in_context(async {
        let (dir, sup, root) = harness();
        std::fs::write(
            dir.path().join("turn-usage"),
            json!({"usage": {"input_tokens": 10, "cache_read_input_tokens": 5,
                             "output_tokens": 3},
                   "total_cost_usd": 0.5})
            .to_string(),
        )
        .unwrap();
        connect(&sup, &root, ConnId(51)).await;
        let receipt = sup
            .spawn_worker(&root, spawn_request("usage-resume"))
            .await
            .expect("spawn");
        let worker = spawned(&receipt);
        settled(&sup, &worker, 1).await;
        let first = turns(&sup, &worker);

        // Its process is let go; the next instruction resumes the session in a new one.
        sup.state
            .borrow_mut()
            .workers
            .get_mut(&worker)
            .unwrap()
            .last_active = Instant::now()
            .checked_sub(Duration::from_secs(3600))
            .expect("a past instant");
        assert_eq!(sup.stop_idle_children(15), 1);
        pump_until(|| sup.state.borrow().workers[&worker].generations.is_empty()).await;
        tool(
            &sup,
            ConnId(51),
            1,
            ToolRequest::Send(instruction(&worker, "once more", "usage-again")),
        )
        .await;
        settled(&sup, &worker, first + 1).await;

        let (listed, snapshot, events) = reported(&sup, ConnId(51), 2, &worker).await;
        assert_eq!(listed, snapshot);
        // A page shows each run's turn, never a process's startup check; the usage counts every
        // turn the worker spent on, the checks included.
        assert_eq!(events.len(), 2, "{events:#?}");
        let counted: Vec<&Value> = events
            .iter()
            .filter(|u| !u["input_tokens"].is_null())
            .collect();
        assert_eq!(counted.len(), 2, "{events:#?}");
        // A resumed process's first total may hold the session's earlier cost, so its first
        // turn has tokens and no cost.
        let expected = |cost: Value| {
            json!({"input_tokens": 15, "cached_input_tokens": 5, "output_tokens": 3,
                   "reasoning_tokens": null, "cost_usd": cost})
        };
        assert_eq!(*counted[0], expected(json!(0.5)));
        assert_eq!(*counted[1], expected(Value::Null));
        assert_eq!(
            listed,
            json!({"input_tokens": 30, "cached_input_tokens": 10, "output_tokens": 6,
                   "reasoning_tokens": null, "cost_usd": 0.5,
                   "turns": turns(&sup, &worker)})
        );
        stop(&sup).await;
    });
}

#[test]
fn a_driver_that_reports_no_usage_gives_nulls_not_zeros() {
    in_context(async {
        let (_dir, sup, root) = harness();
        connect(&sup, &root, ConnId(52)).await;
        let receipt = sup
            .spawn_worker(&root, spawn_request("usage-none"))
            .await
            .expect("spawn");
        let worker = spawned(&receipt);
        settled(&sup, &worker, 1).await;
        let (listed, snapshot, events) = reported(&sup, ConnId(52), 1, &worker).await;
        let none = json!({"input_tokens": null, "cached_input_tokens": null,
                          "output_tokens": null, "reasoning_tokens": null, "cost_usd": null});
        assert_eq!(events.len(), 1, "the task's turn: {events:#?}");
        assert!(events.iter().all(|u| *u == none), "{events:#?}");
        let mut total = none;
        total["turns"] = json!(turns(&sup, &worker));
        assert_eq!(listed, total);
        assert_eq!(snapshot, total);
        stop(&sup).await;
    });
}
