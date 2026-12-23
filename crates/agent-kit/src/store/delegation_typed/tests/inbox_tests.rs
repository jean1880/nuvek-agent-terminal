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
    s.insert_worker_report(&row, parent.as_str(), MessageKind::Report, text, 5)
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
    q.max_events = 2;
    let cut = page(&f.s, &q);
    assert!(cut.truncated);
    let mut next = inbox_query(&f, Some(next_cursor(&cut.page)));
    assert!(ids(&page(&f.s, &next).page).is_empty());
    let new = up(&f.s, &child, "report", "new");
    assert_eq!(ids(&page(&f.s, &next).page), names(&[&new]));
    next.after = None;
    next.filter.target = Some(other);
    assert_eq!(ids(&page(&f.s, &next).page), names(&[&theirs]));
}

/// Checks that marking read covers exactly the shown messages, once per key.
#[test]
fn marking_read_covers_only_what_was_shown_and_replays_the_same_messages() {
    let f = fx();
    let child = pair(&f);
    let a = up(&f.s, &child, "report", "a");
    let b = up(&f.s, &child, "report", "b");
    let ack = AckRequest {
        principal: f.root.worker.clone(),
        request: req(
            ToolName::CrossAgentRead,
            json!({"messages_only": true, "mark_all_read": true, "max_events": 1,
                   "expected_authority_epoch": 0, "idempotency_key": "all"}),
        ),
    };
    let front = |a: &AckRequest| f.s.delegation_read_marks(a).expect("store");
    assert_eq!(front(&ack), Ok(None));
    let mut q = inbox_query(&f, None);
    q.max_events = 1;
    q.mark_read = true;
    let shown = page(&f.s, &q);
    assert_eq!(shown.page["marked_read"], json!(1));
    assert_eq!(ids(&shown.page), names(&[&a]));
    let late = up(&f.s, &child, "question", "late");
    f.s.conn
        .execute("UPDATE delegation_roots SET authority_epoch = 1", [])
        .expect("epoch");
    f.s.mark_delegation_read(&ack, std::slice::from_ref(&a))
        .expect("marked");
    let left = f.s.delegation_inbox(&f.root.worker, &[]).expect("inbox");
    assert_eq!(
        left.unread.total, 2,
        "the late one and the cut one stay unread"
    );
    assert_eq!(front(&ack), Ok(Some(vec![a.clone()])));
    f.s.mark_delegation_read(&ack, &[a.clone(), b.clone(), late.clone()])
        .expect("again");
    let left = f.s.delegation_inbox(&f.root.worker, &[]).expect("inbox");
    assert_eq!(left.unread.total, 2, "a used key marks nothing more");
    q.only = front(&ack).expect("replay");
    let replayed = page(&f.s, &q);
    assert_eq!(ids(&replayed.page), names(&[&a]));
    let on = page(&f.s, &inbox_query(&f, Some(next_cursor(&replayed.page))));
    assert_eq!(ids(&on.page), names(&[&b, &late]));
    let other = AckRequest {
        request: req(
            ToolName::CrossAgentRead,
            json!({"messages_only": true, "mark_all_read": true, "max_events": 2,
                   "idempotency_key": "all"}),
        ),
        ..ack.clone()
    };
    assert_eq!(
        front(&other).expect_err("conflict").code,
        ErrorCode::IdempotencyConflict
    );
    let stale = AckRequest {
        request: req(
            ToolName::CrossAgentRead,
            json!({"messages_only": true, "mark_all_read": true, "expected_authority_epoch": 0,
                   "idempotency_key": "new"}),
        ),
        ..ack
    };
    assert_eq!(
        front(&stale).expect_err("stale").code,
        ErrorCode::StaleEpoch
    );
    f.s.mark_delegation_read(&stale, &[])
        .expect("nothing shown");
    q.only = front(&stale).ok().flatten().or(Some(Vec::new()));
    let none = page(&f.s, &q);
    assert!(ids(&none.page).is_empty());
    let on = page(&f.s, &inbox_query(&f, Some(next_cursor(&none.page))));
    assert_eq!(ids(&on.page), names(&[&b, &late]), "nothing new is skipped");
}
