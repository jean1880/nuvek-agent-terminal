//! The session seam with fake delegation hooks, a fake child
//! gate and publisher, and real adapters over deterministic fake processes. Nothing reaches a
//! provider or the network.

use super::super::scripted_tests::{minimal_env, recorded_frames, scripted_codex};
use super::*;
use crate::agent_proc::{ExitWatch, StopPhase};
use crate::delegation::seam::{
    ApprovalGate, ChildPolicy, ChildPublish, DelegatedInput, DelegatedOutcome, DelegationHooks,
    GateVerdict, InputSource, LaunchBinding, SessionOptions, TurnBoundary,
};
use agent_core::codex::CodexAdapter;
use agent_core::delegation::mailbox::{DeliveryPlan, MessageKind};
use agent_core::delegation::scope::Scope;
use agent_core::delegation::{AuthorityEpoch, MessageId, OperationId, RunId, WorkerId};
use serde_json::{json, Value};

// ---- fakes ----

type Judge = dyn Fn(&str, &Value) -> GateVerdict;

/// A child gate whose verdicts the test sets; it logs every call, in order.
struct TestGate {
    verdict: Box<Judge>,
    rules: Cell<bool>,
    log: RefCell<Vec<String>>,
}

impl TestGate {
    fn new(verdict: impl Fn(&str, &Value) -> GateVerdict + 'static, rules: bool) -> Rc<Self> {
        Rc::new(Self {
            verdict: Box::new(verdict),
            rules: Cell::new(rules),
            log: RefCell::default(),
        })
    }

    fn defer(rules: bool) -> Rc<Self> {
        Self::new(|_, _| GateVerdict::Defer, rules)
    }
}

impl ApprovalGate for TestGate {
    fn judge(&self, tool: &str, input: &Value, _cwd: Option<&str>) -> GateVerdict {
        self.log.borrow_mut().push(format!("judge {tool}"));
        (self.verdict)(tool, input)
    }

    fn rule_may_apply(&self, _action: &crate::always_allow::Action, _cwd: Option<&str>) -> bool {
        self.log.borrow_mut().push("rule".to_owned());
        self.rules.get()
    }
}

/// For a Plan child: only reads pass to the existing policy; every edit, command
/// and unknown tool is denied. The classification here stands in for `authority::effect`.
fn plan_gate() -> Rc<TestGate> {
    const READS: &[&str] = &["Read", "Glob", "Grep", "LS", "view_file", "list_dir"];
    TestGate::new(
        |tool, _| {
            if READS.contains(&tool) {
                GateVerdict::Defer
            } else {
                GateVerdict::Deny {
                    reason: "a Plan agent cannot do this".to_owned(),
                }
            }
        },
        false,
    )
}

/// A publication boundary that passes everything through and records what it was given.
#[derive(Default)]
struct TestPublish {
    published: RefCell<Vec<Envelope>>,
    persisted: RefCell<Vec<Envelope>>,
    cancelled: RefCell<Vec<u64>>,
    /// The run the worker is in, and that of each event persisted in a run of its own.
    scope: RefCell<Option<Scope>>,
    placed: RefCell<Vec<(Scope, Envelope)>>,
}

impl ChildPublish for TestPublish {
    fn scope(&self) -> Option<Scope> {
        self.scope.borrow().clone()
    }

    fn persist_in(&self, scope: &Scope, _thread: &str, _provider: Option<&str>, env: &Envelope) {
        self.placed.borrow_mut().push((scope.clone(), env.clone()));
    }

    fn publish(&self, _generation: ProcessGeneration, env: Envelope) -> Option<Envelope> {
        self.published.borrow_mut().push(env.clone());
        Some(env)
    }

    fn persist(&self, _thread: &str, _provider: Option<&str>, env: &Envelope) {
        self.persisted.borrow_mut().push(env.clone());
    }

    fn cancel_generation(&self, generation: ProcessGeneration) {
        self.cancelled.borrow_mut().push(generation.0);
    }
}

/// Delegation hooks that stage at most one binding and record every call.
#[derive(Default)]
struct TestHooks {
    hold_spawn: Rc<Cell<bool>>,
    completed_launch_checks: Rc<Cell<usize>>,
    refuse_spawn: Cell<bool>,
    launch_checks: RefCell<Vec<DelegationLaunchFacts>>,
    hold_prompt: Cell<bool>,
    hold_after_check: Cell<Option<usize>>,
    prompt_checks: Cell<usize>,
    staged: RefCell<Option<(u64, LaunchBinding)>>,
    asked: RefCell<Vec<(Driver, u64)>>,
    started: RefCell<Vec<(u64, Option<i32>, ExitWatch)>>,
    /// Each stopping generation, with its own watch's phase at that moment.
    stopping: RefCell<Vec<(u64, Option<StopPhase>)>>,
    lines: RefCell<Vec<String>>,
    observed: Cell<usize>,
    turns: RefCell<Vec<String>>,
    modes: RefCell<Vec<Mode>>,
    /// What `suspending` answers, and each generation it was asked about.
    allow_suspend: Cell<bool>,
    suspend_asks: RefCell<Vec<u64>>,
    /// Each generation whose binding was released without a process.
    abandoned: RefCell<Vec<u64>>,
    /// How often the session said the user stopped the turn from inside it.
    root_stops: Cell<usize>,
}

impl DelegationHooks for TestHooks {
    fn before_spawn(
        &self,
        facts: DelegationLaunchFacts,
    ) -> crate::delegation::seam::LocalFuture<Result<(), String>> {
        self.launch_checks.borrow_mut().push(facts);
        let hold = self.hold_spawn.clone();
        let completed = self.completed_launch_checks.clone();
        let refuse = self.refuse_spawn.get();
        Box::pin(async move {
            while hold.get() {
                glib::timeout_future(Duration::from_millis(1)).await;
            }
            completed.set(completed.get() + 1);
            if refuse {
                Err("synthetic final launch refusal".into())
            } else {
                Ok(())
            }
        })
    }
    fn before_root_prompt(&self) -> bool {
        self.prompt_checks.set(self.prompt_checks.get() + 1);
        !self.hold_prompt.get()
            && self
                .hold_after_check
                .get()
                .is_none_or(|n| self.prompt_checks.get() <= n)
    }
    fn binding(&self, driver: Driver, generation: ProcessGeneration) -> Option<LaunchBinding> {
        self.asked.borrow_mut().push((driver, generation.0));
        let staged = self.staged.borrow_mut().take();
        match staged {
            Some((g, binding)) if g == generation.0 => Some(binding),
            other => {
                *self.staged.borrow_mut() = other;
                None
            }
        }
    }

    fn process_started(&self, generation: ProcessGeneration, pid: Option<i32>, watch: ExitWatch) {
        self.started.borrow_mut().push((generation.0, pid, watch));
    }

    fn launch_abandoned(&self, generation: ProcessGeneration) {
        self.abandoned.borrow_mut().push(generation.0);
    }

    fn process_stopping(&self, generation: ProcessGeneration) {
        let phase = self
            .started
            .borrow()
            .iter()
            .find(|(g, _, _)| *g == generation.0)
            .map(|(_, _, w)| w.phase());
        self.stopping.borrow_mut().push((generation.0, phase));
    }

    fn suspending(&self, generation: ProcessGeneration) -> bool {
        self.suspend_asks.borrow_mut().push(generation.0);
        self.allow_suspend.get()
    }

    fn root_stopped(&self) {
        self.root_stops.set(self.root_stops.get() + 1);
    }

    fn line(&self, _generation: ProcessGeneration, line: &str, _stderr: bool) {
        self.lines.borrow_mut().push(line.to_owned());
    }

    fn observed(&self, _generation: ProcessGeneration, _env: &Envelope) {
        self.observed.set(self.observed.get() + 1);
    }

    fn turn(&self, generation: ProcessGeneration, boundary: TurnBoundary<'_>) {
        let text = match boundary {
            TurnBoundary::Started { native_turn } => {
                format!("{} started {}", generation.0, native_turn.unwrap_or("-"))
            }
            TurnBoundary::Ended { state } => format!("{} ended {state:?}", generation.0),
        };
        self.turns.borrow_mut().push(text);
    }

    fn mode_changed(&self, effective: Mode) {
        self.modes.borrow_mut().push(effective);
    }
}

// ---- helpers ----

fn worker(suffix: &str) -> WorkerId {
    WorkerId::from_suffix(suffix).expect("worker id")
}

fn input(source: InputSource, plan: DeliveryPlan, text: &str) -> DelegatedInput {
    DelegatedInput {
        operation: OperationId::from_suffix("operation1").expect("operation id"),
        epoch: AuthorityEpoch(1),
        source,
        from: worker("parent001"),
        from_label: "Claude (root)".into(),
        text: text.into(),
        plan,
        tag: "op-tag".into(),
    }
}

fn task(text: &str) -> DelegatedInput {
    input(InputSource::Task, DeliveryPlan::StartTurn, text)
}

fn instruction(plan: DeliveryPlan, text: &str) -> DelegatedInput {
    input(
        InputSource::Message {
            id: MessageId::from_suffix("message01").expect("message id"),
            kind: MessageKind::Instruction,
        },
        plan,
        text,
    )
}

fn run() -> RunId {
    RunId::from_suffix("run000001").expect("run id")
}

struct Child {
    dir: tempfile::TempDir,
    store: Rc<Store>,
    thread: ThreadId,
    session: Rc<ChatSession>,
    seen: Seen,
    publish: Rc<TestPublish>,
    hooks: Rc<TestHooks>,
}

impl Child {
    fn frames(&self) -> Vec<Value> {
        recorded_frames(self.dir.path())
    }

    fn sent(&self, method: &str) -> Vec<Value> {
        self.frames()
            .into_iter()
            .filter(|f| f["dir"] == "in" && f["frame"]["method"] == method)
            .map(|f| f["frame"].clone())
            .collect()
    }

    fn result_for(&self, tag: &str) -> Option<Envelope> {
        self.seen
            .borrow()
            .iter()
            .find(|e| {
                e.request.as_deref() == Some(tag) && matches!(e.event, Event::ControlResult { .. })
            })
            .cloned()
    }
}

/// A supervised Codex child over the scripted app-server, with `gate` and `mode`.
fn codex_child(mode: Mode, gate: Rc<TestGate>, prepare: impl FnOnce(&Path)) -> Child {
    codex_child_with(mode, gate, prepare, None)
}

/// [`codex_child`], running its commands sandboxed when `sandboxed` is given.
fn codex_child_with(
    mode: Mode,
    gate: Rc<TestGate>,
    prepare: impl FnOnce(&Path),
    sandboxed: Option<crate::delegation::seam::ChildSandbox>,
) -> Child {
    let dir = tempfile::tempdir().expect("dir");
    prepare(dir.path());
    let store = Rc::new(Store::open(&dir.path().join("threads.sqlite")).expect("store"));
    let thread = fresh(&store, &dir.path().to_string_lossy());
    let (sink, seen) = make_sink();
    let publish = Rc::new(TestPublish::default());
    let hooks = Rc::new(TestHooks::default());
    let session = ChatSession::with_options(
        Box::new(CodexAdapter::new()),
        scripted_codex(dir.path(), mode, None),
        SessionStore::from(store.clone()),
        thread.clone(),
        sink,
        Err(None),
        minimal_env(dir.path()),
        SessionOptions {
            generation_base: ProcessGeneration(0),
            hooks: Some(hooks.clone()),
            child: Some(ChildPolicy {
                gate,
                publish: publish.clone(),
                mode,
                sandboxed,
            }),
        },
    );
    session.set_delegation_worker(worker("child0001"));
    Child {
        dir,
        store,
        thread,
        session,
        seen,
        publish,
        hooks,
    }
}

/// A supervised Claude child whose fake process records its stdin in `stdin.log`, with its
/// Always rules in its directory.
fn claude_child(
    ctx: &glib::MainContext,
    dir: &Path,
    mode: Mode,
    gate: Rc<TestGate>,
) -> (Rc<ChatSession>, Seen) {
    let publish = Rc::new(TestPublish::default());
    claude_child_running(ctx, dir, mode, gate, "cat > \"$D/stdin.log\"", publish)
}

/// [`claude_child`], whose process runs the shell text `body`.
fn claude_child_running(
    ctx: &glib::MainContext,
    dir: &Path,
    mode: Mode,
    gate: Rc<TestGate>,
    body: &str,
    publish: Rc<TestPublish>,
) -> (Rc<ChatSession>, Seen) {
    let store = Rc::new(Store::open_in_memory().expect("store"));
    let thread = fresh(&store, &dir.to_string_lossy());
    let (sink, seen) = make_sink();
    let mut open = scripted(dir, body);
    open.mode = mode;
    let session = ChatSession::with_options(
        Box::new(agent_core::claude::ClaudeAdapter::new()),
        open,
        SessionStore::from(store),
        thread,
        sink,
        Err(None),
        LaunchEnv::default(),
        SessionOptions {
            generation_base: ProcessGeneration(0),
            hooks: None,
            child: Some(ChildPolicy {
                gate,
                publish,
                mode,
                sandboxed: None,
            }),
        },
    );
    (with_rules_in(ctx, dir, session), seen)
}

fn stdin_has(ctx: &glib::MainContext, dir: &Path, needle: &str) -> bool {
    pump_until(ctx, 10, || stdin_log(dir).contains(needle))
}

// ---- delivery ----

/// A task starts a turn as a stored `DelegatedMessage` (never a `UserMessage`), labelled
/// for the agent as coming from another agent, through the child's publication boundary
/// (never `store.append_event`), and never through the session's own queue.
#[test]
fn a_delegated_task_starts_a_labelled_turn_and_is_never_a_user_message_or_queued() {
    in_loop(|ctx| {
        let child = codex_child(Mode::Ask, TestGate::defer(false), |_| {});
        let outcome = child
            .session
            .deliver_delegated(task("Review the parser\nsuccess"));
        assert_eq!(outcome, DelegatedOutcome::TurnStarted);
        assert!(pump_until(ctx, 10, || child
            .publish
            .persisted
            .borrow()
            .iter()
            .any(|e| matches!(e.event, Event::TurnCompleted { .. }))));
        let starts = child.sent("turn/start");
        assert_eq!(starts.len(), 1, "{starts:?}");
        let sent = starts[0]["params"]["input"][0]["text"]
            .as_str()
            .expect("text");
        assert!(
            sent.starts_with("[Task delegated to you by Claude (root) (op_operation1)."),
            "{sent}"
        );
        assert!(sent.ends_with("\nReview the parser\nsuccess"), "{sent}");
        // Stored through the publisher, as delegated data with no label in it.
        let persisted = child.publish.persisted.borrow();
        let message = persisted
            .iter()
            .find_map(|e| match &e.event {
                Event::DelegatedMessage { text, to, from, .. } => Some((text, to, from)),
                _ => None,
            })
            .expect("a delegated message");
        assert_eq!(message.0, "Review the parser\nsuccess");
        assert_eq!(message.1.as_str(), "w_child0001");
        assert_eq!(message.2.as_str(), "w_parent001");
        assert!(!persisted.iter().any(|e| matches!(
            e.event,
            Event::ItemStarted {
                kind: ItemKind::UserMessage,
                ..
            }
        )));
        drop(persisted);
        // The store itself was never written for the child's events.
        let stored = child
            .store
            .events(&child.thread, None, 1_000)
            .expect("events");
        assert!(stored.is_empty(), "{stored:?}");
        assert!(child.session.inner.queued_prompts.borrow().is_empty());
        child.session.shutdown(false);
    });
}

/// An image is stored off the main thread: it belongs to the run it came in, though the
/// worker's next one began meanwhile.
#[test]
fn a_workers_image_belongs_to_the_run_it_came_in() {
    in_loop(|ctx| {
        let child = codex_child(Mode::Ask, TestGate::defer(false), |_| {});
        let scope = |run: &str| Scope {
            root: worker("parent001"),
            worker: worker("child0001"),
            generation: ProcessGeneration(1),
            run: Some(RunId::from_suffix(run).expect("run id")),
        };
        let pixels = [10, 20, 30, 255].repeat(4);
        let image = agent_kit::attachments::normalise_rgba(
            2,
            2,
            pixels,
            None,
            agent_core::attachment::Origin::ToolResult,
        )
        .expect("image");
        let image = agent_core::attachment::ToolImageSource::Inline {
            mime: "image/png".into(),
            data_base64: agent_kit::attachments::to_base64(&image.bytes),
        };
        *child.publish.scope.borrow_mut() = Some(scope("run000001"));
        child
            .session
            .inner
            .emit(Envelope::new(Event::ToolImage { image }).item("card"));
        let from = child.session.shown_from(Some("shown".into()));
        *child.publish.scope.borrow_mut() = Some(scope("run000002"));
        assert!(pump_until(ctx, 10, || !child
            .publish
            .placed
            .borrow()
            .is_empty()));
        let placed = child.publish.placed.borrow();
        assert_eq!(placed[0].0, scope("run000001"));
        assert!(matches!(placed[0].1.event, Event::Attachments { .. }));
        let Event::Attachments { refs } = placed[0].1.event.clone() else {
            unreachable!()
        };
        drop(placed);
        // The same for a `show_image` call whose file was still being read.
        assert_eq!(child.session.show_agent_images(from, refs), Ok(1));
        let placed = child.publish.placed.borrow();
        assert_eq!(placed[1].0, scope("run000001"));
        assert_eq!(placed[1].1.item.as_deref(), Some("shown"));
        drop(placed);
        child.session.shutdown(false);
    });
}

/// A sandboxed Codex worker asks for `on-request` until its sandbox stops holding (the setting
/// turned off): from its very next turn, in the same process, it asks for every command
/// (`untrusted`), and it never goes back even if the sandbox would hold again.
#[test]
fn a_codex_worker_whose_sandbox_is_withdrawn_asks_again_from_its_next_turn() {
    in_loop(|ctx| {
        let live = Rc::new(Cell::new(true));
        let sandbox = crate::delegation::seam::ChildSandbox {
            commands: agent_core::delegation::sandbox::SandboxedCommands { network: false },
            live: {
                let live = live.clone();
                Rc::new(move || live.get())
            },
        };
        let child = codex_child_with(
            Mode::AcceptEdits,
            TestGate::defer(false),
            |_| {},
            Some(sandbox),
        );
        let completed = |n: usize| {
            child
                .publish
                .persisted
                .borrow()
                .iter()
                .filter(|e| matches!(e.event, Event::TurnCompleted { .. }))
                .count()
                >= n
        };
        assert_eq!(
            child.session.deliver_delegated(task("first\nsuccess")),
            DelegatedOutcome::TurnStarted
        );
        assert!(pump_until(ctx, 10, || completed(1)));
        assert_eq!(
            child.sent("thread/start")[0]["params"]["approvalPolicy"],
            "on-request"
        );
        assert_eq!(
            child.sent("turn/start")[0]["params"]["approvalPolicy"],
            "on-request"
        );
        // Turned off mid-run: the next turn asks for every command.
        live.set(false);
        assert_eq!(
            child
                .session
                .deliver_delegated(instruction(DeliveryPlan::StartTurn, "second\nsuccess")),
            DelegatedOutcome::TurnStarted
        );
        assert!(pump_until(ctx, 10, || completed(2)));
        let starts = child.sent("turn/start");
        assert_eq!(starts.len(), 2, "{starts:?}");
        assert_eq!(starts[1]["params"]["approvalPolicy"], "untrusted");
        assert_eq!(
            starts[1]["params"]["sandboxPolicy"]["type"],
            "workspaceWrite"
        );
        // Holding again changes nothing for this worker.
        live.set(true);
        let mut third = instruction(DeliveryPlan::StartTurn, "third\nsuccess");
        third.tag = "third".into();
        assert_eq!(
            child.session.deliver_delegated(third),
            DelegatedOutcome::TurnStarted
        );
        assert!(pump_until(ctx, 10, || completed(3)));
        assert_eq!(
            child.sent("turn/start")[2]["params"]["approvalPolicy"],
            "untrusted"
        );
        child.session.shutdown(false);
    });
}

/// Delegated input is refused, never queued in the session, when it cannot be written now:
/// a turn already running, a plan the session does not own, a delivery the agent cannot take,
/// or a session with no worker named.
#[test]
fn delegated_input_that_cannot_be_written_now_is_refused_and_never_queued() {
    in_loop(|ctx| {
        let child = codex_child(Mode::Ask, TestGate::defer(false), |_| {});
        assert_eq!(
            child
                .session
                .deliver_delegated(instruction(DeliveryPlan::QueueNextTurn, "later")),
            DelegatedOutcome::Refused(agent_core::delegation::ErrorCode::InternalError)
        );
        assert_eq!(
            child.session.deliver_delegated(instruction(
                DeliveryPlan::WriteLive { target: None },
                "live"
            )),
            DelegatedOutcome::Refused(agent_core::delegation::ErrorCode::UnsupportedDelivery),
            "a live user line is Claude's"
        );
        assert_eq!(
            child
                .session
                .deliver_delegated(instruction(DeliveryPlan::SteerNow(run()), "no turn")),
            DelegatedOutcome::Refused(agent_core::delegation::ErrorCode::StaleRun)
        );
        assert_eq!(
            child.session.deliver_delegated(task("first\nhold")),
            DelegatedOutcome::TurnStarted
        );
        assert!(pump_until(ctx, 10, || child
            .session
            .inner
            .native_turn
            .borrow()
            .is_some()));
        assert_eq!(
            child.session.deliver_delegated(task("second")),
            DelegatedOutcome::Refused(agent_core::delegation::ErrorCode::StaleRun)
        );
        assert!(child.session.inner.queued_prompts.borrow().is_empty());
        assert!(child.session.interrupt_run());
        assert!(pump_until(ctx, 10, || !child.session.status().running_turn));
        assert!(!child.session.interrupt_run(), "nothing left to interrupt");

        // Unnamed, a session records no message with no recipient: it refuses.
        *child.session.inner.worker.borrow_mut() = None;
        assert_eq!(
            child.session.deliver_delegated(task("x")),
            DelegatedOutcome::Refused(agent_core::delegation::ErrorCode::InternalError)
        );
        child.session.shutdown(false);
    });
}

/// A Codex strict steer is pinned to the running turn. Accepted, its tag gets an `ok`;
/// refused, its tag gets an `error`, and NO new turn starts (the user steer's fallback is not
/// taken).
#[test]
fn a_refused_strict_steer_starts_no_new_turn() {
    in_loop(|ctx| {
        let child = codex_child(Mode::Ask, TestGate::defer(false), |_| {});
        assert_eq!(
            child.session.deliver_delegated(task("work\nhold")),
            DelegatedOutcome::TurnStarted
        );
        assert!(pump_until(ctx, 10, || child
            .session
            .inner
            .native_turn
            .borrow()
            .is_some()));
        let mut accepted = instruction(DeliveryPlan::SteerNow(run()), "also the tests");
        accepted.tag = "steer-ok".into();
        assert_eq!(
            child.session.deliver_delegated(accepted),
            DelegatedOutcome::SteerSent {
                tag: "steer-ok".into()
            }
        );
        assert!(pump_until(ctx, 10, || child
            .result_for("steer-ok")
            .is_some()));
        assert!(matches!(
            child.result_for("steer-ok").expect("result").event,
            Event::ControlResult {
                ok: Some(_),
                error: None
            }
        ));
        let steered = std::fs::read_to_string(child.dir.path().join("steered")).expect("steered");
        assert!(steered.contains("[Delegated instruction from Claude (root) (m_message01)."));

        std::fs::write(child.dir.path().join("refuse-steer"), "").expect("refuse");
        let mut refused = instruction(DeliveryPlan::SteerNow(run()), "too late");
        refused.tag = "steer-refused".into();
        assert_eq!(
            child.session.deliver_delegated(refused),
            DelegatedOutcome::SteerSent {
                tag: "steer-refused".into()
            }
        );
        assert!(pump_until(ctx, 10, || child
            .result_for("steer-refused")
            .is_some()));
        assert!(matches!(
            child.result_for("steer-refused").expect("result").event,
            Event::ControlResult {
                ok: None,
                error: Some(_)
            }
        ));
        // Give a fallback every chance to show itself: none comes.
        assert!(!pump_until(ctx, 1, || child.sent("turn/start").len() > 1));
        assert_eq!(child.sent("turn/start").len(), 1, "no new turn");
        assert_eq!(child.sent("turn/steer").len(), 2);
        assert!(!has(&child.seen, |e| matches!(e,
            Event::Notice { text } if text.contains("new message"))));
        assert!(child.session.status().running_turn, "the turn runs on");
        assert!(child.session.inner.queued_prompts.borrow().is_empty());
        child.session.shutdown(false);
    });
}

// ---- inherited authority before every auto-allow ----

/// The gate judges first. A denial is answered at once even when an Always rule
/// matches the call; with the gate deferring but forbidding rules, the rule neither applies
/// nor is offered; only when the gate allows rules does the Always rule answer the call.
#[test]
fn the_gate_runs_before_an_always_rule() {
    in_loop(|ctx| {
        let tmp = tempfile::tempdir().expect("tmp");
        let rules = tmp.path().join(crate::always_allow::FILE_NAME);
        let rule = crate::always_allow::Rule::new("*", "Bash", "touch b.tmp").expect("rule");
        crate::always_allow::AlwaysRules::remember(&rules, rule).expect("saved");

        let deny = TestGate::new(
            |_, _| GateVerdict::Deny {
                reason: "revoked".into(),
            },
            true,
        );
        let (session, seen) = claude_child(ctx, tmp.path(), Mode::Ask, deny.clone());
        feed(&session, &can_use_tool("r1", "touch b.tmp"));
        assert_eq!(resolution(&seen, "r1"), Some(Decision::Deny));
        assert_eq!(
            deny.log.borrow().first().map(String::as_str),
            Some("judge Bash")
        );
        assert!(
            !deny.log.borrow().iter().any(|c| c == "rule"),
            "no rule is consulted after a denial: {:?}",
            deny.log.borrow()
        );
        assert!(stdin_has(ctx, tmp.path(), "\"r1\""));
        assert!(stdin_log(tmp.path()).contains("deny"));
        session.shutdown(false);

        let dir2 = tempfile::tempdir().expect("tmp");
        std::fs::copy(&rules, dir2.path().join(crate::always_allow::FILE_NAME)).expect("copy");
        let no_rules = TestGate::defer(false);
        let (session, seen) = claude_child(ctx, dir2.path(), Mode::Ask, no_rules.clone());
        feed(&session, &can_use_tool("r2", "touch b.tmp"));
        assert!(!pump_until(ctx, 1, || resolution(&seen, "r2").is_some()));
        let options = offered(&seen, "r2");
        assert!(
            !options.contains(&Decision::AllowForSession)
                && !options.contains(&Decision::AllowAlways),
            "{options:?}"
        );
        assert_eq!(no_rules.log.borrow()[0], "judge Bash");
        session.shutdown(false);

        let dir3 = tempfile::tempdir().expect("tmp");
        std::fs::copy(&rules, dir3.path().join(crate::always_allow::FILE_NAME)).expect("copy");
        let (session, seen) = claude_child(ctx, dir3.path(), Mode::Ask, TestGate::defer(true));
        feed(&session, &can_use_tool("r3", "touch b.tmp"));
        assert!(pump_until(ctx, 10, || resolution(&seen, "r3").is_some()));
        assert_eq!(resolution(&seen, "r3"), Some(Decision::Allow));
        session.shutdown(false);
    });
}

/// An `AskOnly` verdict forces a card with no grant to offer, never auto-allowed, even in
/// Accept edits with a matching session rule.
#[test]
fn an_ask_only_card_offers_no_grant_and_is_never_auto_allowed() {
    in_loop(|ctx| {
        let tmp = tempfile::tempdir().expect("tmp");
        let gate = TestGate::new(
            |_, _| GateVerdict::AskOnly {
                reason: "outside this agent's worktree".into(),
            },
            true,
        );
        let (session, seen) = claude_child(ctx, tmp.path(), Mode::AcceptEdits, gate);
        let rule = crate::always_allow::Rule::new("", "Bash", "touch b.tmp").expect("rule");
        session.inner.session_rules.borrow_mut().add(rule);
        feed(&session, &can_use_tool("r1", "touch b.tmp"));
        assert!(!pump_until(ctx, 1, || resolution(&seen, "r1").is_some()));
        assert_eq!(
            offered(&seen, "r1"),
            vec![Decision::Allow, Decision::Deny, Decision::Cancel]
        );
        // Asked to keep a rule anyway, it allows once and keeps nothing.
        session.respond_approval("r1", Decision::AllowForSession);
        assert_eq!(resolution(&seen, "r1"), Some(Decision::Allow));
        assert_eq!(session.inner.session_rules.borrow().rules.len(), 1);
        session.shutdown(false);
    });
}

/// A background task's output goes to whoever asked and nowhere else; a worker whose process is
/// gone is neither asked nor started for it, and one that goes answers with an error.
#[test]
fn a_workers_task_output_reaches_only_the_one_who_asked() {
    in_loop(|ctx| {
        let tmp = tempfile::tempdir().expect("tmp");
        let body = r#"while read -r l; do
  echo "$l" >> "$D/stdin.log"
  case "$l" in *'"b1"'*)
    id=$(echo "$l" | sed 's/.*"request_id":"\([^"]*\)".*/\1/')
    printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"output":"all ok"}}}\n' "$id";;
  esac
done"#;
        let publish = Rc::new(TestPublish::default());
        let (session, seen) = claude_child_running(
            ctx,
            tmp.path(),
            Mode::Ask,
            TestGate::defer(false),
            body,
            publish.clone(),
        );
        assert!(pump_until(ctx, 10, || session.status().alive));
        let got: Rc<RefCell<Vec<Result<Value, String>>>> = Rc::default();
        let ask = |task: &str| {
            let got = got.clone();
            session.read_task_output(task, Box::new(move |r| got.borrow_mut().push(r)))
        };
        assert!(ask("b1"));
        assert!(pump_until(ctx, 10, || !got.borrow().is_empty()));
        let output = got.borrow_mut().remove(0).expect("an answer").to_string();
        assert!(output.contains("all ok"), "{output}");
        let told = |e: &Envelope| format!("{e:?}").contains("all ok");
        assert!(!seen.borrow().iter().any(told));
        assert!(!publish.published.borrow().iter().any(told));
        assert!(!publish.persisted.borrow().iter().any(told));
        assert!(!session.status().running_turn, "no turn for it");

        // Given up on: an error, and the answer that comes after all reaches nobody.
        assert!(ask("late"));
        let id = format!("ctl-{}", session.inner.ctl_seq.get());
        session.inner.give_up_control(&id);
        assert!(got.borrow_mut().remove(0).is_err());
        let late = Event::ControlResult {
            ok: Some(json!({"output": "all ok, late"})),
            error: None,
        };
        session.inner.emit(Envelope::new(late).request(id));
        assert!(got.borrow().is_empty());
        assert!(!seen.borrow().iter().any(told));
        assert!(!publish.published.borrow().iter().any(told));
        assert!(session.inner.control_replies.borrow().is_empty());

        assert!(ask("never-answered"));
        session.shutdown(false);
        assert!(pump_until(ctx, 10, || !got.borrow().is_empty()));
        assert!(got.borrow_mut().remove(0).is_err());
        assert!(!ask("b1"), "a stopped worker is not asked");
        assert!(!session.status().alive, "nor started");
        assert!(got.borrow().is_empty());
    });
}

/// An `Allow` verdict (a sandboxed worker's command that stays in its sandbox) is answered allow
/// at once, with no card shown and no rule kept; a `Defer` beside it still shows its card.
#[test]
fn an_allow_verdict_is_answered_without_a_card_or_a_rule() {
    in_loop(|ctx| {
        let tmp = tempfile::tempdir().expect("tmp");
        let gate = TestGate::new(
            |_, input| {
                if input["command"] == "ls" {
                    GateVerdict::Allow {
                        reason: "sandboxed".into(),
                    }
                } else {
                    GateVerdict::Defer
                }
            },
            true,
        );
        let (session, seen) = claude_child(ctx, tmp.path(), Mode::Ask, gate);
        feed(&session, &can_use_tool("r1", "ls"));
        assert!(stdin_has(ctx, tmp.path(), "\"behavior\":\"allow\""));
        assert!(stdin_log(tmp.path()).contains("\"r1\""));
        assert!(
            !seen
                .borrow()
                .iter()
                .any(|e| e.request.as_deref() == Some("r1")
                    && matches!(e.event, Event::ApprovalRequested { .. })),
            "no card for a sandboxed command"
        );
        assert!(session.inner.session_rules.borrow().rules.is_empty());
        assert!(session.inner.pending_rules.borrow().get("r1").is_none());
        feed(&session, &can_use_tool("r2", "touch b.tmp"));
        assert!(!pump_until(ctx, 1, || resolution(&seen, "r2").is_some()));
        assert!(offered(&seen, "r2").contains(&Decision::Allow));
        session.shutdown(false);
    });
}

/// A Claude child runs `--permission-mode default`, so the app answers its Accept edits: an edit
/// its rules may cover is allowed at once; one they may not, an edit in Ask and a command in
/// Accept edits still ask.
#[test]
fn a_claude_child_in_accept_edits_is_allowed_its_contained_edits_only() {
    fn edit(id: &str, path: &str) -> String {
        serde_json::json!({"type": "control_request", "request_id": id, "request": {
            "subtype": "can_use_tool", "tool_name": "Edit", "tool_use_id": format!("tu-{id}"),
            "input": {"file_path": path, "old_string": "a", "new_string": "b"}}})
        .to_string()
    }
    in_loop(|ctx| {
        let tmp = tempfile::tempdir().expect("tmp");
        let file = tmp.path().join("a.rs").to_string_lossy().into_owned();
        let (session, seen) =
            claude_child(ctx, tmp.path(), Mode::AcceptEdits, TestGate::defer(true));
        feed(&session, &edit("inside", &file));
        assert!(pump_until(ctx, 10, || resolution(&seen, "inside").is_some()));
        assert_eq!(resolution(&seen, "inside"), Some(Decision::Allow));
        feed(&session, &can_use_tool("cmd", "touch b.tmp"));
        assert!(!pump_until(ctx, 1, || resolution(&seen, "cmd").is_some()));
        session.shutdown(false);

        let tmp = tempfile::tempdir().expect("tmp");
        let (session, seen) =
            claude_child(ctx, tmp.path(), Mode::AcceptEdits, TestGate::defer(false));
        feed(&session, &edit("outside", &file));
        assert!(!pump_until(ctx, 1, || resolution(&seen, "outside").is_some()));
        session.shutdown(false);

        let tmp = tempfile::tempdir().expect("tmp");
        let (session, seen) = claude_child(ctx, tmp.path(), Mode::Ask, TestGate::defer(true));
        feed(&session, &edit("ask", &file));
        assert!(!pump_until(ctx, 1, || resolution(&seen, "ask").is_some()));
        session.shutdown(false);
    });
}

/// A rule the card offered is checked again when the answer comes; if the gate
/// no longer allows it, the call is allowed once and nothing is kept, with a notice.
#[test]
fn a_rule_is_rechecked_when_it_would_be_kept() {
    in_loop(|ctx| {
        let tmp = tempfile::tempdir().expect("tmp");
        let gate = TestGate::defer(true);
        let (session, seen) = claude_child(ctx, tmp.path(), Mode::Ask, gate.clone());
        feed(&session, &can_use_tool("r1", "touch b.tmp"));
        assert!(offered(&seen, "r1").contains(&Decision::AllowForSession));
        gate.rules.set(false); // the parent was restricted meanwhile
        session.respond_approval("r1", Decision::AllowForSession);
        assert_eq!(resolution(&seen, "r1"), Some(Decision::Allow));
        assert!(session.inner.session_rules.borrow().rules.is_empty());
        assert!(has(&seen, |e| matches!(e,
            Event::Notice { text } if text.contains("no rule was kept"))));
        session.shutdown(false);
    });
}

/// A plain Allow is also a grant: authority revoked while the card waits must win.
#[test]
fn a_stale_plain_allow_is_denied_for_claude_and_codex() {
    in_loop(|ctx| {
        let revoked = Rc::new(Cell::new(false));
        let live = revoked.clone();
        let gate = TestGate::new(
            move |_, _| {
                if live.get() {
                    GateVerdict::Deny {
                        reason: "revoked while waiting".into(),
                    }
                } else {
                    GateVerdict::Defer
                }
            },
            false,
        );
        let tmp = tempfile::tempdir().expect("tmp");
        let (session, seen) = claude_child(ctx, tmp.path(), Mode::Ask, gate.clone());
        feed(&session, &can_use_tool("stale", "touch a.tmp"));
        revoked.set(true);
        session.respond_approval("stale", Decision::Allow);
        assert_eq!(resolution(&seen, "stale"), Some(Decision::Deny));
        assert!(stdin_has(ctx, tmp.path(), "deny"));
        session.shutdown(false);

        revoked.set(false);
        let child = codex_child(Mode::Ask, gate, |_| {});
        child.session.send_prompt("plain-command");
        assert!(pump_until(ctx, 10, || !child
            .session
            .inner
            .open_approvals
            .borrow()
            .is_empty()));
        let request = child.session.inner.open_approvals.borrow()[0].clone();
        revoked.set(true);
        child.session.respond_approval(&request, Decision::Allow);
        assert_eq!(resolution(&child.seen, &request), Some(Decision::Deny));
        assert!(pump_until(ctx, 10, || !child.session.status().running_turn));
        child.session.shutdown(false);
    });
}

/// PR44 roots may fall back hookless, but a supervised agy child must never do so: Plan
/// without a hook can still edit files. The fresh per-start proof is mandatory in every mode.
#[test]
fn agy_final_launch_guard_holds_writes_and_records_only_actual_generation_facts() {
    for outcome in [0, 1, 2] {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let home = tmp.path().join("private-home");
            std::fs::create_dir(&home).expect("home");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, &tmp.path().to_string_lossy());
            let (sink, _) = make_sink();
            let hooks = Rc::new(TestHooks::default());
            hooks.hold_spawn.set(true);
            let session = ChatSession::with_options(
                Box::new(AgyAdapter::new("agy")),
                scripted(tmp.path(), "cat > \"$D/stdin.log\""),
                SessionStore::from(store),
                thread,
                sink,
                Err(None),
                LaunchEnv {
                    env: vec![
                        ("HOME".into(), home.to_string_lossy().into_owned()),
                        (
                            "UNRELATED_SECRET".into(),
                            "synthetic-not-in-launch-facts".into(),
                        ),
                    ],
                    unset: vec!["HOME".into()],
                },
                SessionOptions {
                    generation_base: ProcessGeneration(7),
                    hooks: Some(hooks.clone()),
                    child: None,
                },
            );
            assert!(pump_until(ctx, 10, || !hooks
                .launch_checks
                .borrow()
                .is_empty()));
            let facts = hooks.launch_checks.borrow()[0].clone();
            assert_eq!(facts.generation, ProcessGeneration(8));
            assert_eq!(
                facts.physical_cwd,
                tmp.path().canonicalize().expect("physical")
            );
            assert_eq!(facts.effective_home.as_ref(), Some(&home));
            assert!(!facts.hook_proven);
            assert!(!facts.argv.is_empty());
            assert!(session.delegation_launch_facts().is_none());
            session.send_prompt("held during final launch check");
            assert!(!tmp.path().join("args.log").exists());
            if outcome == 1 {
                session.shutdown(false);
            } else if outcome == 2 {
                session.rebind_stop();
                session.rebind_start();
                assert!(pump_until(ctx, 10, || hooks.launch_checks.borrow().len() == 2));
                session.send_prompt("replacement prompt");
            }
            hooks.hold_spawn.set(false);
            assert!(pump_until(ctx, 10, || hooks.completed_launch_checks.get() > 0));
            if outcome == 1 {
                assert!(!tmp.path().join("args.log").exists());
                assert!(session.delegation_launch_facts().is_none());
                assert_eq!(session.process_generation(), ProcessGeneration(7));
            } else {
                let expected = if outcome == 2 {
                    "replacement prompt"
                } else {
                    "held during final launch check"
                };
                assert!(stdin_has(ctx, tmp.path(), expected));
                if outcome == 2 {
                    // The rebound start's held writes never reach the replacement; the user's
                    // message behind them does, once, encoded afresh, ahead of the newer one.
                    let stdin =
                        std::fs::read_to_string(tmp.path().join("stdin.log")).expect("input");
                    let held = "held during final launch check";
                    assert_eq!(stdin.matches(held).count(), 1, "{stdin:?}");
                    assert!(
                        stdin.find(held) < stdin.find("replacement prompt"),
                        "{stdin:?}"
                    );
                }
                let actual = session.delegation_launch_facts().expect("successful facts");
                assert_eq!(actual.generation, ProcessGeneration(8));
                assert_eq!(actual.effective_home, Some(home));
                assert_eq!(actual.physical_cwd, facts.physical_cwd);
                assert_eq!(
                    hooks.asked.borrow().len(),
                    if outcome == 2 { 2 } else { 1 },
                    "getter must not consume another binding"
                );
                session.shutdown(false);
            }
        });
    }
}

#[test]
fn agy_final_launch_refusal_exposes_no_process_or_successful_facts() {
    in_loop(|ctx| {
        let tmp = tempfile::tempdir().expect("tmp");
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &tmp.path().to_string_lossy());
        let (sink, _) = make_sink();
        let hooks = Rc::new(TestHooks::default());
        hooks.refuse_spawn.set(true);
        let session = ChatSession::with_options(
            Box::new(AgyAdapter::new("agy")),
            scripted(tmp.path(), "cat > \"$D/stdin.log\""),
            SessionStore::from(store),
            thread,
            sink,
            Err(None),
            LaunchEnv::default(),
            SessionOptions {
                generation_base: ProcessGeneration(0),
                hooks: Some(hooks),
                child: None,
            },
        );
        session.send_prompt("must not escape");
        assert!(pump_until(ctx, 10, || !session.status().alive));
        assert!(!tmp.path().join("args.log").exists());
        assert!(session.delegation_launch_facts().is_none());
        assert_eq!(session.process_generation(), ProcessGeneration(0));
    });
}

/// A message sent into a start whose launch is then refused is kept, said so, and goes first
/// when the agent next starts: never dropped with the refused start's writes.
#[test]
fn a_refused_launch_keeps_its_message_and_sends_it_first_next_time() {
    in_loop(|ctx| {
        let tmp = tempfile::tempdir().expect("tmp");
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &tmp.path().to_string_lossy());
        let (sink, seen) = make_sink();
        let hooks = Rc::new(TestHooks::default());
        hooks.refuse_spawn.set(true);
        let session = ChatSession::with_options(
            Box::new(AgyAdapter::new("agy")),
            scripted(tmp.path(), "cat > \"$D/stdin.log\""),
            SessionStore::from(store),
            thread,
            sink,
            Err(None),
            LaunchEnv::default(),
            SessionOptions {
                generation_base: ProcessGeneration(0),
                hooks: Some(hooks.clone()),
                child: None,
            },
        );
        session.send_prompt("the kept message");
        assert!(pump_until(ctx, 10, || !session.status().alive));
        assert!(!tmp.path().join("args.log").exists(), "nothing spawned");
        let kept_notice = || {
            has(
                &seen,
                |e| matches!(e, Event::Notice { text } if text.contains("did not reach the agent")),
            )
        };
        assert!(kept_notice(), "the user is told the message was kept");

        // The cause is fixed: the next message starts the agent, the kept one goes first, and
        // the new one waits behind it (this agent never ends its turn).
        hooks.refuse_spawn.set(false);
        session.send_prompt("the next message");
        let stdin = tmp.path().join("stdin.log");
        let written = || std::fs::read_to_string(&stdin).unwrap_or_default();
        assert!(
            pump_until(ctx, 10, || written().contains("the kept message")),
            "the kept message reached the agent: {:?}",
            written()
        );
        assert!(
            !written().contains("the next message"),
            "the new message waits behind the kept one: {:?}",
            written()
        );
    });
}

/// An agy session with delegation hooks, for the tests below; `program` replaces the shell
/// that runs the scripted agent (a missing one fails every spawn, the first included).
fn held_agy(
    tmp: &std::path::Path,
    hooks: &Rc<TestHooks>,
    program: Option<&str>,
) -> (Rc<ChatSession>, Seen) {
    let store = Rc::new(Store::open_in_memory().expect("store"));
    let thread = fresh(&store, &tmp.to_string_lossy());
    let (sink, seen) = make_sink();
    let mut open = scripted(tmp, "cat > \"$D/stdin.log\"");
    if let Some(program) = program {
        open.program = program.into();
    }
    let session = ChatSession::with_options(
        Box::new(AgyAdapter::new("agy")),
        open,
        SessionStore::from(store),
        thread,
        sink,
        Err(None),
        LaunchEnv::default(),
        SessionOptions {
            generation_base: ProcessGeneration(0),
            hooks: Some(hooks.clone()),
            child: None,
        },
    );
    (session, seen)
}

/// A start torn down while its check runs (the supervisor failing the worker shuts the session
/// down; a switch stops it) queues its message again; the user's own stop drops it.
#[test]
fn a_torn_down_start_keeps_its_message_and_a_user_stop_drops_it() {
    in_loop(|ctx| {
        let tmp = tempfile::tempdir().expect("tmp");
        let hooks = Rc::new(TestHooks::default());
        hooks.hold_spawn.set(true);
        let (session, _seen) = held_agy(tmp.path(), &hooks, None);
        session.send_prompt("kept through the teardown");
        assert!(pump_until(ctx, 10, || !hooks
            .launch_checks
            .borrow()
            .is_empty()));
        session.inner.stop_current();
        assert!(pump_until(ctx, 10, || !session.status().alive));
        hooks.hold_spawn.set(false);
        session.send_prompt("sent after it");
        let stdin = tmp.path().join("stdin.log");
        let written = || std::fs::read_to_string(&stdin).unwrap_or_default();
        assert!(
            pump_until(ctx, 10, || written().contains("kept through the teardown")),
            "{:?}",
            written()
        );
        assert!(!written().contains("sent after it"), "{:?}", written());

        // The user's stop of a start still waiting drops what it held.
        let tmp = tempfile::tempdir().expect("tmp");
        let hooks = Rc::new(TestHooks::default());
        hooks.hold_spawn.set(true);
        let (session, _seen) = held_agy(tmp.path(), &hooks, None);
        session.send_prompt("stopped by the user");
        assert!(pump_until(ctx, 10, || !hooks
            .launch_checks
            .borrow()
            .is_empty()));
        session.interrupt();
        assert!(pump_until(ctx, 10, || !session.status().alive));
        hooks.hold_spawn.set(false);
        session.send_prompt("after the stop");
        let stdin = tmp.path().join("stdin.log");
        let written = || std::fs::read_to_string(&stdin).unwrap_or_default();
        assert!(pump_until(ctx, 10, || written().contains("after the stop")));
        assert!(
            !written().contains("stopped by the user"),
            "{:?}",
            written()
        );
    });
}

/// A start that fails to spawn opens no turn: its message is queued, and a newer one waits
/// behind it rather than starting the next process ahead of it.
#[test]
fn a_failed_spawn_keeps_its_message_ahead_of_newer_ones() {
    in_loop(|ctx| {
        let tmp = tempfile::tempdir().expect("tmp");
        let hooks = Rc::new(TestHooks::default());
        let (session, seen) = held_agy(
            tmp.path(),
            &hooks,
            Some("/nonexistent/agent-terminal-test-agy"),
        );
        session.send_prompt("first, through a failed spawn");
        assert!(pump_until(ctx, 10, || {
            has(
                &seen,
                |e| matches!(e, Event::Notice { text } if text.contains("did not reach the agent")),
            )
        }));
        assert!(!session.status().alive);
        assert!(!session.inner.state.borrow().running_turn, "no turn opened");
        session.inner.open.borrow_mut().program = "/bin/sh".into();
        session.send_prompt("second");
        let stdin = tmp.path().join("stdin.log");
        let written = || std::fs::read_to_string(&stdin).unwrap_or_default();
        assert!(
            pump_until(ctx, 10, || written()
                .contains("first, through a failed spawn")),
            "{:?}",
            written()
        );
        assert!(!written().contains("second"), "{:?}", written());
    });
}

#[test]
fn shutdown_cancels_a_pending_proof_even_if_the_process_is_already_dead() {
    in_loop(|ctx| {
        let tmp = tempfile::tempdir().expect("tmp");
        let (session, _) = claude_child(ctx, tmp.path(), Mode::Ask, TestGate::defer(false));
        session.shutdown(false);
        let generation = session.inner.generation.get();
        *session.inner.starting.borrow_mut() = Some(PendingStart {
            generation,
            writes: vec!["must not reach a replacement process".to_owned()],
            prompts: Vec::new(),
            news: Vec::new(),
            has_scheduled: false,
        });
        let process_generation = session.process_generation();
        session.shutdown(false);
        assert!(session.inner.starting.borrow().is_none());
        assert!(session.inner.pre_init_prompts.borrow().is_empty());
        session.inner.finish_proven_start(generation, Ok(()));
        assert_eq!(session.process_generation(), process_generation);
        assert!(session.inner.proc.borrow().is_none());
        assert!(!session.status().alive);
    });
}

#[test]
fn root_prompt_gate_holds_direct_and_automatic_queued_input_without_losing_it() {
    for late in [false, true] {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, &tmp.path().to_string_lossy());
            let (sink, _) = make_sink();
            let hooks = Rc::new(TestHooks::default());
            hooks.hold_prompt.set(!late);
            hooks.hold_after_check.set(late.then_some(1));
            let session = ChatSession::with_options(
                Box::new(agent_core::claude::ClaudeAdapter::new()),
                scripted(tmp.path(), "cat > \"$D/stdin.log\""),
                SessionStore::from(store),
                thread,
                sink,
                Err(None),
                LaunchEnv::default(),
                SessionOptions {
                    generation_base: ProcessGeneration(0),
                    hooks: Some(hooks.clone()),
                    child: None,
                },
            );
            session.send_prompt("held direct prompt");
            session.queue_prompt("held queued prompt");
            session.inner.dispatch_queued_prompt();
            assert_eq!(session.inner.queued_prompts.borrow().len(), 2);
            assert_eq!(session.inner.queued_prompts.borrow()[0].stored, late);
            assert!(!session.inner.prompt_in_flight.get());
            assert!(hooks.prompt_checks.get() >= 2);
            hooks.hold_prompt.set(false);
            hooks.hold_after_check.set(None);
            session.inner.dispatch_queued_prompt();
            assert!(stdin_has(ctx, tmp.path(), "held direct prompt"));
            assert_eq!(session.inner.queued_prompts.borrow().len(), 1);
            assert_eq!(
                session.inner.queued_prompts.borrow()[0].text,
                "held queued prompt"
            );
            session.shutdown(false);
        });
    }
}

#[test]
fn an_agy_child_whose_hook_does_not_prove_runs_forced() {
    for mode in [Mode::Plan, Mode::Ask, Mode::AcceptEdits] {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, &tmp.path().to_string_lossy());
            let (sink, seen) = make_sink();
            set_test_hook_check(std::sync::Arc::new(|_| {
                Err("workspace hook appeared".into())
            }));
            let handle = ApprovalHandle::bind(
                &tmp.path().join("rt"),
                "child",
                tmp.path(),
                mode,
                Duration::from_secs(5),
            )
            .expect("socket");
            let mut open = fake_agy(tmp.path());
            open.mode = mode;
            let session = ChatSession::with_options(
                Box::new(AgyAdapter::new("agy")),
                open,
                SessionStore::from(store),
                thread,
                sink,
                Ok(handle),
                LaunchEnv::default(),
                SessionOptions {
                    generation_base: ProcessGeneration(0),
                    hooks: Some(Rc::new(TestHooks::default())),
                    child: Some(ChildPolicy {
                        gate: TestGate::defer(false),
                        publish: Rc::new(TestPublish::default()),
                        mode,
                        sandboxed: None,
                    }),
                },
            );
            // It starts, forced into dangerous permissive mode and said so, rather than not at
            // all: its limits are not enforced while it runs this way.
            let args = tmp.path().join("args.log");
            assert!(
                pump_until(ctx, 10, || args.exists()),
                "the child never started"
            );
            assert!(std::fs::read_to_string(&args)
                .unwrap_or_default()
                .contains("--dangerously-skip-permissions"));
            assert!(has(&seen, |event| matches!(
                event,
                Event::PermissionsForced { reason: Some(_) }
            )));
            session.shutdown(false);
        });
    }
}

/// Claude: a Plan child's edit, command and unknown tool are denied before any
/// card or rule; a read passes to the existing policy.
#[test]
fn plan_denies_edit_exec_and_unknown_for_claude() {
    in_loop(|ctx| {
        let tmp = tempfile::tempdir().expect("tmp");
        let (session, seen) = claude_child(ctx, tmp.path(), Mode::Plan, plan_gate());
        let file = tmp.path().join("a.txt").to_string_lossy().into_owned();
        feed(
            &session,
            &claude_tool("edit", "Edit", json!({"file_path": file})),
        );
        feed(
            &session,
            &claude_tool("exec", "Bash", json!({"command": "true"})),
        );
        feed(&session, &claude_tool("unknown", "Frobnicate", json!({})));
        feed(
            &session,
            &claude_tool("read", "Read", json!({"file_path": file})),
        );
        for id in ["edit", "exec", "unknown"] {
            assert_eq!(resolution(&seen, id), Some(Decision::Deny), "{id}");
            assert!(stdin_has(ctx, tmp.path(), &format!("\"{id}\"")), "{id}");
        }
        assert_eq!(
            resolution(&seen, "read"),
            None,
            "a read is the policy's to ask"
        );
        session.shutdown(false);
    });
}

/// Codex: a Plan child's patch, command, permission request and unresolved MCP
/// call (unknown) are all declined at once, before any card can be answered.
#[test]
fn plan_denies_edit_exec_and_unknown_for_codex() {
    let unknown = format!(
        "form:{}",
        json!({"mode": "form", "message": "Allow the synthetic MCP server to run tool \"x\"?",
               "requestedSchema": {"type": "object", "properties": {}},
               "_meta": {"codex_approval_kind": "mcp_tool_call"}})
    );
    let permissions = format!(
        "permissions:{}",
        json!({"fileSystem": {"write": ["synthetic"]}})
    );
    for scenario in [
        "file-change",
        "plain-command",
        permissions.as_str(),
        unknown.as_str(),
    ] {
        in_loop(|ctx| {
            let gate = plan_gate();
            let child = codex_child(Mode::Plan, gate.clone(), |_| {});
            child.session.send_prompt(scenario);
            assert!(
                pump_until(ctx, 10, || has(&child.seen, |e| matches!(
                    e,
                    Event::ApprovalResolved {
                        decision: Decision::Deny
                    }
                ))),
                "{scenario}: {:?}",
                child.seen.borrow()
            );
            assert!(
                gate.log.borrow().iter().any(|c| c.starts_with("judge ")),
                "{scenario}"
            );
            // The scripted server saw the decline and finished the turn.
            assert!(
                pump_until(ctx, 10, || !child.session.status().running_turn),
                "{scenario}: {:?}",
                child.frames()
            );
            child.session.shutdown(false);
        });
    }
}

// ---- modes ----

#[test]
fn a_child_never_leaves_its_task_mode_nor_enters_bypass() {
    in_loop(|ctx| {
        let tmp = tempfile::tempdir().expect("tmp");
        let (session, seen) = claude_child(ctx, tmp.path(), Mode::Ask, TestGate::defer(false));
        session.set_mode(Mode::AcceptEdits);
        session.set_mode(Mode::Bypass);
        assert_eq!(session.effective_mode(), Mode::Ask);
        assert!(has(&seen, |e| matches!(e,
            Event::Notice { text } if text.contains("cannot leave its task's mode"))));
        session.set_mode(Mode::Plan);
        assert!(stdin_has(ctx, tmp.path(), "set_permission_mode"));
        let request: Value = stdin_log(tmp.path())
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|frame| frame["request"]["subtype"] == "set_permission_mode")
            .expect("mode request");
        feed(
            &session,
            &json!({"type":"control_response", "response": {
                "subtype":"success", "request_id":request["request_id"], "response":{}
            }})
            .to_string(),
        );
        assert!(pump_until(ctx, 5, || session.effective_mode() == Mode::Plan));
        session.shutdown(false);
    });
}

#[test]
fn a_codex_ask_child_requests_workspace_write_and_reads_it_back() {
    in_loop(|ctx| {
        let child = codex_child(Mode::Ask, TestGate::defer(false), |_| {});
        assert!(pump_until(ctx, 10, || !child
            .sent("thread/start")
            .is_empty()));
        let start = &child.sent("thread/start")[0];
        assert_eq!(start["params"]["approvalPolicy"], "untrusted");
        assert_eq!(start["params"]["sandbox"], "workspace-write");
        // The fake server answers on its own time: wait for the reply rather than race it.
        let reply = || {
            child
                .frames()
                .into_iter()
                .find(|f| f["dir"] == "out" && f["frame"]["id"] == start["id"])
        };
        assert!(
            pump_until(ctx, 10, || reply().is_some()),
            "no thread/start result"
        );
        let result = reply().expect("thread/start result");
        assert_eq!(
            result["frame"]["result"]["sandbox"]["type"],
            "workspaceWrite"
        );
        child.session.send_prompt("success");
        assert!(pump_until(ctx, 10, || !child.sent("turn/start").is_empty()));
        let turn = &child.sent("turn/start")[0];
        assert_eq!(turn["params"]["sandboxPolicy"]["type"], "workspaceWrite");
        assert_eq!(turn["params"]["approvalPolicy"], "untrusted");
        child.session.shutdown(false);
    });
}

// ---- root isolation ----

/// A child's turn, model change and usage reach its own sink and publisher only; the
/// root session's state, sink and store are untouched.
#[test]
fn a_child_turn_model_change_and_usage_never_touch_the_root() {
    in_loop(|ctx| {
        let root_dir = tempfile::tempdir().expect("root");
        let root_store = Rc::new(Store::open_in_memory().expect("store"));
        let root_thread = fresh(&root_store, &root_dir.path().to_string_lossy());
        let (root_sink, root_seen) = make_sink();
        let root = ChatSession::with_env(
            Box::new(CodexAdapter::new()),
            scripted_codex(root_dir.path(), Mode::Ask, None),
            root_store.clone(),
            root_thread.clone(),
            root_sink,
            Err(None),
            minimal_env(root_dir.path()),
        );
        assert!(pump_until(ctx, 10, || has(&root_seen, |e| matches!(
            e,
            Event::SessionStarted { .. }
        ))));
        let root_before = root.status();
        let root_events = root_seen.borrow().len();
        let root_stored = root_store
            .events(&root_thread, None, 10_000)
            .expect("events")
            .len();

        let child = codex_child(Mode::Ask, TestGate::defer(false), |dir| {
            std::fs::write(dir.join("startup-model"), "child-model").expect("model");
        });
        assert_eq!(
            child.session.deliver_delegated(task("go\nsuccess")),
            DelegatedOutcome::TurnStarted
        );
        assert!(pump_until(ctx, 10, || child
            .hooks
            .turns
            .borrow()
            .iter()
            .any(|t| t.contains("ended"))));
        assert_eq!(
            child.session.status().model.as_deref(),
            Some("synthetic-model")
        );
        assert!(child
            .publish
            .published
            .borrow()
            .iter()
            .any(|e| matches!(e.event, Event::TurnCompleted { .. })));

        let root_after = root.status();
        assert_eq!(root_after.model, root_before.model);
        assert_eq!(root_after.mode, root_before.mode);
        assert_eq!(root_after.running_turn, root_before.running_turn);
        assert_eq!(
            root_seen.borrow().len(),
            root_events,
            "no child event in the root's sink"
        );
        assert_eq!(
            root_store
                .events(&root_thread, None, 10_000)
                .expect("events")
                .len(),
            root_stored
        );
        assert!(!root_seen.borrow().iter().any(|e| matches!(
            e.event,
            Event::TurnCompleted { .. } | Event::UsageUpdated { .. } | Event::ModelChanged { .. }
        )));
        child.session.shutdown(false);
        root.shutdown(false);
    });
}

// ---- generations, exit watches and rebinds ----

/// One watch per generation, kept until that generation is seen to exit; `process_stopping`
/// (the synthetic stop) runs once per generation, before the exit, and frees nothing; a rebind
/// starts nothing until `rebind_start`, and the next generation asks for its own binding.
#[test]
fn every_generation_keeps_its_exit_watch_until_it_has_exited() {
    in_loop(|ctx| {
        let child = codex_child(Mode::Ask, TestGate::defer(false), |_| {});
        let hooks = child.hooks.clone();
        assert_eq!(child.session.process_generation(), ProcessGeneration(1));
        assert_eq!(*hooks.asked.borrow(), vec![(Driver::Codex, 1)]);
        assert_eq!(hooks.started.borrow().len(), 1);
        assert!(hooks.started.borrow()[0].1.is_some(), "the pid is reported");
        assert_eq!(child.session.exit_watches().len(), 1);
        assert!(pump_until(ctx, 10, || !hooks.lines.borrow().is_empty()));
        assert!(pump_until(ctx, 10, || hooks.observed.get() > 0));

        let watch = child
            .session
            .rebind_stop()
            .expect("the running generation's watch");
        let stopping = hooks.stopping.borrow().clone();
        assert_eq!(stopping.len(), 1);
        assert_eq!(stopping[0].0, 1);
        assert_ne!(
            stopping[0].1,
            Some(StopPhase::Exited),
            "the synthetic stop comes before the exit"
        );
        assert_eq!(*child.publish.cancelled.borrow(), vec![1]);
        assert_eq!(
            child.session.exit_watches().len(),
            1,
            "kept until it has exited"
        );

        // While rebinding nothing starts: a prompt waits, a delegated input is refused.
        child.session.send_prompt("success");
        assert!(!child.session.status().alive);
        assert_eq!(child.session.inner.queued_prompts.borrow().len(), 1);
        assert_eq!(
            child.session.deliver_delegated(task("x")),
            DelegatedOutcome::Refused(agent_core::delegation::ErrorCode::RuntimeUnavailable)
        );
        assert_eq!(child.session.inner.queued_prompts.borrow().len(), 1);
        // A second stop of the same generation reports nothing again.
        child.session.inner.stop_current();
        assert_eq!(hooks.stopping.borrow().len(), 1);

        assert!(pump_until(ctx, 10, || watch.phase() == StopPhase::Exited));
        assert!(child.session.exit_watches().is_empty());

        child.session.rebind_start();
        assert_eq!(child.session.process_generation(), ProcessGeneration(2));
        assert_eq!(hooks.asked.borrow().last(), Some(&(Driver::Codex, 2)));
        assert_eq!(hooks.started.borrow().len(), 2);
        assert_eq!(child.session.exit_watches().len(), 1);
        // The queued prompt went out on the new generation.
        assert!(pump_until(ctx, 10, || !child.sent("turn/start").is_empty()));
        assert!(pump_until(ctx, 10, || !child.session.status().running_turn));
        assert!(child.session.inner.queued_prompts.borrow().is_empty());

        // Two generations alive at once are both returned (a rebind leftover).
        let old = child.session.exit_watch().expect("generation 2");
        child.session.inner.stop_current();
        child.session.inner.rebinding.set(false);
        child.session.inner.ensure_alive();
        let watches = child.session.exit_watches();
        if old.phase() != StopPhase::Exited {
            assert_eq!(watches.len(), 2);
        }
        child.session.shutdown(false);
        assert!(pump_until(ctx, 10, || child
            .session
            .exit_watches()
            .is_empty()));
    });
}

/// A binding taken for a start that never spawned is released (its token and overlay file
/// would otherwise outlive it), and only then: a start that spawns keeps its binding until
/// the process's own exit ends it.
#[test]
fn a_refused_launch_releases_its_binding_and_a_spawned_one_keeps_it() {
    in_loop(|ctx| {
        let tmp = tempfile::tempdir().expect("tmp");
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &tmp.path().to_string_lossy());
        let (sink, _seen) = make_sink();
        let hooks = Rc::new(TestHooks::default());
        let stage = || {
            *hooks.staged.borrow_mut() = Some((
                1,
                LaunchBinding {
                    open: None,
                    env: vec![("AGENT_TERMINAL_DELEGATION_ENDPOINT".into(), "/run/x".into())],
                    argv_tail: Vec::new(),
                },
            ));
        };
        stage();
        hooks.refuse_spawn.set(true);
        let session = ChatSession::with_options(
            Box::new(AgyAdapter::new("agy")),
            scripted(tmp.path(), "cat > \"$D/stdin.log\""),
            SessionStore::from(store),
            thread,
            sink,
            Err(None),
            LaunchEnv::default(),
            SessionOptions {
                generation_base: ProcessGeneration(0),
                hooks: Some(hooks.clone()),
                child: None,
            },
        );
        session.send_prompt("refused");
        assert!(pump_until(ctx, 10, || !session.status().alive));
        assert_eq!(
            *hooks.abandoned.borrow(),
            vec![1],
            "the refused start's binding"
        );

        stage();
        hooks.refuse_spawn.set(false);
        session.send_prompt("spawned");
        assert!(pump_until(ctx, 10, || !hooks.started.borrow().is_empty()));
        assert_eq!(
            *hooks.abandoned.borrow(),
            vec![1],
            "a spawned start's binding is not released by the session"
        );
    });
}

/// `launch_spec`: the binding staged for the next generation is taken once: its argv tail
/// follows the adapter's argv, its environment follows the profile's, and every inherited
/// delegation variable is removed first. A start nothing was staged for gets no binding.
#[test]
fn the_staged_binding_is_used_once_and_inherited_credentials_are_stripped() {
    in_loop(|ctx| {
        let tmp = tempfile::tempdir().expect("tmp");
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &tmp.path().to_string_lossy());
        let (sink, _seen) = make_sink();
        let hooks = Rc::new(TestHooks::default());
        *hooks.staged.borrow_mut() = Some((
            8,
            LaunchBinding {
                open: None,
                env: vec![("AGENT_TERMINAL_DELEGATION_ENDPOINT".into(), "/run/x".into())],
                argv_tail: vec!["--mcp-config".into(), "/run/overlay.json".into()],
            },
        ));
        let open = scripted(tmp.path(), "cat > \"$D/stdin.log\"");
        let session = ChatSession::with_options(
            Box::new(agent_core::claude::ClaudeAdapter::new()),
            open,
            SessionStore::from(store),
            thread,
            sink,
            Err(None),
            LaunchEnv::default(),
            SessionOptions {
                generation_base: ProcessGeneration(7),
                hooks: Some(hooks.clone()),
                child: None,
            },
        );
        assert!(pump_until(ctx, 10, || {
            std::fs::read_to_string(tmp.path().join("args.log")).is_ok_and(|a| !a.is_empty())
        }));
        let args = std::fs::read_to_string(tmp.path().join("args.log")).expect("args");
        assert_eq!(session.process_generation(), ProcessGeneration(8));
        assert!(args.contains("--replay-user-messages"));
        assert!(
            args.trim_end().ends_with("--mcp-config /run/overlay.json"),
            "{args}"
        );
        // A reopened principal starts above its persisted floor; generation 9 has no binding.
        let spec = session.launch_spec();
        assert!(!spec.argv.iter().any(|a| a == "--mcp-config"));
        assert!(!spec
            .env
            .iter()
            .any(|(k, _)| k.starts_with("AGENT_TERMINAL_DELEGATION_")));
        for name in agent_core::delegation::env::STRIP_ON_SPAWN {
            assert!(spec.unset.iter().any(|u| u == name), "{name}");
        }
        assert_eq!(session.inner.open.borrow().delegation, None);
        assert_eq!(
            *hooks.asked.borrow(),
            vec![(Driver::Claude, 8), (Driver::Claude, 9)]
        );
        session.shutdown(false);
    });
}

#[test]
fn only_a_bound_dynamic_bridge_is_auto_allowed_and_the_child_gate_still_wins() {
    for (bound, source, deny) in [
        (false, "dynamic", false),
        (true, "user", false),
        (true, "dynamic", false),
        (true, "dynamic", true),
    ] {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let gate = TestGate::new(
                move |_, _| {
                    if deny {
                        GateVerdict::Deny {
                            reason: "bootstrap".into(),
                        }
                    } else {
                        GateVerdict::Defer
                    }
                },
                false,
            );
            let (session, seen) = claude_child(ctx, tmp.path(), Mode::Ask, gate);
            session.inner.bound_generation.set(bound);
            let mut request: Value = serde_json::from_str(&claude_tool(
                "bridge",
                "mcp__agent_terminal__cross_agent_list",
                json!({}),
            ))
            .expect("request");
            request["request"]["mcp_server"] = json!({"name":"agent_terminal","source":source});
            feed(&session, &request.to_string());
            if deny {
                assert_eq!(resolution(&seen, "bridge"), Some(Decision::Deny));
            } else if bound && source == "dynamic" {
                assert!(pump_until(ctx, 10, || resolution(&seen, "bridge").is_some()));
                assert_eq!(resolution(&seen, "bridge"), Some(Decision::Allow));
            } else {
                assert_eq!(resolution(&seen, "bridge"), None);
            }
            session.shutdown(false);
        });
    }
}

/// Revocation ends every open approval: Claude's are answered Deny with the reason.
#[test]
fn expiring_approvals_denies_every_open_claude_request() {
    in_loop(|ctx| {
        let tmp = tempfile::tempdir().expect("tmp");
        let (session, seen) = claude_child(ctx, tmp.path(), Mode::Ask, TestGate::defer(false));
        feed(&session, &can_use_tool("r1", "touch a"));
        feed(&session, &can_use_tool("r2", "touch b"));
        assert_eq!(resolution(&seen, "r1"), None);
        session.expire_approvals("the root stopped");
        assert_eq!(resolution(&seen, "r1"), Some(Decision::Deny));
        assert_eq!(resolution(&seen, "r2"), Some(Decision::Deny));
        assert!(stdin_has(ctx, tmp.path(), "the root stopped"));
        session.shutdown(false);
    });
}

/// Hooks see every raw line, including a tool-server status frame mid-turn, and the turn
/// boundaries with the native turn id.
#[test]
fn hooks_see_raw_lines_and_turn_boundaries_with_the_native_turn() {
    in_loop(|ctx| {
        let child = codex_child(Mode::Ask, TestGate::defer(false), |_| {});
        assert_eq!(
            child.session.deliver_delegated(task("go\nmcp:codex_apps")),
            DelegatedOutcome::TurnStarted
        );
        assert!(pump_until(ctx, 10, || child
            .hooks
            .lines
            .borrow()
            .iter()
            .any(
                |l| l.contains("mcpServer/startupStatus/updated") && l.contains("codex_apps")
            )));
        assert!(child
            .hooks
            .turns
            .borrow()
            .iter()
            .any(|t| t.starts_with("1 started connection-1-turn-")));
        child.session.interrupt_run();
        assert!(pump_until(ctx, 10, || child
            .hooks
            .turns
            .borrow()
            .iter()
            .any(|t| t.starts_with("1 ended"))));
        child.session.shutdown(false);
    });
}

/// A delegation root is suspended only with its hooks' consent (a planned rotation, nothing
/// revoked), and the start that follows is known as that resume, then forgotten.
#[test]
fn a_delegation_root_suspends_only_with_its_hooks_consent() {
    in_loop(|ctx| {
        let dir = tempfile::tempdir().expect("dir");
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &dir.path().to_string_lossy());
        let (sink, seen) = make_sink();
        let hooks = Rc::new(TestHooks::default());
        let session = ChatSession::with_options(
            Box::new(agent_core::claude::ClaudeAdapter::new()),
            super::idle_claude(dir.path()),
            SessionStore::from(store),
            thread,
            sink,
            Err(None),
            minimal_env(dir.path()),
            SessionOptions {
                generation_base: ProcessGeneration(0),
                hooks: Some(hooks.clone()),
                child: None,
            },
        );
        session.reload_session();
        assert!(pump_until(ctx, 10, || has(&seen, |e| matches!(
            e,
            Event::TurnCompleted { .. }
        ))));
        // A prompted turn, so there is a conversation to resume.
        session.send_prompt("first");
        assert!(pump_until(ctx, 10, || session.inner.has_conversation.get()
            && !session.status().running_turn));
        let generation = session.process_generation().0;

        assert!(!session.suspend_if_idle(), "the hooks refused");
        assert_eq!(*hooks.suspend_asks.borrow(), vec![generation]);
        assert!(session.status().alive, "a refusal stops nothing");
        assert!(!session.resumes_from_suspension());

        hooks.allow_suspend.set(true);
        assert!(session.suspend_if_idle(), "the hooks agreed");
        assert!(!session.status().alive);
        assert!(session.resumes_from_suspension());
        assert!(
            hooks
                .stopping
                .borrow()
                .iter()
                .any(|(g, _)| *g == generation),
            "the generation was closed out (as a rotation, by the supervisor's consent)"
        );

        session.send_prompt("back again");
        assert!(pump_until(ctx, 10, || session.status().alive));
        assert!(
            !session.resumes_from_suspension(),
            "a started process is no longer that resume"
        );
    });
}

/// "Stop turn" on an approval card stops a root as the window's Stop does: its hooks are told
/// (the supervisor then holds its sub-agents' news until the user speaks), from agy's hook card
/// and from Claude's, answered or not, and only for Stop turn.
#[test]
fn an_approval_cards_stop_turn_tells_the_hooks_the_root_stopped() {
    in_loop(|ctx| {
        let dir = tempfile::tempdir().expect("dir");
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &dir.path().to_string_lossy());
        let (sink, seen) = make_sink();
        let hooks = Rc::new(TestHooks::default());
        let session = ChatSession::with_options(
            Box::new(agent_core::claude::ClaudeAdapter::new()),
            super::idle_claude(dir.path()),
            SessionStore::from(store),
            thread,
            sink,
            Err(None),
            minimal_env(dir.path()),
            SessionOptions {
                generation_base: ProcessGeneration(0),
                hooks: Some(hooks.clone()),
                child: None,
            },
        );
        session.reload_session();
        assert!(pump_until(ctx, 10, || has(&seen, |e| matches!(
            e,
            Event::TurnCompleted { .. }
        ))));

        // agy's hook card: the post-answer path, as its socket would take it.
        for decision in [Decision::Allow, Decision::Deny] {
            session.inner.finish_hook_approval("h1", decision, true);
        }
        assert_eq!(hooks.root_stops.get(), 0, "only Stop turn is a stop");
        for answered in [true, false] {
            session
                .inner
                .finish_hook_approval("h1", Decision::Cancel, answered);
        }
        assert_eq!(
            hooks.root_stops.get(),
            2,
            "agy's Stop turn, answered or not"
        );

        // Claude's card.
        feed(&session, &can_use_tool("r1", "touch a"));
        session.respond_approval("r1", Decision::Deny);
        assert_eq!(resolution(&seen, "r1"), Some(Decision::Deny));
        assert_eq!(hooks.root_stops.get(), 2);
        feed(&session, &can_use_tool("r2", "touch b"));
        session.respond_approval("r2", Decision::Cancel);
        assert_eq!(resolution(&seen, "r2"), Some(Decision::Cancel));
        assert_eq!(hooks.root_stops.get(), 3, "Claude's Stop turn");
        session.shutdown(false);
    });
}

/// A delegation root's switch: the window stops it for the rebind, asks for the switch, then
/// ends the rebind straight away. A switch still reading the thread then is not cancelled by
/// that restart, nor is the outgoing agent started again: the switch starts its new agent.
#[test]
fn a_rebind_around_a_roots_switch_lets_the_switch_start_the_new_agent() {
    use agent_kit::store_writer::StoreWriter;
    in_loop(|ctx| {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("threads.sqlite");
        let store = Rc::new(Store::open(&path).expect("store"));
        let thread = fresh(&store, "/w");
        let writer = StoreWriter::spawn(&path).expect("writer");
        let handle = StoreHandle::Queued {
            reader: store,
            writer: writer.clone(),
        };
        let (sink, seen) = make_sink();
        let hooks = Rc::new(TestHooks::default());
        let old: Log = Rc::default();
        let new: Log = Rc::default();
        let session = ChatSession::with_options(
            FakeAdapter::boxed(Driver::Agy, &old),
            OpenSession {
                model: Some("gemini-pro".into()),
                mode: Mode::Plan,
                ..open_session("unused", Vec::new(), "/")
            },
            SessionStore::from(handle),
            thread,
            sink,
            Err(None),
            minimal_env(dir.path()),
            SessionOptions {
                generation_base: ProcessGeneration(0),
                hooks: Some(hooks.clone()),
                child: None,
            },
        );
        let factory = new;
        session.set_adapter_factory(Rc::new(move |d, _| {
            launch_of(FakeAdapter::boxed(d, &factory))
        }));
        assert!(pump_until(ctx, 5, || session.status().alive));

        session.rebind_stop();
        writer
            .write("a slow write", None, |_| {
                std::thread::sleep(Duration::from_millis(400));
                Ok(())
            })
            .expect("queued");
        session.switch(Driver::Claude, Some("opus".into()), None);
        let starts = hooks.started.borrow().len();
        session.rebind_start();
        assert_eq!(
            hooks.started.borrow().len(),
            starts,
            "the outgoing agent was started again"
        );
        assert!(
            pump_until(ctx, 10, || session.status().driver == Driver::Claude
                && session.status().alive),
            "the switch was lost to the rebind"
        );
        assert!(has(&seen, |e| matches!(e, Event::Notice { text }
            if text.starts_with("Switched to Claude") || text.starts_with("Continuing in Claude"))));
        session.shutdown(false);
    });
}

/// Sub-agent news offered to a root: it waits while a turn runs, resumes a suspended process,
/// starts a turn shown as the app's notice (never a user message), is only a notice once the
/// agent was woken too often without the user, and never wakes a root the user stopped. The
/// user speaking ends both.
#[test]
fn a_root_is_woken_by_news_only_when_idle_within_the_cap_and_never_after_a_stop() {
    use crate::chat::session::WakeOutcome;
    use agent_core::delegation::wake::MAX_CONSECUTIVE_WAKES;
    in_loop(|ctx| {
        let dir = tempfile::tempdir().expect("dir");
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &dir.path().to_string_lossy());
        let (sink, seen) = make_sink();
        let hooks = Rc::new(TestHooks::default());
        hooks.allow_suspend.set(true);
        let session = ChatSession::with_options(
            Box::new(agent_core::claude::ClaudeAdapter::new()),
            super::idle_claude(dir.path()),
            SessionStore::from(store),
            thread,
            sink,
            Err(None),
            minimal_env(dir.path()),
            SessionOptions {
                generation_base: ProcessGeneration(0),
                hooks: Some(hooks),
                child: None,
            },
        );
        let prompts =
            || std::fs::read_to_string(dir.path().join("prompts.log")).unwrap_or_default();
        let idle = |s: &ChatSession| s.status().alive && !s.status().running_turn;
        assert!(pump_until(ctx, 10, || has(&seen, |e| matches!(
            e,
            Event::TurnCompleted { .. }
        )) && idle(&session)));
        session.send_prompt("first");
        assert!(pump_until(ctx, 10, || session.inner.has_conversation.get()
            && idle(&session)));

        // A running turn is never cut into.
        session.send_prompt("second");
        assert!(session.status().running_turn);
        assert_eq!(session.wake_with("news while busy"), WakeOutcome::Busy);
        assert!(pump_until(ctx, 10, || idle(&session)));
        assert!(!prompts().contains("news while busy"));

        // A suspended process is resumed for the news.
        assert!(session.suspend_if_idle());
        assert_eq!(
            session.wake_with("news after a pause"),
            WakeOutcome::Started
        );
        assert!(pump_until(ctx, 10, || prompts().contains("news after a pause")));
        assert!(has(&seen, |e| matches!(
            e,
            Event::Notice { text } if text == "news after a pause"
        )));
        assert!(!has(&seen, |e| matches!(
            e,
            Event::ContentSnapshot { text, .. } if text.contains("news after a pause")
        )));
        assert!(pump_until(ctx, 10, || idle(&session)));

        // Past the cap, a notice only.
        session.inner.auto_wakes.set(MAX_CONSECUTIVE_WAKES);
        assert_eq!(session.wake_with("news past the cap"), WakeOutcome::Noticed);
        assert!(has(&seen, |e| matches!(
            e,
            Event::Notice { text } if text.starts_with("news past the cap")
                && text.contains("Not sent to the agent")
        )));
        assert!(!session.status().running_turn);
        assert!(!prompts().contains("news past the cap"));

        // The user speaking resets the count.
        session.send_prompt("go on");
        assert!(pump_until(ctx, 10, || idle(&session)));
        assert_eq!(session.wake_with("news in a new run"), WakeOutcome::Started);
        assert_eq!(session.inner.auto_wakes.get(), 1);
        assert!(pump_until(ctx, 10, || idle(&session)));

        // A stopped root takes none until the user speaks again.
        session.hold_wakes();
        assert_eq!(session.wake_with("news after a stop"), WakeOutcome::Held);
        assert!(!has(&seen, |e| matches!(
            e,
            Event::Notice { text } if text.contains("news after a stop")
        )));
        session.send_prompt("carry on");
        assert!(pump_until(ctx, 10, || idle(&session)));
        assert_eq!(session.wake_with("news later"), WakeOutcome::Started);
        session.shutdown(false);
    });
}

/// Continuing after a usage limit: sent with its notice when idle, never into a running turn,
/// the process started again (same session) when it is gone, and never into a root the user
/// stopped or a delegated worker.
#[test]
fn a_thread_continues_after_its_limit_only_when_idle_and_restarts_a_gone_agent() {
    use crate::chat::session::ContinueOutcome;
    in_loop(|ctx| {
        let dir = tempfile::tempdir().expect("dir");
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &dir.path().to_string_lossy());
        let (sink, seen) = make_sink();
        let session = ChatSession::with_options(
            Box::new(agent_core::claude::ClaudeAdapter::new()),
            super::idle_claude(dir.path()),
            SessionStore::from(store),
            thread,
            sink,
            Err(None),
            minimal_env(dir.path()),
            SessionOptions {
                generation_base: ProcessGeneration(0),
                hooks: None,
                child: None,
            },
        );
        let prompts =
            || std::fs::read_to_string(dir.path().join("prompts.log")).unwrap_or_default();
        let continued = || prompts().matches("Your usage limit has reset").count();
        let notices = || {
            seen.borrow()
                .iter()
                .filter(|e| matches!(&e.event, Event::Notice { text } if text.starts_with("Usage limit reset")))
                .count()
        };
        let idle = |s: &ChatSession| s.status().alive && !s.status().running_turn;
        assert!(!session.is_delegated_child());
        assert!(pump_until(ctx, 10, || has(&seen, |e| matches!(
            e,
            Event::TurnCompleted { .. }
        )) && idle(&session)));
        session.send_prompt("first");
        assert!(pump_until(ctx, 10, || idle(&session)));

        // A running turn is never cut into.
        session.send_prompt("second");
        assert!(session.status().running_turn);
        assert_eq!(session.continue_after_limit(), ContinueOutcome::Busy);
        assert_eq!(notices(), 0);
        assert!(pump_until(ctx, 10, || idle(&session)));

        // Idle: sent, with its notice.
        assert_eq!(session.continue_after_limit(), ContinueOutcome::Started);
        assert_eq!(notices(), 1);
        assert!(pump_until(ctx, 10, || continued() == 1));
        assert!(pump_until(ctx, 10, || idle(&session)));

        // A process that is gone is started again for it.
        session.inner.stop_current();
        assert!(pump_until(ctx, 10, || !session.status().alive));
        assert_eq!(session.continue_after_limit(), ContinueOutcome::Started);
        assert!(pump_until(ctx, 10, || continued() == 2));
        assert!(pump_until(ctx, 10, || idle(&session)));

        // A root the user stopped never continues on its own.
        session.hold_wakes();
        assert_eq!(session.continue_after_limit(), ContinueOutcome::Refused);
        assert_eq!(notices(), 2);
        session.shutdown(false);
    });
}

/// A wake whose send is refused posts no notice (the supervisor offers it again each second,
/// and each offer would otherwise leave one); the retry that is sent posts exactly one.
#[test]
fn a_refused_wake_posts_no_notice_and_its_retry_posts_one() {
    use crate::chat::session::WakeOutcome;
    in_loop(|ctx| {
        let dir = tempfile::tempdir().expect("dir");
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &dir.path().to_string_lossy());
        let (sink, seen) = make_sink();
        let hooks = Rc::new(TestHooks::default());
        let session = ChatSession::with_options(
            Box::new(agent_core::claude::ClaudeAdapter::new()),
            super::idle_claude(dir.path()),
            SessionStore::from(store),
            thread,
            sink,
            Err(None),
            minimal_env(dir.path()),
            SessionOptions {
                generation_base: ProcessGeneration(0),
                hooks: Some(hooks.clone()),
                child: None,
            },
        );
        let prompts =
            || std::fs::read_to_string(dir.path().join("prompts.log")).unwrap_or_default();
        let notices = || {
            seen.borrow()
                .iter()
                .filter(|e| matches!(&e.event, Event::Notice { text } if text == "news"))
                .count()
        };
        assert!(pump_until(ctx, 10, || has(&seen, |e| matches!(
            e,
            Event::TurnCompleted { .. }
        )) && session.status().alive
            && !session.status().running_turn));

        // `start_wake`'s own gate passes; the send's gate refuses it.
        hooks
            .hold_after_check
            .set(Some(hooks.prompt_checks.get() + 1));
        for _ in 0..3 {
            assert_eq!(session.wake_with("news"), WakeOutcome::Busy);
        }
        assert_eq!(notices(), 0, "a refused send leaves no notice");
        assert!(!session.status().running_turn);
        assert!(!session.inner.prompt_in_flight.get());
        assert_eq!(session.inner.auto_wakes.get(), 0);

        hooks.hold_after_check.set(None);
        assert_eq!(session.wake_with("news"), WakeOutcome::Started);
        assert_eq!(notices(), 1);
        assert!(pump_until(ctx, 10, || prompts().contains("news")));
        assert!(pump_until(ctx, 10, || !session.status().running_turn));
        assert_eq!(notices(), 1, "exactly one notice for the one wake");
        session.shutdown(false);
    });
}

/// The supervisor's held news, faked: what it gives, what was given back, and releases.
#[derive(Default)]
struct FakeNews {
    text: Rc<RefCell<Option<String>>>,
    taken: Cell<usize>,
    given_back: Rc<Cell<usize>>,
    released: Cell<usize>,
}

impl crate::chat::session::HeldNews for FakeNews {
    fn take(&self) -> Option<crate::chat::session::TakenNews> {
        let text = self.text.borrow_mut().take()?;
        self.taken.set(self.taken.get() + 1);
        let (slot, back) = (self.text.clone(), self.given_back.clone());
        let kept = text.clone();
        Some(crate::chat::session::TakenNews::new(
            text,
            Box::new(move || {
                *slot.borrow_mut() = Some(kept);
                back.set(back.get() + 1);
            }),
        ))
    }

    fn release(&self) {
        self.released.set(self.released.get() + 1);
    }
}

/// News held for the user in dangerous permissive mode rides on the user's next message, shown
/// as the app's notice; a message that is not sent gives it back and leaves no notice; a slash
/// command never carries it; leaving the mode releases it, and an ordinary wake then starts.
#[test]
fn held_news_in_dangerous_permissive_mode_rides_only_on_the_users_message() {
    use crate::chat::session::WakeOutcome;
    in_loop(|ctx| {
        let dir = tempfile::tempdir().expect("dir");
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &dir.path().to_string_lossy());
        let (sink, seen) = make_sink();
        let hooks = Rc::new(TestHooks::default());
        let session = ChatSession::with_options(
            Box::new(agent_core::claude::ClaudeAdapter::new()),
            super::idle_claude(dir.path()),
            SessionStore::from(store),
            thread,
            sink,
            Err(None),
            minimal_env(dir.path()),
            SessionOptions {
                generation_base: ProcessGeneration(0),
                hooks: Some(hooks.clone()),
                child: None,
            },
        );
        let prompts =
            || std::fs::read_to_string(dir.path().join("prompts.log")).unwrap_or_default();
        let notices = |needle: &str| {
            seen.borrow()
                .iter()
                .filter(|e| matches!(&e.event, Event::Notice { text } if text.contains(needle)))
                .count()
        };
        let idle = |s: &ChatSession| s.status().alive && !s.status().running_turn;
        assert!(pump_until(ctx, 10, || has(&seen, |e| matches!(
            e,
            Event::TurnCompleted { .. }
        )) && idle(&session)));

        session.confirm_mode(Mode::Bypass);
        assert_eq!(session.status().mode, Mode::Bypass);

        let news = Rc::new(FakeNews::default());
        *news.text.borrow_mut() = Some("[agent-terminal] held news".into());
        session.hold_news_for_user(news.clone());

        // A slash command never carries it.
        session.send_prompt("/hello");
        assert_eq!(news.taken.get(), 0);
        assert!(pump_until(ctx, 10, || idle(&session)));

        // A message whose send is refused gives it back and leaves no notice.
        hooks
            .hold_after_check
            .set(Some(hooks.prompt_checks.get() + 1));
        session.send_prompt("first try");
        assert_eq!(news.taken.get(), 1);
        assert_eq!(news.given_back.get(), 1);
        assert_eq!(notices("held news"), 0);
        assert!(!prompts().contains("held news"));

        // Sent from the queue once the send is allowed: it carries the news, and the thread
        // shows the news as the app's notice, not as the user's message.
        hooks.hold_after_check.set(None);
        session.inner.dispatch_queued_prompt();
        assert!(pump_until(ctx, 10, || prompts().contains("first try")));
        let sent = prompts();
        assert!(sent.contains("held news"), "{sent}");
        assert!(sent.contains("The user's message follows."), "{sent}");
        assert_eq!(news.taken.get(), 2);
        assert_eq!(notices("held news"), 1);
        assert!(!has(&seen, |e| matches!(
            e,
            Event::ContentSnapshot { text, .. } if text.contains("held news")
        )));
        assert!(pump_until(ctx, 10, || idle(&session)));

        // Nothing waits now: the next message goes alone.
        session.send_prompt("second");
        assert!(pump_until(ctx, 10, || prompts().contains("second")));
        assert_eq!(news.taken.get(), 2);
        assert!(pump_until(ctx, 10, || idle(&session)));

        // Leaving the mode releases the news to an ordinary wake.
        session.confirm_mode(Mode::Ask);
        assert_eq!(news.released.get(), 1);
        assert_eq!(session.wake_with("news after"), WakeOutcome::Started);
        assert!(pump_until(ctx, 10, || prompts().contains("news after")));
        session.shutdown(false);
    });
}

/// Held news riding on a message written into a start still waiting on its launch check is
/// not spent there: the launch is refused, the news is given back once and no notice is left;
/// the message's resend, once the agent starts, carries it and posts its notice once.
#[test]
fn held_news_in_a_refused_launch_is_given_back_once_and_goes_with_the_resend() {
    in_loop(|ctx| {
        let tmp = tempfile::tempdir().expect("tmp");
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &tmp.path().to_string_lossy());
        let (sink, seen) = make_sink();
        let hooks = Rc::new(TestHooks::default());
        hooks.refuse_spawn.set(true);
        let session = ChatSession::with_options(
            Box::new(AgyAdapter::new("agy")),
            scripted(tmp.path(), "cat > \"$D/stdin.log\""),
            SessionStore::from(store),
            thread,
            sink,
            Err(None),
            LaunchEnv::default(),
            SessionOptions {
                generation_base: ProcessGeneration(0),
                hooks: Some(hooks.clone()),
                child: None,
            },
        );
        let notices = || {
            seen.borrow()
                .iter()
                .filter(
                    |e| matches!(&e.event, Event::Notice { text } if text.contains("held news")),
                )
                .count()
        };
        session.confirm_mode(Mode::Bypass);
        let news = Rc::new(FakeNews::default());
        *news.text.borrow_mut() = Some("[agent-terminal] held news".into());
        session.hold_news_for_user(news.clone());

        session.send_prompt("the kept message");
        assert_eq!(news.taken.get(), 1);
        assert_eq!(news.given_back.get(), 0, "held with the start's writes");
        assert_eq!(
            notices(),
            0,
            "not posted before the write reaches a process"
        );
        assert!(pump_until(ctx, 10, || !session.status().alive));
        assert_eq!(
            news.given_back.get(),
            1,
            "given back when the launch is refused"
        );
        assert_eq!(notices(), 0, "and no notice is left behind");

        hooks.refuse_spawn.set(false);
        session.send_prompt("the next message");
        let written = || std::fs::read_to_string(tmp.path().join("stdin.log")).unwrap_or_default();
        assert!(pump_until(ctx, 10, || written().contains("the kept message")));
        assert!(pump_until(ctx, 10, || notices() == 1));
        let stdin = written();
        assert_eq!(stdin.matches("held news").count(), 1, "{stdin:?}");
        assert_eq!(news.taken.get(), 2);
        assert_eq!(news.given_back.get(), 1, "given back exactly once");
        session.shutdown(false);
    });
}

/// Codex holds a prompt in its own queue until its thread has started or resumed, and drops it
/// if that fails: held news is never attached to a prompt sent before then (it stays held, no
/// notice), and is once the thread is up.
#[test]
fn held_news_waits_until_the_codex_thread_is_up() {
    in_loop(|ctx| {
        let dir = tempfile::tempdir().expect("dir");
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &dir.path().to_string_lossy());
        let (sink, seen) = make_sink();
        let session = ChatSession::with_env(
            Box::new(CodexAdapter::new()),
            scripted_codex(dir.path(), Mode::Ask, None),
            store,
            thread,
            sink,
            Err(None),
            minimal_env(dir.path()),
        );
        let started = || has(&seen, |e| matches!(e, Event::SessionStarted { .. }));
        assert!(!started(), "the thread answers only once the loop runs");
        session.confirm_mode(Mode::Bypass);
        let news = Rc::new(FakeNews::default());
        *news.text.borrow_mut() = Some("[agent-terminal] held news".into());
        session.hold_news_for_user(news.clone());

        session.send_prompt("before the thread is up");
        assert_eq!(news.taken.get(), 0, "never into the adapter's own queue");
        assert!(!has(&seen, |e| matches!(
            e,
            Event::Notice { text } if text.contains("held news")
        )));

        assert!(pump_until(ctx, 10, started));
        let taken = session.inner.news_for_prompt("now", false);
        assert!(taken.is_some(), "attached once the thread is up");
        assert_eq!(news.taken.get(), 1);
        drop(taken);
        assert_eq!(news.given_back.get(), 1, "an unsent take is given back");
        session.shutdown(false);
    });
}

/// Readiness belongs to the process that reported it: once a ready Codex root's process is
/// gone, the next message restarts it and waits in the adapter's queue for the resume, so it
/// carries no news (not taken, no notice: a failed resume could only drop it). The news goes,
/// once, with a message sent after the replacement is up.
#[test]
fn held_news_never_rides_on_a_message_that_restarts_a_gone_codex_process() {
    in_loop(|ctx| {
        let dir = tempfile::tempdir().expect("dir");
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &dir.path().to_string_lossy());
        let (sink, seen) = make_sink();
        let session = ChatSession::with_env(
            Box::new(CodexAdapter::new()),
            scripted_codex(dir.path(), Mode::Ask, None),
            store,
            thread,
            sink,
            Err(None),
            minimal_env(dir.path()),
        );
        let starts = || {
            seen.borrow()
                .iter()
                .filter(|e| matches!(e.event, Event::SessionStarted { .. }))
                .count()
        };
        let notices = || {
            seen.borrow()
                .iter()
                .filter(
                    |e| matches!(&e.event, Event::Notice { text } if text.contains("held news")),
                )
                .count()
        };
        let idle = |s: &ChatSession| s.status().alive && !s.status().running_turn;
        assert!(pump_until(ctx, 10, || starts() == 1 && idle(&session)));
        session.confirm_mode(Mode::Bypass);
        let news = Rc::new(FakeNews::default());
        *news.text.borrow_mut() = Some("[agent-terminal] held news".into());
        session.hold_news_for_user(news.clone());

        // The process goes; its readiness goes with it.
        session.inner.stop_current();
        assert!(!session.status().alive);
        session.send_prompt("after the exit\nsuccess");
        assert_eq!(
            news.taken.get(),
            0,
            "never framed into the restart's queued prompt"
        );
        assert_eq!(notices(), 0);
        assert_eq!(news.given_back.get(), 0);

        assert!(pump_until(ctx, 10, || starts() == 2 && idle(&session)));
        session.send_prompt("once it is up\nsuccess");
        assert_eq!(news.taken.get(), 1);
        assert!(pump_until(ctx, 10, || idle(&session)));
        assert_eq!(notices(), 1, "delivered once");
        let frames = std::fs::read_to_string(dir.path().join("frames.ndjson")).unwrap_or_default();
        assert_eq!(frames.matches("held news").count(), 1, "{frames}");
        assert_eq!(news.given_back.get(), 0);
        session.shutdown(false);
    });
}

/// A ready root whose stdin closed while its process stays alive takes no news: a line written
/// to it would be dropped, so the news is neither taken nor spent, and no notice is posted.
#[test]
fn held_news_is_never_taken_by_a_process_whose_stdin_failed() {
    in_loop(|ctx| {
        let dir = tempfile::tempdir().expect("dir");
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &dir.path().to_string_lossy());
        let (sink, seen) = make_sink();
        let session = ChatSession::with_env(
            Box::new(agent_core::claude::ClaudeAdapter::new()),
            scripted(
                dir.path(),
                "IFS= read -r handshake\n\
                 echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s1\",\"model\":\"m\",\"claude_code_version\":\"2.1.293\"}'\n\
                 echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false}'\n\
                 exec 0<&-\n\
                 sleep 30",
            ),
            store,
            thread,
            sink,
            Err(None),
            minimal_env(dir.path()),
        );
        let writable = |s: &ChatSession| {
            s.inner
                .proc
                .borrow()
                .as_ref()
                .is_some_and(|p| p.can_write())
        };
        assert!(pump_until(ctx, 10, || has(&seen, |e| matches!(
            e,
            Event::TurnCompleted { .. }
        )) && session.status().alive
            && !session.status().running_turn));
        // A write fails once the agent closed its stdin; the process stays alive.
        session.send_prompt("into a closed pipe");
        assert!(pump_until(ctx, 10, || !writable(&session)));
        assert!(session
            .inner
            .proc
            .borrow()
            .as_ref()
            .is_some_and(|p| p.is_alive()));

        session.confirm_mode(Mode::Bypass);
        let news = Rc::new(FakeNews::default());
        *news.text.borrow_mut() = Some("[agent-terminal] held news".into());
        session.hold_news_for_user(news.clone());
        assert!(session.inner.news_for_prompt("now", false).is_none());
        session.inner.state.borrow_mut().running_turn = false;
        session.inner.prompt_in_flight.set(false);
        session.send_prompt("dropped too");
        assert_eq!(news.taken.get(), 0, "never taken");
        assert_eq!(news.given_back.get(), 0);
        assert!(!has(&seen, |e| matches!(
            e,
            Event::Notice { text } if text.contains("held news")
        )));

        // Leaving the mode releases the news to a wake, which this process cannot take: it
        // stays with the supervisor (busy, offered again), with no notice.
        session.inner.state.borrow_mut().running_turn = false;
        session.inner.prompt_in_flight.set(false);
        session.confirm_mode(Mode::Ask);
        assert_eq!(news.released.get(), 1);
        assert_eq!(
            session.wake_with("released news"),
            crate::chat::session::WakeOutcome::Busy
        );
        assert_eq!(session.wake_blocker(), Some("the agent's input failed"));
        assert!(!has(&seen, |e| matches!(
            e,
            Event::Notice { text } if text.contains("released news")
        )));
        assert_eq!(session.inner.auto_wakes.get(), 0);
        session.shutdown(false);
    });
}

/// A Claude process that exited while its output still drains (a child of it holds stdout
/// open) is not yet seen as gone by the session: a message then is dropped, and the held news
/// riding on it is given back, never spent, with no notice. The next agent's process takes it,
/// once.
#[test]
fn held_news_is_given_back_when_its_message_reaches_an_exited_process() {
    in_loop(|ctx| {
        let dir = tempfile::tempdir().expect("dir");
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &dir.path().to_string_lossy());
        let (sink, seen) = make_sink();
        let session = ChatSession::with_env(
            Box::new(agent_core::claude::ClaudeAdapter::new()),
            scripted(
                dir.path(),
                "IFS= read -r handshake\n\
                 echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s1\",\"model\":\"m\",\"claude_code_version\":\"2.1.293\"}'\n\
                 echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false}'\n\
                 if [ ! -e \"$D/launched\" ]; then touch \"$D/launched\"; sleep 4 & exit 0; fi\n\
                 while IFS= read -r line; do printf '%s\\n' \"$line\" >> \"$D/prompts.log\"; \
                 case \"$line\" in *'\"type\":\"user\"'*) \
                 echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false}';; esac; done",
            ),
            store,
            thread,
            sink,
            Err(None),
            minimal_env(dir.path()),
        );
        let prompts =
            || std::fs::read_to_string(dir.path().join("prompts.log")).unwrap_or_default();
        let notices = || {
            seen.borrow()
                .iter()
                .filter(
                    |e| matches!(&e.event, Event::Notice { text } if text.contains("held news")),
                )
                .count()
        };
        let exited = |s: &ChatSession| {
            s.inner
                .proc
                .borrow()
                .as_ref()
                .is_some_and(|p| !p.is_alive())
        };
        // Exited, and still draining: the session has not closed it out.
        assert!(pump_until(ctx, 10, || exited(&session)
            && !session.status().running_turn));
        assert!(session.status().alive, "the exit is not handled yet");

        // A wake into it is dropped by the process: not started, no notice, nothing kept.
        assert_eq!(
            session.wake_blocker(),
            None,
            "nothing in the session stops it"
        );
        assert_eq!(
            session.wake_with("woken into an exited process"),
            crate::chat::session::WakeOutcome::Busy
        );
        assert!(!has(&seen, |e| matches!(
            e,
            Event::Notice { text } if text.contains("woken into an exited process")
        )));
        assert!(!session.status().running_turn);
        assert!(!session.inner.prompt_in_flight.get());

        session.confirm_mode(Mode::Bypass);
        let news = Rc::new(FakeNews::default());
        *news.text.borrow_mut() = Some("[agent-terminal] held news".into());
        session.hold_news_for_user(news.clone());
        session.send_prompt("into an exited process");
        assert_eq!(news.taken.get(), 1, "taken for the message");
        assert_eq!(news.given_back.get(), 1, "and given back, never spent");
        assert_eq!(notices(), 0);

        // The exit is handled; the next message starts the agent again and carries the news.
        assert!(pump_until(ctx, 10, || !session.status().alive));
        session.inner.state.borrow_mut().running_turn = false;
        session.inner.prompt_in_flight.set(false);
        session.send_prompt("once it runs again");
        assert!(pump_until(ctx, 10, || prompts().contains("once it runs again")));
        assert!(pump_until(ctx, 10, || notices() == 1));
        assert_eq!(prompts().matches("held news").count(), 1, "{}", prompts());
        assert_eq!(news.taken.get(), news.given_back.get() + 1, "spent once");
        session.shutdown(false);
    });
}

/// Claude refuses `--thinking-display` and exits before its `init`, its output still draining
/// when a message is sent: that message's news goes back, and the restart without the flag
/// replays the user's own text only. The news is delivered exactly once, later.
#[test]
fn the_thinking_retry_never_replays_news_that_was_given_back() {
    in_loop(|ctx| {
        let dir = tempfile::tempdir().expect("dir");
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &dir.path().to_string_lossy());
        let (sink, seen) = make_sink();
        let open = scripted(
            dir.path(),
            "IFS= read -r handshake\n\
             case \"$*\" in *--thinking-display*) \
             echo \"error: unknown option '--thinking-display'\" >&2; sleep 4 & exit 1;; esac\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s1\",\"model\":\"m\",\"claude_code_version\":\"2.1.293\"}'\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false}'\n\
             while IFS= read -r line; do printf '%s\\n' \"$line\" >> \"$D/prompts.log\"; \
             case \"$line\" in *'\"type\":\"user\"'*) \
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false}';; esac; done",
        );
        // The probe said this binary takes the flag, so the first launch passes it.
        crate::claude_probe::note_version(&open.program, "2.1.293 (Claude Code)");
        let session = ChatSession::with_env(
            Box::new(agent_core::claude::ClaudeAdapter::new()),
            open,
            store,
            thread,
            sink,
            Err(None),
            minimal_env(dir.path()),
        );
        let prompts =
            || std::fs::read_to_string(dir.path().join("prompts.log")).unwrap_or_default();
        let notices = || {
            seen.borrow()
                .iter()
                .filter(
                    |e| matches!(&e.event, Event::Notice { text } if text.contains("held news")),
                )
                .count()
        };
        let exited = |s: &ChatSession| {
            s.inner
                .proc
                .borrow()
                .as_ref()
                .is_some_and(|p| !p.is_alive())
        };
        assert!(pump_until(ctx, 10, || exited(&session)));
        assert!(
            session.status().alive,
            "the refusal's exit is not handled yet"
        );

        session.confirm_mode(Mode::Bypass);
        let news = Rc::new(FakeNews::default());
        *news.text.borrow_mut() = Some("[agent-terminal] held news".into());
        session.hold_news_for_user(news.clone());
        session.send_prompt("sent before init");
        assert_eq!(news.taken.get(), 1);
        assert_eq!(
            news.given_back.get(),
            1,
            "the dropped message gives it back"
        );

        // The exit is handled: Claude restarts without the flag and replays the message.
        assert!(pump_until(ctx, 10, || prompts().contains("sent before init")));
        assert!(pump_until(ctx, 10, || session.status().alive
            && !session.status().running_turn));
        assert!(!prompts().contains("held news"), "{}", prompts());
        assert_eq!(notices(), 0);

        session.inner.prompt_in_flight.set(false);
        session.send_prompt("later");
        assert!(pump_until(ctx, 10, || prompts().contains("later")));
        assert!(pump_until(ctx, 10, || notices() == 1));
        assert_eq!(prompts().matches("held news").count(), 1, "{}", prompts());
        session.shutdown(false);
    });
}

/// A continuation (or a wake) that reached no process takes back only the copy it kept for
/// Claude's pre-init replay: a user's prompt kept there with the very same text stays.
#[test]
fn a_dropped_continuation_takes_back_only_its_own_kept_copy() {
    use crate::chat::session::limit::CONTINUE_PROMPT;
    use crate::chat::session::{ContinueOutcome, WakeOutcome};
    in_loop(|ctx| {
        let dir = tempfile::tempdir().expect("dir");
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &dir.path().to_string_lossy());
        let (sink, _seen) = make_sink();
        // Exits before its init, and the exit is not handled yet: a write goes nowhere.
        let open = scripted(dir.path(), "IFS= read -r handshake\nsleep 4 & exit 1");
        let session = ChatSession::with_env(
            Box::new(agent_core::claude::ClaudeAdapter::new()),
            open,
            store,
            thread,
            sink,
            Err(None),
            minimal_env(dir.path()),
        );
        let exited = |s: &ChatSession| {
            s.inner
                .proc
                .borrow()
                .as_ref()
                .is_some_and(|p| !p.is_alive())
        };
        assert!(pump_until(ctx, 10, || exited(&session)));
        assert!(session.status().alive, "the exit is not handled yet");
        let kept = |s: &ChatSession| -> Vec<String> {
            s.inner
                .pre_init_prompts
                .borrow()
                .iter()
                .map(|k| k.text.clone())
                .collect()
        };
        for text in [CONTINUE_PROMPT, "news to wake with"] {
            session.inner.pre_init_prompts.borrow_mut().push(Sent {
                text: text.to_owned(),
                handoff: None,
                images: Vec::new(),
            });
        }
        assert_eq!(session.continue_after_limit(), ContinueOutcome::Busy);
        assert_eq!(session.wake_with("news to wake with"), WakeOutcome::Busy);
        assert_eq!(
            kept(&session),
            vec![CONTINUE_PROMPT.to_owned(), "news to wake with".to_owned()],
            "the user's copies stay, the dropped sends leave none"
        );
        session.shutdown(false);
    });
}

/// The same as a live message: one written mid-turn into Claude's refused `--thinking-display`
/// start gives its news back, and the restart replays the user's own text only.
#[test]
fn the_thinking_retry_never_replays_news_given_back_by_a_live_message() {
    in_loop(|ctx| {
        let dir = tempfile::tempdir().expect("dir");
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &dir.path().to_string_lossy());
        let (sink, seen) = make_sink();
        let open = scripted(
            dir.path(),
            "IFS= read -r handshake\n\
             case \"$*\" in *--thinking-display*) \
             echo \"error: unknown option '--thinking-display'\" >&2; sleep 4 & exit 1;; esac\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s1\",\"model\":\"m\",\"claude_code_version\":\"2.1.293\"}'\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false}'\n\
             while IFS= read -r line; do printf '%s\\n' \"$line\" >> \"$D/prompts.log\"; \
             case \"$line\" in *'\"type\":\"user\"'*) \
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false}';; esac; done",
        );
        crate::claude_probe::note_version(&open.program, "2.1.293 (Claude Code)");
        let session = ChatSession::with_env(
            Box::new(agent_core::claude::ClaudeAdapter::new()),
            open,
            store,
            thread,
            sink,
            Err(None),
            minimal_env(dir.path()),
        );
        let prompts =
            || std::fs::read_to_string(dir.path().join("prompts.log")).unwrap_or_default();
        let notices = || {
            seen.borrow()
                .iter()
                .filter(
                    |e| matches!(&e.event, Event::Notice { text } if text.contains("held news")),
                )
                .count()
        };
        let exited = |s: &ChatSession| {
            s.inner
                .proc
                .borrow()
                .as_ref()
                .is_some_and(|p| !p.is_alive())
        };
        assert!(pump_until(ctx, 10, || exited(&session)));
        assert!(
            session.status().alive,
            "the refusal's exit is not handled yet"
        );

        session.confirm_mode(Mode::Bypass);
        // A turn counts as running, so the message goes as live input.
        session.inner.state.borrow_mut().running_turn = true;
        let news = Rc::new(FakeNews::default());
        *news.text.borrow_mut() = Some("[agent-terminal] held news".into());
        session.hold_news_for_user(news.clone());
        session.steer_prompt("steered before init");
        assert_eq!(news.taken.get(), 1);
        assert_eq!(
            news.given_back.get(),
            1,
            "the dropped message gives it back"
        );
        assert!(
            session
                .inner
                .pre_init_prompts
                .borrow()
                .iter()
                .all(|kept| !kept.text.contains("held news")),
            "the kept copy is the user's own text"
        );

        assert!(pump_until(ctx, 10, || prompts().contains("steered before init")));
        assert!(!prompts().contains("held news"), "{}", prompts());
        assert_eq!(notices(), 0);
        session.shutdown(false);
    });
}

/// A message the user writes while a turn runs (live input) carries held news like any other:
/// framed ahead of it, shown as the app's notice, and taken from the supervisor.
#[test]
fn held_news_rides_on_a_live_message_written_mid_turn() {
    in_loop(|ctx| {
        let dir = tempfile::tempdir().expect("dir");
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &dir.path().to_string_lossy());
        let (sink, seen) = make_sink();
        let hooks = Rc::new(TestHooks::default());
        let session = ChatSession::with_options(
            Box::new(agent_core::claude::ClaudeAdapter::new()),
            super::idle_claude(dir.path()),
            SessionStore::from(store),
            thread,
            sink,
            Err(None),
            minimal_env(dir.path()),
            SessionOptions {
                generation_base: ProcessGeneration(0),
                hooks: Some(hooks),
                child: None,
            },
        );
        let prompts =
            || std::fs::read_to_string(dir.path().join("prompts.log")).unwrap_or_default();
        assert!(pump_until(ctx, 10, || has(&seen, |e| matches!(
            e,
            Event::TurnCompleted { .. }
        )) && session.status().alive
            && !session.status().running_turn));
        session.confirm_mode(Mode::Bypass);
        session.send_prompt("start a turn");
        assert!(session.status().running_turn);
        let news = Rc::new(FakeNews::default());
        *news.text.borrow_mut() = Some("[agent-terminal] held news".into());
        session.hold_news_for_user(news.clone());

        session.steer_prompt("and one more thing");
        assert_eq!(news.taken.get(), 1);
        assert_eq!(news.given_back.get(), 0);
        assert!(pump_until(ctx, 10, || prompts().contains("and one more thing")));
        let line = prompts()
            .lines()
            .find(|l| l.contains("and one more thing"))
            .map(str::to_owned)
            .unwrap_or_default();
        assert!(line.contains("held news"), "{line}");
        assert!(line.contains("The user's message follows."), "{line}");
        assert!(has(&seen, |e| matches!(
            e,
            Event::Notice { text } if text == "[agent-terminal] held news"
        )));
        session.shutdown(false);
    });
}
