use super::*;
use crate::chat::ChatBackend;
use agent_core::event::{Envelope, Event};

type Seen = Rc<RefCell<Vec<Envelope>>>;

/// The root's fake Claude, in its own directory.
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
    pub(super) fn user_turns(&self) -> usize {
        self.prompts()
            .lines()
            .filter(|l| l.contains("\"type\":\"user\""))
            .count()
    }

    pub(super) fn notices(&self) -> Vec<String> {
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

    /// The prompts that woke the root.
    pub(super) fn wakes(&self) -> Vec<String> {
        let prompts = self.prompts();
        let woke = prompts.lines().filter(|l| l.contains("[agent-terminal]"));
        woke.map(str::to_owned).collect()
    }

    /// The notices that say the root was woken.
    pub(super) fn woken_notices(&self) -> usize {
        let seen = self.seen.borrow();
        let woken = |e: &&Envelope| matches!(&e.event, Event::Notice { text } if text.starts_with("The agent was woken"));
        seen.iter().filter(woken).count()
    }

    /// Makes the next turns run until [`Root::release`].
    pub(super) fn hold(&self) {
        std::fs::write(self.dir.join("hold"), "").unwrap();
    }

    pub(super) fn release(&self) {
        std::fs::remove_file(self.dir.join("hold")).unwrap();
    }

    /// Makes the next turns fail over a usage limit, or work again.
    pub(super) fn limit(&self, on: bool) {
        let file = self.dir.join("limit");
        if on {
            std::fs::write(file, "").unwrap();
        } else {
            std::fs::remove_file(file).unwrap();
        }
    }

    pub(super) fn idle(&self) -> bool {
        !self.session.status().running_turn && self.user_turns() < self.turns_ended()
    }

    pub(super) fn turns_ended(&self) -> usize {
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
         if [ -e \"$D/limit\" ]; then \
         echo '{\"type\":\"result\",\"subtype\":\"error_during_execution\",\"is_error\":true,\"errors\":[\"usage limit reached\"]}'; else \
         echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false}'; fi;; esac; done\n",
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
        let (sup, thread) = (Rc::downgrade(sup), thread.clone());
        Rc::new(move |e: &Envelope| {
            seen.borrow_mut().push(e.clone());
            if let (Event::TurnCompleted { .. }, Some(sup)) = (&e.event, sup.upgrade()) {
                sup.on_root_turn_end(&thread);
            }
        })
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

/// Long enough for anything the app would do on its own to have happened.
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

/// Checks that a finished run and a progress report wait in the mailbox and wake nobody by default.
#[test]
fn a_finish_and_a_report_wait_unread_unless_the_parent_asked_for_finishes() {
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
                wake: None,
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
        assert_eq!(r.woken_notices(), 0);
        assert!(!r.session.status().running_turn);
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

/// Checks that a root's unread count is read again when its workers' messages arrive or are shown.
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
                wake: None,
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

/// Checks that a Claude child's startup check runs a turn of its own before its task is sent.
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

/// Checks that an unattended root lends its children Accept edits.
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
