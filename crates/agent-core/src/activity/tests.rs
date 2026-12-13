use serde_json::json;

use super::*;
use crate::adapter::Driver;
use crate::delegation::mailbox::{DeliveryState, MessageKind};
use crate::delegation::{MessageId, OperationId, WorkerId};
use crate::event::{Decision, ResponseCapability, WorkerSnapshot};

fn started(id: &str, kind: ItemKind, title: &str, input: Value) -> Envelope {
    Envelope::new(Event::ItemStarted {
        kind,
        title: title.to_owned(),
        input: Some(input),
        parent: None,
    })
    .item(id)
}

fn child(id: &str, parent: &str, kind: ItemKind, title: &str, input: Value) -> Envelope {
    Envelope::new(Event::ItemStarted {
        kind,
        title: title.to_owned(),
        input: Some(input),
        parent: Some(parent.to_owned()),
    })
    .item(id)
}

fn done(id: &str, status: ItemStatus) -> Envelope {
    Envelope::new(Event::ItemCompleted {
        status,
        output: None,
        error: None,
    })
    .item(id)
}

fn prompt(a: &mut Activity, id: &str, text: &str) {
    a.apply_root(
        &started(id, ItemKind::UserMessage, "", Value::Null),
        Some(1),
    );
    a.apply_root(
        &Envelope::new(Event::ContentSnapshot {
            stream: StreamKind::Assistant,
            text: text.to_owned(),
        })
        .item(id),
        Some(1),
    );
    a.apply_root(&Envelope::new(Event::TurnStarted { model: None }), Some(1));
}

fn turn_done(a: &mut Activity) {
    a.apply_root(
        &Envelope::new(Event::TurnCompleted {
            state: TurnState::Completed,
            usage: None,
            cost_usd: None,
            error: None,
            model: None,
            billing: None,
        }),
        Some(9),
    );
}

fn read(a: &mut Activity, id: &str, path: &str) {
    a.apply_root(
        &started(id, ItemKind::FileRead, "Read", json!({"file_path": path})),
        Some(2),
    );
    a.apply_root(&done(id, ItemStatus::Completed), Some(3));
}

fn kinds(a: &Activity) -> Vec<String> {
    a.rows
        .iter()
        .map(|r| match &r.kind {
            RowKind::Turn { index, prompt, .. } => {
                format!("turn{index}:{}", prompt.clone().unwrap_or_default())
            }
            RowKind::Phase(p) => format!(
                "{}:{}",
                a.tracks[r.track].label,
                a.phase_text(&a.phases[*p])
            ),
            RowKind::Reply { text } => format!("{}:reply:{text}", a.tracks[r.track].label),
            RowKind::Fork { child } => format!(
                "{}:fork:{}",
                a.tracks[r.track].label, a.tracks[*child].label
            ),
            RowKind::Join { child, how } => {
                format!(
                    "{}:join:{}:{how:?}",
                    a.tracks[r.track].label, a.tracks[*child].label
                )
            }
            RowKind::End { how } => format!("{}:end:{how:?}", a.tracks[r.track].label),
            RowKind::Message { from, to, .. } => {
                format!("msg:{}->{}", a.tracks[*from].label, a.tracks[*to].label)
            }
            RowKind::Need(n) => format!("{}:need:{:?}", a.tracks[r.track].label, a.needs[*n].kind),
        })
        .collect()
}

#[test]
fn consecutive_steps_of_one_kind_fold_into_one_phase_and_a_reply_splits_them() {
    let mut a = Activity::new();
    prompt(&mut a, "u1", "Fix the bug");
    a.apply_root(
        &Envelope::new(Event::Reasoning {
            state: crate::event::ReasoningState::Complete,
            label: crate::event::ReasoningLabel::Thinking,
        })
        .item("r1"),
        Some(1),
    );
    read(&mut a, "t1", "src/chat/a.rs");
    read(&mut a, "t2", "src/chat/b.rs");
    a.apply_root(
        &started(
            "t3",
            ItemKind::FileRead,
            "Grep",
            json!({"pattern": "fn main", "path": "src"}),
        ),
        Some(4),
    );
    a.apply_root(
        &started(
            "t4",
            ItemKind::FileChange,
            "Edit",
            json!({"file_path": "src/chat/a.rs", "old_string": "a", "new_string": "b"}),
        ),
        Some(5),
    );
    a.apply_root(&done("t4", ItemStatus::Failed), Some(6));
    a.apply_root(
        &started("m1", ItemKind::AssistantMessage, "", Value::Null),
        Some(7),
    );
    a.apply_root(
        &Envelope::new(Event::ContentDelta {
            stream: StreamKind::Assistant,
            text: "Done.".to_owned(),
        })
        .item("m1"),
        Some(7),
    );
    read(&mut a, "t5", "README.md");
    turn_done(&mut a);
    assert_eq!(
        kinds(&a),
        vec![
            "turn1:Fix the bug",
            "Main:Explored · 2 reads, 1 search · src/chat",
            "Main:Changed · 1 edit · 1 failed · Edit src/chat/a.rs",
            "Main:reply:Done.",
            "Main:Explored · 1 read · Read README.md",
        ]
    );
    assert_eq!(
        a.phases[0].thinking, 1,
        "thinking rides with the next phase"
    );
    assert_eq!(a.tracks[MAIN].failures, 1);
    assert_eq!(a.tracks[MAIN].last_reply.as_deref(), Some("Done."));
    let Some(RowKind::Turn { state, .. }) = a.rows.first().map(|r| &r.kind) else {
        panic!("turn row")
    };
    assert_eq!(*state, Some(TurnState::Completed));
}

#[test]
fn a_long_replys_deltas_redraw_nothing_once_both_bounds_are_reached() {
    let mut a = Activity::new();
    prompt(&mut a, "u1", "Talk");
    a.apply_root(
        &started("m1", ItemKind::AssistantMessage, "", Value::Null),
        None,
    );
    let delta = |a: &mut Activity, text: &str| {
        a.apply_root(
            &Envelope::new(Event::ContentDelta {
                stream: StreamKind::Assistant,
                text: text.to_owned(),
            })
            .item("m1"),
            None,
        );
    };
    let mut whole = String::new();
    while whole.len() < RESULT_MAX {
        delta(&mut a, "naïve  words\n");
        whole.push_str("naïve  words\n");
    }
    // The same text as summarizing everything received in one go.
    let row = a.rows.iter().find_map(|r| match &r.kind {
        RowKind::Reply { text } => Some(text.clone()),
        _ => None,
    });
    assert_eq!(row, Some(summary(&whole, TEXT_MAX)));
    let kept = a.tracks[MAIN].last_reply.clone().expect("kept");
    assert!(kept.len() <= RESULT_MAX && whole.starts_with(&kept));

    // Fill the last bytes a multi-byte character left, then nothing changes any more.
    delta(&mut a, "xxxx");
    let revision = a.revision;
    delta(&mut a, "more");
    assert_eq!(a.revision, revision);
}

#[test]
fn a_summary_reads_the_same_however_long_the_text() {
    assert_eq!(summary("  a \n b  ", 10), "a b");
    assert_eq!(summary("abc def", 7), "abc def");
    assert_eq!(summary("abc def", 6), "abc d…");
    assert_eq!(summary("abc def", 4), "abc…");
    assert_eq!(summary("", 4), "");
}

#[test]
fn shell_commands_and_mcp_calls_are_phases_of_their_own() {
    let mut a = Activity::new();
    prompt(&mut a, "u1", "Look around");
    for (id, kind, title, input) in [
        ("c1", ItemKind::Command, "Bash", json!({"command": "ls"})),
        (
            "c2",
            ItemKind::Command,
            "Bash",
            json!({"command": "git status"}),
        ),
        (
            "m1",
            ItemKind::McpTool,
            "mcp__github__list_issues",
            json!({}),
        ),
        ("m2", ItemKind::McpTool, "mcp__github__get_issue", json!({})),
        ("c3", ItemKind::Command, "Bash", json!({"command": "make"})),
        ("m3", ItemKind::McpTool, "mcp__github__get_issue", json!({})),
        ("m4", ItemKind::McpTool, "mcp__grafana__query", json!({})),
    ] {
        a.apply_root(&started(id, kind, title, input), Some(2));
        a.apply_root(&done(id, ItemStatus::Completed), Some(3));
    }
    assert_eq!(
        kinds(&a),
        vec![
            "turn1:Look around",
            "Main:Ran · 2 commands",
            "Main:Called · 2 MCP calls · github",
            "Main:Ran · 1 command · Run make",
            "Main:Called · 2 MCP calls",
        ],
        "a shell command never shares a row with an MCP call; one server is named"
    );
}

#[test]
fn a_queued_prompt_opens_its_turn_only_when_sent() {
    let mut a = Activity::new();
    a.apply_root(
        &started("u1", ItemKind::UserMessage, "queued", Value::Null),
        None,
    );
    assert!(a.rows.is_empty());
    a.apply_root(
        &Envelope::new(Event::ContentSnapshot {
            stream: StreamKind::Assistant,
            text: "later".to_owned(),
        })
        .item("u1"),
        None,
    );
    a.apply_root(&started("u1", ItemKind::UserMessage, "", Value::Null), None);
    a.apply_root(
        &Envelope::new(Event::ContentSnapshot {
            stream: StreamKind::Assistant,
            text: "later".to_owned(),
        })
        .item("u1"),
        None,
    );
    a.apply_root(&Envelope::new(Event::TurnStarted { model: None }), None);
    assert_eq!(kinds(&a), vec!["turn1:later"]);
}

#[test]
fn a_native_sub_agent_branches_off_and_returns_to_its_call() {
    let mut a = Activity::new();
    prompt(&mut a, "u1", "Look around");
    a.apply_root(
        &started(
            "task1",
            ItemKind::Subagent,
            "Task",
            json!({"description": "Survey the docs"}),
        ),
        Some(2),
    );
    a.apply_root(
        &child(
            "c1",
            "task1",
            ItemKind::FileRead,
            "Read",
            json!({"file_path": "docs/a.md"}),
        ),
        Some(3),
    );
    a.apply_root(&done("c1", ItemStatus::Completed), Some(4));
    read(&mut a, "t1", "src/main.rs");
    a.apply_root(&done("task1", ItemStatus::Completed), Some(5));
    assert_eq!(
        kinds(&a),
        vec![
            "turn1:Look around",
            "Main:Delegated · 1 sub-agent · Subagent Survey the docs",
            "Main:fork:S1",
            "S1:Explored · 1 read · Read docs/a.md",
            "Main:Explored · 1 read · Read src/main.rs",
            "Main:join:S1:Returned",
        ]
    );
    assert_eq!(a.tracks[1].name.as_deref(), Some("Survey the docs"));
    assert_eq!(a.tracks[1].state, TrackState::Joined(JoinKind::Returned));
    assert_eq!(a.steps[1].track, 1, "the child's step is on its branch");
}

fn worker_snapshot(id: &str, state: WorkerState) -> WorkerSnapshot {
    WorkerSnapshot {
        id: id.to_owned(),
        name: Some("Port the parser".to_owned()),
        task: None,
        state,
        activity: None,
        delegation: None,
    }
}

fn workers(a: &mut Activity, list: Vec<WorkerSnapshot>, waiting: Vec<String>) {
    a.apply_root(
        &Envelope::new(Event::WorkersUpdated {
            workers: list,
            waiting_for: waiting,
        }),
        Some(5),
    );
}

#[test]
fn a_supervised_worker_forks_at_its_spawn_and_joins_where_it_is_waited_for() {
    let mut a = Activity::new();
    let w = WorkerId::parse("w_abcdefgh").expect("id");
    prompt(&mut a, "u1", "Delegate");
    a.apply_root(
        &started(
            "s1",
            ItemKind::McpTool,
            "mcp__agent_terminal__cross_agent_spawn",
            json!({}),
        ),
        Some(2),
    );
    a.apply_root(
        &Envelope::new(Event::WorkerLinked {
            worker_id: w.clone(),
            operation_id: OperationId::parse("op_abcdefgh").expect("op"),
        })
        .item("s1"),
        Some(2),
    );
    a.apply_root(&done("s1", ItemStatus::Completed), Some(2));
    // The worker's own stream: its ids are its own.
    a.apply_worker(
        w.as_str(),
        &started(
            "s1",
            ItemKind::Command,
            "Bash",
            json!({"command": "cargo test"}),
        ),
        Some(3),
    );
    a.apply_worker(w.as_str(), &done("s1", ItemStatus::Completed), Some(4));
    a.apply_worker(
        w.as_str(),
        &started("m", ItemKind::AssistantMessage, "", Value::Null),
        Some(4),
    );
    a.apply_worker(
        w.as_str(),
        &Envelope::new(Event::ContentSnapshot {
            stream: StreamKind::Assistant,
            text: "All green.".to_owned(),
        })
        .item("m"),
        Some(4),
    );
    workers(
        &mut a,
        vec![worker_snapshot(w.as_str(), WorkerState::Completed)],
        vec![],
    );
    assert_eq!(a.tracks[1].state, TrackState::Uncollected);
    a.apply_root(
        &started(
            "wt",
            ItemKind::McpTool,
            "mcp__agent_terminal__cross_agent_wait",
            json!({}),
        ),
        Some(6),
    );
    a.apply_root(&done("wt", ItemStatus::Completed), Some(7));
    assert_eq!(
        kinds(&a),
        vec![
            "turn1:Delegate",
            "Main:Called · 1 MCP call · agent_terminal/cross_agent_spawn",
            "Main:fork:W1",
            "W1:Ran · 1 command · Run cargo test",
            "W1:reply:All green.",
            "Main:Called · 1 MCP call · agent_terminal/cross_agent_wait",
            "Main:join:W1:Wait",
        ]
    );
    assert_eq!(a.tracks[1].last_reply.as_deref(), Some("All green."));
    assert_eq!(a.tracks[1].name.as_deref(), Some("Port the parser"));
    assert_eq!(a.worker_track(w.as_str()), Some(1));
}

#[test]
fn a_finished_worker_that_wakes_the_thread_joins_there_and_a_failed_one_ends() {
    let mut a = Activity::new();
    prompt(&mut a, "u1", "Go");
    workers(
        &mut a,
        vec![
            worker_snapshot("w_one11111", WorkerState::Running),
            worker_snapshot("w_two22222", WorkerState::Running),
        ],
        vec!["w_one11111".to_owned()],
    );
    assert!(a.tracks[1].awaited);
    turn_done(&mut a);
    workers(
        &mut a,
        vec![
            worker_snapshot("w_one11111", WorkerState::Completed),
            worker_snapshot("w_two22222", WorkerState::Failed),
        ],
        vec![],
    );
    a.apply_root(&Envelope::new(Event::TurnStarted { model: None }), Some(8));
    assert_eq!(
        kinds(&a),
        vec![
            "turn1:Go",
            "Main:fork:S1",
            "Main:fork:S2",
            "S2:end:Failed",
            "turn2:",
            "Main:join:S1:Wake",
        ]
    );
}

#[test]
fn requests_for_the_user_open_and_close_on_their_track() {
    let mut a = Activity::new();
    prompt(&mut a, "u1", "Go");
    a.apply_worker(
        "w_abcdefgh",
        &Envelope::new(Event::ApprovalRequested {
            tool: "Bash".to_owned(),
            title: Some("Run rm -rf build".to_owned()),
            input: json!({}),
            reason: None,
            options: vec![Decision::Allow, Decision::Deny],
            response: ResponseCapability::Live,
            remembers: None,
        })
        .request("q1"),
        Some(3),
    );
    assert_eq!(a.open_needs().count(), 1);
    assert_eq!(a.needs[0].track, 1);
    a.apply_worker(
        "w_abcdefgh",
        &Envelope::new(Event::ApprovalResolved {
            decision: Decision::Allow,
        })
        .request("q1"),
        Some(4),
    );
    assert_eq!(a.open_needs().count(), 0);
    assert_eq!(a.needs[0].closed, Some(4));
    assert_eq!(
        kinds(&a),
        vec!["turn1:Go", "Main:fork:W1", "W1:need:Approval"]
    );
}

#[test]
fn messages_between_a_worker_and_its_parent_are_rows() {
    let mut a = Activity::new();
    workers(
        &mut a,
        vec![worker_snapshot("w_abcdefgh", WorkerState::Running)],
        vec![],
    );
    let msg = |direction, from: &str, to: &str| {
        Envelope::new(Event::DelegatedMessage {
            message_id: MessageId::parse("m_abcdefgh").expect("id"),
            direction,
            kind: MessageKind::Report,
            from: WorkerId::parse(from).expect("from"),
            to: WorkerId::parse(to).expect("to"),
            reply_to: None,
            text: "halfway".to_owned(),
            delivery: DeliveryState::Queued,
        })
    };
    a.apply_root(
        &msg(Direction::ChildToParent, "w_abcdefgh", "w_rootroot"),
        None,
    );
    a.apply_root(
        &msg(Direction::ParentToChild, "w_rootroot", "w_abcdefgh"),
        None,
    );
    workers(
        &mut a,
        vec![
            worker_snapshot("w_abcdefgh", WorkerState::Running),
            worker_snapshot("w_ijklmnop", WorkerState::Running),
        ],
        vec![],
    );
    a.apply_root(&msg(Direction::Peer, "w_abcdefgh", "w_ijklmnop"), None);
    assert_eq!(
        kinds(&a),
        vec![
            "Main:fork:S1",
            "msg:S1->Main",
            "msg:Main->S1",
            "Main:fork:S2",
            "msg:S1->S2",
        ]
    );
}

#[test]
fn lanes_are_reused_once_a_branch_comes_back() {
    let mut a = Activity::new();
    prompt(&mut a, "u1", "Go");
    for (n, id) in ["a", "b"].iter().enumerate() {
        a.apply_root(
            &started(
                id,
                ItemKind::Subagent,
                "Task",
                json!({"description": format!("job {n}")}),
            ),
            None,
        );
    }
    a.apply_root(&done("a", ItemStatus::Completed), None);
    a.apply_root(
        &started(
            "c",
            ItemKind::Subagent,
            "Task",
            json!({"description": "job 3"}),
        ),
        None,
    );
    let layout = a.layout();
    let forks: Vec<Option<usize>> = layout.rows.iter().map(|l| l.fork_to).collect();
    // turn, phase, fork a→1, fork b→2, join a, phase, fork c reuses lane 1.
    assert_eq!(
        forks.iter().flatten().copied().collect::<Vec<_>>(),
        vec![1, 2, 1]
    );
    assert_eq!(layout.width, 3);
    let join = layout
        .rows
        .iter()
        .find(|l| l.join_from.is_some())
        .expect("join");
    assert_eq!(join.join_from, Some(1));
    assert!(
        !join.through.contains(&1),
        "the lane is free after the join"
    );
}

#[test]
fn the_footprint_counts_reads_and_changes_by_folder_and_says_what_was_not_reported() {
    let mut a = Activity::new();
    prompt(&mut a, "u1", "Go");
    read(&mut a, "t1", "src/a.rs");
    read(&mut a, "t2", "src/a.rs");
    a.apply_root(
        &started(
            "t3",
            ItemKind::FileChange,
            "apply_patch",
            json!({"changes": [{"path": "src/a.rs"}, {"path": "docs/b.md"}]}),
        ),
        None,
    );
    a.apply_root(&started("t4", ItemKind::FileRead, "", Value::Null), None);
    let f = a.footprint();
    assert_eq!(f.folders[0].folder, "src");
    assert_eq!(
        f.folders[0].files,
        vec![(
            "a.rs".to_owned(),
            FileUse {
                read: 2,
                changed: 1
            }
        )]
    );
    assert_eq!(f.folders[1].folder, "docs");
    assert_eq!(f.unreported, 1);
}

#[test]
fn mcp_calls_group_by_server_and_tool_busiest_first() {
    let mut a = Activity::new();
    for (id, name) in [
        ("1", "mcp__plans__plan_read"),
        ("2", "mcp__graph__query"),
        ("3", "mcp__graph__query"),
        ("4", "mcp__graph__schema"),
    ] {
        a.apply_root(&started(id, ItemKind::McpTool, name, json!({})), None);
    }
    a.apply_root(&done("3", ItemStatus::Failed), None);
    let m = a.mcp_usage();
    assert_eq!(m[0].server, "graph");
    assert_eq!(m[0].calls(), 3);
    assert_eq!(m[0].tools[0].tool, "query");
    assert_eq!(m[0].tools[0].failed, 1);
    assert_eq!(m[1].server, "plans");
}

#[test]
fn a_session_of_hundreds_of_actions_stays_a_few_rows() {
    let mut a = Activity::new();
    prompt(&mut a, "u1", "Big job");
    for i in 0..300 {
        read(&mut a, &format!("r{i}"), &format!("src/m{}/f{i}.rs", i % 7));
    }
    assert_eq!(a.steps.len(), 300);
    assert_eq!(a.rows.len(), 2, "one turn, one phase");
    assert_eq!(a.turn_counts()[1][StepSort::Read.index()], 300);
}

#[test]
fn every_agents_names_read_the_same() {
    let mut a = Activity::new();
    // agy names its tools in `tool_name` and stores arguments JSON-encoded.
    a.apply_root(
        &started(
            "1",
            ItemKind::Tool,
            "src/x.rs",
            json!({"tool_name": "view_file", "AbsolutePath": "/w/src/x.rs"}),
        ),
        None,
    );
    // Codex runs commands through a shell wrapper.
    a.apply_root(
        &started(
            "2",
            ItemKind::Command,
            "commandExecution",
            json!({"command": "/usr/bin/zsh -lc 'ls src'"}),
        ),
        None,
    );
    a.apply_root(
        &started("3", ItemKind::McpTool, "plans.plan_list", json!({})),
        None,
    );
    assert_eq!(a.steps[0].sort, StepSort::Read);
    assert_eq!(
        a.steps[0].target,
        Target::Files(vec!["/w/src/x.rs".to_owned()])
    );
    assert_eq!(a.steps[1].sort, StepSort::Command);
    assert_eq!(
        a.steps[2].target,
        Target::Mcp {
            server: "plans".to_owned(),
            tool: "plan_list".to_owned()
        }
    );
}

#[test]
fn an_exited_worker_ends_its_branch() {
    let mut a = Activity::new();
    a.apply_worker(
        "w_abcdefgh",
        &Envelope::new(Event::SessionExited {
            code: Some(1),
            expected: false,
        }),
        None,
    );
    assert_eq!(a.tracks[1].state, TrackState::Ended(EndKind::Failed));
    // A provider label for the worker's agent.
    let mut b = Activity::new();
    let mut snap = worker_snapshot("w_abcdefgh", WorkerState::Running);
    snap.name = None;
    snap.task = Some("A task".to_owned());
    workers(&mut b, vec![snap], vec![]);
    assert_eq!(b.tracks[1].name.as_deref(), Some("A task"));
    let _ = Driver::Claude;
}

#[test]
fn garbage_in_any_order_never_panics() {
    let events = vec![
        (None, done("x", ItemStatus::Completed), None),
        (
            Some("w_abcdefgh".to_owned()),
            done("y", ItemStatus::Failed),
            Some(1),
        ),
        (
            None,
            Envelope::new(Event::TurnStarted { model: None }),
            None,
        ),
        (
            None,
            child("z", "nope", ItemKind::FileRead, "", Value::Null),
            None,
        ),
        (
            Some(String::new()),
            started("q", ItemKind::Subagent, "Task", json!(null)),
            None,
        ),
        (None, Envelope::new(Event::ApprovalExpired), None),
    ];
    let a = fold_all(&events);
    assert!(a.tracks.len() <= 2);
}

fn facts<'a>(id: &'a str, parent: Option<&'a str>, state: WorkerState) -> WorkerFacts<'a> {
    WorkerFacts {
        id,
        parent,
        name: "Port the parser",
        agent: Some("Codex"),
        state,
        doing: Some("Running the tests"),
    }
}

fn wait_for(a: &mut Activity, id: &str, input: Value) {
    a.apply_root(
        &started(
            id,
            ItemKind::McpTool,
            "mcp__agent_terminal__cross_agent_wait",
            input,
        ),
        Some(6),
    );
    a.apply_root(&done(id, ItemStatus::Completed), Some(7));
}

fn approval(request: String) -> Envelope {
    Envelope::new(Event::ApprovalRequested {
        tool: "Bash".to_owned(),
        title: None,
        input: json!({}),
        reason: None,
        options: vec![Decision::Allow, Decision::Deny],
        response: ResponseCapability::Live,
        remembers: None,
    })
    .request(request)
}

#[test]
fn the_registry_names_a_worker_and_says_when_it_finished() {
    let mut a = Activity::new();
    prompt(&mut a, "u1", "Delegate");
    a.set_worker(&facts("w_one", None, WorkerState::Running), Some(2));
    let t = a.worker_track("w_one").expect("a branch");
    assert_eq!(a.tracks[t].name.as_deref(), Some("Port the parser"));
    assert_eq!(a.tracks[t].agent.as_deref(), Some("Codex"));
    assert_eq!(a.tracks[t].activity.as_deref(), Some("Running the tests"));
    assert_eq!(a.tracks[t].state, TrackState::Running);
    // A nested worker forks off its parent's branch.
    a.set_worker(
        &facts("w_two", Some("w_one"), WorkerState::Running),
        Some(2),
    );
    let nested = a.worker_track("w_two").expect("a branch");
    assert_eq!(a.tracks[nested].parent, Some(t));
    // The same listing again changes nothing.
    let rev = a.revision;
    a.set_worker(&facts("w_one", None, WorkerState::Running), Some(3));
    assert_eq!(a.revision, rev);
    a.set_worker(&facts("w_one", None, WorkerState::Completed), Some(4));
    assert_eq!(a.tracks[t].state, TrackState::Uncollected);
}

#[test]
fn a_workers_finished_turn_leaves_it_waiting_to_be_collected() {
    let mut a = Activity::new();
    a.set_worker(&facts("w_one", None, WorkerState::Running), Some(2));
    a.apply_worker(
        "w_one",
        &Envelope::new(Event::TurnCompleted {
            state: TurnState::Completed,
            usage: None,
            cost_usd: None,
            error: None,
            model: None,
            billing: None,
        }),
        Some(3),
    );
    let t = a.worker_track("w_one").expect("a branch");
    assert_eq!(a.tracks[t].state, TrackState::Uncollected);
}

#[test]
fn a_workers_later_run_reusing_an_id_is_a_step_of_its_own() {
    let mut a = Activity::new();
    for run in ["1/r_a", "1/r_b"] {
        a.apply_worker_in(
            "w_one",
            run,
            &started("t1", ItemKind::Command, "Bash", json!({"command": "ls"})),
            Some(2),
        );
        a.apply_worker_in("w_one", run, &done("t1", ItemStatus::Completed), Some(3));
    }
    assert_eq!(a.steps.len(), 2, "each run's t1 is its own step");
    assert!(a.steps.iter().all(|s| s.status == StepStatus::Completed));
    // A request keeps the id it is answered by.
    a.apply_worker_in("w_one", "1/r_b", &approval("q1".to_owned()), Some(4));
    assert_eq!(a.needs.len(), 1);
    assert_eq!(a.needs[0].request, "q1");
}

#[test]
fn a_wait_naming_workers_collects_only_those() {
    let mut a = Activity::new();
    prompt(&mut a, "u1", "Delegate");
    a.set_worker(&facts("w_one", None, WorkerState::Completed), Some(2));
    a.set_worker(&facts("w_two", None, WorkerState::Completed), Some(2));
    wait_for(&mut a, "wt1", json!({"workers": ["w_one"]}));
    let one = a.worker_track("w_one").expect("one");
    let two = a.worker_track("w_two").expect("two");
    assert_eq!(a.tracks[one].state, TrackState::Joined(JoinKind::Wait));
    assert_eq!(a.tracks[two].state, TrackState::Uncollected);
    a.apply_root(
        &started(
            "rd",
            ItemKind::McpTool,
            "mcp__agent_terminal__cross_agent_read",
            json!({"target": "w_two"}),
        ),
        Some(8),
    );
    a.apply_root(&done("rd", ItemStatus::Completed), Some(8));
    assert_eq!(a.tracks[two].state, TrackState::Joined(JoinKind::Read));
}

#[test]
fn a_branch_working_again_never_shares_a_lane_taken_meanwhile() {
    let mut a = Activity::new();
    prompt(&mut a, "u1", "Delegate");
    a.set_worker(&facts("w_one", None, WorkerState::Completed), Some(2));
    wait_for(&mut a, "wt1", json!({}));
    // Another branch takes the lane w_one gave back.
    a.set_worker(&facts("w_two", None, WorkerState::Running), Some(3));
    // w_one is told more and works again while w_two still runs.
    a.set_worker(&facts("w_one", None, WorkerState::Running), Some(4));
    a.apply_worker(
        "w_one",
        &started("t1", ItemKind::Command, "Bash", json!({"command": "ls"})),
        Some(5),
    );
    let layout = a.layout();
    let one = a.worker_track("w_one").expect("one");
    let two = a.worker_track("w_two").expect("two");
    let last_one = a.rows.iter().rposition(|r| r.track == one).expect("a row");
    let lane_two = layout.track_lanes[two].expect("a lane");
    assert_ne!(layout.rows[last_one].lane, lane_two);
    assert!(layout.rows[last_one].through.contains(&lane_two));
}

#[test]
fn ids_and_requests_past_their_caps_are_not_kept() {
    let mut a = Activity::new();
    for i in 0..(NEEDS_MAX + 10) {
        a.apply_root(&approval(format!("r{i}")), None);
    }
    assert_eq!(a.needs.len(), NEEDS_MAX);
    for i in 0..(ITEMS_MAX + 10) {
        a.apply_root(
            &started(&format!("x{i}"), ItemKind::Reasoning, "", Value::Null),
            None,
        );
    }
    assert_eq!(a.items_kept, ITEMS_MAX);
}

#[test]
fn a_replys_streamed_text_moves_the_revision_but_not_the_shape() {
    let mut a = Activity::new();
    a.apply_root(
        &started("m", ItemKind::AssistantMessage, "", Value::Null),
        Some(1),
    );
    let (rev, shape) = (a.revision, a.shape);
    a.apply_root(
        &Envelope::new(Event::ContentDelta {
            stream: StreamKind::Assistant,
            text: "Hello".to_owned(),
        })
        .item("m"),
        Some(2),
    );
    assert_ne!(a.revision, rev);
    assert_eq!(a.shape, shape);
}

#[test]
fn a_change_marks_only_the_rows_it_touches() {
    let mut a = Activity::new();
    let feed = |a: &mut Activity, envelope: Envelope| a.apply_root(&envelope, None);
    feed(
        &mut a,
        started(
            "r1",
            ItemKind::FileRead,
            "Read",
            json!({"file_path": "a.rs"}),
        ),
    );
    feed(
        &mut a,
        started("reply", ItemKind::AssistantMessage, "", json!({})),
    );
    let touched = |a: &Activity, since: u64| {
        (0..a.rows.len())
            .filter(|&i| a.rows[i].changed > since)
            .collect::<Vec<_>>()
    };
    let since = a.revision;
    feed(
        &mut a,
        Envelope::delta("reply", StreamKind::Assistant, "Done"),
    );
    assert_eq!(touched(&a, since), [1], "the reply's own row");
    let since = a.revision;
    feed(
        &mut a,
        Envelope::new(Event::ItemCompleted {
            status: ItemStatus::Failed,
            output: None,
            error: None,
        })
        .item("r1"),
    );
    assert_eq!(touched(&a, since), [0], "the step's phase");
}
