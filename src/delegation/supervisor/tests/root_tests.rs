//! A root's own session beside its sub-agents: the app never prompts it on their behalf.
//! A child's result and messages wait in the mailbox until the root asks for them.
use super::*;
use crate::chat::ChatBackend;
use agent_core::event::{Envelope, Event};

type Seen = Rc<RefCell<Vec<Envelope>>>;

/// The root's fake Claude, in its own directory (the child's writes the shared one): it takes
/// the handshake, ends Claude's prompt-less init turn, then logs every line it is sent and
/// completes a turn for each prompt.
pub(super) struct Root {
    dir: PathBuf,
    pub(super) session: Rc<ChatSession>,
    seen: Seen,
}

impl Root {
    pub(super) fn prompts(&self) -> String {
        std::fs::read_to_string(self.dir.join("prompts.log")).unwrap_or_default()
    }

    /// Lines sent to the agent as a user turn.
    fn user_turns(&self) -> usize {
        self.prompts()
            .lines()
            .filter(|l| l.contains("\"type\":\"user\""))
            .count()
    }

    fn notices(&self) -> Vec<String> {
        self.seen
            .borrow()
            .iter()
            .filter_map(|e| match &e.event {
                Event::Notice { text } if text.starts_with("[agent-terminal]") => {
                    Some(text.clone())
                }
                _ => None,
            })
            .collect()
    }

    fn turns_ended(&self) -> usize {
        self.seen
            .borrow()
            .iter()
            .filter(|e| matches!(e.event, Event::TurnCompleted { .. }))
            .count()
    }
}

pub(super) async fn root_session(
    sup: &Rc<Supervisor>,
    dir: &std::path::Path,
    root: &WorkerId,
) -> Root {
    let rdir = dir.join("root");
    std::fs::create_dir(&rdir).unwrap();
    let script = rdir.join("agent.sh");
    std::fs::write(
        &script,
        "D=$(dirname \"$0\")\n\
         IFS= read -r handshake\n\
         echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s1\",\"model\":\"m\",\"claude_code_version\":\"2.1.293\"}'\n\
         echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false}'\n\
         while IFS= read -r line; do printf '%s\\n' \"$line\" >> \"$D/prompts.log\"; \
         case \"$line\" in *'\"type\":\"user\"'*) \
         while [ -e \"$D/hold\" ]; do sleep 0.02; done; \
         echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false}';; esac; done\n",
    )
    .unwrap();
    let thread = sup.state.borrow().roots[root].row.root_thread_id.clone();
    let provider = sup
        .services
        .handle
        .reader()
        .add_provider_thread(&thread, "claude", "default")
        .unwrap();
    let open = agent_core::adapter::OpenSession {
        program: "/bin/sh".into(),
        extra_args: vec![script.to_string_lossy().into_owned()],
        cwd: rdir.to_string_lossy().into_owned(),
        model: None,
        effort: None,
        mode: Mode::Ask,
        resume: None,
        new_session_id: None,
        forced_permissive: false,
        delegation: None,
    };
    let seen: Seen = Rc::default();
    let sink = {
        let seen = seen.clone();
        Rc::new(move |e: &Envelope| seen.borrow_mut().push(e.clone()))
    };
    let session = ChatSession::with_options(
        Box::new(agent_core::claude::ClaudeAdapter::new()),
        open,
        crate::chat::session::SessionStore {
            handle: sup.services.handle.clone(),
            provider: Some(Some(provider)),
        },
        thread.clone(),
        sink,
        crate::agent_proc::AgentEnv::default(),
        crate::delegation::seam::SessionOptions {
            generation_base: sup.root_generation_base(&thread),
            hooks: None,
            child: None,
        },
    );
    sup.attach_root_session(&thread, Rc::downgrade(&session));
    let root = Root {
        dir: rdir,
        session,
        seen,
    };
    pump_until(|| root.turns_ended() >= 1 && !root.session.status().running_turn).await;
    root
}

fn worker_of(receipt: &Value) -> WorkerId {
    WorkerId::parse(receipt["worker_id"].as_str().unwrap()).unwrap()
}

/// Long enough for anything the app would do on its own to have happened: what has not
/// happened by then is not merely late.
pub(super) async fn settle() {
    glib::timeout_future(std::time::Duration::from_millis(1500)).await;
}

async fn completed(sup: &Rc<Supervisor>, worker: &WorkerId) {
    pump_until(|| {
        let state = sup.state.borrow();
        let w = &state.workers[worker];
        assert_ne!(w.row.state, "failed", "{:?}", w.row.delegation_reason);
        w.row.state == "completed"
    })
    .await;
}

/// A child's finished run and its report to an idle root reach the root's mailbox only: no
/// turn is started, no notice posted. The root reads them when it asks.
#[test]
fn an_idle_root_is_never_prompted_by_its_childs_result_or_report() {
    in_context(async {
        let (dir, sup, root) = harness();
        let r = root_session(&sup, dir.path(), &root).await;
        connect(&sup, &root, ConnId(41)).await;
        let before = r.user_turns();
        let turns = r.turns_ended();
        let worker = worker_of(
            &sup.spawn_worker(&root, spawn_request("quiet-idle"))
                .await
                .unwrap(),
        );
        completed(&sup, &worker).await;
        connect(&sup, &worker, ConnId(42)).await;
        tool(
            &sup,
            ConnId(42),
            1,
            ToolRequest::Send(SendRequest {
                target: Target::Parent,
                text: "halfway there".into(),
                kind: agent_core::delegation::mailbox::MessageKind::Report,
                reply_to: None,
                delivery: Delivery::NextTurn,
                expected_run_id: None,
                expected_authority_epoch: None,
                idempotency_key: IdempotencyKey::parse("quiet-report").unwrap(),
            }),
        )
        .await;
        settle().await;
        assert_eq!(r.user_turns(), before, "{}", r.prompts());
        assert_eq!(r.turns_ended(), turns);
        assert!(r.notices().is_empty(), "{:?}", r.notices());
        assert!(!r.session.status().running_turn);
        // Both wait in the mailbox for the root to ask.
        let read = tool(
            &sup,
            ConnId(41),
            1,
            ToolRequest::Read(ReadRequest::default()),
        )
        .await;
        let kinds: Vec<&str> = read["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["kind"].as_str())
            .collect();
        assert_eq!(
            kinds.iter().filter(|k| **k == "report").count(),
            2,
            "{read:#}"
        );
        r.session.shutdown(false);
        stop(&sup).await;
    });
}

/// The sidebar reads a root's count of messages it was not shown again when one of its workers'
/// messages commits (a finished run's result, a sent report) and when a page shows the root its
/// messages. The root's own message to a child, and a page with nothing new, ask for nothing.
#[test]
fn a_roots_unread_count_is_read_again_when_its_workers_messages_arrive_or_are_shown() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let told = || TEST_REPORTS_CHANGED.with(std::cell::Cell::get);
        let quiet = |sup: &Rc<Supervisor>| !sup.state.borrow().reports_dirty;
        connect(&sup, &root, ConnId(41)).await;
        let worker = worker_of(
            &sup.spawn_worker(&root, spawn_request("counted"))
                .await
                .unwrap(),
        );
        completed(&sup, &worker).await;
        // The finished run's result is a message to the root.
        pump_until(|| told() > 0 && quiet(&sup)).await;
        let before = told();
        connect(&sup, &worker, ConnId(42)).await;
        use agent_core::delegation::mailbox::MessageKind;
        let send = |target: Target, kind: MessageKind, key: &str| {
            ToolRequest::Send(SendRequest {
                target,
                text: "a message".into(),
                kind,
                reply_to: None,
                delivery: Delivery::NextTurn,
                expected_run_id: None,
                expected_authority_epoch: None,
                idempotency_key: IdempotencyKey::parse(key).unwrap(),
            })
        };
        tool(
            &sup,
            ConnId(42),
            1,
            send(Target::Parent, MessageKind::Report, "up"),
        )
        .await;
        pump_until(|| told() > before && quiet(&sup)).await;
        // The root's own message to its child is no message to the root: asked for nothing,
        // since a send asks (synchronously) before it answers.
        let before = told();
        let down = send(
            Target::Worker(worker.clone()),
            MessageKind::Instruction,
            "down",
        );
        tool(&sup, ConnId(41), 1, down).await;
        assert!(
            quiet(&sup) && told() == before,
            "the root's send to a child asked for a reload"
        );
        // A page that shows the root its messages lowers its count.
        tool(
            &sup,
            ConnId(41),
            2,
            ToolRequest::Read(ReadRequest::default()),
        )
        .await;
        pump_until(|| told() > before && quiet(&sup)).await;
        stop(&sup).await;
    });
}

/// A Claude child's startup check runs a turn of its own before its task is sent. The parent's
/// page never shows that turn: its "turn completed" would name the task's run as completed, with
/// no result, before the task even began, and a parent reading it would stop waiting. The turn
/// stays in the child's own transcript.
#[test]
fn a_page_never_shows_the_startup_check_as_the_tasks_run_ending() {
    in_context(async {
        let (_dir, sup, root) = harness();
        connect(&sup, &root, ConnId(45)).await;
        let worker = worker_of(
            &sup.spawn_worker(&root, spawn_request("startup-check-hidden"))
                .await
                .unwrap(),
        );
        completed(&sup, &worker).await;
        let page = tool(
            &sup,
            ConnId(45),
            1,
            ToolRequest::Read(ReadRequest {
                target: Some(worker.clone()),
                ..Default::default()
            }),
        )
        .await;
        let summaries = page["events"]
            .as_array()
            .expect("events")
            .iter()
            .map(|e| e["summary"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>();
        let count = |s: &str| summaries.iter().filter(|x| *x == s).count();
        assert_eq!(count("turn started"), 1, "{page:#}");
        assert_eq!(count("turn completed"), 1, "{page:#}");
        // That one end is the task's, and its result is on the same page.
        assert_eq!(page["messages"][0]["kind"], "report", "{page:#}");
        let thread = sup.state.borrow().workers[&worker]
            .row
            .backing_thread_id
            .clone()
            .expect("thread");
        let ended = sup
            .services
            .handle
            .reader()
            .events(&thread, None, 1024)
            .expect("events")
            .into_iter()
            .filter(|(_, e)| matches!(e.event, Event::TurnCompleted { .. }))
            .count();
        assert_eq!(ended, 2, "the startup check's turn and the task's");
        stop(&sup).await;
    });
}

/// An unattended (dangerous permissive) root lends its children Accept edits, so an overnight
/// run can start workers that write inside their leases; leaving Bypass for Ask takes it back.
#[test]
fn a_root_in_dangerous_permissive_mode_may_start_accept_edits_workers() {
    use agent_core::delegation::authority::permits;
    in_context(async {
        let (dir, sup, root) = harness();
        let r = root_session(&sup, dir.path(), &root).await;
        r.session.confirm_mode(Mode::Bypass);
        let lent = sup.principal_mode(&root);
        assert_eq!(
            lent,
            Mode::AcceptEdits,
            "Bypass lends Accept edits, never itself"
        );
        assert!(permits(lent, TaskMode::AcceptEdits));
        r.session.confirm_mode(Mode::Ask);
        assert!(!permits(sup.principal_mode(&root), TaskMode::AcceptEdits));
        r.session.shutdown(false);
        stop(&sup).await;
    });
}
