use agent_core::delegation::wake::{wake_point, WakePolicy};
use agent_core::delegation::wire::MAX_UNREAD_LISTED;

use super::*;

/// A root with one child, both ready to exchange messages.
fn pair(f: &Fx) -> WorkerId {
    spawn(&f.s, &f.root.worker, "spawn-child")
        .worker
        .expect("worker")
}

/// Sends `kind` from `child` to its parent and returns the message id.
fn up(s: &Store, child: &WorkerId, kind: &str, key: &str) -> MessageId {
    new_op(send(s, child, "parent", kind, key, key))
        .message
        .expect("message")
}

/// Leaves the report the app writes when a run of `child` ends.
fn finish(s: &Store, child: &WorkerId, parent: &WorkerId, text: &str) -> MessageId {
    let row = s
        .delegation_worker(child.as_str())
        .expect("q")
        .expect("row");
    s.insert_worker_report(&row, parent.as_str(), MessageKind::Report, text, None, 5)
        .expect("report")
        .0
}

fn inbox_query(f: &Fx, after: Option<Cursor>) -> PageQuery {
    let mut q = query(&f.root.worker, &f.root.worker, Vec::new(), after);
    q.filter.messages_only = true;
    q
}

fn page(s: &Store, q: &PageQuery) -> PageOut {
    s.read_delegation_page(q).expect("store").expect("page")
}

fn ids(page: &Value) -> Vec<String> {
    page["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .map(|m| m["message_id"].as_str().expect("id").to_owned())
        .collect()
}

fn names(ids: &[&MessageId]) -> Vec<String> {
    ids.iter().map(|m| m.to_string()).collect()
}

/// Checks that the unread object counts a caller's own children, questions first, and leaves out what is shown.
#[test]
fn unread_lists_questions_first_then_the_newest() {
    let f = fx();
    let child = pair(&f);
    let grandchild = spawn(&f.s, &child, "spawn-grandchild")
        .worker
        .expect("worker");
    let q1 = up(&f.s, &child, "question", "q1");
    let r1 = up(&f.s, &child, "report", "r1");
    let r2 = finish(&f.s, &child, &f.root.worker, "done");
    up(&f.s, &grandchild, "question", "theirs");
    let inbox = f.s.delegation_inbox(&f.root.worker, &[]).expect("inbox");
    assert_eq!((inbox.unread.total, inbox.unread.questions), (3, 1));
    let listed: Vec<MessageId> = inbox
        .unread
        .messages
        .iter()
        .map(|m| m.message_id.clone())
        .collect();
    assert_eq!(listed, [q1.clone(), r2.clone(), r1.clone()]);
    assert_eq!(inbox.groups.len(), 3, "{:?}", inbox.groups);
    let app: Vec<bool> = inbox.groups.iter().map(|g| g.app_written).collect();
    assert_eq!(app.iter().filter(|a| **a).count(), 1);
    let less =
        f.s.delegation_inbox(&f.root.worker, &[q1.clone(), r1])
            .expect("inbox");
    assert_eq!((less.unread.total, less.unread.questions), (1, 0));
    f.s.mark_delegation_presented(&f.root.worker, &[q1, r2])
        .expect("presented");
    let left = f.s.delegation_inbox(&f.root.worker, &[]).expect("inbox");
    assert_eq!(left.unread.total, 1);
    let theirs = f.s.delegation_inbox(&child, &[]).expect("inbox");
    assert_eq!((theirs.unread.total, theirs.unread.questions), (1, 1));
    for i in 0..MAX_UNREAD_LISTED + 3 {
        up(&f.s, &child, "report", &format!("many-{i}"));
    }
    let many = f.s.delegation_inbox(&f.root.worker, &[]).expect("inbox");
    assert_eq!(many.unread.total as usize, MAX_UNREAD_LISTED + 4);
    assert_eq!(many.unread.messages.len(), MAX_UNREAD_LISTED);
}

/// Checks that a wake setting defaults, is stored, changes through a send and survives a restart.
#[test]
fn a_wake_setting_is_stored_with_its_worker() {
    let f = fx();
    let child = pair(&f);
    let wake = |s: &Store| {
        s.delegation_worker(child.as_str())
            .expect("q")
            .expect("row")
            .wake_policy()
    };
    assert_eq!(wake(&f.s), WakePolicy::NeedsMe);
    let spawned = new_op(accept(
        &f.s,
        &f.root.worker,
        req(
            ToolName::CrossAgentSpawn,
            json!({"profile_id": "codex-default", "name": "n", "task": "t", "task_mode": "plan",
                   "workspace": {"kind": "shared_read_only"}, "wake": "none",
                   "idempotency_key": "quiet"}),
        ),
        Resolution::default(),
        AcceptPlan::Spawn(spawn_plan()),
    ));
    assert_eq!(spawned.receipt["wake"], json!("none"));
    let send_wake = |from: &WorkerId, to: &WorkerId, kind: &str, wake: Option<&str>, key: &str| {
        let mut v = json!({"target": to.as_str(), "text": key, "kind": kind,
                           "delivery": "next_turn", "idempotency_key": key});
        if let Some(wake) = wake {
            v["wake"] = json!(wake);
        }
        accept(
            &f.s,
            from,
            req(ToolName::CrossAgentSend, v),
            Resolution::default(),
            AcceptPlan::Send(SendPlan {
                initial: DeliveryState::QueuedNextTurn,
                target_run: None,
            }),
        )
    };
    new_op(send_wake(
        &f.root.worker,
        &child,
        "instruction",
        Some("all"),
        "s1",
    ));
    assert_eq!(wake(&f.s), WakePolicy::All);
    new_op(send_wake(&f.root.worker, &child, "instruction", None, "s2"));
    assert_eq!(wake(&f.s), WakePolicy::All);
    let peer = spawned.worker.expect("worker");
    let grandchild = spawn(&f.s, &child, "spawn-grandchild")
        .worker
        .expect("worker");
    for (from, to, kind) in [
        (&peer, &child, "report"),
        (&f.root.worker, &grandchild, "instruction"),
    ] {
        let refused = send_wake(from, to, kind, Some("none"), &format!("no-{to}"));
        let e = refused.expect_err("only the parent sets it");
        assert_eq!(e.code, ErrorCode::AuthorityDenied);
    }
    assert_eq!(wake(&f.s), WakePolicy::All);
    f.s.set_delegation_woken(f.root.worker.as_str(), 7)
        .expect("woken");
    f.s.set_delegation_woken(f.root.worker.as_str(), 3)
        .expect("woken");
    let again = open(&f.path);
    assert_eq!(wake(&again), WakePolicy::All);
    let root = again
        .delegation_worker(f.root.worker.as_str())
        .expect("q")
        .expect("row");
    assert_eq!(root.woken_seq, 7, "a wake point never goes back");
    f.s.conn
        .execute(
            "UPDATE delegation_workers SET wake = 'someday' WHERE id = ?1",
            params![child.as_str()],
        )
        .expect("update");
    assert_eq!(wake(&f.s), WakePolicy::NeedsMe);
}

/// Checks each setting against a finish, a question and a failure as the store reads them.
#[test]
fn each_setting_decides_what_wakes_from_the_store() {
    for (policy, finish_wakes, needs_wakes) in [
        (WakePolicy::All, true, true),
        (WakePolicy::NeedsMe, false, true),
        (WakePolicy::None, false, false),
    ] {
        for (what, expected) in [
            ("finish", finish_wakes),
            ("question", needs_wakes),
            ("blocked", needs_wakes),
            ("failure", needs_wakes),
            ("report", false),
        ] {
            let f = fx();
            let child = pair(&f);
            f.s.set_delegation_worker_wake(child.as_str(), policy)
                .expect("wake");
            match what {
                "finish" => {
                    finish(&f.s, &child, &f.root.worker, "done");
                }
                "failure" => {
                    f.s.report_worker_trouble(&child, "the process died")
                        .expect("trouble");
                }
                kind => {
                    up(&f.s, &child, kind, "k");
                }
            }
            let inbox = f.s.delegation_inbox(&f.root.worker, &[]).expect("inbox");
            assert_eq!(inbox.unread.total, 1, "{what} is counted under {policy:?}");
            assert_eq!(
                wake_point(&inbox.groups, 0).is_some(),
                expected,
                "{what} under {policy:?}"
            );
        }
    }
}

/// Checks that a messages-only read starts at the unacknowledged messages and its cursor covers messages alone.
#[test]
fn a_messages_only_page_starts_unacknowledged_and_goes_on_from_its_cursor() {
    let f = fx();
    let child = pair(&f);
    let old = up(&f.s, &child, "report", "old");
    f.s.mark_delegation_presented(&f.root.worker, std::slice::from_ref(&old))
        .expect("presented");
    f.s.acknowledge_delegation_messages(&AckRequest {
        principal: f.root.worker.clone(),
        request: ack_req(&[&old], "ack-old"),
    })
    .expect("store")
    .expect("ack");
    let empty = page(&f.s, &inbox_query(&f, None));
    assert!(ids(&empty.page).is_empty());
    assert_eq!(empty.page["events"], json!([]));
    let after_empty = next_cursor(&empty.page);
    let a = up(&f.s, &child, "question", "a");
    let b = finish(&f.s, &child, &f.root.worker, "b");
    let both = page(&f.s, &inbox_query(&f, None));
    assert_eq!(ids(&both.page), names(&[&a, &b]));
    assert_eq!(both.page["events"], json!([]));
    assert_eq!(both.presented, [a.clone(), b.clone()]);
    let on = page(&f.s, &inbox_query(&f, Some(after_empty)));
    assert_eq!(ids(&on.page), names(&[&a, &b]), "history is not replayed");
    let done = page(&f.s, &inbox_query(&f, Some(next_cursor(&both.page))));
    assert!(ids(&done.page).is_empty());
    let mut one = inbox_query(&f, None);
    one.max_events = 1;
    let first = page(&f.s, &one);
    assert!(first.truncated);
    assert_eq!(ids(&first.page), names(&[&a]));
    one.after = Some(next_cursor(&first.page));
    assert_eq!(ids(&page(&f.s, &one).page), names(&[&b]));
    let mut events = query(&f.root.worker, &f.root.worker, vec![child], None);
    events.after = Some(next_cursor(&both.page));
    let refused = f.s.read_delegation_page(&events).expect("store");
    assert_eq!(
        refused.expect_err("filter").code,
        ErrorCode::InvalidArgument
    );
}

/// Checks both orders, and that a sender filter leaves other workers out.
#[test]
fn an_ordered_read_covers_the_whole_inbox() {
    let f = fx();
    let child = pair(&f);
    let other = spawn(&f.s, &f.root.worker, "spawn-other")
        .worker
        .expect("worker");
    let m: Vec<MessageId> = (0..4)
        .map(|i| up(&f.s, &child, "report", &format!("m{i}")))
        .collect();
    let theirs = up(&f.s, &other, "report", "other");
    f.s.mark_delegation_presented(&f.root.worker, &m[..2])
        .expect("presented");
    let mut q = inbox_query(&f, None);
    q.order = Some(InboxOrder::NewestFirst);
    assert_eq!(
        ids(&page(&f.s, &q).page),
        names(&[&theirs, &m[3], &m[2], &m[1], &m[0]])
    );
    q.order = Some(InboxOrder::UnreadFirst);
    assert_eq!(
        ids(&page(&f.s, &q).page),
        names(&[&m[2], &m[3], &theirs, &m[1], &m[0]])
    );
    let mut one = inbox_query(&f, None);
    one.filter.target = Some(other);
    assert_eq!(ids(&page(&f.s, &one).page), names(&[&theirs]));
}

/// Checks that an ordered read that was cut goes on in its order, whatever happens between pages.
#[test]
fn a_cut_ordered_read_goes_on_in_its_order_and_skips_nothing() {
    for order in InboxOrder::ALL {
        for by_bytes in [false, true] {
            let f = fx();
            let child = pair(&f);
            let me = &f.root.worker;
            let m: Vec<MessageId> = (0..6)
                .map(|i| up(&f.s, &child, "report", &format!("m{i}")))
                .collect();
            f.s.mark_delegation_presented(me, &m[..2]).expect("read");
            let expected = match order {
                InboxOrder::UnreadFirst => names(&[&m[2], &m[3], &m[4], &m[5], &m[1], &m[0]]),
                InboxOrder::NewestFirst => names(&[&m[5], &m[4], &m[3], &m[2], &m[1], &m[0]]),
            };
            let mut q = inbox_query(&f, None);
            q.order = Some(order);
            if by_bytes {
                q.max_bytes = 1;
            } else {
                q.max_events = 1;
            }
            let mut seen = Vec::new();
            let mut late = Vec::new();
            loop {
                let out = page(&f.s, &q);
                seen.extend(ids(&out.page));
                f.s.mark_delegation_presented(me, &out.presented)
                    .expect("delivered");
                q.after = Some(next_cursor(&out.page));
                q.order = (seen.len() % 2 == 0).then_some(order);
                match seen.len() {
                    1 => late.push(up(&f.s, &child, "question", "late")),
                    2 => {
                        f.s.mark_delegation_presented(me, &m[4..5]).expect("read");
                    }
                    _ => {}
                }
                if !out.truncated {
                    break;
                }
            }
            assert_eq!(seen, expected, "{order:?}, by bytes: {by_bytes}");
            assert_eq!(ids(&page(&f.s, &q).page), names(&[&late[0]]));
        }
    }
}

/// Checks that a cursor of one order is refused with the other.
#[test]
fn a_cut_ordered_reads_cursor_keeps_its_own_order() {
    let f = fx();
    let child = pair(&f);
    up(&f.s, &child, "report", "a");
    up(&f.s, &child, "report", "b");
    let mut q = inbox_query(&f, None);
    q.order = Some(InboxOrder::NewestFirst);
    q.max_events = 1;
    q.after = Some(next_cursor(&page(&f.s, &q).page));
    q.order = Some(InboxOrder::UnreadFirst);
    let refused = f.s.read_delegation_page(&q).expect("store");
    assert_eq!(refused.expect_err("order").code, ErrorCode::InvalidArgument);
}

/// Checks that a key stands for the messages its first use chose, marked only once delivered.
#[test]
fn a_mark_all_key_reserves_its_messages_and_marks_only_those() {
    let f = fx();
    let child = pair(&f);
    let me = &f.root.worker;
    let a = up(&f.s, &child, "report", "a");
    let b = up(&f.s, &child, "report", "b");
    let ack = |args: Value| AckRequest {
        principal: me.clone(),
        request: req(ToolName::CrossAgentRead, args),
    };
    let all = |max: u32| {
        ack(
            json!({"messages_only": true, "mark_all_read": true, "max_events": max,
                   "expected_authority_epoch": 0, "idempotency_key": "all"}),
        )
    };
    let unread = || {
        let inbox = f.s.delegation_inbox(me, &[]).expect("inbox");
        inbox.unread.total
    };
    let mut q = inbox_query(&f, None);
    q.max_events = 2;
    q.mark_read = true;
    let reserve = |a: &AckRequest, q: &PageQuery| f.s.reserve_delegation_read(a, q).expect("store");
    let first = reserve(&all(2), &q).expect("page");
    assert_eq!(ids(&first.page), names(&[&a, &b]));
    let late = up(&f.s, &child, "question", "late");
    let second = reserve(&all(2), &q).expect("page");
    assert_eq!(second.page["messages"], first.page["messages"]);
    assert_eq!(second.page["marked_read"], json!(2));
    assert_eq!(second.page["next_cursor"], first.page["next_cursor"]);
    assert_eq!(second.page["truncated"], first.page["truncated"]);
    assert_eq!(unread(), 3, "a reservation marks nothing");

    f.s.conn
        .execute("UPDATE delegation_roots SET authority_epoch = 1", [])
        .expect("epoch");
    for out in [&second, &first] {
        f.s.mark_delegation_read(me, &out.messages()).expect("read");
        assert_eq!(unread(), 1, "the late one stays unread");
    }
    let read = |id: &MessageId| {
        let row =
            f.s.delegation_message(id.as_str())
                .expect("q")
                .expect("row");
        (row.presented_at.is_some(), row.acknowledged_at.is_some())
    };
    assert_eq!(
        [read(&a), read(&b), read(&late)],
        [(true, true), (true, true), (false, false)]
    );
    let again = reserve(&all(2), &q).expect("page");
    assert_eq!(ids(&again.page), names(&[&a, &b]));
    let on = page(&f.s, &inbox_query(&f, Some(next_cursor(&again.page))));
    assert_eq!(ids(&on.page), names(&[&late]));

    let conflict = reserve(&all(3), &q).expect_err("conflict");
    assert_eq!(conflict.code, ErrorCode::IdempotencyConflict);
    let stale = ack(json!({"messages_only": true, "mark_all_read": true,
                           "expected_authority_epoch": 0, "idempotency_key": "new"}));
    assert_eq!(
        reserve(&stale, &q).expect_err("stale").code,
        ErrorCode::StaleEpoch
    );
}

/// Checks that a replayed ordered page keeps the cursor its first use returned.
#[test]
fn a_replayed_cut_page_goes_on_where_the_first_did() {
    let f = fx();
    let child = pair(&f);
    let a = up(&f.s, &child, "report", "a");
    let b = up(&f.s, &child, "report", "b");
    let ack = AckRequest {
        principal: f.root.worker.clone(),
        request: req(
            ToolName::CrossAgentRead,
            json!({"messages_only": true, "mark_all_read": true, "order": "newest_first",
                   "max_events": 1, "idempotency_key": "cut"}),
        ),
    };
    let mut q = inbox_query(&f, None);
    q.order = Some(InboxOrder::NewestFirst);
    q.max_events = 1;
    q.mark_read = true;
    for _ in 0..2 {
        let out = f.s.reserve_delegation_read(&ack, &q).expect("store");
        let out = out.expect("page");
        assert_eq!(ids(&out.page), names(&[&b]));
        assert_eq!(out.page["truncated"], json!(true));
        f.s.mark_delegation_read(&f.root.worker, &out.messages())
            .expect("read");
        let mut next = q.clone();
        next.after = Some(next_cursor(&out.page));
        assert_eq!(ids(&page(&f.s, &next).page), names(&[&a]));
    }
}

/// Checks that a lost message is told once to whoever sent it, redacted, and outlives a revocation.
#[test]
fn a_lost_message_is_told_once_to_its_sender() {
    let f = fx();
    let child = pair(&f);
    let grandchild = spawn(&f.s, &child, "spawn-grandchild")
        .worker
        .expect("worker");
    let peer = spawn(&f.s, &f.root.worker, "spawn-peer")
        .worker
        .expect("worker");
    let secret = format!("{}_{}", "ghp", "Ab3D".repeat(9));
    for (from, to, direction) in [
        (&f.root.worker, &child, "child_to_parent"),
        (&f.root.worker, &grandchild, "child_to_parent"),
        (&peer, &child, "peer"),
    ] {
        let key = format!("lost-{from}-{to}");
        let lost = new_op(send(&f.s, from, to.as_str(), "instruction", "x", &key))
            .message
            .expect("message");
        let why = format!("no folder {secret}");
        let tell = || f.s.report_undelivered_message(&lost, &why).expect("told");
        assert_eq!(tell().as_ref(), Some(from));
        assert_eq!(tell(), None, "once");
        f.s.revoke_delegation(
            &f.root.worker,
            &RevocationEvent::GenerationExited(to.clone()),
        )
        .expect("revoked");
        let (id, event): (String, String) =
            f.s.conn
                .query_row(
                    "SELECT m.id, e.envelope_json FROM delegation_messages m
                     JOIN events e ON e.seq = m.event_seq WHERE m.reply_to = ?1",
                    params![lost.as_str()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .expect("one notice");
        let notice = f.s.delegation_message(&id).expect("q").expect("row");
        assert_eq!(notice.sender_worker_id, to.as_str());
        assert_eq!(notice.recipient_worker_id, from.as_str());
        assert_eq!(notice.kind, "failure");
        assert_eq!(notice.delivery_state, "queued", "a revocation leaves it");
        assert!(notice.body.starts_with("no folder"), "{}", notice.body);
        assert!(!notice.body.contains(&secret), "{}", notice.body);
        assert!(event.contains(direction), "{event}");
    }
    let unknown = MessageId::from_suffix(&"7".repeat(32)).expect("id");
    let none = f.s.report_undelivered_message(&unknown, "why");
    assert_eq!(none.expect("none"), None);
}
