use super::*;
use agent_core::delegation::mailbox::MessageKind;
use agent_core::delegation::wake::WakePolicy;
use agent_core::delegation::Cursor;

/// Starts a worker of `parent` that stays busy.
async fn busy(sup: &Rc<Supervisor>, parent: &WorkerId, key: &str) -> WorkerId {
    let mut request = spawn_request(key);
    request.task = "hold".into();
    let worker = spawned(&sup.spawn_worker(parent, request).await.unwrap());
    pump_until(|| sup.state.borrow().workers[&worker].row.state == "running").await;
    worker
}

/// A messages-only wait from `after`.
fn wait_messages(after: Option<Cursor>, timeout_ms: u64) -> ToolRequest {
    ToolRequest::Wait(WaitRequest {
        messages_only: Some(true),
        after,
        timeout_ms: Some(timeout_ms),
        ..Default::default()
    })
}

/// A messages-only read.
fn read_inbox(order: Option<InboxOrder>, mark: Option<&str>) -> ToolRequest {
    ToolRequest::Read(ReadRequest {
        messages_only: Some(true),
        order,
        mark_all_read: mark.map(|_| true),
        idempotency_key: mark.map(|k| IdempotencyKey::parse(k).unwrap()),
        ..Default::default()
    })
}

/// The cursor a page returned.
fn cursor(page: &Value) -> Cursor {
    serde_json::from_value(page["next_cursor"].clone()).unwrap()
}

/// The texts of a page's messages.
fn texts(page: &Value) -> Vec<&str> {
    page["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["text"].as_str().unwrap())
        .collect()
}

/// Sends `text` from `worker` to its parent.
async fn tell(sup: &Rc<Supervisor>, worker: &WorkerId, text: &str, kind: MessageKind, key: &str) {
    sup.send_worker(worker, send_request(Target::Parent, text, kind, key))
        .await
        .unwrap();
}

#[test]
fn a_messages_only_wait_returns_the_one_report_and_then_blocks() {
    in_context(async {
        let (_dir, sup, root) = harness();
        connect(&sup, &root, ConnId(61)).await;
        let a = busy(&sup, &root, "busy-a").await;
        let _b = busy(&sup, &root, "busy-b").await;
        let _c = busy(&sup, &root, "busy-c").await;

        let waiting = {
            let sup = sup.clone();
            glib::spawn_future_local(async move {
                tool(&sup, ConnId(61), 1, wait_messages(None, 60_000)).await
            })
        };
        pump_until(|| !sup.state.borrow().waits.is_empty()).await;
        tell(&sup, &a, "halfway", MessageKind::Report, "half").await;
        let page = waiting.await.unwrap();
        assert_eq!(texts(&page), ["halfway"]);
        assert_eq!(page["events"], serde_json::json!([]));
        assert_eq!(
            page["unread"]["total"], 0,
            "what a reply carries is not counted"
        );

        let waiting = {
            let sup = sup.clone();
            let after = cursor(&page);
            glib::spawn_future_local(async move {
                tool(&sup, ConnId(61), 2, wait_messages(Some(after), 60_000)).await
            })
        };
        pump_until(|| !sup.state.borrow().waits.is_empty()).await;
        sup.state_changed(&root);
        for _ in 0..20 {
            glib::timeout_future(Duration::from_millis(1)).await;
        }
        assert!(!sup.state.borrow().waits.is_empty(), "nothing new arrived");
        tell(&sup, &a, "nearly", MessageKind::Report, "near").await;
        assert_eq!(texts(&waiting.await.unwrap()), ["nearly"]);
        stop(&sup).await;
    });
}

#[test]
fn a_messages_only_wait_that_nothing_answers_ends_with_its_cursor() {
    in_context(async {
        let (_dir, sup, root) = harness();
        connect(&sup, &root, ConnId(62)).await;
        let a = busy(&sup, &root, "silent").await;
        let page = tool(&sup, ConnId(62), 1, wait_messages(None, 0)).await;
        assert_eq!(texts(&page), Vec::<&str>::new());
        tell(&sup, &a, "late", MessageKind::Report, "late").await;
        let page = tool(
            &sup,
            ConnId(62),
            2,
            wait_messages(Some(cursor(&page)), 60_000),
        )
        .await;
        assert_eq!(
            texts(&page),
            ["late"],
            "a late message is kept for the next wait"
        );
        stop(&sup).await;
    });
}

#[test]
fn a_parent_worker_waiting_for_messages_is_woken_by_its_own_child() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let lead = busy(&sup, &root, "lead").await;
        let hand = busy(&sup, &lead, "hand").await;
        connect(&sup, &lead, ConnId(63)).await;
        let waiting = {
            let sup = sup.clone();
            glib::spawn_future_local(async move {
                tool(&sup, ConnId(63), 1, wait_messages(None, 60_000)).await
            })
        };
        pump_until(|| !sup.state.borrow().waits.is_empty()).await;
        tell(&sup, &hand, "which branch?", MessageKind::Question, "ask").await;
        assert_eq!(texts(&waiting.await.unwrap()), ["which branch?"]);
        stop(&sup).await;
    });
}

#[test]
fn every_reply_counts_what_waits_questions_first() {
    in_context(async {
        let (_dir, sup, root) = harness();
        connect(&sup, &root, ConnId(64)).await;
        let a = busy(&sup, &root, "counted").await;
        tell(&sup, &a, "which branch?", MessageKind::Question, "q").await;
        tell(&sup, &a, "halfway", MessageKind::Report, "r").await;

        let check = |reply: &Value, what: &str| {
            assert_eq!(reply["unread"]["total"], 2, "{what}: {reply}");
            assert_eq!(reply["unread"]["questions"], 1, "{what}");
            assert_eq!(reply["unread"]["messages"][0]["kind"], "question", "{what}");
            assert_eq!(reply["unread"]["messages"][0]["from"], a.as_str(), "{what}");
        };
        let list = tool(&sup, ConnId(64), 1, ToolRequest::List(Default::default())).await;
        check(&list, "list");
        assert_eq!(list["workers"][0]["wake"], "needs_me");
        let caps = ToolRequest::Capabilities(CapabilitiesRequest::default());
        check(&tool(&sup, ConnId(64), 2, caps).await, "capabilities");
        let sent = ToolRequest::Send(instruction(&a, "carry on", "carry"));
        check(&tool(&sup, ConnId(64), 3, sent).await, "send");
        let mut second = spawn_request("second");
        second.task = "hold".into();
        let receipt = tool(&sup, ConnId(64), 4, ToolRequest::Spawn(second)).await;
        check(&receipt, "spawn");
        assert_eq!(receipt["wake"], "needs_me");
        let cancel = ToolRequest::Cancel(cancel_request(&spawned(&receipt), "enough"));
        let cancelled = tool(&sup, ConnId(64), 5, cancel).await;
        assert_eq!(cancelled["unread"]["questions"], 1, "cancel");
        assert_eq!(cancelled["unread"]["messages"][0]["kind"], "question");
        let read = ToolRequest::Read(ReadRequest::default());
        let read = tool(&sup, ConnId(64), 6, read).await;
        assert!(texts(&read).contains(&"which branch?"));
        assert_eq!(read["unread"]["total"], 0, "what a reply carries");
        stop(&sup).await;
    });
}

#[test]
fn an_inbox_read_marks_what_it_showed_and_nothing_else() {
    in_context(async {
        let (_dir, sup, root) = harness();
        connect(&sup, &root, ConnId(65)).await;
        let a = busy(&sup, &root, "marked").await;
        tell(&sup, &a, "one", MessageKind::Report, "one").await;
        tell(&sup, &a, "two", MessageKind::Report, "two").await;

        let mark = || read_inbox(Some(InboxOrder::NewestFirst), Some("mark"));
        let lost = sup.call(ConnId(65), call(1, mark())).await;
        let agent_core::delegation::ipc::CallOutcome::Ok(lost) = lost else {
            panic!("the read failed");
        };
        assert_eq!(texts(&lost), ["two", "one"]);
        let list = tool(&sup, ConnId(65), 2, ToolRequest::List(Default::default())).await;
        assert_eq!(
            list["unread"]["total"], 2,
            "an undelivered reply marks nothing"
        );

        let read = tool(&sup, ConnId(65), 3, mark()).await;
        assert_eq!(read["marked_read"], 2);
        pump_until(|| {
            let inbox = sup.services.handle.reader().delegation_inbox(&root, &[]);
            inbox.unwrap().unread.total == 0
        })
        .await;
        tell(&sup, &a, "three", MessageKind::Report, "three").await;
        let again = tool(&sup, ConnId(65), 4, mark()).await;
        assert_eq!(
            texts(&again),
            ["two", "one"],
            "a replay shows the same messages"
        );
        assert_eq!(again["unread"]["total"], 1);
        let fresh = tool(
            &sup,
            ConnId(65),
            5,
            read_inbox(Some(InboxOrder::UnreadFirst), None),
        )
        .await;
        assert_eq!(texts(&fresh), ["three", "two", "one"]);
        stop(&sup).await;
    });
}

/// Checks that two overlapping reads with one key return and mark the same messages.
#[test]
fn overlapping_reads_with_one_key_mark_the_same_messages() {
    in_context(async {
        let (_dir, sup, root) = harness();
        connect(&sup, &root, ConnId(66)).await;
        let a = busy(&sup, &root, "overlap").await;
        tell(&sup, &a, "one", MessageKind::Report, "one").await;
        let mark = || read_inbox(None, Some("both"));
        let first = sup.call(ConnId(66), call(1, mark())).await;
        tell(&sup, &a, "two", MessageKind::Report, "two").await;
        let second = sup.call(ConnId(66), call(2, mark())).await;
        for (id, reply) in [(2, second), (1, first)] {
            let agent_core::delegation::ipc::CallOutcome::Ok(page) = reply else {
                panic!("the read failed");
            };
            assert_eq!(texts(&page), ["one"]);
            assert_eq!(page["marked_read"], 1);
            sup.delivered(ConnId(66), id);
        }
        let left = || {
            let inbox = sup.services.handle.reader().delegation_inbox(&root, &[]);
            inbox.unwrap().unread.total
        };
        pump_until(|| left() == 1).await;
        let fresh = tool(&sup, ConnId(66), 3, read_inbox(None, None)).await;
        assert_eq!(texts(&fresh), ["two"], "only the first was acknowledged");
        stop(&sup).await;
    });
}

#[test]
fn only_a_direct_parent_sets_when_a_worker_wakes_it() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let mut request = spawn_request("quiet");
        request.task = "hold".into();
        request.wake = Some(WakePolicy::None);
        let receipt = sup.spawn_worker(&root, request).await.unwrap();
        assert_eq!(receipt["wake"], "none");
        let a = spawned(&receipt);
        let b = busy(&sup, &a, "nested").await;
        let c = busy(&sup, &root, "peer").await;

        let with = |to: &WorkerId, wake, key: &str| {
            let mut r = instruction(to, "carry on", key);
            r.wake = Some(wake);
            r
        };
        sup.send_worker(&root, with(&a, WakePolicy::All, "louder"))
            .await
            .unwrap();
        let policy = |w: &WorkerId| sup.state.borrow().workers[w].row.wake_policy();
        assert_eq!(policy(&a), WakePolicy::All);
        sup.send_worker(&root, instruction(&a, "and on", "omitted"))
            .await
            .unwrap();
        assert_eq!(policy(&a), WakePolicy::All, "omitted leaves it");
        for (from, to, key) in [(&root, &b, "grandparent"), (&c, &a, "sibling")] {
            let refused = sup.send_worker(from, with(to, WakePolicy::None, key)).await;
            assert_eq!(refused.unwrap_err().code, ErrorCode::AuthorityDenied);
        }
        assert_eq!(policy(&a), WakePolicy::All);
        assert_eq!(policy(&b), WakePolicy::NeedsMe);
        let stored = sup.services.handle.reader();
        let row = stored.delegation_worker(a.as_str()).unwrap().unwrap();
        assert_eq!(row.wake_policy(), WakePolicy::All, "kept in the store");
        stop(&sup).await;
    });
}
