//! One chat thread's backend: adapter + agent process + store + switching and handoff.
//! Implements [`super::ChatBackend`].
//!
//! Everything runs on the GTK main thread. The session is shared as an `Rc`; every callback it
//! hands out (process lines, process exit, approval envelopes, side-process results) holds a
//! `Weak`, so dropping the session ends the process and removes the approval socket.
//!
//! No `RefCell` borrow is ever held across a call that can re-enter (the sink, an adapter call
//! that emits, the process): the view may call straight back into the backend from the sink.
//!
//! Logging never includes prompt or frame bodies.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use agent_core::adapter::{
    Action, Adapter, AdapterError, Command, Control, Driver, Mode, OpenSession, OpenSessionDelta,
};
use agent_core::catalog::Replacement;
use agent_core::event::{
    AgentCommand, Decision, Envelope, Event, ItemKind, ItemStatus, StreamKind, TurnState,
};
use agent_core::handoff_budget::{
    handoff_budget, handoff_coverage, provider_message_with_handoff, render_history,
    select_history, HistoricalMessage, Role, DEFAULT_HANDOFF_TOKEN_CAP,
};
use agent_core::line_split::MAX_AGENT_LINE_BYTES;
use agent_core::transition::{
    decide_transition, plan_selection, ModelSelection, SessionState, Transition,
};
use agent_kit::store::{LiveGate, ProviderThreadId, Store, ThreadId, TranscriptMessage};
use agent_kit::store_writer::StoreHandle;
use gtk4::glib;
use tracing::{debug, info, warn};

mod agy_transcript;
mod codex_policy;
mod delegated;
mod limit;
mod reply_questions;
mod scheduled;

pub(crate) use delegated::{HeldNews, TakenNews, WakeOutcome};
pub(crate) use limit::ContinueOutcome;
pub(crate) use scheduled::ScheduledOutcome;

use super::{ChatBackend, EnvelopeSink, PromptImage, PromptInput, SessionStatus};
use crate::agent_proc::{
    run_side, AgentEnv, AgentProcess, ExitWatch, SpawnSpec, StopPhase, AGY_TIMEOUT,
};
use crate::approval_server::ApprovalHandle;
use crate::delegation::seam::{
    ChildPolicy, DelegationHooks, DelegationLaunchFacts, GateVerdict, SessionOptions, TurnBoundary,
};
use agent_core::delegation::ProcessGeneration;

/// Process environment the adapter does not own: what the agent's profile adds (its env file)
/// and what the app removes (`clear_env`, a launching agent session's markers).
pub type LaunchEnv = AgentEnv;

/// agy's approval socket, or why it has none: `Err(None)` when the hook is not installed (and
/// for Claude and Codex, which never use one); `Err(Some(reason))` when it is installed but the
/// socket could not be bound (say, the package was upgraded under the running app).
pub type Approval = Result<ApprovalHandle, Option<String>>;

/// Everything a switch to another agent starts with. The window builds it from that agent's
/// profile; this module does not know profiles.
pub struct AgentLaunch {
    pub adapter: Box<dyn Adapter>,
    /// The binary, resolved from the profile (absolute when detection found it).
    pub program: String,
    /// The profile's own arguments.
    pub extra_args: Vec<String>,
    /// The agent's configured default model, used when the switch names none.
    pub default_model: Option<String>,
    /// The agent's configured default effort, used when the switch names none.
    pub default_effort: Option<String>,
    pub env: LaunchEnv,
    /// agy: the approval socket for the new process. Without one agy cannot ask (Ask runs as
    /// Plan; see [`effective_mode`]).
    pub approval: Approval,
    /// The profile this launch moves the thread to (its id), when it is not the thread's own: the
    /// window binds the thread to it once this process's session starts
    /// ([`ChatSession::launched_profile`]), and never for another process.
    pub profile: Option<String>,
    /// The model server the profile this was built from runs the agent on (`None`: its vendor),
    /// as it was at launch ([`ChatSession::launched_server`]): whose usage limit the process hits.
    pub server: Option<agent_core::provider::ModelProvider>,
    /// The profile this was built from is free to run (`config::profile_is_free`), as it was at
    /// launch: the process's turns are stamped free.
    pub free: bool,
}

/// `Continued on <new model> (<old> was retired)`.
pub fn retired_notice(retired: &RetiredModel) -> String {
    format!(
        "Continued on {} ({} was retired)",
        retired.replacement.display, retired.model
    )
}

/// A model its agent no longer offers, and where the thread goes instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetiredModel {
    pub model: String,
    pub replacement: Replacement,
}

/// Builds what another driver starts with (the window knows how; this module does not), on the
/// profile a switch names (its id), or with `None` the thread's own for that driver. An `Err` is
/// the reason the driver cannot be started (missing or switched off): the switch is refused with
/// it and nothing changes.
pub type AdapterFactory = Rc<dyn Fn(Driver, Option<&str>) -> Result<AgentLaunch, String>>;

/// Another profile than the thread's own a switch moves it to (another model server, or the
/// vendor from a server): always a new process continuing from a handoff, even on the same agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchTarget {
    /// The profile's id, handed to the [`AdapterFactory`].
    pub profile: String,
    /// What the thread's notice calls where it went (`Local Model Server on NAS`).
    pub label: String,
}

/// How long a state-changing tool step may run before its hook query must have arrived.
const CANARY_GRACE: Duration = Duration::from_secs(8);

/// Proves agy's approval hook for one launch ([`crate::hook_config::check_target`]); run off the
/// main thread before every agy process that would get `--dangerously-skip-permissions`.
pub(crate) type HookCheck =
    std::sync::Arc<dyn Fn(&crate::hook_config::HookTarget) -> Result<(), String> + Send + Sync>;

/// The real launch proof. Under test it accepts everything unless the test installed its own
/// (as [`Inner::home`] reads no real home): a test session must never read this machine's
/// `~/.gemini`. Tests of the proof itself install the real check with [`set_test_hook_check`].
fn default_hook_check() -> HookCheck {
    #[cfg(test)]
    {
        TEST_HOOK_CHECK
            .with(|check| check.borrow().clone())
            .unwrap_or_else(|| std::sync::Arc::new(|_| Ok(())))
    }
    #[cfg(not(test))]
    {
        std::sync::Arc::new(crate::hook_config::check_target)
    }
}

#[cfg(test)]
thread_local! {
    /// Each test runs on its own thread, so this never leaks between tests.
    static TEST_HOOK_CHECK: RefCell<Option<HookCheck>> = const { RefCell::new(None) };
}

/// The check every session this test thread creates from now on runs before a hooked agy start.
#[cfg(test)]
fn set_test_hook_check(check: HookCheck) {
    TEST_HOOK_CHECK.with(|slot| *slot.borrow_mut() = Some(check));
}

/// An agy process waiting on its fresh hook proof: what was written to it meanwhile, in order,
/// and the user messages behind those writes, as the user wrote them: a start that ends without
/// a process (refused, failed to spawn, torn down) queues them again rather than dropping them.
struct PendingStart {
    generation: u64,
    writes: Vec<String>,
    prompts: Vec<QueuedPrompt>,
    /// Sub-agent news riding on those messages: settled once the writes reach a process, given
    /// back (by being dropped) when they never do.
    news: Vec<TakenNews>,
    /// A scheduled prompt rode in `writes`: if the hook check fails, cancel it rather than
    /// sending an unattended turn into a hookless process.
    has_scheduled: bool,
}

fn delegation_redirect_names(spec: &SpawnSpec) -> Vec<String> {
    use agent_core::delegation::agy_guard::{CONFIG_REDIRECT_VARS, REDIRECT_VAR_PREFIX};
    let relevant =
        |name: &str| CONFIG_REDIRECT_VARS.contains(&name) || name.starts_with(REDIRECT_VAR_PREFIX);
    let mut names = std::env::vars_os()
        .map(|(name, _)| name.to_string_lossy().into_owned())
        .filter(|name| relevant(name) && !spec.unset.contains(name))
        .collect::<std::collections::BTreeSet<_>>();
    for (name, _) in &spec.env {
        if relevant(name) {
            names.insert(name.clone());
        }
    }
    names.into_iter().collect()
}

/// What a refused fresh hook proof changed, to be said once its hookless process has spawned.
struct RefusedHook {
    /// The socket taken from the session, dropped (closed) with the announcement: closing it
    /// may expire cards through the sink.
    socket: Option<ApprovalHandle>,
    mode_changed: Option<Mode>,
    text: String,
}

/// The HOME a process launched with `env` set after `unset` sees: the last HOME it sets, else
/// `inherited` (the app's) unless it unsets HOME.
fn launch_home(
    env: &[(String, String)],
    unset: &[String],
    inherited: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    env.iter()
        .rev()
        .find(|(name, _)| name == "HOME")
        .map(|(_, value)| PathBuf::from(value))
        .or_else(|| {
            (!unset.iter().any(|name| name == "HOME"))
                .then(|| inherited.map(PathBuf::from))
                .flatten()
        })
}

/// The hooked tool names a started item of this kind can be. `None`: not watched (see
/// [`Inner::watch_tool_step`]).
fn canary_tools(kind: ItemKind) -> Option<&'static [&'static str]> {
    match kind {
        ItemKind::Command => Some(&[
            "run_command",
            "send_command_input",
            "manage_task",
            "schedule",
        ]),
        ItemKind::FileChange => Some(&[
            "replace_file_content",
            "multi_replace_file_content",
            "write_to_file",
            "edit_file",
            "sed_file",
            "notebook_edit",
        ]),
        ItemKind::McpTool => Some(&["call_mcp_tool"]),
        ItemKind::Subagent => Some(&[
            "start_subagent",
            "invoke_subagent",
            "define_subagent",
            "browser_subagent",
            "manage_subagents",
            "send_message",
        ]),
        ItemKind::WebSearch => Some(&["search_web", "read_url_content"]),
        ItemKind::FileRead
        | ItemKind::Tool
        | ItemKind::UserMessage
        | ItemKind::AssistantMessage
        | ItemKind::Reasoning => None,
    }
}

/// The tool a started step names (the adapter records the step's own tool name in its input),
/// when it is one of the `tools` its kind is watched for.
fn step_tool(input: Option<&serde_json::Value>, tools: &[&str]) -> Option<String> {
    input
        .and_then(|i| i.get("tool_name"))
        .and_then(serde_json::Value::as_str)
        .filter(|name| tools.contains(name))
        .map(str::to_owned)
}

/// Uses up the hook query that covers a step: one for its own tool when it names one, else one
/// for any tool of its kind.
fn consume_for_step(approval: &ApprovalHandle, exact: Option<&str>, tools: &[&str]) -> bool {
    match exact {
        Some(name) => approval.consume_query(&[name]),
        None => approval.consume_query(tools),
    }
}

/// Room assumed for the user's next prompt when budgeting a handoff, in budget units.
const HANDOFF_PROMPT_ALLOWANCE: usize = 2_048;

/// The most open `show_image` calls a session remembers (an agent may run a few at once).
const SHOW_IMAGE_CALLS_KEPT: usize = 16;

struct State {
    model: Option<String>,
    /// Reasoning effort of the running session (Claude `--effort`); `None` is the agent's own.
    effort: Option<String>,
    mode: Mode,
    running_turn: bool,
    alive: bool,
    commands: Rc<[AgentCommand]>,
    native_id: Option<String>,
}

/// An unacknowledged selection, kept separate from the model reported by the agent.
struct PendingModel {
    model: String,
    request: Option<String>,
    effort: Option<String>,
    previous_model: Option<String>,
    previous_effort: Option<String>,
    restarting: bool,
}

fn accepted_model_choice(driver: Driver, requested: Option<&str>, reported: &str) -> String {
    let alias = requested.filter(|choice| {
        driver == Driver::Claude
            && (*choice == "default"
                || matches!(*choice, "opus" | "sonnet" | "haiku")
                    && agent_core::catalog::family_of(reported) == *choice)
    });
    alias.unwrap_or(reported).to_owned()
}

/// An open approval a rule can describe: the call, the working directory its rule is judged in,
/// and the folder its card offered for "Allow for session" (pinned against a later re-resolve).
type PendingRule = (crate::always_allow::Action, Option<String>, Option<PathBuf>);

/// How long whoever asked for a control's answer itself waits for it.
const REPLY_WAITS: Duration = Duration::from_secs(30);

struct Inner {
    /// Settings changes are adopted by a resumed Local generation at the next prompt boundary.
    pending_local_context:
        RefCell<Option<Result<agent_core::local_context::LocalLaunchContext, String>>>,
    /// A pending Local context waits for this delegation root's sub-agents (said once).
    local_context_held: Cell<bool>,
    adapter: RefCell<Box<dyn Adapter>>,
    open: RefCell<OpenSession>,
    /// Writes are queued to the store writer (never run on this thread); the reads that need
    /// this session's own writes go through its barrier ([`StoreHandle::read`]).
    store: StoreHandle,
    thread: ThreadId,
    provider_thread: RefCell<ProviderThreadId>,
    sink: EnvelopeSink,
    /// Cleared (never re-set) when the canary proves the hook is not gating agy.
    approval: RefCell<Option<ApprovalHandle>>,
    /// Why agy has no socket although its hook is installed (see [`Approval`]); said in the
    /// notice instead of "install the hook".
    unbound: RefCell<Option<String>>,
    /// How long a tool step may wait for its hook query to show up.
    canary_grace: Cell<Duration>,
    /// Tool item ids a hook refused before they ran (`ItemStatus::Declined`): the canary lets
    /// them off, and only them.
    canary_cancelled: RefCell<HashSet<String>>,
    /// The fresh proof every hooked agy start waits on (see [`Inner::start_process`]).
    hook_check: RefCell<HookCheck>,
    /// The agy start waiting on that proof, if any.
    starting: RefCell<Option<PendingStart>>,
    factory: RefCell<Option<AdapterFactory>>,
    /// The profile the next [`Inner::switch`] moves the thread to ([`ChatSession::switch_to`]);
    /// taken by that switch.
    switch_target: RefCell<Option<SwitchTarget>>,
    /// The profile the installed agent was launched on by a switch ([`AgentLaunch::profile`]);
    /// `None` for the thread's own. Replaced at every install, rollbacks included.
    launched_profile: RefCell<Option<String>>,
    /// The model server the installed agent was launched on ([`AgentLaunch::server`]); replaced
    /// at every install, rollbacks included.
    launched_server: RefCell<Option<agent_core::provider::ModelProvider>>,
    /// The profile the installed agent was launched on is free to run ([`AgentLaunch::free`]):
    /// its turns are stamped free. Replaced at every install, rollbacks included.
    launched_free: Cell<bool>,
    /// Whether a switch to agy now would get its approval hook (the window's cached proof). Only
    /// says so before the switch; the launch itself proves the hook as always.
    agy_can_ask: RefCell<Option<Rc<dyn Fn() -> bool>>>,
    launch_env: RefCell<LaunchEnv>,
    proc: RefCell<Option<AgentProcess>>,
    /// Holds back what of the streamed text could still be part of a secret ([`Self::emit_in`]).
    live: RefCell<LiveGate>,
    state: RefCell<State>,
    /// A rendered, redacted handoff the new agent has not confirmed yet. Stored as
    /// `Event::HandoffSeeded` too, so a restart re-arms it; spent only by a completed turn.
    pending_handoff: RefCell<Option<Handoff>>,
    answer_adopting: Cell<bool>,
    /// The pending handoff went out with the prompt now running: not sent again unless that turn
    /// ends without completing.
    handoff_in_flight: Cell<bool>,
    /// Which turn the prompt carrying the handoff is in, while it is in flight
    /// ([`handoff_turn_end`]).
    handoff_turn: Cell<HandoffTurn>,
    /// The `result` being read ends a turn Claude ran itself for a finished background task
    /// (`origin.kind` "task-notification"), not one a prompt of ours started.
    turn_from_task: Cell<bool>,
    /// The agent a switch left, until the new one reports a session (see [`Previous`]).
    rollback: RefCell<Option<Previous>>,
    /// The thread's model was retired by its agent: the next prompt first moves to this one.
    retired: RefCell<Option<RetiredModel>>,
    /// The model the thread was last SET to (an alias where the agent has one), as opposed to the
    /// resolved id its events report: what is stored and what retirement is judged on.
    selected: RefCell<Option<String>>,
    pending_model: RefCell<Option<PendingModel>>,
    /// The hook already enforces this mode; only agy's process restart waits for the turn.
    deferred_mode: Cell<Option<Mode>>,
    ctl_seq: Cell<u64>,
    /// Whoever asked for a control's answer itself, by its id: that answer goes only there. `None`
    /// once it was given up on: what still comes is dropped, never shown to anyone else.
    control_replies: RefCell<HashMap<String, Option<crate::chat::ControlReply>>>,
    /// Bumped on every (re)start and stop: callbacks of an older process are ignored.
    generation: Cell<u64>,
    /// Deliberate teardown must not dispatch queued work from its closing envelopes.
    stopping: Cell<bool>,
    /// Retirement can switch agents while dispatching; that switch must not pop another prompt.
    dispatching_queue: Cell<bool>,
    /// Nested envelopes finish reaching the view before a queued prompt can start.
    delivering: Cell<bool>,
    queued_dispatch_pending: Cell<bool>,
    /// Bumped when the adapter is replaced (a switch to another agent, a rollback); unlike
    /// `generation`, a restart of the same agent keeps it. A side process (agy's usage or model
    /// list) that finishes after a switch is answered with an error, never fed to the new agent.
    adapter_epoch: Cell<u64>,
    /// The mode the user last chose. The running mode can differ (agy without its hook cannot
    /// ask), and a switch to an agent that can honour it goes back to it.
    wanted_mode: Cell<Mode>,
    /// The user's last choice other than [`Mode::Bypass`]: what is stored, and what a switch to
    /// another agent goes back to, since dangerous permissive mode never outlives its agent.
    safe_mode: Cell<Mode>,
    /// Open Claude and Codex approvals a rule can describe: the call and the working directory
    /// its rule is judged in (`None`: relative paths never resolve), by request id, so "Allow for
    /// session" / "Always allow" can record it.
    pending_rules: RefCell<HashMap<String, PendingRule>>,
    local_mcp_proposals: RefCell<
        HashMap<
            String,
            (
                crate::always_allow::Rule,
                Decision,
                agent_core::local_mcp::ApprovalStamp,
            ),
        >,
    >,
    /// This thread's session rules, each tagged with its agent; shared with agy's approval
    /// server, kept through a same-agent restart, cleared by a cross-agent switch.
    session_rules: crate::approval_server::SessionRules,
    /// The Always rules ([`crate::always_allow::path`]), cached and re-read when the file
    /// changes; `None` offers no "Always".
    saved_rules: RefCell<Option<crate::always_allow::StoreCache>>,
    /// The unusable-rules-file notice was already shown in this thread.
    rules_blocked_noticed: Cell<bool>,
    /// Queued user prompts submitted while a turn is already running.
    queued_prompts: RefCell<std::collections::VecDeque<QueuedPrompt>>,
    /// Already published input held when a startup retry waits for root rebinding. Its text
    /// already includes any handoff, so it must not enter the ordinary prompt builder again.
    held_retries: RefCell<std::collections::VecDeque<Sent>>,
    launch_facts: RefCell<Option<DelegationLaunchFacts>>,
    weak_self: RefCell<Option<std::rc::Weak<Inner>>>,
    prompt_in_flight: Cell<bool>,
    /// Schedule id of the active scheduled-prompt turn, if any.
    active_schedule: RefCell<Option<String>>,
    /// Schedule ids interrupted by Stop, preserved until taken by the scheduler.
    stopped_schedules: RefCell<Vec<String>>,
    /// Last step index enriched with thinking from Antigravity transcript, avoiding repeated disk reads,
    /// and whether that read was an image read's final one ([`AgyEnrichJob::media`]).
    last_enriched_step: Cell<Option<(u64, bool)>>,
    /// A new Codex thread id and its provider thread, not stored until a turn on it produces an
    /// item or completes: Codex has no rollout before that, so a stored id could not be resumed.
    provisional_native: RefCell<Option<(ProviderThreadId, String)>>,
    /// The process generation whose agy transcript read is in flight (off the main thread).
    /// Lines that arrive meanwhile wait in `agy_hold`, so the adapter still sees them in order.
    agy_reading: Cell<Option<u64>>,
    agy_hold: RefCell<std::collections::VecDeque<(String, bool)>>,
    /// The bytes of the lines in `agy_hold`, bounded by [`AGY_HOLD_BYTES`].
    agy_hold_bytes: Cell<usize>,
    /// The step the read in flight is for, with the read's ticket: whichever of its answer, its
    /// deadline or a full hold comes first takes it, and the others find nothing to do.
    agy_job: RefCell<Option<(u64, AgyEnrichJob)>>,
    agy_ticket: Cell<u64>,
    /// Reads still running on a worker, answered in time or not. At [`AGY_MAX_READS`] no more
    /// are started, so a wedged disk cannot fill the blocking pool or delay every step.
    agy_reads: Cell<u32>,
    agy_reader: RefCell<AgyReader>,
    agy_deadline: Cell<Duration>,
    /// An exit that arrived during that read; handled once the held lines are in.
    agy_deferred_exit: Cell<Option<(u64, Option<i32>)>>,
    /// How long a Claude permission request may wait for the user before it is denied (agy's
    /// socket has the same bound). Injectable for tests.
    approval_deadline: Cell<Duration>,
    /// Claude's `--thinking-display summarized` for the running process.
    thinking: ThinkingFlag,
    /// User input written before Claude's init, retained only for the thinking-flag retry.
    pre_init_prompts: RefCell<Vec<Sent>>,
    /// Tool images shown in the running turn ([`agent_core::attachment::MAX_PER_TURN`]): a
    /// count of its own for each turn, so an image stored late counts in the turn it came in.
    turn_images: RefCell<Rc<Cell<usize>>>,
    /// The open calls to our own `show_image`, by item id, oldest first: where the images such
    /// a call shows go ([`ChatSession::show_agent_images`]).
    show_image_calls: RefCell<std::collections::VecDeque<String>>,
    /// Each top-level reply's text while it is open, for the local images it names.
    reply_texts: RefCell<std::collections::HashMap<String, String>>,
    /// Queued messages with images the user was told this agent cannot take, so it is said once.
    image_waits_told: RefCell<std::collections::HashSet<String>>,
    /// Open Codex permission requests, by request id: what the answer may be (see
    /// [`Inner::gate_codex_permissions`]). Never a rule.
    codex_permissions: RefCell<HashMap<String, PermissionCard>>,
    /// What Codex was allowed for its session (`scope: "session"`), said plainly; held by the
    /// app-server process, so forgotten when it ends.
    codex_grants: RefCell<Vec<String>>,
    /// Codex permission cards whose targets are being checked on disk (`hold_codex_permissions`).
    held_permissions: RefCell<HashSet<String>>,
    /// A Codex permission card shown again under a new id: adapter id → the id shown.
    codex_shown: RefCell<HashMap<String, String>>,
    /// Where session grants let Codex write (resolved), for later rename checks.
    codex_grant_paths: RefCell<Vec<PathBuf>>,
    /// Where this turn's grants let Codex write (resolved); cleared when the turn ends.
    codex_turn_grant_paths: RefCell<Vec<PathBuf>>,
    /// What the current turn said, for the quick replies offered when it completes.
    reply_turn: RefCell<reply_questions::ReplyTurn>,
    // ---- delegation ----
    /// A bound root's or a supervised child's delegation hooks.
    hooks: Option<Rc<dyn DelegationHooks>>,
    /// A supervised child's gate, publication boundary and fixed task mode.
    child: Option<ChildPolicy>,
    /// The child's sandboxed commands were withdrawn from its adapter (for good).
    sandbox_withdrawn: Cell<bool>,
    /// The contract's process generation: bumped only when a process starts (unlike
    /// `generation`, which a stop bumps too).
    process_generation: Cell<u64>,
    /// The last process generation closed out (`process_stopping` runs once per generation).
    stopped_generation: Cell<u64>,
    /// Every started generation's exit watch, dropped only once it reports `Exited`.
    watches: RefCell<Vec<(u64, ExitWatch)>>,
    /// A rebind stopped the process: nothing starts one until `rebind_start`.
    rebinding: Cell<bool>,
    /// Why agy runs in dangerous permissive mode whatever the chosen mode (no hook gates it);
    /// `None`: it does not. Worked out again at every start (`launch_spec`), and set in place
    /// when the canary finds the hook not gating a running process.
    forced: RefCell<Option<String>>,
    /// The view has been told `forced` once: the first launch always says it, so a reopened
    /// thread whose stored history was forced is unlocked when its agent is not.
    forced_told: Cell<bool>,
    /// Tool steps of this process seen without a hook query while its hook still proved
    /// installed: the second one forces the process.
    canary_misses: Cell<u32>,
    /// Restarts made in a row after the agent exited on its own with a failure; reset once a
    /// started agent reports its session.
    crash_restarts: Cell<u32>,
    /// This process was interrupted (agy exits after one): its exit is not a crash.
    interrupted: Cell<bool>,
    /// The native id of the running turn (Codex), which a delegated steer is pinned to.
    native_turn: RefCell<Option<String>>,
    /// Open approval requests by the id the view knows them by, so revocation can end them.
    open_approvals: RefCell<Vec<String>>,
    /// Provider workers (Codex sub-agents) the agent last listed as still active: they run in
    /// the agent's process, so stopping it to save memory would end them.
    active_workers: Cell<usize>,
    /// Background tasks most recently reported by the agent process.
    background_tasks: Cell<usize>,
    /// Original tool/input for a final authority check immediately before answering a card.
    approval_inputs: RefCell<HashMap<String, (String, serde_json::Value)>>,
    /// Requests a child's gate let through only as a card with no grant (`AskOnly`).
    ask_only: RefCell<HashSet<String>>,
    /// The worker this session is (a root principal or a child), named by the supervisor; the
    /// recipient of every delegated message it is given.
    worker: RefCell<Option<agent_core::delegation::WorkerId>>,
    /// This launch consumed a prepared binding; same-name user MCP servers confer no trust.
    bound_generation: Cell<bool>,
    /// The process generation a binding was taken for whose process has not spawned yet. A
    /// start that ends without one releases the binding (`DelegationHooks::launch_abandoned`).
    unspawned_binding: Cell<Option<u64>>,
    /// Set while a busy switch or restart stops the process and carries its unfinished task to
    /// the next one itself (the handoff and the continuation): a message still waiting in a
    /// start that never spawned is part of that task, so it is not also queued again.
    carrying_task: Cell<bool>,
    /// The stored messages such a switch took over, held until its continuation is sent (they
    /// are in the transcript its handoff carries). A switch that sends none (it rolled back, or
    /// the replacement is not running) queues them again.
    carried_unsent: RefCell<Vec<QueuedPrompt>>,
    /// Set while a switch waits, off the main thread, for the store writer before it reads the
    /// thread to hand it on ([`Inner::with_thread_handoff`]): prompts queue for the new process
    /// meanwhile, and neither a wake nor a suspension cuts in.
    switch_reading: Cell<bool>,
    /// Bumped by every switch and every stop: a read finishing under an older value is
    /// overtaken and goes no further.
    switch_serial: Cell<u64>,
    /// The agent the waiting switch goes to.
    switch_to: Cell<Option<Driver>>,
    /// A waiting switch was dropped with messages queued for its new agent
    /// (`QueuedPrompt::for_switch`): the queue is held, with a notice, until the user writes
    /// again or takes them back, so they never go to the old agent unasked.
    switch_held: Cell<bool>,
    /// The thread is closing ([`ChatSession::shutdown`]): a switch it drops says nothing.
    closing: Cell<bool>,
    /// Bumped by every rollback of a switch's new agent to the old one (`roll_back`).
    rollbacks: Cell<u64>,
    /// A switch installed its new agent, which has not reported that it started (no session
    /// or turn yet): what was written for it may go to it, and stays marked until it starts.
    switch_confirming: Cell<Option<Driver>>,
    /// That agent rolled back before it started: the marked messages are held, with a notice,
    /// once they are back in the queue ([`Inner::announce_failed_switch`]).
    switch_failed: Cell<Option<Driver>>,
    /// Set while [`Inner::suspend`] stops the process: its exit is not the thread's news, so the
    /// adapter's exit envelopes reach neither the view nor the store.
    quiet_exit: Cell<bool>,
    /// The process was suspended and nothing has started since: the next start is a resume the
    /// user did not ask for, so a delegation rebind around it says nothing.
    suspended: Cell<bool>,
    /// The current process generation is up: its adapter accepted the handshake's answer
    /// ([`Adapter::handshake_answered`]), or it reported its session or started a turn.
    /// Presentation only (reset by every start).
    reported: Cell<bool>,
    /// The current start resumes a suspended process: the header says "Resuming…" until it
    /// is up. Presentation only.
    resuming: Cell<bool>,
    /// The [`crate::chat::Lifecycle`] last given to `lifecycle_listener`.
    lifecycle_told: Cell<crate::chat::Lifecycle>,
    /// Told whenever the lifecycle changes, with or without an envelope (a silent handshake
    /// answer, a suspension). Set by the window; it must not call back into the session
    /// synchronously.
    lifecycle_listener: RefCell<Option<crate::chat::LifecycleListener>>,
    /// The native session has a conversation an agent can resume: this process was started
    /// resuming one, or a turn completed on it after a prompt was sent to it. A session id alone
    /// (a fresh start, Claude's prompt-less init turn) may name no transcript yet.
    has_conversation: Cell<bool>,
    /// The running process has taken a prompt (reset by every start).
    prompted: Cell<bool>,
    /// Whom to tell, once, that nothing blocks a wake any more
    /// ([`ChatSession::when_unblocked`]), and whether a look is queued.
    unblocked: RefCell<Option<Box<dyn FnOnce()>>>,
    unblock_look_queued: Cell<bool>,
    /// The user stopped this root (Stop, with or without a delegation supervisor): no sub-agent
    /// news wakes it, and no usage-limit continuation starts, until the user speaks again.
    wakes_held: Cell<bool>,
    /// Sub-agent news the supervisor holds for the user while this root is in dangerous
    /// permissive mode ([`delegated::HeldNews`]).
    held_news: RefCell<Option<Rc<dyn delegated::HeldNews>>>,
    /// The start generation whose process reported its native session (`Event::SessionStarted`):
    /// a Codex prompt to that live process is written at once, never held in the adapter's own
    /// queue. Cleared by every start and every teardown.
    provider_session_up: Cell<Option<u64>>,
    /// The window waits for this thread's usage limit to reset (`continue_after_limit`): sub-agent
    /// news does not wake it meanwhile; only the continuation starts a turn. Cleared by the window
    /// (which ends its wait once a switch's new agent is up) and by the agent working again
    /// ([`agent_core::limit_wait::limit_over`]); never by a switch alone, which may roll back.
    limit_waiting: Cell<bool>,
    /// The continuation a busy switch owes its task ([`SwitchContinuation`]).
    switch_continuation: RefCell<Option<SwitchContinuation>>,
    /// Bumped by every switch: a continuation an older switch armed is never sent.
    switch_revision: Cell<u64>,
    /// A delegation root's rebind is about to stop the running turn for a switch
    /// ([`ChatSession::note_switch_interrupts_turn`]): the switch that follows continues it, though
    /// no turn runs by then. Taken by the next switch; a turn that ends on its own clears it.
    switch_interrupted: Cell<bool>,
    /// The next switch to this agent continues the thread though no turn runs: "Continue in" after
    /// a usage limit ([`ChatSession::continue_after_switch_to`]). Taken by the next switch.
    continue_on_switch_to: Cell<Option<(Driver, u64)>>,
    /// Bumped by every "Continue in", which it names.
    continue_armed: Cell<u64>,
    /// Bumped whenever the agent works again on its own ([`ChatSession::work_epoch`]).
    work_epoch: Cell<u64>,
    /// The folder on another machine this thread's agent runs in, through `ssh`: fixed for the
    /// session's life. `None`: a local thread.
    remote: Option<RemoteLaunch>,
    /// Asked before every remote process: is its machine still listed.
    host_check: Option<HostCheck>,
    /// The last lines the current remote `ssh` wrote to standard error (bounded, raw; redacted
    /// when read), for why it failed.
    remote_stderr: RefCell<std::collections::VecDeque<String>>,
    /// The last remote `ssh` stopped at something only a person can answer (a host key, a
    /// password): taken once by the window, which offers a terminal page there.
    remote_needs_terminal: Cell<bool>,
    /// Codex permission requests of a remote session, which can only be denied: an Allow sent
    /// for one is answered Deny.
    remote_deny_only: RefCell<HashSet<String>>,
    /// The thread has said that its remote agent reported dangerous permissive mode and was put
    /// back in a safe one ([`REMOTE_BYPASS_REPORTED`]): said once a session.
    remote_bypass_told: Cell<bool>,
}

/// What a thread on another machine starts its agent with: the folder there and what the probe
/// found (the CLI's absolute path and a login shell's `PATH`). Every process of the session is
/// [`agent_core::remote::ssh_chat_argv`] of these, with nothing of this machine's environment,
/// profile or delegation binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteLaunch {
    pub folder: agent_core::remote::RemoteFolder,
    pub probe: agent_core::remote::RemoteProbe,
}

/// Whether a machine may be reached now: `Ok` while it is listed in Settings
/// ([`agent_core::remote::listed`]), else why not. Asked before every process of a remote
/// session (its first, a crash restart, an idle resume, a mode or model respawn), so removing a
/// machine stops every later connection to it.
pub type HostCheck = Rc<dyn Fn(&str) -> Result<(), String>>;

/// The most of a remote session's `ssh` standard error kept, in lines and bytes a line: what
/// says why ssh failed (a host key, a refused login), read once it exits.
const REMOTE_STDERR_LINES: usize = 20;
const REMOTE_STDERR_LINE_BYTES: usize = 512;

#[cfg(test)]
thread_local! {
    /// The `ssh` a test's remote session runs in place of the real one (a recording fake), so
    /// no test ever connects anywhere. Each test runs on its own thread.
    static TEST_SSH: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// The program a remote session's `ssh` runs: `ssh` on `PATH`, or a test's fake. A test that
/// set none gets `false`, which exits at once: no test can reach a real `ssh` by mistake.
fn ssh_program() -> String {
    #[cfg(test)]
    {
        TEST_SSH
            .with(|ssh| ssh.borrow().clone())
            .unwrap_or_else(|| "false".to_owned())
    }
    #[cfg(not(test))]
    {
        "ssh".to_owned()
    }
}

/// A remote session's process: the local `ssh` running the adapter's `argv` there
/// ([`agent_core::remote::ssh_chat_argv`], the probed CLI in place of the program), in the app's
/// own environment minus `unset` (the configured `clear_env`) and every variable the app keeps
/// from agents, plus nothing: no profile env file, no model provider, no key file, no approval
/// socket, no delegation binding. No local working directory: the folder is the remote `cd`. An
/// argv that cannot be built is empty, which refuses the spawn.
fn remote_spec(remote: &RemoteLaunch, argv: &[String], unset: &[String]) -> SpawnSpec {
    let args = argv.get(1..).unwrap_or_default();
    let argv = match agent_core::remote::ssh_chat_argv(&remote.folder, &remote.probe, args) {
        Ok(mut argv) => {
            argv[0] = ssh_program();
            argv
        }
        Err(why) => {
            warn!(%why, "a remote agent's command line could not be built");
            Vec::new()
        }
    };
    let mut unset = unset.to_vec();
    for name in agent_core::delegation::env::STRIP_ON_SPAWN
        .iter()
        .copied()
        .chain([
            agent_core::approval::ENV_SOCKET,
            crate::approval_server::ENV_HOOK_BIN,
        ])
    {
        if !unset.iter().any(|u| u == name) {
            unset.push(name.to_owned());
        }
    }
    SpawnSpec {
        argv,
        cwd: None,
        env: Vec::new(),
        unset,
        key_file: Default::default(),
    }
}

/// Which value of `event` a remote agent reported that could not go on its command line again
/// ([`agent_core::remote::plain_arg`]): a session id or a model.
fn remote_unplain_field(event: &Event) -> Option<&'static str> {
    let plain = agent_core::remote::plain_arg;
    match event {
        Event::SessionStarted {
            native_id, model, ..
        } => {
            if !plain(native_id) {
                Some("session id")
            } else if model.as_deref().is_some_and(|m| !plain(m)) {
                Some("model")
            } else {
                None
            }
        }
        Event::ModelChanged { model } if !plain(model) => Some("model"),
        _ => None,
    }
}

/// Why a thread on another machine refuses a switch to another agent or profile.
pub(crate) const REMOTE_SWITCH_REFUSED: &str = "A thread on another machine keeps its agent: \
    start a new thread there for another agent.";

/// Why a thread on another machine refuses dangerous permissive mode.
pub(crate) const REMOTE_NO_BYPASS: &str = "Dangerous permissive mode is not available for a \
    thread on another machine: its approval cards are the only check on what it does there.";

/// Said once when an agent on another machine reports it entered dangerous permissive mode on its
/// own (its own settings there, say): the thread keeps a safe mode and tells the agent so.
pub(crate) const REMOTE_BYPASS_REPORTED: &str = "The agent on the other machine reported \
    dangerous permissive mode; this thread keeps a safe mode there and asked the agent to return \
    to it.";

/// The warning on a Codex permission card from another machine.
const REMOTE_PERMISSIONS: &str = "Codex asks for these permissions on another machine, where \
    this app cannot check what they reach, so they can only be denied.";

/// Said, not stored, in place of an image an agent on another machine viewed from a file.
const REMOTE_TOOL_IMAGE: &str = "The agent viewed an image file on the other machine; it is not \
    shown here, since the file is there.";

/// Installs the fake `ssh` every remote session this test thread starts from now on runs.
#[cfg(test)]
pub(crate) fn set_test_ssh(program: &str) {
    TEST_SSH.with(|ssh| *ssh.borrow_mut() = Some(program.to_owned()));
}

/// The one continuation a busy switch sends its new process, once two things are true, in
/// either order: the handoff is prepared (the switch read the thread and made the new process its
/// own) and nothing holds the process any more (no delegation rebind, or `rebind_start` ran).
/// Whichever comes second sends it, once. A later switch drops it, and a turn that ends on its
/// own before the handoff is prepared drops it too (nothing is left to continue).
struct SwitchContinuation {
    /// The switch it belongs to (`switch_revision`).
    revision: u64,
    /// The agent it continues on.
    driver: Driver,
    prepared: bool,
    ready: bool,
}

/// What the session decided about one Codex permission request, keyed by the id the view knows
/// it by.
#[derive(Debug, Clone)]
struct PermissionCard {
    /// The adapter's request id (the card's own id, unless it was shown again).
    wire: String,
    /// The card as the adapter sent it, before any narrowing: what is checked again.
    original: Envelope,
    /// What the disk check found when the card was shown; an answer is sent only if a fresh
    /// check finds the same.
    verdict: codex_policy::Verdict,
    /// An answer is being checked again.
    checking: bool,
    /// How many times the card was shown again.
    round: u32,
    /// Allow (this turn) may be sent: the card showed the request exactly.
    allow: bool,
    /// Allow for session may be sent: nothing it reaches is too broad or sensitive.
    session_allowed: bool,
    /// Why Allow for session is not offered, when it is not.
    warning: Option<String>,
    /// What the request grants, for the session-grant notice.
    summary: String,
}

/// Whether the running Claude process got `--thinking-display summarized`, and how it took it.
/// The flag is hidden, so a CLI that refuses it at start is retried once without it.
#[derive(Default)]
struct ThinkingFlag {
    /// The running process was started with the flag.
    passed: Cell<bool>,
    /// It said on stderr that it does not take the flag.
    refused: Cell<bool>,
    /// The one retry without the flag was spent: this thread never passes it again.
    retried: Cell<bool>,
    /// The running process sent its `init`: it started, so a later exit is not the CLI refusing
    /// the flag at start.
    init_seen: Cell<bool>,
}

struct QueuedPrompt {
    item_id: String,
    text: String,
    /// The images sent with it; they wait with it, and go back to the composer with it.
    images: Vec<PromptImage>,
    stored: bool,
    /// Written while a switch waited to read the thread: meant for its new agent, so held if
    /// the switch does not go ahead ([`Inner::hold_for_switch`]).
    for_switch: bool,
}

struct Sent {
    text: String,
    handoff: Option<Handoff>,
    images: Vec<PromptImage>,
}

/// The session's machinery at work ([`Inner::work_in_flight`]), with the words each check
/// that waits for it uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InFlight {
    Starting,
    Stopping,
    Rebinding,
    Delivering,
    SendingQueue,
    QueueDue,
    Switching,
}

impl InFlight {
    /// A blocker-list entry: whether `work` is under way, and its reason in `words`.
    fn reason(work: Option<Self>, words: fn(Self) -> &'static str) -> (bool, &'static str) {
        (work.is_some(), work.map_or("", words))
    }

    fn wake_reason(self) -> &'static str {
        match self {
            Self::Starting => "the agent is starting",
            Self::Stopping => "the agent is stopping",
            Self::Rebinding => "a rebind is under way",
            Self::Delivering => "an event is being delivered",
            Self::SendingQueue => "the queue is being sent",
            Self::QueueDue => "the queue is due",
            Self::Switching => "a switch is reading the thread",
        }
    }

    fn suspend_reason(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Stopping => "stopping",
            Self::Rebinding => "rebinding",
            Self::Delivering => "delivering",
            Self::SendingQueue => "dispatching the queue",
            Self::QueueDue => "a queued dispatch",
            Self::Switching => "switching",
        }
    }
}

struct ScopedFlag<'a> {
    flag: &'a Cell<bool>,
    previous: bool,
}

impl<'a> ScopedFlag<'a> {
    fn set(flag: &'a Cell<bool>) -> Self {
        Self {
            flag,
            previous: flag.replace(true),
        }
    }
}

impl Drop for ScopedFlag<'_> {
    fn drop(&mut self) {
        self.flag.set(self.previous);
    }
}

/// The mode a session keeps as the user's. agy without its approval hook runs forced into
/// dangerous permissive mode whatever this says (`Inner::forced`): the chosen mode is kept, not
/// narrowed, so it applies again as soon as a start proves the hook.
fn effective_mode(_hookless_agy: bool, wanted: Mode) -> Mode {
    wanted
}

/// Whether `mode` is no wider than a supervised child's fixed task mode `ceiling`: Plan, then
/// Ask, then Accept edits. Dangerous permissive mode is never within any child's.
fn mode_within(mode: Mode, ceiling: Mode) -> bool {
    fn rank(mode: Mode) -> u8 {
        match mode {
            Mode::Plan => 0,
            Mode::Ask => 1,
            Mode::AcceptEdits => 2,
            Mode::Bypass => 3,
        }
    }
    mode != Mode::Bypass && rank(mode) <= rank(ceiling)
}

/// Why agy has no approval socket when its hooks file has not been checked yet (a switch to agy
/// before the first check finished). Not "not installed": that is not known yet.
pub(crate) const HOOK_NOT_CHECKED: &str = "the approval hook has not been checked yet";

/// What agy does, said in every notice about it.
const HOOKLESS_STILL: &str = "It runs in dangerous permissive mode: it runs commands and edits \
                              files without asking you first, whatever mode you choose, and the \
                              mode picker stays locked on it.";

/// Why agy runs forced into dangerous permissive mode when no other reason is known.
const FORCED_NO_HOOK: &str = AGY_PERMISSIVE_ONLY;

/// agy runs in dangerous permissive mode only: the app binds it no approval hook.
pub(crate) const AGY_PERMISSIVE_ONLY: &str = "Antigravity runs only in dangerous permissive mode";

/// The notice for agy: it never asks before acting. (`_unbound`, the old hook's reason, no
/// longer changes what is said: there is no hook to install or fix.)
fn hookless_text(_unbound: Option<&str>) -> String {
    format!("Antigravity cannot ask you before acting. {HOOKLESS_STILL}")
}

/// The most of a streaming reply kept to find the images its markdown names; an image named
/// past it stays text.
const REPLY_IMAGE_SCAN_BYTES: usize = 512 * 1024;

/// Appends as much of `more` as keeps `head` within [`REPLY_IMAGE_SCAN_BYTES`].
fn keep_reply_head(head: &mut String, more: &str) {
    let room = REPLY_IMAGE_SCAN_BYTES.saturating_sub(head.len());
    head.push_str(agent_core::text::truncate_bytes(more, room));
}

/// A transcript read for one agy `step_update` line: the parsed line and what to look up.
struct AgyEnrichJob {
    val: serde_json::Value,
    conv_id: String,
    step_index: u64,
    /// The finished step may be an image read (a file read with no output on stdout): its result,
    /// and the image agy gave its model, are only in the transcript, written about when the
    /// step finishes, so the read waits briefly for it ([`AGY_MEDIA_WAITS`]).
    media: bool,
}

/// Whether an agy `step_update` is a finished file read stdout gave no output for, as an image
/// read is (live, 2026-11-14: a text read says `42 lines, 6631 bytes`). Pure.
fn agy_may_be_image_read(step: &serde_json::Map<String, serde_json::Value>) -> bool {
    let info = step.get("tool_info");
    let name = step
        .get("tool_name")
        .or_else(|| info.and_then(|i| i.get("name")))
        .and_then(serde_json::Value::as_str);
    step.get("state").and_then(serde_json::Value::as_str) == Some("DONE")
        && matches!(name, Some("read_file" | "view_file"))
        && info
            .and_then(|i| i.get("output"))
            .is_none_or(serde_json::Value::is_null)
}

/// How many times, [`AGY_MEDIA_WAIT`] apart, an image read's transcript is read again for its
/// result's `media` line before the step is shown without an image.
const AGY_MEDIA_WAITS: u32 = 5;
const AGY_MEDIA_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

/// How long output waits for a transcript read before it is shown without what the transcript
/// adds. Well past a slow read plus the media waits; an exit held behind reads waits at most
/// [`AGY_MAX_READS`] of these.
const AGY_READ_DEADLINE: Duration = Duration::from_secs(3);
/// The most lines, and bytes of them, held behind one read; past either the read is given up
/// and everything held is shown. No line is dropped.
const AGY_HOLD_LINES: usize = 1024;
const AGY_HOLD_BYTES: usize = 8 * 1024 * 1024;
const AGY_MAX_READS: u32 = 2;

/// [`agy_transcript::read_step`], replaceable so a test can make a read late or never answer.
type AgyReader =
    std::sync::Arc<dyn Fn(&std::path::Path, &str, u64) -> agy_transcript::StepRecord + Send + Sync>;

/// One thread's chat backend. See the module docs.
pub struct ChatSession {
    inner: Rc<Inner>,
}

/// The store a session writes through, and the thread's active provider thread when its caller
/// has already read it (off the main thread, after the store writer's barrier).
pub struct SessionStore {
    pub handle: StoreHandle,
    /// `Some(None)`: the thread has none yet (one is created). `None`: not read; the session
    /// reads it itself, behind the barrier.
    pub provider: Option<Option<ProviderThreadId>>,
}

impl From<StoreHandle> for SessionStore {
    fn from(handle: StoreHandle) -> Self {
        Self {
            handle,
            provider: None,
        }
    }
}

impl From<Rc<Store>> for SessionStore {
    fn from(store: Rc<Store>) -> Self {
        StoreHandle::from(store).into()
    }
}

/// Where an agent's `show_image` call came in, taken before its files are read: another run or
/// turn may have begun by the time they are ([`ChatSession::show_agent_images`]).
pub struct ShownFrom {
    /// The item the call's invocation key names.
    exact: Option<String>,
    /// The call's item as far as it was known then.
    item: Option<String>,
    scope: Option<agent_core::delegation::scope::Scope>,
    /// The count of the turn it came in.
    used: Rc<Cell<usize>>,
}

impl ChatSession {
    /// Where a `show_image` call arriving now belongs; `exact`: the item its invocation key
    /// names.
    pub fn shown_from(&self, exact: Option<String>) -> ShownFrom {
        ShownFrom {
            item: self.inner.show_image_item(exact.clone()),
            exact,
            scope: self.inner.child_scope(),
            used: self.inner.turn_images.borrow().clone(),
        }
    }

    /// Shows images an agent's `show_image` call read (already stored) on that call's own tool
    /// item, persisted as [`Event::Attachments`]: the item its invocation key names when that is
    /// an open `show_image` call, else the newest open one
    /// ([`agent_core::delegation::correlation::show_image_item`]); once another run or turn has
    /// begun, only the item known when the call came in, in the run it came in. They count
    /// toward that turn's [`agent_core::attachment::MAX_PER_TURN`]; returns how many (the first
    /// ones) were shown, or why none could be when there is no call to show them on.
    pub fn show_agent_images(
        &self,
        from: ShownFrom,
        refs: Vec<agent_core::attachment::AttachmentRef>,
    ) -> Result<usize, String> {
        use agent_core::attachment::{MAX_PER_ITEM, MAX_PER_TURN};
        let inner = &self.inner;
        let same_turn = Rc::ptr_eq(&from.used, &inner.turn_images.borrow())
            && inner.child_scope() == from.scope;
        // The call's item may have been announced only while its files were read.
        let now = same_turn
            .then(|| inner.show_image_item(from.exact))
            .flatten();
        let item = now
            .or(from.item)
            .ok_or_else(|| "the tool call to show it on was not found".to_owned())?;
        let used = from.used.get();
        let room = MAX_PER_TURN.saturating_sub(used).min(MAX_PER_ITEM);
        let shown: Vec<_> = refs.into_iter().take(room).collect();
        let n = shown.len();
        if n > 0 {
            from.used.set(used + n);
            inner.emit_in(
                from.scope,
                Envelope::new(Event::Attachments { refs: shown }).item(item),
            );
        }
        Ok(n)
    }

    /// Starts the agent process and returns the live session.
    ///
    /// - `open` describes the process; its `approval_hook` field is overwritten from `approval`
    ///   (hook on only when there is a socket to export, one source for both).
    /// - The store's active provider thread for `thread` is used, or created from the adapter's
    ///   driver and `open.model` when there is none.
    /// - `approval` (agy): the socket exported to the process; envelopes for its requests flow
    ///   through this session.
    #[cfg_attr(not(test), allow(dead_code))] // exercised by tests; kept as API
    pub fn new(
        adapter: Box<dyn Adapter>,
        open: OpenSession,
        store: impl Into<SessionStore>,
        thread: ThreadId,
        sink: EnvelopeSink,
        approval: Option<ApprovalHandle>,
    ) -> Rc<Self> {
        Self::with_env(
            adapter,
            open,
            store,
            thread,
            sink,
            approval.ok_or(None),
            LaunchEnv::default(),
        )
    }

    /// [`Self::new`] with the profile's environment applied to every process it starts, and
    /// agy's approval as an [`Approval`] (so a socket that could not be bound says why).
    pub fn with_env(
        adapter: Box<dyn Adapter>,
        open: OpenSession,
        store: impl Into<SessionStore>,
        thread: ThreadId,
        sink: EnvelopeSink,
        approval: Approval,
        env: LaunchEnv,
    ) -> Rc<Self> {
        Self::build(
            adapter,
            open,
            store.into(),
            thread,
            sink,
            approval,
            env,
            SessionOptions::default(),
        )
    }

    /// A thread on another machine: its agent runs there through `ssh`
    /// ([`RemoteLaunch`]). No approval socket, no delegation hooks, no environment of this
    /// machine's but `env.unset` (what the local `ssh` must not inherit). Claude and Codex only:
    /// any other agent is refused with its reason, and nothing starts. `listed` is asked before
    /// every process: a machine no longer listed is refused, never connected to.
    #[allow(clippy::too_many_arguments)] // the session's parts, plus where and whether to go
    pub fn remote(
        adapter: Box<dyn Adapter>,
        open: OpenSession,
        store: impl Into<SessionStore>,
        thread: ThreadId,
        sink: EnvelopeSink,
        env: LaunchEnv,
        remote: RemoteLaunch,
        listed: HostCheck,
    ) -> Rc<Self> {
        Self::build_with(
            adapter,
            open,
            store.into(),
            thread,
            sink,
            Err(None),
            env,
            SessionOptions::default(),
            Some((remote, listed)),
        )
    }

    /// Takes whether the last remote `ssh` stopped at a host key or a login only a terminal page
    /// there can answer, with the machine and folder to open one on.
    pub fn take_remote_needs_terminal(&self) -> Option<(String, String)> {
        let remote = self.inner.remote.as_ref()?;
        self.inner.remote_needs_terminal.replace(false).then(|| {
            (
                remote.folder.alias().to_owned(),
                remote.folder.dir().to_owned(),
            )
        })
    }

    /// Whether this session's agent runs on another machine.
    pub fn is_remote(&self) -> bool {
        self.inner.remote.is_some()
    }

    /// [`Self::with_env`] with delegation options installed before the first process starts.
    #[allow(clippy::too_many_arguments)] // `with_env`'s seven, plus the options
    fn build(
        adapter: Box<dyn Adapter>,
        open: OpenSession,
        store: SessionStore,
        thread: ThreadId,
        sink: EnvelopeSink,
        approval: Approval,
        env: LaunchEnv,
        opts: SessionOptions,
    ) -> Rc<Self> {
        Self::build_with(
            adapter, open, store, thread, sink, approval, env, opts, None,
        )
    }

    /// [`Self::build`], on another machine when `remote` is given.
    #[allow(clippy::too_many_arguments)] // `build`'s eight, plus the remote folder
    fn build_with(
        mut adapter: Box<dyn Adapter>,
        mut open: OpenSession,
        store: SessionStore,
        thread: ThreadId,
        sink: EnvelopeSink,
        approval: Approval,
        env: LaunchEnv,
        mut opts: SessionOptions,
        remote: Option<(RemoteLaunch, HostCheck)>,
    ) -> Rc<Self> {
        let (remote, host_check) = match remote {
            Some((remote, check)) => (Some(remote), Some(check)),
            None => (None, None),
        };
        let SessionStore {
            handle: store,
            provider: known_provider,
        } = store;
        let driver = adapter.driver();
        // A remote agent's refusal (agy, the Local agent) stops it here, before any process.
        let remote_refused = remote
            .as_ref()
            .and_then(|_| agent_core::remote::chat_cli(driver).err());
        let approval = if remote.is_some() {
            // Sub-agents run on this machine and an approval socket is this machine's: a remote
            // thread is never a delegation root and never has a socket.
            opts.hooks = None;
            opts.child = None;
            // The adapter's cwd would reach Codex's requests as a path there: the process
            // starts in the folder instead (`cd --` in its command line).
            open.cwd = String::new();
            Err(None)
        } else {
            approval
        };
        let (approval, unbound) = match approval {
            Ok(handle) => (Some(handle), None),
            Err(reason) => (None, reason),
        };
        if let Some(child) = &opts.child {
            // A child requests a child's policies, starts in no mode wider than its task's, and
            // its approval socket judges every call by its gate first.
            adapter.supervise_as_child();
            if let Some(sandbox) = &child.sandboxed {
                adapter.sandbox_child_commands(sandbox.commands);
            }
            if !mode_within(open.mode, child.mode) {
                open.mode = child.mode;
            }
            if let Some(handle) = &approval {
                handle.set_gate(child.gate.clone());
            }
        }
        open.approval_hook = approval.is_some();
        let hookless_agy = driver == Driver::Agy && approval.is_none();
        // No process starts in dangerous permissive mode, whatever asked for it (a stored
        // choice, a fork, a profile default): it is only ever entered by the user, in-session.
        let wanted_mode = open.mode.session_safe();
        open.mode = effective_mode(hookless_agy, wanted_mode);
        // Read by the caller off the main thread, after the writer's barrier, when it could;
        // else here (behind the same barrier).
        let active = match known_provider {
            Some(known) => Ok(known),
            None => store
                .read(|s| s.active_provider_thread(&thread))
                .and_then(|r| r),
        };
        let provider_thread = match active {
            Ok(Some(p)) => p,
            // Never a second provider thread for a thread whose own could not be read.
            Err(agent_kit::store::StoreError::Behind) => {
                warn!("the store is behind; this session's events are stored without its agent");
                String::new()
            }
            _ => match store.create_provider_thread(
                &thread,
                driver.info().key,
                open.model.as_deref().unwrap_or("default"),
            ) {
                Ok(p) => p,
                Err(e) => {
                    warn!(error = %e, "could not create a provider thread");
                    String::new()
                }
            },
        };
        let selected = open.model.clone();
        let state = State {
            model: open.model.clone(),
            effort: open.effort.clone(),
            mode: open.mode,
            running_turn: false,
            alive: false,
            commands: Rc::default(),
            native_id: open.resume.clone(),
        };
        let inner = Rc::new(Inner {
            pending_local_context: RefCell::new(None),
            local_context_held: Cell::new(false),
            adapter: RefCell::new(adapter),
            open: RefCell::new(open),
            store,
            thread,
            provider_thread: RefCell::new(provider_thread),
            sink,
            approval: RefCell::new(approval),
            unbound: RefCell::new(unbound),
            canary_grace: Cell::new(CANARY_GRACE),
            canary_cancelled: RefCell::new(HashSet::new()),
            hook_check: RefCell::new(default_hook_check()),
            starting: RefCell::new(None),
            factory: RefCell::new(None),
            switch_target: RefCell::new(None),
            launched_profile: RefCell::new(None),
            launched_server: RefCell::new(None),
            launched_free: Cell::new(false),
            agy_can_ask: RefCell::new(None),
            launch_env: RefCell::new(env),
            proc: RefCell::new(None),
            live: RefCell::default(),
            state: RefCell::new(state),
            pending_handoff: RefCell::new(None),
            answer_adopting: Cell::new(false),
            handoff_in_flight: Cell::new(false),
            handoff_turn: Cell::new(HandoffTurn::Waiting),
            turn_from_task: Cell::new(false),
            rollback: RefCell::new(None),
            retired: RefCell::new(None),
            selected: RefCell::new(selected),
            pending_model: RefCell::new(None),
            deferred_mode: Cell::new(None),
            ctl_seq: Cell::new(0),
            control_replies: RefCell::default(),
            generation: Cell::new(0),
            stopping: Cell::new(false),
            dispatching_queue: Cell::new(false),
            delivering: Cell::new(false),
            queued_dispatch_pending: Cell::new(false),
            adapter_epoch: Cell::new(0),
            wanted_mode: Cell::new(wanted_mode),
            safe_mode: Cell::new(wanted_mode),
            pending_rules: RefCell::new(HashMap::new()),
            local_mcp_proposals: RefCell::new(HashMap::new()),
            session_rules: crate::approval_server::SessionRules::default(),
            saved_rules: RefCell::new(
                crate::always_allow::path().map(crate::always_allow::StoreCache::new),
            ),
            rules_blocked_noticed: Cell::new(false),
            queued_prompts: RefCell::new(std::collections::VecDeque::new()),
            held_retries: RefCell::new(std::collections::VecDeque::new()),
            launch_facts: RefCell::new(None),
            weak_self: RefCell::new(None),
            prompt_in_flight: Cell::new(false),
            active_schedule: RefCell::new(None),
            stopped_schedules: RefCell::new(Vec::new()),
            last_enriched_step: Cell::new(None),
            provisional_native: RefCell::new(None),
            agy_reading: Cell::new(None),
            agy_deferred_exit: Cell::new(None),
            agy_hold: RefCell::new(std::collections::VecDeque::new()),
            agy_hold_bytes: Cell::new(0),
            agy_job: RefCell::new(None),
            agy_ticket: Cell::new(0),
            agy_reads: Cell::new(0),
            agy_reader: RefCell::new(std::sync::Arc::new(agy_transcript::read_step)),
            agy_deadline: Cell::new(AGY_READ_DEADLINE),
            approval_deadline: Cell::new(crate::approval_server::DEFAULT_DEADLINE),
            thinking: ThinkingFlag::default(),
            pre_init_prompts: RefCell::new(Vec::new()),
            turn_images: RefCell::default(),
            show_image_calls: RefCell::new(std::collections::VecDeque::new()),
            reply_texts: RefCell::default(),
            image_waits_told: RefCell::default(),
            codex_permissions: RefCell::new(HashMap::new()),
            codex_grants: RefCell::new(Vec::new()),
            held_permissions: RefCell::new(HashSet::new()),
            codex_shown: RefCell::new(HashMap::new()),
            codex_grant_paths: RefCell::new(Vec::new()),
            codex_turn_grant_paths: RefCell::new(Vec::new()),
            reply_turn: RefCell::default(),
            hooks: opts.hooks,
            child: opts.child,
            sandbox_withdrawn: Cell::new(false),
            process_generation: Cell::new(opts.generation_base.0),
            stopped_generation: Cell::new(opts.generation_base.0),
            watches: RefCell::new(Vec::new()),
            rebinding: Cell::new(false),
            forced: RefCell::new(None),
            forced_told: Cell::new(false),
            canary_misses: Cell::new(0),
            crash_restarts: Cell::new(0),
            interrupted: Cell::new(false),
            native_turn: RefCell::new(None),
            open_approvals: RefCell::new(Vec::new()),
            active_workers: Cell::new(0),
            background_tasks: Cell::new(0),
            approval_inputs: RefCell::new(HashMap::new()),
            ask_only: RefCell::new(HashSet::new()),
            worker: RefCell::new(None),
            bound_generation: Cell::new(false),
            unspawned_binding: Cell::new(None),
            carrying_task: Cell::new(false),
            carried_unsent: RefCell::new(Vec::new()),
            switch_reading: Cell::new(false),
            switch_serial: Cell::new(0),
            switch_to: Cell::new(None),
            switch_held: Cell::new(false),
            closing: Cell::new(false),
            rollbacks: Cell::new(0),
            switch_confirming: Cell::new(None),
            switch_failed: Cell::new(None),
            quiet_exit: Cell::new(false),
            suspended: Cell::new(false),
            reported: Cell::new(false),
            resuming: Cell::new(false),
            lifecycle_told: Cell::new(crate::chat::Lifecycle::default()),
            lifecycle_listener: RefCell::new(None),
            has_conversation: Cell::new(false),
            prompted: Cell::new(false),
            unblocked: RefCell::new(None),
            unblock_look_queued: Cell::new(false),
            wakes_held: Cell::new(false),
            held_news: RefCell::new(None),
            provider_session_up: Cell::new(None),
            limit_waiting: Cell::new(false),
            switch_continuation: RefCell::new(None),
            switch_revision: Cell::new(0),
            switch_interrupted: Cell::new(false),
            continue_on_switch_to: Cell::new(None),
            continue_armed: Cell::new(0),
            work_epoch: Cell::new(0),
            remote,
            host_check,
            remote_stderr: RefCell::default(),
            remote_needs_terminal: Cell::new(false),
            remote_deny_only: RefCell::default(),
            remote_bypass_told: Cell::new(false),
        });
        *inner.weak_self.borrow_mut() = Some(Rc::downgrade(&inner));
        if remote_refused.is_some() {
            // Said by `start_process`, which refuses it at every start.
            warn!("a thread on another machine refused its agent");
        }
        inner.attach_approval();
        // Hookless agy runs forced into dangerous permissive mode: said every time the thread
        // opens on it, whatever its mode, since nothing asks before it acts.
        if hookless_agy {
            inner.hookless_notice();
        }
        inner.start_process();
        Rc::new(Self { inner })
    }

    /// Lets `switch` build an adapter for the other driver (needed for `CreateWithHandoff`).
    pub fn set_adapter_factory(&self, factory: AdapterFactory) {
        *self.inner.factory.borrow_mut() = Some(factory);
    }

    /// Switches to `driver` on `target`'s profile: as [`ChatBackend::switch`], but always onto a
    /// new process on that profile continuing from a handoff, even on the same agent. Rolled back
    /// to the thread's own profile if it never starts.
    pub fn switch_to(
        &self,
        driver: Driver,
        target: SwitchTarget,
        model: Option<String>,
        effort: Option<String>,
    ) {
        if self.inner.answer_adopting.get() {
            self.inner
                .error("Wait for the chosen answer to be saved before switching agents");
            return;
        }
        *self.inner.switch_target.borrow_mut() = Some(target);
        self.inner.switch(driver, model, effort);
    }

    /// The profile the running agent was launched on by a switch, `None` for the thread's own:
    /// what a staged profile is committed against, so a process that never started on it (a
    /// refused move, a restart of the old agent) cannot bind the thread to it.
    pub fn launched_profile(&self) -> Option<String> {
        self.inner.launched_profile.borrow().clone()
    }

    /// The model server the installed agent was launched on (`None`: its vendor), from the
    /// profile it was launched with, whatever Settings say of that profile since: whose usage
    /// limit it hits. A restart of the same agent keeps it, as it keeps the launch.
    pub fn launched_server(&self) -> Option<agent_core::provider::ModelProvider> {
        self.inner.launched_server.borrow().clone()
    }

    /// The model server the first process was launched on (the window's own start, not a
    /// switch's [`AgentLaunch`]): see [`Self::launched_server`].
    pub fn set_launched_server(&self, server: Option<agent_core::provider::ModelProvider>) {
        *self.inner.launched_server.borrow_mut() = server;
    }

    /// Whether the profile the first process was launched on is free to run (the window's own
    /// start, or a delegated worker's): see [`AgentLaunch::free`].
    pub fn set_launched_free(&self, free: bool) {
        self.inner.launched_free.set(free);
    }

    #[cfg(test)]
    pub(crate) fn launched_free(&self) -> bool {
        self.inner.launched_free.get()
    }

    pub fn stage_local_context(
        &self,
        context: Result<agent_core::local_context::LocalLaunchContext, String>,
    ) {
        // A delegated child's context is the snapshot it was spawned with (no user MCP server).
        if self.inner.adapter.borrow().driver() != Driver::Local || self.inner.child.is_some() {
            return;
        }
        let context = context.and_then(|value| {
            value.validate()?;
            Ok(value)
        });
        let restrictive = context.as_ref().map_or(true, |next| {
            self.inner
                .adapter
                .borrow()
                .local_context()
                .is_some_and(|old| {
                    agent_core::local_mcp::narrows(&old.mcp_servers, &next.mcp_servers)
                })
        });
        let unchanged = context
            .as_ref()
            .is_ok_and(|value| self.inner.adapter.borrow().local_context() == Some(value));
        let pending = if unchanged { None } else { Some(context) };
        let changed = *self.inner.pending_local_context.borrow() != pending;
        let restart_pending = pending.is_some();
        *self.inner.pending_local_context.borrow_mut() = pending;
        if changed && restart_pending && restrictive {
            // A narrowing never waits, not even for live sub-agents: it stops the root at once,
            // and its exit revokes them. Said, so the user knows they went with it.
            // `holds_restart` is also true for a root that is merely busy, so it cannot say
            // whether sub-agents existed: a delegation root's notice names them as "any".
            let delegation_root = self.inner.hooks.is_some();
            self.inner.stop_current();
            self.note(if delegation_root {
                "Local MCP authority changed: pending approvals and active calls were stopped, and so were any of this thread's sub-agents. The next prompt uses the saved settings."
            } else {
                "Local MCP authority changed: pending approvals and active calls were stopped. The next prompt uses the saved settings."
            });
            return;
        }
        if changed && restart_pending {
            self.note("Local settings saved: runner restart pending before the next prompt. The current turn keeps its snapshot.");
        }
    }

    /// Lets the picker say, before a switch to agy, whether it could ask first
    /// ([`ChatBackend::switch_caveats`]). Without it, agy is assumed unable to.
    pub fn set_agy_can_ask(&self, can_ask: Rc<dyn Fn() -> bool>) {
        *self.inner.agy_can_ask.borrow_mut() = Some(can_ask);
    }

    /// The current launch environment, including any cross-agent switch since the thread opened.
    pub(crate) fn launch_environment(&self) -> LaunchEnv {
        self.inner.launch_env.borrow().clone()
    }

    /// The mode the user chose, which the running one can differ from (agy without its hook
    /// cannot ask), as a new process would get it (a fork, a handoff): never dangerous
    /// permissive mode, which ends with its agent; the last safe choice instead.
    pub fn wanted_mode(&self) -> Mode {
        self.inner.safe_mode.get()
    }

    /// A delegation root is about to be stopped for a switch (its rebind): a turn running now
    /// is interrupted by that switch, not finished, so the switch that follows continues it
    /// once, as a busy switch does. Called before the stop.
    ///
    /// A new preparation also overtakes an earlier switch: one still reading the thread goes no
    /// further, and the continuation it still owed (its turn was stopped, nothing continued it)
    /// passes to the switch that follows, the newest choice.
    pub(crate) fn note_switch_interrupts_turn(&self) {
        let inner = &self.inner;
        inner.end_pending_switch();
        let owed = inner.switch_continuation.borrow_mut().take().is_some();
        if owed || inner.state.borrow().running_turn {
            inner.switch_interrupted.set(true);
        }
    }

    /// "Continue in" another agent: the next switch to `driver` hands the thread over and then
    /// starts a turn with the handoff, as a busy switch does, though no turn runs now. Another
    /// switch, or the user writing first, drops it.
    ///
    /// `since` is [`Self::work_epoch`] when the user asked (a question may have been open
    /// since): if the agent has continued or completed a turn meanwhile, the work it was to
    /// continue is done, and nothing is armed. False then.
    pub(crate) fn continue_after_switch_to(&self, driver: Driver, since: u64) -> bool {
        if self.inner.work_epoch.get() != since {
            return false;
        }
        let armed = self.inner.continue_armed.get().wrapping_add(1);
        self.inner.continue_armed.set(armed);
        self.inner.continue_on_switch_to.set(Some((driver, armed)));
        true
    }

    /// Stops the running turn for a switch the user confirmed ("Stop and Switch"): not a Stop of
    /// the thread, so it is not held from continuing on its own (the switch's own continuation,
    /// sub-agent news, a later usage-limit continuation), as the user's Stop holds it.
    pub(crate) fn interrupt_for_switch(&self) {
        self.inner.end_pending_switch();
        self.inner.command(Command::Interrupt);
    }

    /// Bumped whenever the agent works again on its own: it continued after its usage limit,
    /// or completed a turn after a prompt. What a "Continue in" asked at one value is for.
    pub(crate) fn work_epoch(&self) -> u64 {
        self.inner.work_epoch.get()
    }

    /// Which "Continue in" waits for the next switch, if one does: what a switch attempt that
    /// may never reach the session takes back ([`Self::forget_continue_after_switch`]).
    pub(crate) fn continue_after_switch_armed(&self) -> Option<u64> {
        self.inner
            .continue_on_switch_to
            .get()
            .map(|(_, armed)| armed)
    }

    /// The switch a "Continue in" was asked for will not happen (its question was cancelled,
    /// its preparation failed): it is dropped. `armed` names the one to drop, so a later one
    /// asked meanwhile stays; `None` drops whichever waits.
    pub(crate) fn forget_continue_after_switch(&self, armed: Option<u64>) {
        let current = self.inner.continue_on_switch_to.get();
        if armed.is_none() || current.map(|(_, a)| a) == armed {
            self.inner.continue_on_switch_to.set(None);
        }
    }

    /// The window waits (or no longer waits) for this thread's usage limit to reset: while it
    /// does, sub-agent news does not wake the agent; only the continuation does.
    pub(crate) fn set_limit_wait(&self, waiting: bool) {
        self.inner.limit_waiting.set(waiting);
    }

    /// Reserve an idle source until its atomic answer/group write has actually committed.
    pub(crate) fn reserve_answer(&self) -> Result<AnswerAdoption, &'static str> {
        let i = &self.inner;
        if i.answer_adopting.get() || i.pending_handoff.borrow().is_some() {
            return Err("The source already holds an undelivered handoff");
        }
        if i.state.borrow().running_turn
            || i.work_in_flight().is_some()
            || i.prompt_in_flight.get()
            || i.rebinding.get()
            || !i.queued_prompts.borrow().is_empty()
            || !i.held_retries.borrow().is_empty()
            || !i.pre_init_prompts.borrow().is_empty()
        {
            return Err("Wait for the source thread to finish its work before keeping an answer");
        }
        i.answer_adopting.set(true);
        Ok(AnswerAdoption {
            inner: self.inner.clone(),
        })
    }

    /// Undo may retract only this idle, unsent answer. The reservation keeps a newly typed
    /// message queued until the withdrawal has committed, exactly as adoption does.
    pub(crate) fn reserve_answer_withdrawal(&self, fence: &str) -> Option<AnswerAdoption> {
        let i = &self.inner;
        if i.answer_adopting.get()
            || i.handoff_in_flight.get()
            || i.prompt_in_flight.get()
            || i.rebinding.get()
            || i.switch_reading.get()
            || !i
                .pending_handoff
                .borrow()
                .as_ref()
                .is_some_and(|h| h.fence == fence)
        {
            return None;
        }
        i.answer_adopting.set(true);
        Some(AnswerAdoption { inner: i.clone() })
    }

    /// Re-arms a stored undelivered handoff on opening, without storing or announcing it again.
    /// An invalid fence is never trusted.
    pub fn restore_handoff(&self, handoff: Handoff) {
        if !agent_core::handoff_budget::is_valid_fence(&handoff.fence) {
            warn!("ignoring a stored handoff with an invalid fence");
            return;
        }
        self.inner.handoff_in_flight.set(false);
        *self.inner.pending_handoff.borrow_mut() = Some(handoff);
    }

    /// Marks the thread's model as retired (or clears it with `None`): the next prompt moves the
    /// thread to the replacement first, through the ordinary same-agent switch, and says so. A
    /// switch the user makes meanwhile replaces the whole question.
    pub fn set_retired(&self, retired: Option<RetiredModel>) {
        // Judged by this machine's model list: never applied to an agent on another machine.
        let retired = retired.filter(|_| self.inner.remote.is_none());
        *self.inner.retired.borrow_mut() = retired;
    }

    /// The model the thread was last set to (an alias where the agent has one); `None` is the
    /// agent's own default.
    pub fn selected_model(&self) -> Option<String> {
        self.inner.selected.borrow().clone()
    }

    /// The reasoning effort the session runs at; `None` is the agent's own default.
    pub fn selected_effort(&self) -> Option<String> {
        self.inner.state.borrow().effort.clone()
    }

    /// Adds a notice to the thread (stored and shown like any event).
    pub fn note(&self, text: impl Into<String>) {
        self.inner.notice(text);
    }

    /// Records what a finished turn changed in the repository (stored and shown like any
    /// event). Paths are redacted and at most [`agent_core::event::TURN_CHANGES_PATHS`] kept;
    /// `after` is the turn's last top-level item, where its summary is shown.
    pub fn record_turn_changes(
        &self,
        files: u32,
        added: u64,
        deleted: u64,
        paths: &[String],
        after: Option<String>,
    ) {
        let paths = paths
            .iter()
            .take(agent_core::event::TURN_CHANGES_PATHS)
            .map(|p| agent_core::redact::redact(p))
            .collect();
        self.inner.emit(Envelope::new(Event::TurnChanges {
            files,
            added,
            deleted,
            paths,
            after,
        }));
    }

    /// Stops the agent on purpose and closes the thread's history out: open items end
    /// Interrupted, pending approvals are cancelled, and a turn in flight is completed as
    /// Interrupted, followed by the session's exit. Every envelope is persisted before it reaches
    /// the sink (`Inner::emit`), so it lands in the store even when the view and window that
    /// would show it are already gone. Call when the thread's page closes or the app quits;
    /// dropping the session alone only kills the process and leaves the history open-ended.
    /// A session with no process (already exited, or stopped before) is left alone.
    ///
    /// The closing events land after the thread's read mark, which would show every closed
    /// thread as unread. `keep_read`: the thread was read before, so it is marked read again,
    /// synchronously (a write queued for later may not finish before the process exits). A
    /// thread that really was unread stays unread.
    /// Messages written for a switch's new agent that are still unsent: the switch is waiting
    /// for the thread, or did not go ahead and holds them. Closing the thread would lose them,
    /// so the close asks first, as for an unsent draft.
    pub(crate) fn has_unsent_held(&self) -> bool {
        let starting = self
            .inner
            .starting
            .borrow()
            .as_ref()
            .is_some_and(|p| p.prompts.iter().any(|q| q.for_switch));
        self.inner.switch_marked() > 0 || starting
    }

    pub fn shutdown(&self, keep_read: bool) {
        // A switch this close drops is not news: the close already asked about what it held.
        self.inner.closing.set(true);
        if !self.inner.state.borrow().alive
            && self.inner.proc.borrow().is_none()
            && self.inner.starting.borrow().is_none()
        {
            return;
        }
        self.inner.stop_current();
        if keep_read {
            if let Err(e) = self.inner.store.mark_read(&self.inner.thread) {
                warn!(error = %e, "could not keep the closed thread read");
            }
        }
        // Queued after the closing events: the store's heal tails of this thread can go.
        self.inner.store.forget_thread(&self.inner.thread);
    }

    /// Stops the agent process if the thread is idle in every way that matters, keeping the
    /// conversation: the next prompt starts it again, resuming the same native session. Nothing
    /// is said to the view or stored. Whether it stopped.
    pub fn suspend_if_idle(&self) -> bool {
        self.inner.suspend(false)
    }

    /// Where the agent process is in its life, for the header and the sidebar (read-only).
    pub fn lifecycle(&self) -> crate::chat::Lifecycle {
        self.inner.lifecycle()
    }

    /// Calls `listener` whenever [`Self::lifecycle`] changes, whether or not an envelope says
    /// so (Codex's handshake answer carries none; a suspension is silent). It is called from
    /// inside the session, so it must defer anything that calls back into it.
    pub fn set_lifecycle_listener(&self, listener: crate::chat::LifecycleListener) {
        self.inner.lifecycle_told.set(self.inner.lifecycle());
        *self.inner.lifecycle_listener.borrow_mut() = Some(listener);
    }

    /// A watch on the running agent process, if one is alive: taken before [`Self::shutdown`],
    /// it follows the process out (closing the window waits on it).
    pub fn exit_watch(&self) -> Option<crate::agent_proc::ExitWatch> {
        self.inner
            .proc
            .borrow()
            .as_ref()
            .filter(|p| p.is_alive())
            .map(AgentProcess::exit_watch)
    }

    /// Safe facts of the last successfully spawned generation; never rebuilds a launch or
    /// consumes its staged binding. No other environment values are retained here.
    pub(crate) fn delegation_launch_facts(&self) -> Option<DelegationLaunchFacts> {
        self.inner.launch_facts.borrow().clone()
    }

    #[cfg(test)]
    fn set_canary_grace(&self, grace: Duration) {
        self.inner.canary_grace.set(grace);
    }

    /// The command line, working directory and environment the next start would use.
    #[cfg(test)]
    fn launch_spec(&self) -> SpawnSpec {
        self.inner.launch_spec()
    }
}

#[cfg(test)]
fn create_provider_thread(
    store: &Store,
    thread: &str,
    driver: Driver,
    model: Option<&str>,
) -> Result<ProviderThreadId, agent_kit::store::StoreError> {
    let id = store.add_provider_thread(thread, driver.info().key, model.unwrap_or("default"))?;
    store.set_active_provider_thread(thread, &id)?;
    Ok(id)
}

impl Inner {
    /// Routes the current approval handle's envelopes through this session.
    fn attach_approval(self: &Rc<Self>) {
        if let Some(handle) = self.approval() {
            handle.share_session_rules(self.session_rules.clone());
            let weak = Rc::downgrade(self);
            handle.attach(move |env| {
                if let Some(inner) = weak.upgrade() {
                    inner.emit(env);
                }
            });
            handle.set_mode(self.state.borrow().mode);
        }
    }

    fn hookless_notice(&self) {
        let text = hookless_text(self.unbound.borrow().as_deref());
        self.notice(text);
    }

    /// Records whether the agent runs forced into dangerous permissive mode, and tells the view
    /// when that changed (the picker locks or unlocks; the chosen mode is kept either way).
    fn set_forced(&self, reason: Option<String>) {
        if self.forced_told.replace(true) && *self.forced.borrow() == reason {
            return;
        }
        if let Some(why) = &reason {
            warn!(reason = %why, "agy runs in dangerous permissive mode: no hook gates it");
        }
        self.forced.replace(reason.clone());
        self.emit(Envelope::new(Event::PermissionsForced { reason }));
    }

    // ---- events ----

    /// Emits a [`Event::Notice`] reading `text`.
    fn notice(&self, text: impl Into<String>) {
        self.emit(Envelope::new(Event::Notice { text: text.into() }));
    }

    /// Refuses a mode change: says why in `text`, and puts the picker back on the running mode.
    /// `stored: false` only shows both (a suspended thread, whose history the refusal is not).
    fn refuse_mode(&self, text: &str, stored: bool) {
        let notice = Envelope::new(Event::Notice {
            text: text.to_owned(),
        });
        if stored {
            self.emit(notice);
        } else {
            self.deliver(&notice);
        }
        let current = Envelope::new(Event::ModeChanged {
            mode: self.state.borrow().mode,
        });
        if stored {
            self.emit(current);
        } else {
            self.deliver(&current);
        }
    }

    /// Answers the agent's request `wire` Deny, telling it `message`; true when the adapter
    /// took the answer.
    fn deny_request(self: &Rc<Self>, wire: impl Into<String>, message: impl Into<String>) -> bool {
        self.command(Command::Approve {
            request: wire.into(),
            decision: Decision::Deny,
            updated_input: None,
            message: Some(message.into()),
        })
    }

    /// Persists (under the current provider thread), updates the status, then delivers.
    fn emit(&self, env: Envelope) {
        self.emit_in(None, env);
    }

    /// The delegated worker's run now, for what is emitted only once it has been prepared
    /// ([`Self::emit_in`]); `None` for a thread of the user's.
    fn child_scope(&self) -> Option<agent_core::delegation::scope::Scope> {
        self.child.as_ref()?.publish.scope()
    }

    /// [`Self::emit`] for an event of `origin`, the run a worker was in when it came, whatever
    /// run it is in by now.
    fn emit_in(&self, origin: Option<agent_core::delegation::scope::Scope>, mut env: Envelope) {
        self.look_for_unblock();
        if let (Event::ControlResult { .. }, Some(id)) = (&env.event, env.request.as_deref()) {
            let asked = self.control_replies.borrow_mut().remove(id);
            if let Some(reply) = asked {
                let Some(reply) = reply else { return };
                reply(match crate::approval_server::masked_for_view(env).event {
                    Event::ControlResult { error: Some(e), .. } => Err(e),
                    Event::ControlResult { ok, .. } => Ok(ok.unwrap_or_default()),
                    _ => Err("it could not be masked".to_owned()),
                });
                return;
            }
        }
        // An agent on another machine never runs in dangerous permissive mode here, whatever it
        // reports: the session keeps its safe mode (so no card is ever auto-answered and no
        // respawn carries it), says so once, and tells the agent that mode once its handlers
        // have returned.
        if self.remote.is_some() && matches!(env.event, Event::ModeChanged { mode: Mode::Bypass }) {
            let safe = self.safe_mode.get().session_safe();
            warn!("the remote agent reported dangerous permissive mode; kept in a safe mode");
            env.event = Event::ModeChanged { mode: safe };
            if !self.remote_bypass_told.replace(true) {
                self.notice(REMOTE_BYPASS_REPORTED);
            }
            let weak = self.weak_self.borrow().clone();
            glib::spawn_future_local(async move {
                if let Some(inner) = weak.and_then(|w| w.upgrade()) {
                    if inner.proc.borrow().is_some() {
                        inner.command(Command::SetMode { mode: safe });
                    }
                }
            });
        }
        if let Event::ToolImage { image } = env.event {
            // A path from an agent on another machine names a file there: never read here (it
            // would read whatever this machine has at that path).
            if self.remote.is_some()
                && matches!(image, agent_core::attachment::ToolImageSource::File { .. })
            {
                self.deliver(&Envelope::new(Event::Notice {
                    text: REMOTE_TOOL_IMAGE.to_owned(),
                }));
                return;
            }
            self.store_tool_image(env.item, image);
            return;
        }
        // A session id or model the other machine reported goes back on its command line at the
        // next start: one with a control, bidi or invisible character (a NUL above all) is
        // refused here, never stored, so no later start can carry it.
        if self.remote.is_some() {
            if let Some(field) = remote_unplain_field(&env.event) {
                warn!(
                    field,
                    "the remote agent reported a value that cannot be kept"
                );
                self.deliver(&Envelope::new(Event::Error {
                    message: format!(
                        "The agent on the other machine reported a {field} holding a control or \
                         invisible character; it was not kept."
                    ),
                }));
                return;
            }
        }
        let env = self.stamp_turn(env);
        if matches!(env.event, Event::TurnStarted { .. }) {
            *self.turn_images.borrow_mut() = Rc::default();
        }
        self.track_show_image_calls(&env);
        self.track_reply_images(&env);
        let delivery = ScopedFlag::set(&self.delivering);
        // A prompted turn ran on this native session: there is a conversation to resume.
        if self.prompted.get() && matches!(env.event, Event::TurnCompleted { .. }) {
            self.has_conversation.set(true);
        }
        let env = self.route_codex_permission(env);
        // A supervised child's events cross its publication boundary first: what it
        // withholds goes nowhere, and what it passes is the sanitised envelope.
        let env = match &self.child {
            Some(child) => {
                let generation = ProcessGeneration(self.process_generation.get());
                match child.publish.publish(generation, env) {
                    Some(env) => env,
                    None => return,
                }
            }
            None => env,
        };
        let pt = self.provider_thread.borrow().clone();
        let provider = (!pt.is_empty()).then_some(pt.as_str());
        // A control reply answers a live request and replay drops it; storing it would also
        // write a polled background task's output to the store once a second.
        let transient = matches!(env.event, Event::ControlResult { .. });
        if !transient {
            match &self.child {
                Some(child) => match &origin {
                    Some(origin) => child
                        .publish
                        .persist_in(origin, &self.thread, provider, &env),
                    None => child.publish.persist(&self.thread, provider, &env),
                },
                None => {
                    if let Err(e) = self.store.append_event(&self.thread, provider, &env) {
                        warn!(error = %e, "could not persist an event");
                    }
                }
            }
        }
        self.apply(&env);
        self.reply_turn.borrow_mut().observe(&env);
        // Every event is masked on the way to the view (not only approvals: tool input and
        // output, errors, notices and questions carry secrets too); the rules judged the real
        // call.
        let turn_ended = matches!(env.event, Event::TurnCompleted { .. }).then(|| env.clone());
        // Streamed text goes through the store's own gate, so a secret split across deltas is
        // withheld until it can be judged whole. Passed before the sink, which may re-enter.
        let shown = self.live.borrow_mut().pass(env);
        for env in shown {
            (self.sink)(&crate::approval_server::masked_for_view(env));
        }
        if let Some(ended) = turn_ended {
            self.offer_reply_question(&ended);
        }
        drop(delivery);
        // An exit, a failed spawn: whatever the envelope changed of the lifecycle.
        self.notify_lifecycle();
        self.flush_queued_dispatch();
    }

    /// A completed turn carries the model it ran on and how it was paid for, from the agent's
    /// own word and the profile its process was launched on (`spend::turn_billing`), so that
    /// a profile changed later does not relabel it. Every other event passes as it is.
    fn stamp_turn(&self, mut env: Envelope) -> Envelope {
        if let Event::TurnCompleted { model, billing, .. } = &mut env.event {
            if model.is_none() {
                model.clone_from(&self.state.borrow().model);
            }
            *billing = agent_core::spend::turn_billing(
                *billing,
                self.launched_free.get(),
                self.launched_server.borrow().is_some(),
            );
        }
        env
    }

    /// Delivers without persisting, including transient queued-item state.
    fn deliver(&self, env: &Envelope) {
        let delivery = ScopedFlag::set(&self.delivering);
        self.apply(env);
        (self.sink)(&crate::approval_server::masked_for_view(env.clone()));
        drop(delivery);
        // An exit, a failed spawn: whatever the envelope changed of the lifecycle.
        self.notify_lifecycle();
        self.flush_queued_dispatch();
    }

    fn error(&self, message: impl Into<String>) {
        self.emit(Envelope::new(Event::Error {
            message: message.into(),
        }));
    }

    fn report(&self, e: &AdapterError) {
        self.error(e.to_string());
    }

    fn apply(&self, env: &Envelope) {
        // The agent works again: the thread no longer waits for its usage limit. The window ends
        // its own wait on the same event, by the same test.
        if agent_core::limit_wait::limit_over(&env.event) {
            self.limit_waiting.set(false);
        }
        match &env.event {
            Event::SessionStarted {
                native_id, model, ..
            } => {
                // The agent is up: a switch to it can no longer roll back.
                *self.rollback.borrow_mut() = None;
                self.provider_session_up.set(Some(self.generation.get()));
                self.confirm_carried();
                self.confirm_switch();
                self.mark_up();
                if !native_id.is_empty() {
                    let pt = self.provider_thread.borrow().clone();
                    // A resume that started a new native session leaves the old one behind:
                    // it is this thread's history now, never a separate session to list.
                    let previous = self.state.borrow().native_id.clone();
                    let resumed = previous.as_deref() == Some(native_id.as_str());
                    if let Some(old) = previous.filter(|old| old != native_id) {
                        let driver = self.adapter.borrow().driver().info().key;
                        if let Err(e) = self.store.dismiss_native(driver, &old) {
                            warn!(error = %e, "could not record the replaced native session");
                        }
                    }
                    // A new Codex thread stays provisional until a turn completes (2.5).
                    if self.adapter.borrow().driver() == Driver::Codex && !resumed {
                        *self.provisional_native.borrow_mut() = Some((pt, native_id.clone()));
                    } else if pt.is_empty() {
                        // No provider thread to record it on (the store could not be read).
                    } else if let Err(e) = self.store.set_native_id(&pt, native_id) {
                        warn!(error = %e, "could not record the native session id");
                    }
                    self.state.borrow_mut().native_id = Some(native_id.clone());
                }
                if let Some(m) = model {
                    self.set_model(m);
                    if self.pending_model.borrow().as_ref().is_some_and(|p| {
                        p.restarting
                            && (self.adapter.borrow().driver() != Driver::Codex || p.model == *m)
                    }) {
                        self.confirm_model_change(m);
                    }
                }
            }
            Event::TurnStarted { model } => {
                // An agent that runs turns has started, whether or not it reported a session:
                // an exit from here on is an ordinary one, not a failed switch.
                *self.rollback.borrow_mut() = None;
                self.confirm_carried();
                self.confirm_switch();
                self.mark_up();
                if let Some(m) = model {
                    self.set_model(m);
                }
                self.state.borrow_mut().running_turn = true;
                // The first turn to start after the prompt carrying the handoff went out is the
                // one that may carry it ([`handoff_turn_end`] judges it as it ends).
                if self.handoff_in_flight.get() && self.handoff_turn.get() == HandoffTurn::Waiting {
                    self.handoff_turn.set(HandoffTurn::Open { answered: false });
                }
                self.last_enriched_step.set(None);
                let native = self.adapter.borrow().active_turn();
                *self.native_turn.borrow_mut() = native.clone();
                if let Some(hooks) = &self.hooks {
                    hooks.turn(
                        ProcessGeneration(self.process_generation.get()),
                        TurnBoundary::Started {
                            native_turn: native.as_deref(),
                        },
                    );
                }
            }
            Event::TurnCompleted { state, .. } => {
                self.prompt_in_flight.set(false);
                self.state.borrow_mut().running_turn = false;
                *self.active_schedule.borrow_mut() = None;
                self.last_enriched_step.set(None);
                *self.native_turn.borrow_mut() = None;
                if let Some(hooks) = &self.hooks {
                    hooks.turn(
                        ProcessGeneration(self.process_generation.get()),
                        TurnBoundary::Ended { state: *state },
                    );
                }
                // Codex's turn-scoped permission grants ended with the turn.
                self.codex_turn_grant_paths.borrow_mut().clear();
                if !self.stopping.get() {
                    self.turn_ended_on_its_own(*state);
                }
                // Only the turn of the prompt that carried the handoff spends it, and only when
                // it completed with a top-level answer: see `handoff_turn_end`.
                let end = handoff_turn_end(
                    self.handoff_in_flight.get(),
                    self.handoff_turn.get(),
                    *state,
                    self.turn_from_task.replace(false),
                );
                match end {
                    HandoffTurnEnd::NotCarried => {}
                    HandoffTurnEnd::StillInFlight => self.handoff_turn.set(HandoffTurn::Waiting),
                    HandoffTurnEnd::Undelivered => self.handoff_in_flight.set(false),
                    HandoffTurnEnd::Delivered => {
                        self.handoff_in_flight.set(false);
                        // Stored as delivered (a handoff carrying nothing withdraws it), so a
                        // reopen never re-arms what this turn carried.
                        if self.pending_handoff.borrow_mut().take().is_some() {
                            self.emit(handoff_spent());
                        }
                    }
                }
                if *state == TurnState::Completed {
                    self.confirm_provisional_native();
                }
                if !self.stopping.get() {
                    self.queued_dispatch_pending.set(true);
                }
            }
            // The agent produced an item: Codex has recorded the turn, so the thread can be
            // resumed even if this turn never completes (2.5).
            Event::ItemStarted { kind, parent, .. } if *kind != ItemKind::UserMessage => {
                // A top-level answer in the turn that may carry the handoff. A background
                // sub-agent's item (it has a parent, and outlives the turn that launched it) says
                // nothing about our prompt.
                if parent.is_none() {
                    if let HandoffTurn::Open { .. } = self.handoff_turn.get() {
                        self.handoff_turn.set(HandoffTurn::Open { answered: true });
                    }
                }
                self.confirm_provisional_native();
            }
            Event::ModelChanged { model } => {
                self.set_model(model);
                let accepted = self.pending_model.borrow().as_ref().is_some_and(|p| {
                    match (&p.request, &env.request) {
                        (Some(expected), Some(actual)) => expected == actual,
                        (None, _) => p.model == *model || (p.restarting && env.request.is_none()),
                        _ => false,
                    }
                });
                if accepted {
                    self.confirm_model_change(model);
                } else {
                    // An earlier request may succeed while a later one is pending. Preserve
                    // that later request, but rollback/reopen must follow this actual success.
                    let requested = env
                        .request
                        .is_none()
                        .then(|| self.selected.borrow().clone())
                        .flatten();
                    let stored = accepted_model_choice(
                        self.adapter.borrow().driver(),
                        requested.as_deref(),
                        model,
                    );
                    self.persist_model(&stored);
                    self.open.borrow_mut().model = Some(stored.clone());
                    if let Some(pending) = self.pending_model.borrow_mut().as_mut() {
                        pending.previous_model = Some(stored);
                        pending.previous_effort = self.state.borrow().effort.clone();
                    }
                }
            }
            Event::ModelChangeRequested { model } => {
                if !self
                    .pending_model
                    .borrow()
                    .as_ref()
                    .is_some_and(|p| p.model == *model)
                {
                    self.prepare_model_change(
                        model.clone(),
                        self.state.borrow().effort.clone(),
                        false,
                    );
                }
                if let Some(pending) = self.pending_model.borrow_mut().as_mut() {
                    pending.request.clone_from(&env.request);
                }
            }
            Event::ModelChangeFailed { model, .. } => {
                if self.pending_model.borrow().as_ref().is_some_and(|p| {
                    match (&p.request, &env.request) {
                        (Some(expected), Some(actual)) => expected == actual,
                        (None, _) => p.model == *model,
                        _ => false,
                    }
                }) {
                    self.reject_model_change();
                }
            }
            Event::ModeChanged { mode } => {
                self.state.borrow_mut().mode = *mode;
                self.open.borrow_mut().mode = *mode;
                if let Some(a) = self.approval() {
                    a.set_mode(*mode);
                }
                if let Some(hooks) = &self.hooks {
                    hooks.mode_changed(*mode);
                }
                self.wake_mode_changed(*mode);
            }
            Event::CommandsChanged { commands } => {
                self.state.borrow_mut().commands = commands.as_slice().into();
            }
            Event::ApprovalRequested { tool, input, .. } => {
                if let Some(req) = &env.request {
                    self.approval_inputs
                        .borrow_mut()
                        .insert(req.clone(), (tool.clone(), input.clone()));
                    let mut open = self.open_approvals.borrow_mut();
                    if !open.contains(req) {
                        open.push(req.clone());
                    }
                }
            }
            Event::WorkersUpdated { workers, .. } => {
                self.active_workers
                    .set(workers.iter().filter(|w| w.state.is_active()).count());
            }
            Event::BackgroundTasks { tasks } => self.background_tasks.set(tasks.len()),
            Event::ApprovalResolved { .. } | Event::ApprovalExpired => {
                if let Some(req) = &env.request {
                    let proposed = self.local_mcp_proposals.borrow_mut().remove(req);
                    if let Some((rule, expected, stamp)) = proposed {
                        if matches!(&env.event, Event::ApprovalResolved {decision} if *decision == expected)
                            && env
                                .raw
                                .as_ref()
                                .and_then(|raw| {
                                    serde_json::from_value::<agent_core::local_mcp::ApprovalStamp>(
                                        raw.clone(),
                                    )
                                    .ok()
                                })
                                .as_ref()
                                == Some(&stamp)
                        {
                            self.keep_rule(rule, expected);
                        }
                    }
                    self.pending_rules.borrow_mut().remove(req);
                    self.codex_permissions.borrow_mut().remove(req);
                    self.held_permissions.borrow_mut().remove(req);
                    self.open_approvals.borrow_mut().retain(|r| r != req);
                    self.approval_inputs.borrow_mut().remove(req);
                    self.ask_only.borrow_mut().remove(req);
                }
            }
            _ => {}
        }
    }

    fn set_model(&self, model: &str) {
        self.state.borrow_mut().model = Some(model.to_owned());
        self.open.borrow_mut().model = Some(model.to_owned());
    }

    /// Stores a provisional Codex thread id once a turn on it produced an item or completed, if
    /// its provider thread is still this thread's agent.
    fn confirm_provisional_native(&self) {
        let Some((pt, native)) = self.provisional_native.borrow_mut().take() else {
            return;
        };
        if *self.provider_thread.borrow() != pt {
            return;
        }
        if pt.is_empty() {
            return;
        }
        if let Err(e) = self.store.set_native_id(&pt, &native) {
            warn!(error = %e, "could not record the native session id");
        }
    }

    /// Whether `env` starts a Codex thread other than the one this session asked to resume: the
    /// adapter fell back to a new thread because the old one had no rollout.
    fn is_lost_codex_resume(&self, env: &Envelope) -> bool {
        let Event::SessionStarted { native_id, .. } = &env.event else {
            return false;
        };
        self.adapter.borrow().driver() == Driver::Codex
            && !native_id.is_empty()
            && self
                .state
                .borrow()
                .native_id
                .as_ref()
                .is_some_and(|old| old != native_id)
    }

    /// The new Codex thread knows nothing of this one: its history rides on the next prompt,
    /// like a switch's handoff, unless a handoff is already waiting.
    fn hand_off_to_fresh_codex_thread(&self) {
        if self.pending_handoff.borrow().is_some() {
            return;
        }
        let handoff = match self.thread_handoff(Driver::Codex) {
            Ok(handoff) => handoff,
            Err(e) => {
                warn!(error = %e, "could not read the thread to carry it into a new Codex thread");
                return;
            }
        };
        if handoff.carried > 0 {
            self.arm_handoff(handoff);
        }
    }

    /// The thread's history, read from the store, as a handoff from `from`'s thread
    /// ([`build_handoff`] redacts and budgets it).
    fn thread_handoff(&self, from: Driver) -> agent_kit::store::Result<Handoff> {
        let messages = self
            .store
            .read(|s| s.transcript_messages(&self.thread))
            .and_then(|r| r)?;
        Ok(build_handoff(&messages, &self.handoff_source(from)))
    }

    fn handoff_source(&self, from: Driver) -> String {
        format!("{} thread {}", from.info().long_label, self.thread)
    }

    /// [`Self::thread_handoff`] for a switch, without blocking the main thread: the transcript
    /// is read and the handoff built on the store writer's thread, in order after every write
    /// queued so far, and waited for on a worker; `then` gets it. Meanwhile every message the
    /// user writes (sent, steered or queued) is queued and marked as the new agent's
    /// (`QueuedPrompt::for_switch`), and nothing wakes, suspends or restarts the session
    /// (`switch_reading`). A marked message is sent only once the switch went ahead
    /// ([`Self::switch_went_ahead`]) or the user released it; else it is held
    /// ([`Self::hold_for_switch`]). The wait is keyed to this switch alone: a later switch, a
    /// stop of the turn, or a process stopped or started meanwhile drops it
    /// ([`Self::end_pending_switch`]) and `then` never runs. With no store writer (the in-memory
    /// store) the read is made now. `to`: the agent it switches to.
    ///
    /// Residual cost: the read runs as a job in the writer's batch, so a very long transcript
    /// delays the writes queued behind it (never the main loop). `StoreHandle` has no path for a
    /// connection of its own.
    fn with_thread_handoff(
        self: &Rc<Self>,
        from: Driver,
        to: Driver,
        then: impl FnOnce(&Rc<Self>, agent_kit::store::Result<Handoff>) + 'static,
    ) {
        let Some(writer) = self.store.writer() else {
            let handoff = self.thread_handoff(from);
            then(self, handoff);
            return;
        };
        let thread = self.thread.clone();
        let source = self.handoff_source(from);
        let read = writer.call("read the thread to hand it on", move |s| {
            s.transcript_messages(&thread)
                .map(|messages| build_handoff(&messages, &source))
        });
        let serial = self.switch_serial.get().wrapping_add(1);
        self.switch_serial.set(serial);
        self.switch_reading.set(true);
        self.switch_to.set(Some(to));
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let wait = agent_kit::store_writer::READ_FLUSH_WAIT;
            let read = gtk4::gio::spawn_blocking(move || read.recv_timeout(wait)).await;
            let Some(inner) = weak.upgrade() else { return };
            if inner.switch_serial.get() != serial {
                return; // overtaken by a later switch, a stop or a process change
            }
            inner.switch_reading.set(false);
            let handoff = match read {
                Ok(Ok(handoff)) => handoff,
                _ => {
                    tracing::error!("the store writer did not read the thread in time");
                    Err(agent_kit::store::StoreError::Behind)
                }
            };
            then(&inner, handoff);
        });
    }

    /// Drops a switch still waiting to read the thread ([`Self::with_thread_handoff`]): a later
    /// switch, a stop of the turn, or a process stopped or started meanwhile (a canary restart,
    /// a close). What the user queued for its new agent is held ([`Self::hold_for_switch`]);
    /// a closing thread says nothing (its close asked first: [`ChatSession::has_unsent_held`]).
    fn end_pending_switch(&self) {
        self.switch_serial
            .set(self.switch_serial.get().wrapping_add(1));
        if !self.switch_reading.replace(false) {
            return;
        }
        let to = self.switch_to.take();
        if !self.closing.get() {
            self.hold_for_switch(to, "was cancelled");
        }
    }

    /// The messages queued for a switch's new agent (`QueuedPrompt::for_switch`).
    fn switch_marked(&self) -> usize {
        self.queued_prompts
            .borrow()
            .iter()
            .filter(|q| q.for_switch)
            .count()
    }

    /// The switch went ahead: what was written for its new agent is ordinary queue now.
    fn switch_went_ahead(&self) {
        self.switch_to.set(None);
        self.release_switch_hold();
    }

    /// The switch installed its new agent `to`, and started it: what was written for it may
    /// go to it now, but stays marked until it reports that it started
    /// ([`Self::confirm_switch`]); a rollback before then holds it ([`Self::roll_back`]).
    fn switch_installed(&self, to: Driver) {
        self.switch_to.set(None);
        self.switch_held.set(false);
        self.switch_failed.set(None);
        self.switch_confirming.set(Some(to));
    }

    /// The new agent of a switch reported that it started (a session or a turn): nothing
    /// written for it is held any more.
    fn confirm_switch(&self) {
        if self.switch_confirming.take().is_some() {
            self.release_switch_hold();
        }
    }

    /// A switch's new agent rolled back before it started: once its marked messages are back
    /// in the queue (at once, or when its unspawned start gives them back), they are held with
    /// the notice. Called from both places; says it once.
    fn announce_failed_switch(&self) {
        let Some(to) = self.switch_failed.get() else {
            return;
        };
        if self.switch_marked() == 0 {
            return; // not back yet: the start that never spawned gives them back
        }
        self.switch_failed.set(None);
        self.hold_for_switch(Some(to), "failed");
    }

    /// The user wrote again, or the switch went ahead: nothing is held any more.
    fn release_switch_hold(&self) {
        self.switch_held.set(false);
        for queued in self.queued_prompts.borrow_mut().iter_mut() {
            queued.for_switch = false;
        }
    }

    /// A switch to `to` did not go ahead (`what`: it "was cancelled", or "failed"). The
    /// messages the user wrote for its new agent while it waited (sent, steered or queued) are
    /// never sent to the agent the thread is still on unasked: the queue stays held, and the
    /// user is told, until the user writes again or takes them back. One rule for every way a
    /// switch does not happen.
    fn hold_for_switch(&self, to: Option<Driver>, what: &str) {
        self.switch_to.set(None);
        // No new agent is waiting to report its start: nothing may release the hold but the
        // user, whatever an earlier switch left.
        self.switch_confirming.set(None);
        let queued = self.switch_marked();
        if queued == 0 {
            return;
        }
        self.switch_held.set(true);
        let to = to.map_or("the new agent", |d| d.info().long_label);
        let current = match self.adapter.borrow().driver().info().long_label {
            // The new agent may already be the one running (stopped after it was installed, or
            // a move between profiles of one agent): name it once.
            label if label == to => "the agent this thread runs now",
            label => label,
        };
        let (messages, were, wait, them) = if queued == 1 {
            ("1 message".to_owned(), "was", "It waits", "it")
        } else {
            (format!("{queued} messages"), "were", "They wait", "them")
        };
        self.notice(format!(
            "The switch to {to} {what}, so {messages} written for it {were} not sent. {wait} in \
             the queue: press Up in an empty message box to take {them} back, or send another \
             message to send the queue to {current}."
        ));
    }

    fn prepare_model_change(&self, model: String, effort: Option<String>, restarting: bool) {
        let state = self.state.borrow();
        let previous_model = self
            .selected
            .borrow()
            .clone()
            .or_else(|| state.model.clone());
        *self.pending_model.borrow_mut() = Some(PendingModel {
            model,
            request: None,
            effort,
            previous_model,
            previous_effort: state.effort.clone(),
            restarting,
        });
    }

    fn confirm_model_change(&self, reported: &str) {
        let Some(pending) = self.pending_model.borrow_mut().take() else {
            return;
        };
        self.state.borrow_mut().effort = pending.effort.clone();
        self.open.borrow_mut().effort = pending.effort;
        // Known Claude aliases legitimately resolve to versioned ids. A different model
        // reported by a resumed process or reroute must instead be what reopens.
        let stored = accepted_model_choice(
            self.adapter.borrow().driver(),
            Some(&pending.model),
            reported,
        );
        self.persist_model(&stored);
        self.open.borrow_mut().model = Some(stored);
    }

    fn reject_model_change(&self) {
        let Some(pending) = self.pending_model.borrow_mut().take() else {
            return;
        };
        self.open.borrow_mut().model = pending.previous_model;
        self.open.borrow_mut().effort = pending.previous_effort.clone();
        self.state.borrow_mut().effort = pending.previous_effort;
    }

    // ---- process ----

    fn launch_spec(&self) -> SpawnSpec {
        // An agent on another machine starts in a safe mode, whatever led here (`set_mode`
        // refuses Bypass; this is the floor for every respawn).
        if self.remote.is_some() && self.open.borrow().mode == Mode::Bypass {
            let safe = self.safe_mode.get().session_safe();
            self.open.borrow_mut().mode = safe;
            self.state.borrow_mut().mode = safe;
            self.wanted_mode.set(safe);
        }
        // One source for the hook flag and the socket env var: both come from `approval`.
        let approval = self.approval();
        self.open.borrow_mut().approval_hook = approval.is_some();
        // The delegation binding staged for exactly the next process generation; a start the
        // supervisor did not stage takes none, so it gets no token (fail closed).
        let driver = self.adapter.borrow().driver();
        // agy with no hook to gate it runs in dangerous permissive mode, and the thread says so;
        // worked out again for every process, so it lifts once a start proves the hook.
        let forced = (driver == Driver::Agy && approval.is_none()).then(|| {
            self.unbound
                .borrow()
                .clone()
                .unwrap_or_else(|| FORCED_NO_HOOK.to_owned())
        });
        // It keeps its delegation binding: the supervisor's launch check accepts a forced agy (the
        // skip flag with no proven hook), so its sub-agents keep working.
        self.open.borrow_mut().forced_permissive = forced.is_some();
        self.set_forced(forced);
        let next = ProcessGeneration(self.process_generation.get() + 1);
        // A binding an earlier launch took and never spawned is released before another is
        // taken.
        self.abandon_unspawned_binding();
        let binding = self.hooks.as_ref().and_then(|h| h.binding(driver, next));
        self.bound_generation.set(binding.is_some());
        if binding.is_some() {
            self.unspawned_binding.set(Some(next.0));
        }
        self.open.borrow_mut().delegation = binding.as_ref().and_then(|b| b.open.clone());
        self.refresh_child_sandbox();
        let open = self.open.borrow();
        let mut argv = self.adapter.borrow().argv(&open);
        // The Local runner takes this generation's binding into its startup frame (and nothing,
        // when none was staged).
        self.adapter.borrow_mut().bind_launch(&open);
        // A model server's Claude names this process's model in its settings overlay too.
        agent_core::provider::bind_thread_model_args(&mut argv, open.model.as_deref());
        // Claude shares its thinking only with this hidden flag, so it goes only to a
        // version known to take it (`claude_probe`), and never after the one retry without it.
        // (Never to a remote one: the version probed is this machine's.)
        let thinking = self.adapter.borrow().driver() == Driver::Claude
            && self.remote.is_none()
            && !self.thinking.retried.get()
            && crate::claude_probe::thinking_display_allowed(&open.program);
        if thinking {
            argv.extend(agent_core::claude::THINKING_DISPLAY_ARGS.map(str::to_owned));
        }
        self.thinking.passed.set(thinking);
        self.thinking.refused.set(false);
        self.thinking.init_seen.set(false);
        if let Some(binding) = &binding {
            if driver == Driver::Claude {
                argv.push("--replay-user-messages".to_owned());
            }
            argv.extend(binding.argv_tail.iter().cloned());
            // A sandboxed Claude worker's `--settings` and its profile's (or its model server's
            // overlay) become one, as Claude reads only the last. One that cannot be merged (a
            // file) leaves the worker's own out: its startup check then finds no sandbox and
            // stops it, rather than lose the profile's settings or run commands unsandboxed.
            if driver == Driver::Claude && binding.argv_tail.iter().any(|a| a == "--settings") {
                match agent_core::provider::collapse_settings(argv.clone()) {
                    Ok(merged) => argv = merged,
                    Err(why) => {
                        warn!(%why, "a worker's sandbox settings could not be merged");
                        // The worker's own is the last: it came with the binding, at the end.
                        if let Some(at) = argv.iter().rposition(|a| a == "--settings") {
                            argv.drain(at..(at + 2).min(argv.len()));
                        }
                    }
                }
            }
        }
        let launch = self.launch_env.borrow();
        if let Some(remote) = &self.remote {
            return remote_spec(remote, &argv, &launch.unset);
        }
        // The profile's environment first, so it can never override the approval socket or the
        // delegation binding.
        let mut env = launch.env.clone();
        // A model server's Claude names this process's model for its own aliases and subagents:
        // bound at every spawn, so a respawn on another model moves them with it.
        agent_core::provider::bind_thread_model(&mut env, open.model.as_deref());
        env.extend(approval.as_ref().map(|a| a.env()).unwrap_or_default());
        if let Some(binding) = binding {
            env.extend(binding.env);
        }
        let mut unset = launch.unset.clone();
        // No inherited delegation credential or approval socket ever reaches an agent; its own
        // values (above) are set after these are removed.
        for name in agent_core::delegation::env::STRIP_ON_SPAWN {
            if !unset.iter().any(|u| u == name) {
                unset.push(name.to_owned());
            }
        }
        if approval.is_none() {
            if !unset.iter().any(|u| u == agent_core::approval::ENV_SOCKET) {
                unset.push(agent_core::approval::ENV_SOCKET.to_owned());
            }
            if !unset
                .iter()
                .any(|u| u == crate::approval_server::ENV_HOOK_BIN)
            {
                unset.push(crate::approval_server::ENV_HOOK_BIN.to_owned());
            }
        }
        SpawnSpec {
            argv,
            cwd: (!open.cwd.is_empty()).then(|| open.cwd.clone()),
            env,
            unset,
            key_file: Default::default(),
        }
    }

    /// Starts the next process generation. An agy process that would get
    /// `--dangerously-skip-permissions` first waits for a fresh proof of its hook sources, read
    /// off the main thread just before the spawn: a proof cached earlier (which built the socket
    /// and drives the UI) is never what passes the flag, since a hook file may have appeared
    /// since. Meanwhile the session is starting (alive, no process) and writes to it are held.
    /// A failed proof starts it hookless instead.
    fn start_process(self: &Rc<Self>) {
        // An agent that cannot run on another machine (agy, the Local agent) never starts there.
        // Nor on a machine no longer listed in Settings: asked at every start (the first, a
        // crash restart, an idle resume, a mode or model respawn, a reload).
        if let Err(why) = self.remote_start_allowed() {
            self.error(why);
            return;
        }
        // A new `ssh`: only what it writes says why it fails.
        self.remote_stderr.borrow_mut().clear();
        self.remote_needs_terminal.set(false);
        self.end_pending_switch();
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        self.resuming.set(self.suspended.replace(false));
        self.reported.set(false);
        self.provider_session_up.set(None);
        // A fresh native session (no resume: a new thread, a switch) has nothing to resume yet,
        // whatever the previous one had.
        self.has_conversation
            .set(self.open.borrow().resume.is_some());
        self.prompted.set(false);
        self.clear_agy_read();
        self.canary_cancelled.borrow_mut().clear();
        self.canary_misses.set(0);
        self.interrupted.set(false);
        *self.starting.borrow_mut() = None;
        if self.adapter.borrow().driver() != Driver::Agy || self.approval().is_none() {
            self.spawn_generation(generation);
            self.notify_lifecycle();
            return;
        }
        let target = {
            let open = self.open.borrow();
            crate::hook_config::HookTarget::new(
                &self.launch_env.borrow(),
                Some(PathBuf::from(&open.cwd)).filter(|cwd| !cwd.as_os_str().is_empty()),
            )
        };
        let check = self.hook_check.borrow().clone();
        *self.starting.borrow_mut() = Some(PendingStart {
            generation,
            writes: Vec::new(),
            prompts: Vec::new(),
            news: Vec::new(),
            has_scheduled: false,
        });
        self.state.borrow_mut().alive = true;
        self.notify_lifecycle();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let verdict = gtk4::gio::spawn_blocking(move || check(&target))
                .await
                .unwrap_or_else(|_| Err("the hook check panicked".to_owned()));
            if let Some(inner) = weak.upgrade() {
                inner.finish_proven_start(generation, verdict);
            }
        });
    }

    /// The fresh proof for start `generation` is in. A start that was stopped or replaced
    /// meanwhile is dropped; otherwise the process spawns, with the skip flag only on `Ok`.
    fn finish_proven_start(self: &Rc<Self>, generation: u64, verdict: Result<(), String>) {
        if self.generation.get() != generation {
            return;
        }
        let Some(pending) = self
            .starting
            .borrow_mut()
            .take_if(|p| p.generation == generation)
        else {
            return;
        };
        // A sink can re-enter while the refusal is said (stop the session, or replace it with a
        // new start whose own proof is still out). So the hookless launch is fixed before
        // anything is emitted, and spawned only if this start is still the session's afterwards.
        let (writes, prompts, news, spec) = match verdict {
            Ok(()) => (
                pending.writes,
                pending.prompts,
                pending.news,
                self.launch_spec(),
            ),
            Err(reason) => {
                let refused = self.refuse_unproven_hook(reason);
                let scheduled = pending.has_scheduled;
                if scheduled {
                    self.prompt_in_flight.set(false);
                    self.state.borrow_mut().running_turn = false;
                    self.handoff_in_flight.set(false);
                    *self.active_schedule.borrow_mut() = None;
                    self.adapter.borrow_mut().discard_queued_prompts();
                }
                let spec = self.launch_spec();
                if self.generation.get() != generation || self.stopping.get() {
                    return;
                }
                self.announce_refused_hook(generation, refused);
                if self.generation.get() != generation || self.stopping.get() {
                    return;
                }
                if scheduled {
                    self.notice(
                        "Scheduled prompt cancelled: agy could not verify its approval hook.",
                    );
                    if self.generation.get() != generation || self.stopping.get() {
                        return;
                    }
                    (Vec::new(), Vec::new(), Vec::new(), spec)
                } else {
                    (pending.writes, pending.prompts, pending.news, spec)
                }
            }
        };
        if self.generation.get() != generation || self.stopping.get() {
            return;
        }
        self.spawn_spec_with_writes(generation, spec, writes, prompts, news);
    }

    /// The hook could not be proven right before a start: agy runs without the skip flag and
    /// without its socket from now on, exactly as after a canary trip. Only changes state, and
    /// never reaches the sink; [`Self::announce_refused_hook`] says it.
    fn refuse_unproven_hook(&self, reason: String) -> RefusedHook {
        warn!(%reason, "agy's approval hook could not be proven for this start; it runs hookless");
        // Taken, not dropped here: closing the socket may expire cards through the sink.
        let socket = self.approval.borrow_mut().take();
        if self.wanted_mode.get() == Mode::Bypass {
            self.wanted_mode.set(self.safe_mode.get());
        }
        let mode = effective_mode(true, self.open.borrow().mode.session_safe());
        let changed = self.state.borrow().mode != mode;
        self.open.borrow_mut().mode = mode;
        self.state.borrow_mut().mode = mode;
        let text = format!(
            "Antigravity's approval hook was checked again just before it started, and could not \
             be confirmed: {reason}. {HOOKLESS_STILL}"
        );
        *self.unbound.borrow_mut() = Some(reason);
        RefusedHook {
            socket,
            mode_changed: changed.then_some(mode),
            text,
        }
    }

    /// Says what [`Self::refuse_unproven_hook`] did, each event only while start `generation` is
    /// still the session's (a sink handling one may stop or replace it).
    fn announce_refused_hook(&self, generation: u64, refused: RefusedHook) {
        let RefusedHook {
            socket,
            mode_changed,
            text,
        } = refused;
        drop(socket); // closes it
        if let Some(mode) = mode_changed {
            if self.generation.get() != generation {
                return;
            }
            self.emit(Envelope::new(Event::ModeChanged { mode }));
        }
        if self.generation.get() == generation {
            self.notice(text);
        }
    }

    fn spawn_generation(self: &Rc<Self>, generation: u64) {
        let spec = self.launch_spec();
        // Building the launch can tell the sink something (`set_forced`), which may start, stop
        // or replace this process: only a start still the session's spawns. (`stopping` is no
        // test here: a restart made while stopping, the thinking retry's, is still its own.)
        if self.generation.get() != generation {
            return;
        }
        self.spawn_spec(generation, spec);
    }

    fn spawn_spec(self: &Rc<Self>, generation: u64, spec: SpawnSpec) {
        self.spawn_spec_with_writes(generation, spec, Vec::new(), Vec::new(), Vec::new());
    }

    fn spawn_spec_with_writes(
        self: &Rc<Self>,
        generation: u64,
        mut spec: SpawnSpec,
        writes: Vec<String>,
        prompts: Vec<QueuedPrompt>,
        news: Vec<TakenNews>,
    ) {
        // A model server's key never enters the agent's environment: it goes to a key file for
        // this one process, written off the main thread before the spawn.
        if let Some(key) = crate::agent_proc::take_provider_key(&mut spec) {
            self.spawn_with_key_file(generation, spec, key, writes, prompts, news);
            return;
        }
        if self.adapter.borrow().driver() != Driver::Agy || self.hooks.is_none() {
            self.spawn_spec_now(generation, spec, None);
            self.flush_or_keep(generation, writes, prompts, news);
            return;
        }
        let Some(hooks) = self.hooks.clone() else {
            return;
        };
        use agent_core::delegation::agy_guard::CONFIG_REDIRECT_VARS;
        let home = launch_home(&spec.env, &spec.unset, std::env::var_os("HOME"));
        let redirects = delegation_redirect_names(&spec);
        // Freeze inherited safety inputs across the asynchronous guard. Redirects are never
        // allowed by a delegated launch, so absence is fixed explicitly in the final spec.
        match &home {
            Some(home) => spec
                .env
                .push(("HOME".into(), home.to_string_lossy().into_owned())),
            None => spec.unset.push("HOME".into()),
        }
        for name in CONFIG_REDIRECT_VARS {
            if !redirects.iter().any(|n| n == name) {
                spec.unset.push(name.into());
            }
        }
        let mut facts = DelegationLaunchFacts {
            generation: ProcessGeneration(self.process_generation.get() + 1),
            argv: spec.argv.clone(),
            physical_cwd: PathBuf::new(),
            effective_home: home,
            config_redirect_vars: redirects,
            hook_proven: self.approval().is_some()
                && spec
                    .argv
                    .iter()
                    .any(|arg| arg == "--dangerously-skip-permissions"),
            forced_permissive: self.open.borrow().forced_permissive,
        };
        *self.starting.borrow_mut() = Some(PendingStart {
            generation,
            writes,
            prompts,
            news,
            has_scheduled: false,
        });
        self.state.borrow_mut().alive = true;
        let cwd = spec.cwd.clone();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let physical = gtk4::gio::spawn_blocking(move || {
                let cwd = cwd
                    .map(PathBuf::from)
                    .map(Ok)
                    .unwrap_or_else(std::env::current_dir)?;
                std::fs::canonicalize(cwd)
            })
            .await;
            let Some(inner) = weak.upgrade() else { return };
            if inner.generation.get() != generation
                || inner
                    .starting
                    .borrow()
                    .as_ref()
                    .is_none_or(|p| p.generation != generation)
            {
                return;
            }
            let verdict = match physical {
                Ok(Ok(cwd)) => {
                    facts.physical_cwd = cwd.clone();
                    match (
                        cwd.to_str(),
                        facts
                            .effective_home
                            .as_ref()
                            .is_none_or(|h| h.to_str().is_some()),
                    ) {
                        (Some(cwd), true) => {
                            spec.cwd = Some(cwd.to_owned());
                            hooks.before_spawn(facts.clone()).await
                        }
                        _ => Err("the checked launch paths are not valid UTF-8".into()),
                    }
                }
                _ => Err("the agent's physical working directory could not be checked".into()),
            };
            if inner.generation.get() != generation || inner.stopping.get() {
                return;
            }
            let Some(pending) = inner
                .starting
                .borrow_mut()
                .take_if(|p| p.generation == generation)
            else {
                return;
            };
            let refused = match verdict {
                Err(reason) => Some(format!(
                    "The agent's final delegation launch was refused: {reason}"
                )),
                Ok(()) if delegation_redirect_names(&spec) != facts.config_redirect_vars => Some(
                    "The agent's configuration redirect environment changed during its launch \
                     check; it was not started."
                        .to_owned(),
                ),
                Ok(()) => None,
            };
            if let Some(message) = refused {
                // A switch's new agent refused here goes back to the old one, as one that could
                // not be spawned does.
                if inner.generation.get() == generation && inner.rollback.borrow().is_some() {
                    inner.not_spawned(message);
                    inner.keep_unsent_prompts(pending.prompts);
                    return;
                }
                inner.error(message);
                if inner.generation.get() == generation {
                    inner.finish_process(Some(1), false, None);
                    inner.keep_unsent_prompts(pending.prompts);
                }
                return;
            }
            inner.spawn_spec_now(generation, spec, Some(facts));
            inner.flush_or_keep(generation, pending.writes, pending.prompts, pending.news);
        });
    }

    /// Spawns `spec` once `key` is in a key file of its own ([`crate::agent_proc::write_key_file`]),
    /// holding the start's writes meanwhile, as a hook check does. A start stopped or replaced
    /// meanwhile is dropped (its file with it); one whose file cannot be written is refused.
    fn spawn_with_key_file(
        self: &Rc<Self>,
        generation: u64,
        mut spec: SpawnSpec,
        key: String,
        writes: Vec<String>,
        prompts: Vec<QueuedPrompt>,
        news: Vec<TakenNews>,
    ) {
        *self.starting.borrow_mut() = Some(PendingStart {
            generation,
            writes,
            prompts,
            news,
            has_scheduled: false,
        });
        self.state.borrow_mut().alive = true;
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let written = crate::agent_proc::write_key_file(&mut spec.argv, key).await;
            let Some(inner) = weak.upgrade() else { return };
            if inner.generation.get() != generation || inner.stopping.get() {
                return;
            }
            let Some(pending) = inner
                .starting
                .borrow_mut()
                .take_if(|p| p.generation == generation)
            else {
                return;
            };
            match written {
                Ok(file) => {
                    spec.key_file = file;
                    inner.spawn_spec_now(generation, spec, None);
                    inner.flush_or_keep(generation, pending.writes, pending.prompts, pending.news);
                }
                Err(reason) => {
                    let message = format!("The agent was not started: {reason}.");
                    // A switch's new agent goes back to the old one, as one that could not be
                    // spawned does, and the start's messages are kept for the agent that runs
                    // next.
                    if inner.rollback.borrow().is_some() {
                        inner.not_spawned(message);
                        inner.flush_or_keep(
                            generation,
                            pending.writes,
                            pending.prompts,
                            pending.news,
                        );
                        return;
                    }
                    // Any other start ends as a refused one always has.
                    inner.error(message);
                    inner.finish_process(Some(1), false, None);
                    inner.keep_unsent_prompts(pending.prompts);
                }
            }
        });
    }

    /// After a held start's spawn: its writes go to the process, or, when it did not spawn (a
    /// failed spawn may already have rolled back to the previous agent), the messages behind
    /// them are queued again.
    fn flush_or_keep(
        &self,
        generation: u64,
        writes: Vec<String>,
        prompts: Vec<QueuedPrompt>,
        news: Vec<TakenNews>,
    ) {
        let spawned = self.generation.get() == generation
            && self.proc.borrow().as_ref().is_some_and(|p| p.is_alive());
        if spawned {
            self.flush_start_writes(generation, writes);
            for news in news {
                self.news_delivered(news);
            }
        } else {
            // Given back before the messages are queued again, so the resend can take it.
            drop(news);
            self.keep_unsent_prompts(prompts);
        }
    }

    /// User messages that never reached an agent (its start was refused, did not spawn, or was
    /// torn down by anything but the user's own stop): queued again, in order and ahead of
    /// anything newer, as the user wrote them. Sent the ordinary way when the agent next starts,
    /// so whichever agent and handoff are current then apply. The notice is said, not stored:
    /// the queue lives in memory only, and a stored promise could outlast it.
    fn keep_unsent_prompts(&self, prompts: Vec<QueuedPrompt>) {
        if prompts.is_empty() {
            return;
        }
        let kept = prompts.len();
        // Their turn never opened: nothing is running, and the next message must queue behind.
        self.state.borrow_mut().running_turn = false;
        for queued in prompts.into_iter().rev() {
            self.hold_queued_prompt(queued);
        }
        // Behind messages written for a switch's new agent, the queue is held, not sent when the
        // agent next starts: the user is told that instead (once), and how to send them.
        if self.switch_marked() > 0 && self.switch_confirming.get().is_none() {
            if self.switch_failed.get().is_some() {
                self.announce_failed_switch();
            } else if !self.switch_held.get() {
                self.hold_for_switch(None, "did not go ahead");
            }
            return;
        }
        self.deliver(&Envelope::new(Event::Notice {
            text: if kept == 1 {
                "Your message did not reach the agent. It is kept, and goes first when the agent \
                 next starts."
                    .to_owned()
            } else {
                format!(
                    "Your {kept} messages did not reach the agent. They are kept, and go first \
                     when the agent next starts."
                )
            },
        }));
        // Among them, any written for a switch whose new agent rolled back: held, and said so.
        self.announce_failed_switch();
    }

    /// A binding taken for a start that ended without a process (refused, failed to spawn, or
    /// stopped first) is released: no exit will ever be observed for it to end it otherwise.
    fn abandon_unspawned_binding(&self) {
        if let Some(generation) = self.unspawned_binding.take() {
            if let Some(hooks) = &self.hooks {
                hooks.launch_abandoned(ProcessGeneration(generation));
            }
        }
    }

    fn flush_start_writes(&self, generation: u64, writes: Vec<String>) {
        if self.generation.get() == generation {
            if let Some(proc) = self.proc.borrow().as_ref().filter(|p| p.is_alive()) {
                for line in &writes {
                    proc.write_line(line);
                }
            }
        }
    }

    fn spawn_spec_now(
        self: &Rc<Self>,
        generation: u64,
        spec: SpawnSpec,
        facts: Option<DelegationLaunchFacts>,
    ) {
        let (w_out, w_err, w_exit) = (
            Rc::downgrade(self),
            Rc::downgrade(self),
            Rc::downgrade(self),
        );
        let spawned = AgentProcess::spawn(
            &spec,
            move |line| {
                if let Some(s) = w_out.upgrade() {
                    s.on_line(generation, line, false);
                }
            },
            move |line| {
                if let Some(s) = w_err.upgrade() {
                    s.on_line(generation, line, true);
                }
            },
            move |code| {
                if let Some(s) = w_exit.upgrade() {
                    s.on_exit(generation, code);
                }
            },
        );
        match spawned {
            Ok(proc) => {
                let process_generation = self.process_generation.get() + 1;
                self.process_generation.set(process_generation);
                // Its binding reached a process, whose exit ends it.
                self.unspawned_binding.set(None);
                *self.launch_facts.borrow_mut() = facts;
                let (pid, watch) = (proc.pid(), proc.exit_watch());
                let w_long = Rc::downgrade(self);
                proc.connect_long_line(move || {
                    if let Some(s) = w_long.upgrade() {
                        s.on_frame_lost(generation);
                    }
                });
                let w_write = Rc::downgrade(self);
                proc.connect_write_failure(move |why| {
                    if let Some(s) = w_write.upgrade() {
                        s.on_write_failed(generation, &why);
                    }
                });
                {
                    let mut watches = self.watches.borrow_mut();
                    watches.retain(|(_, w)| w.phase() != StopPhase::Exited);
                    watches.push((process_generation, watch.clone()));
                }
                let handshake = self.adapter.borrow_mut().handshake();
                for line in &handshake {
                    proc.write_line(line);
                }
                *self.proc.borrow_mut() = Some(proc);
                self.state.borrow_mut().alive = true;
                if let Some(hooks) = &self.hooks {
                    hooks.process_started(ProcessGeneration(process_generation), pid, watch);
                }
            }
            Err(e) => self.not_spawned(e),
        }
    }

    /// A start that got no process (the spawn failed, or what it needed first could not be
    /// made): no turn, and a switch's new agent goes back to the old one.
    fn not_spawned(self: &Rc<Self>, e: String) {
        {
            // No process, so no turn: a prompt written into the start opened none.
            let mut state = self.state.borrow_mut();
            state.alive = false;
            state.running_turn = false;
        }
        *self.active_schedule.borrow_mut() = None;
        self.abandon_unspawned_binding();
        // Nothing will complete a turn: a pending handoff goes out with the next prompt.
        self.handoff_in_flight.set(false);
        // A switch's new agent that cannot even be spawned: back to the old one.
        if self.rollback.borrow().is_some() {
            self.reject_model_change();
        }
        if self.roll_back_unstarted(&e) {
            return;
        }
        let pending = self
            .pending_model
            .borrow()
            .as_ref()
            .map(|p| p.model.clone());
        if let Some(model) = pending {
            self.emit(Envelope::new(Event::ModelChangeFailed {
                model,
                message: e,
            }));
        } else {
            self.error(e);
        }
    }

    /// A switch's new agent that never started (not spawned, refused, or gone before it
    /// started): back to the old one, saying `reason`. Whether there was a switch to undo. The
    /// switch is taken first: `roll_back` starts a process, whose own failure lands back here.
    fn roll_back_unstarted(self: &Rc<Self>, reason: &str) -> bool {
        let previous = self.rollback.borrow_mut().take();
        let Some(previous) = previous else {
            return false;
        };
        self.roll_back(previous, reason);
        true
    }

    fn approval(&self) -> Option<ApprovalHandle> {
        self.approval.borrow().clone()
    }

    /// Whether an Antigravity `step_update` line needs its thinking (and tool-call args) read
    /// from the native transcript. `agy` streams token usage over stdout but omits the raw
    /// thinking block, persisting it to disk. Pure: the read itself is the caller's job, on a
    /// worker thread.
    fn agy_enrich_job(&self, line: &str) -> Option<AgyEnrichJob> {
        if self.adapter.borrow().driver() != Driver::Agy || !line.contains("\"step_update\"") {
            return None;
        }
        let val: serde_json::Value = serde_json::from_str(line).ok()?;
        if val.get("event").and_then(serde_json::Value::as_str) != Some("step_update") {
            return None;
        }
        let step = val.get("step_update")?.as_object()?;
        let has_thinking = step
            .get("thinking")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|t| !t.trim().is_empty());
        let media = agy_may_be_image_read(step);
        if has_thinking && !media {
            return None;
        }
        let step_index = step.get("step_index")?.as_u64()?;
        match self.last_enriched_step.get() {
            Some((index, _)) if index == step_index && !media => return None,
            Some((index, true)) if index == step_index => return None,
            _ => {}
        }
        let conv_id = step
            .get("conversation_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .or_else(|| self.state.borrow().native_id.clone())?;
        Some(AgyEnrichJob {
            val,
            conv_id,
            step_index,
            media,
        })
    }

    fn on_line(self: &Rc<Self>, generation: u64, line: &str, stderr: bool) {
        if generation != self.generation.get() {
            return;
        }
        // A remote session's ssh writes why it failed to stderr: its last lines are kept,
        // bounded, for its exit.
        if stderr && self.remote.is_some() {
            let mut tail = self.remote_stderr.borrow_mut();
            if tail.len() == REMOTE_STDERR_LINES {
                tail.pop_front();
            }
            tail.push_back(
                agent_core::text::truncate_bytes(line, REMOTE_STDERR_LINE_BYTES).to_owned(),
            );
        }
        self.look_for_unblock();
        // Every raw line, in arrival order, before agy's hold (read-back; memory only).
        if let Some(hooks) = &self.hooks {
            hooks.line(
                ProcessGeneration(self.process_generation.get()),
                line,
                stderr,
            );
            if generation != self.generation.get() {
                return; // the hook stopped this process
            }
        }
        self.on_line_in_order(generation, line, stderr);
    }

    /// [`Self::on_line`] after the hooks saw it: a line held behind an agy transcript read
    /// comes back here, so the hooks see each line once.
    fn on_line_in_order(self: &Rc<Self>, generation: u64, line: &str, stderr: bool) {
        if generation != self.generation.get() {
            return;
        }
        match self.agy_reading.get() {
            Some(reading) if reading == generation => {
                // A transcript read is in flight: keep the order the adapter must see.
                let bytes = self.agy_hold_bytes.get().saturating_add(line.len());
                self.agy_hold_bytes.set(bytes);
                let held = {
                    let mut hold = self.agy_hold.borrow_mut();
                    hold.push_back((line.to_owned(), stderr));
                    hold.len()
                };
                if held >= AGY_HOLD_LINES || bytes >= AGY_HOLD_BYTES {
                    warn!(
                        lines = held,
                        bytes, "output outran the agy transcript read; showing it without it"
                    );
                    let ticket = self.agy_job.borrow().as_ref().map(|(ticket, _)| *ticket);
                    if let Some(ticket) = ticket {
                        self.finish_agy_read(ticket, agy_transcript::StepRecord::default());
                    }
                }
                return;
            }
            // Left over from a replaced process.
            Some(_) => self.clear_agy_read(),
            None => {}
        }
        if !stderr && self.agy_reads.get() < AGY_MAX_READS {
            if let Some(job) = self.agy_enrich_job(line) {
                // agy keeps its transcript under the HOME it runs with: the profile's, if set.
                let home = {
                    let launch = self.launch_env.borrow();
                    launch_home(&launch.env, &launch.unset, std::env::var_os("HOME"))
                };
                if let Some(home) = home {
                    self.start_agy_read(generation, home, job);
                    return;
                }
            }
        }
        self.dispatch_line(generation, line, stderr);
    }

    /// Reads the transcript for `job` on a worker, holding the lines that follow until it
    /// answers or [`AGY_READ_DEADLINE`] passes.
    fn start_agy_read(
        self: &Rc<Self>,
        generation: u64,
        home: std::path::PathBuf,
        job: AgyEnrichJob,
    ) {
        let ticket = self.agy_ticket.get().wrapping_add(1);
        self.agy_ticket.set(ticket);
        let (conv_id, step_index) = (job.conv_id.clone(), job.step_index);
        let waits = if job.media { AGY_MEDIA_WAITS } else { 0 };
        self.agy_reading.set(Some(generation));
        *self.agy_job.borrow_mut() = Some((ticket, job));
        self.agy_reads.set(self.agy_reads.get() + 1);

        let read = std::sync::Arc::clone(&self.agy_reader.borrow());
        let read = gtk4::gio::spawn_blocking(move || {
            let mut record = read(&home, &conv_id, step_index);
            for _ in 0..waits {
                if !record.media.is_empty() {
                    break;
                }
                std::thread::sleep(AGY_MEDIA_WAIT);
                record = read(&home, &conv_id, step_index);
            }
            record
        });
        let me = Rc::clone(self);
        glib::spawn_future_local(async move {
            let record = read.await.unwrap_or_default();
            me.agy_reads.set(me.agy_reads.get().saturating_sub(1));
            me.finish_agy_read(ticket, record);
        });
        let weak = Rc::downgrade(self);
        let deadline = self.agy_deadline.get();
        glib::spawn_future_local(async move {
            glib::timeout_future(deadline).await;
            let Some(me) = weak.upgrade() else { return };
            if me.agy_job.borrow().as_ref().map(|(t, _)| *t) == Some(ticket) {
                warn!("the agy transcript read is late; showing the step without it");
                me.finish_agy_read(ticket, agy_transcript::StepRecord::default());
            }
        });
    }

    /// Ends read `ticket` with what it found (nothing when given up): the step goes to the
    /// adapter, then the lines held behind it, then a deferred exit. A read already ended, or
    /// whose process is gone, does nothing.
    fn finish_agy_read(self: &Rc<Self>, ticket: u64, record: agy_transcript::StepRecord) {
        let job = {
            let mut pending = self.agy_job.borrow_mut();
            match pending.as_ref() {
                Some((current, _)) if *current == ticket => pending.take(),
                _ => None,
            }
        };
        let Some((_, job)) = job else { return };
        let Some(generation) = self.agy_reading.take() else {
            return;
        };
        let enriched = self.apply_agy_record(job, record);
        self.dispatch_line(generation, &enriched, false);
        loop {
            if self.agy_reading.get().is_some() {
                return; // a later line started its own read; it drains the rest
            }
            let next = self.agy_hold.borrow_mut().pop_front();
            let Some((held, held_stderr)) = next else {
                break;
            };
            self.agy_hold_bytes
                .set(self.agy_hold_bytes.get().saturating_sub(held.len()));
            self.on_line_in_order(generation, &held, held_stderr);
        }
        if let Some((exit_gen, code)) = self.agy_deferred_exit.take() {
            self.on_exit(exit_gen, code);
        }
    }

    /// Merges a transcript record into the step: its thinking, and its tool calls with args
    /// decoded (`transcript_calls`), exposed for the card-title builder in agent-core.
    fn apply_agy_record(&self, job: AgyEnrichJob, record: agy_transcript::StepRecord) -> String {
        let AgyEnrichJob {
            mut val,
            step_index,
            media,
            ..
        } = job;
        let original = val.to_string();
        let Some(step) = val
            .get_mut("step_update")
            .and_then(serde_json::Value::as_object_mut)
        else {
            return original;
        };
        if record.is_empty() {
            return original;
        }
        self.last_enriched_step.set(Some((step_index, media)));
        if let Some(thinking) = record.thinking {
            if let Some(info) = step
                .get_mut("tool_info")
                .and_then(serde_json::Value::as_object_mut)
            {
                info.insert(
                    "thinking".to_owned(),
                    serde_json::Value::String(thinking.clone()),
                );
            }
            step.insert("thinking".to_owned(), serde_json::Value::String(thinking));
        }
        if !record.calls.is_empty() {
            let calls = record
                .calls
                .into_iter()
                .map(|c| serde_json::json!({ "name": c.name, "args": c.args }))
                .collect();
            step.insert(
                "transcript_calls".to_owned(),
                serde_json::Value::Array(calls),
            );
        }
        if !record.media.is_empty() {
            let media = record
                .media
                .iter()
                .map(|path| serde_json::Value::String(path.to_string_lossy().into_owned()))
                .collect();
            step.insert(
                "transcript_media".to_owned(),
                serde_json::Value::Array(media),
            );
        }
        val.to_string()
    }

    /// Feeds one line to the adapter and handles what comes out.
    fn dispatch_line(self: &Rc<Self>, generation: u64, line: &str, stderr: bool) {
        if generation != self.generation.get() {
            return;
        }
        if stderr
            && self.thinking.passed.get()
            && agent_core::claude::refuses_thinking_display(line)
        {
            // Not the user's error: the exit that follows is retried without the flag.
            warn!("claude refused --thinking-display; retrying without it");
            self.thinking.refused.set(true);
            return;
        }
        if !stderr && line.contains("\"init\"") {
            // What a Claude `init` says it is: the next launch's thinking-flag gate.
            if let Ok(frame) = serde_json::from_str::<serde_json::Value>(line) {
                if frame["type"] == "system" && frame["subtype"] == "init" {
                    self.thinking.init_seen.set(true);
                    self.pre_init_prompts.borrow_mut().clear();
                }
                // A remote Claude's version is the other machine's: never recorded against a
                // program name this machine's probe keys on.
                if let Some(version) =
                    agent_core::claude::session_version(&frame).filter(|_| self.remote.is_none())
                {
                    crate::claude_probe::note_version(&self.open.borrow().program, version);
                }
            }
        }
        // A turn Claude ran itself for a finished background task is not one our prompt
        // started: its end never spends a handoff (`handoff_turn_end`). Read from the frame,
        // which says where the turn came from; the TurnCompleted it becomes does not.
        self.turn_from_task.set(
            !stderr
                && line.contains("task-notification")
                && serde_json::from_str::<serde_json::Value>(line).is_ok_and(|frame| {
                    frame["type"] == "result" && frame["origin"]["kind"] == "task-notification"
                }),
        );
        let envelopes = if stderr {
            self.adapter.borrow_mut().feed_stderr(line)
        } else {
            self.adapter.borrow_mut().feed(line)
        };
        // The adapter accepted the agent's answer to its handshake: it is up. Claude reports its
        // session only with the first prompt's turn, and Codex's reply carries no event, so
        // neither `SessionStarted` nor any envelope can be waited for.
        if !self.reported.get() && self.adapter.borrow().handshake_answered() {
            self.mark_up();
        }
        self.dispatch_envelopes(generation, envelopes);
    }

    fn dispatch_envelopes(self: &Rc<Self>, generation: u64, envelopes: Vec<Envelope>) {
        for env in envelopes {
            self.observe(&env);
            if generation != self.generation.get() {
                return; // a hook stopped the process
            }
            let Some(env) = self.gate_form(env) else {
                continue; // declined before it was shown; the notice is out
            };
            let Some(env) = self.hold_codex_permissions(generation, env) else {
                continue; // shown once its targets are checked on disk
            };
            let Some(env) = self.gate_child_approval(env) else {
                continue; // denied by the child's inherited authority; the card is resolved
            };
            let (env, auto) = self.gate_approval(env);
            let lost_resume = self.is_lost_codex_resume(&env);
            self.emit(env.clone());
            if lost_resume {
                self.hand_off_to_fresh_codex_thread();
            }
            self.watch_tool_step(&env);
            self.arm_approval_deadline(&env);
            if auto {
                self.auto_approve(&env);
            }
            if generation != self.generation.get() {
                return; // the process was replaced while handling this envelope
            }
        }
        self.drain_outbox();
    }

    // ---- hook canary ----

    /// agy runs with `--dangerously-skip-permissions`, so the hook is its only gate. If the hook
    /// entry is not really firing (edited away, a narrower matcher, a different agy build), every
    /// tool would run unasked. So each state-changing tool step must be matched by a query the
    /// hook sent us. The query and the step travel on different channels, hence the grace.
    ///
    /// Scope: command (task management and scheduling included), file edit, MCP, subagent and web
    /// steps. Unclassified (`Tool`) steps are not watched: agy's internal steps (finish, wait) are
    /// not known to be hooked, and killing a healthy session over one would be worse than missing
    /// it.
    fn watch_tool_step(self: &Rc<Self>, env: &Envelope) {
        match &env.event {
            Event::ItemStarted { kind, input, .. } => {
                let Some(tools) = canary_tools(*kind) else {
                    return;
                };
                let Some(approval) = self.approval() else {
                    return;
                };
                // The step names its tool: only a query for that very tool covers it. A step
                // that does not name one of the kind's tools falls back to the whole group.
                let exact = step_tool(input.as_ref(), tools);
                if self.adapter.borrow().driver() != Driver::Agy
                    || consume_for_step(&approval, exact.as_deref(), tools)
                {
                    return;
                }
                let item_id = env.item.clone();
                if let Some(id) = &item_id {
                    if self.canary_cancelled.borrow().contains(id) {
                        return;
                    }
                }
                let weak = Rc::downgrade(self);
                let generation = self.generation.get();
                let process_generation = self.process_generation.get();
                let grace = self.canary_grace.get();
                glib::spawn_future_local(async move {
                    glib::timeout_future(grace).await;
                    let Some(inner) = weak.upgrade() else { return };
                    // That process is already gone: replaced, or stopped or exited, which leaves
                    // `generation` as it was. A dead agy runs no more tools to gate.
                    if inner.generation.get() != generation
                        || inner.process_generation.get() != process_generation
                        || !inner.state.borrow().alive
                    {
                        return;
                    }
                    if inner
                        .approval()
                        .is_some_and(|a| consume_for_step(&a, exact.as_deref(), tools))
                    {
                        return;
                    }
                    if let Some(id) = &item_id {
                        if inner.canary_cancelled.borrow().contains(id) {
                            return;
                        }
                    }
                    inner.trip_canary();
                });
            }
            // Only a step the adapter reports refused before it ran (`Declined`) is let off: it
            // ran nothing. A step that ran and then failed, or was interrupted, ran unasked all
            // the same; its error text is never read here, as a tool can print anything.
            Event::ItemCompleted {
                status: ItemStatus::Declined,
                ..
            } => {
                if let Some(id) = &env.item {
                    self.canary_cancelled.borrow_mut().insert(id.clone());
                }
            }
            _ => {}
        }
    }

    /// The user's home, for the dotfile rule of the path check; none under test.
    fn home() -> Option<PathBuf> {
        if cfg!(test) {
            return None;
        }
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|h| h.is_absolute())
    }

    /// The thread's directory, and the working directory the call's rule is judged in: `cwd` in
    /// its input, else the thread's; none for a Claude file call (Claude's own directory moves
    /// with `cd`, so a relative path is never offered or matched).
    fn rule_dirs(
        &self,
        input: &serde_json::Value,
        action: Option<&crate::always_allow::Action>,
    ) -> (PathBuf, Option<String>) {
        let open_cwd = self.open.borrow().cwd.clone();
        let file_call = action.is_some_and(|a| {
            matches!(
                a.kind(),
                crate::always_allow::ActionKind::Edit | crate::always_allow::ActionKind::Read
            )
        });
        let cwd = if file_call && self.adapter.borrow().driver() == Driver::Claude {
            None
        } else {
            Some(
                input
                    .get("cwd")
                    .and_then(serde_json::Value::as_str)
                    .filter(|c| !c.is_empty())
                    .map_or_else(|| open_cwd.clone(), str::to_owned),
            )
        };
        (PathBuf::from(open_cwd), cwd)
    }

    /// Whether an Always rule allows `action`, from the cached store. An unusable file allows
    /// nothing: saved rules are off, the notice names the file once per thread, and the file is
    /// never touched.
    fn saved_allow(
        &self,
        action: &crate::always_allow::Action,
        ctx: &crate::always_allow::Context,
    ) -> bool {
        // The cache borrow ends inside the helper, before any notice goes out.
        match crate::always_allow::saved_allow(&self.saved_rules, action, ctx) {
            Ok(allowed) => allowed,
            Err(notice) => {
                warn!("approval rules file unusable; saved rules are off");
                if !self.rules_blocked_noticed.replace(true) {
                    self.notice(notice);
                }
                false
            }
        }
    }

    /// Codex fields an approval request is known to carry. Any other field with a
    /// value (an escalation, extra permissions, a grant root) means the request is not the plain
    /// call a rule was made for, so it is never auto-accepted.
    fn codex_plain_request(tool: &str, input: &serde_json::Value) -> bool {
        const COMMAND: &[&str] = &[
            "kind",
            "threadId",
            "turnId",
            "itemId",
            "startedAtMs",
            "environmentId",
            "command",
            "cwd",
            "commandActions",
            "proposedExecpolicyAmendment",
            "availableDecisions",
            "reason",
        ];
        // `changes` is the adapter's own: the diff it takes from the item that started the patch.
        const FILE: &[&str] = &[
            "kind",
            "threadId",
            "turnId",
            "itemId",
            "startedAtMs",
            "reason",
            "changes",
        ];
        let (known, kind) = match tool {
            "command_execution" => (COMMAND, "command"),
            "file_change" => (FILE, "fileChange"),
            // An MCP tool-call approval carries the call's own arguments, which an MCP rule does
            // not judge (it names the tool, whatever its arguments). The adapter names `mcp__`
            // tools only for a request it tied to one open call (`on_mcp_tool_approval`).
            t if t.starts_with("mcp__") => return true,
            _ => return false,
        };
        let Some(fields) = input.as_object() else {
            return false;
        };
        let kind_ok = match fields.get("kind") {
            None | Some(serde_json::Value::Null) => true,
            Some(k) => k.as_str() == Some(kind),
        };
        kind_ok
            && fields
                .iter()
                .all(|(k, v)| known.contains(&k.as_str()) || v.is_null())
    }

    /// The app's own approval gate for Claude and Codex (agy's is its socket). For an
    /// `ApprovalRequested` envelope it sets the buttons that mean the same everywhere ("Allow for
    /// session" only where a rule could match the call; "Always allow" also needs a rules file and
    /// a kind it applies to: shell, a contained edit, an MCP tool), says what Always keeps,
    /// records the call for the answer, and returns
    /// whether a session rule of this agent or an Always rule already allows it. With saved rules
    /// off ([`crate::always_allow::saved_rules_enabled`]) Always neither applies nor is offered.
    fn gate_approval(&self, mut env: Envelope) -> (Envelope, bool) {
        let driver = self.adapter.borrow().driver();
        if driver == Driver::Agy {
            return (env, false);
        }
        // A call on another machine: rules are judged against this machine's files, so none is
        // offered, recorded or applied, and nothing answers the card but the user (Allow once or
        // Deny), whatever the mode. A Codex permission request included.
        if self.remote.is_some() {
            if let Event::ApprovalRequested {
                options, remembers, ..
            } = &mut env.event
            {
                agent_core::remote::approval_options(options);
                *remembers = None;
            }
            return (env, false);
        }
        // A Codex permission request is never matched, answered or remembered by a rule.
        if matches!(&env.event, Event::ApprovalRequested { tool, .. }
            if tool == agent_core::codex::PERMISSIONS_TOOL)
        {
            return (env, false); // narrowed by `hold_codex_permissions`
        }
        let Some(request) = env.request.clone() else {
            return (env, false);
        };
        let Event::ApprovalRequested {
            tool,
            input,
            options,
            remembers,
            ..
        } = &mut env.event
        else {
            return (env, false);
        };
        if tool == agent_core::local_mcp::APPROVAL_TOOL {
            let stamp =
                serde_json::from_value::<agent_core::local_mcp::ApprovalCard>(input.clone())
                    .ok()
                    .map(|card| card.binding);
            if driver != Driver::Local
                || stamp.as_ref() != self.adapter.borrow().local_mcp_approval(&request).as_ref()
                || stamp.is_none()
            {
                options.retain(|decision| matches!(decision, Decision::Deny | Decision::Cancel));
                *remembers = None;
                return (env, false);
            }
        }
        let action = crate::always_allow::Action::of(tool, input);
        let (workspace, cwd) = self.rule_dirs(input, action.as_ref());
        let home = Self::home();
        let ctx = crate::always_allow::Context {
            driver: driver.info().key,
            workspace: &workspace,
            cwd: cwd.as_deref(),
            home: home.as_deref(),
        };
        // In a supervised child, a rule applies, and a card offers to keep one, only where
        // its gate says (inside its own lease, a writing mode within the parent's ceiling); a
        // card the gate forced (`AskOnly`) offers none.
        let forced = self.ask_only.borrow().contains(&request);
        let rule_ok = !forced
            && action
                .as_ref()
                .is_some_and(|a| self.rule_may_apply(a, cwd.as_deref()));
        let offer = rule_ok
            && action
                .as_ref()
                .is_some_and(|a| crate::always_allow::offerable(a, &ctx));
        // Automatic Pattern Approvals off: saved rules neither approve nor are offered.
        let saved_on = crate::always_allow::saved_rules_enabled();
        let always = offer
            && saved_on
            && self.saved_rules.borrow().is_some()
            && action
                .as_ref()
                .is_some_and(crate::always_allow::always_offerable);
        options.retain(|d| match d {
            Decision::AllowForSession => offer,
            Decision::AllowAlways => always,
            _ => true,
        });
        *remembers = action.as_ref().and_then(|a| {
            crate::approval_server::card_note(
                a,
                &ctx,
                options.contains(&Decision::AllowForSession),
                options.contains(&Decision::AllowAlways),
            )
        });
        // A Codex request with a field a plain call does not carry (an escalation) is never
        // answered by the app, by a rule or by Accept edits.
        let plain = driver != Driver::Codex || Self::codex_plain_request(tool, input);
        // Codex Accept edits runs on `untrusted`: the app accepts edits whose every path is
        // in the workspace and not sensitive; anything else, and every shell command, asks.
        // A child's Accept edits auto also needs every target to be one its rules may cover.
        let codex_accept_edit = driver == Driver::Codex
            && tool == "file_change"
            && self.state.borrow().mode == Mode::AcceptEdits
            && !forced
            && codex_edits_contained(input, &workspace, home.as_deref())
            && (self.child.is_none()
                || crate::always_allow::codex_change_targets(input).is_some_and(|targets| {
                    targets.iter().all(|path| {
                        let edit = crate::always_allow::Action::Edit {
                            path: (*path).to_owned(),
                        };
                        self.rule_may_apply(&edit, cwd.as_deref())
                    })
                }));
        // A Claude child runs `--permission-mode default`, so its CLI never accepts an edit
        // itself and the gate sees every call. Its Accept edits is answered here: an edit whose
        // target its rules may cover (inside its lease, not sensitive, within the ceiling).
        let claude_child_accept_edit = driver == Driver::Claude
            && self.child.is_some()
            && self.state.borrow().mode == Mode::AcceptEdits
            && !forced
            && matches!(action, Some(crate::always_allow::Action::Edit { .. }))
            && action
                .as_ref()
                .is_some_and(|a| self.rule_may_apply(a, cwd.as_deref()));
        // A Local child asks before every edit (its runner's supervised gate), so its Accept
        // edits is answered here, as a Claude child's is.
        // The target the runner resolved (and will write) must be one its rules may cover too.
        let local_child_accept_edit = driver == Driver::Local
            && self.child.is_some()
            && self.state.borrow().mode == Mode::AcceptEdits
            && !forced
            && matches!(action, Some(crate::always_allow::Action::Edit { .. }))
            && action
                .as_ref()
                .is_some_and(|a| self.rule_may_apply(a, cwd.as_deref()))
            && input
                .get(agent_core::local_agent::RESOLVED_PATH)
                .and_then(serde_json::Value::as_str)
                .is_some_and(|resolved| {
                    let edit = crate::always_allow::Action::Edit {
                        path: resolved.to_owned(),
                    };
                    self.rule_may_apply(&edit, cwd.as_deref())
                });
        let accept_edit = codex_accept_edit || claude_child_accept_edit || local_child_accept_edit;
        // Dangerous permissive mode: the agent's own bypass should leave nothing to ask, and
        // whatever still arrives (escalations included) is approved, as the user agreed to. A
        // supervised child never runs it.
        let bypass = self.state.borrow().mode == Mode::Bypass && self.child.is_none();
        let bridge = self.bound_generation.get()
            && !forced
            && self.adapter.borrow().is_own_bridge_approval(&request);
        let auto = options.contains(&Decision::Allow)
            && (bridge
                || bypass
                || plain
                    && (accept_edit
                        || rule_ok
                            && action.as_ref().is_some_and(|a| {
                                let in_session =
                                    self.session_rules.borrow().matches_session(a, &ctx);
                                in_session || saved_on && self.saved_allow(a, &ctx)
                            })));
        // The folder the card offered (pinned: the answer keeps it only if it is still the same).
        let shown = action
            .as_ref()
            .filter(|_| options.contains(&Decision::AllowForSession))
            .and_then(|a| crate::always_allow::session_folder(a, &ctx));
        if let Some(action) = action {
            self.pending_rules
                .borrow_mut()
                .insert(request, (action, cwd, shown));
        }
        (env, auto)
    }

    /// Claude blocks on a `can_use_tool` request for as long as the app stays silent. A request
    /// still unanswered at the deadline is denied with a notice (fail closed), as agy's socket
    /// does. A request answered, cancelled or expired by then is no longer pending: nothing is
    /// sent.
    fn arm_approval_deadline(self: &Rc<Self>, env: &Envelope) {
        // AskUserQuestion arrives as `QuestionRequested`, which is intentionally not timed.
        if self.adapter.borrow().driver() != Driver::Claude
            || !matches!(env.event, Event::ApprovalRequested { .. })
        {
            return;
        }
        let Some(request) = env.request.clone() else {
            return;
        };
        let weak = Rc::downgrade(self);
        let deadline = self.approval_deadline.get();
        glib::spawn_future_local(async move {
            glib::timeout_future(deadline).await;
            if let Some(inner) = weak.upgrade() {
                inner.expire_approval(&request);
            }
        });
    }

    fn expire_approval(self: &Rc<Self>, request: &str) {
        if !self
            .adapter
            .borrow()
            .pending_request_ids()
            .iter()
            .any(|id| id == request)
        {
            return;
        }
        self.pending_rules.borrow_mut().remove(request);
        let denied = self.deny_request(
            request,
            "No answer in agent-terminal before the deadline; denied.",
        );
        if denied {
            self.emit(
                Envelope::new(Event::ApprovalResolved {
                    decision: Decision::Deny,
                })
                .request(request),
            );
            self.notice("A permission request got no answer in time and was denied.");
        }
    }

    /// Answers `env`'s request Allow once its card is out (the card then shows it resolved).
    fn auto_approve(self: &Rc<Self>, env: &Envelope) {
        let Some(req) = env.request.clone() else {
            return;
        };
        info!("auto-approving a call allowed by the session's policy");
        let weak = Rc::downgrade(self);
        glib::MainContext::ref_thread_default().invoke_local(move || {
            if let Some(inner) = weak.upgrade() {
                inner.respond_approval(&req, Decision::Allow);
            }
        });
    }

    /// The rule "Allow for session" / "Always allow" would keep for a Claude or Codex call,
    /// judged afresh by [`crate::always_allow::decide`] (the card's buttons are not trusted), with
    /// what the user should know about it ([`crate::always_allow::Rule::warnings`]). Pure:
    /// nothing is kept until the agent has taken the answer ([`Self::keep_rule`]).
    fn plan_rule(
        &self,
        pending: Option<&PendingRule>,
        decision: Decision,
        custom: Option<crate::always_allow::Rule>,
    ) -> Result<(crate::always_allow::Rule, Vec<String>), String> {
        let driver = self.adapter.borrow().driver();
        let workspace = PathBuf::from(self.open.borrow().cwd.clone());
        let home = Self::home();
        let ctx = crate::always_allow::Context {
            driver: driver.info().key,
            workspace: &workspace,
            cwd: pending.and_then(|(_, cwd, _)| cwd.as_deref()),
            home: home.as_deref(),
        };
        let scope = if decision == Decision::AllowAlways {
            crate::always_allow::Scope::Always
        } else {
            crate::always_allow::Scope::Session
        };
        crate::always_allow::decide_as_shown(
            pending.map(|(a, _, _)| a),
            custom,
            scope,
            &ctx,
            pending.and_then(|(_, _, shown)| shown.as_deref()),
        )
        .map(|rule| {
            let warnings = rule.warnings(scope, Some(&ctx));
            (rule, warnings)
        })
    }

    /// Keeps `rule`: for the session at once, and for an Always answer also in the rules file,
    /// written off the main thread (a failure is said in a notice; the session rule stands).
    /// Nothing reaches the file while saved rules are off.
    fn keep_rule(&self, rule: crate::always_allow::Rule, decision: Decision) {
        let path = self
            .saved_rules
            .borrow()
            .as_ref()
            .filter(|_| crate::always_allow::saved_rules_enabled())
            .map(|cache| cache.path().to_owned());
        if let (Decision::AllowAlways, Some(path)) = (decision, path) {
            let weak = self.weak_self.borrow().clone();
            let saved = rule.clone();
            glib::spawn_future_local(async move {
                let target = path.clone();
                // Checked again at the write: the switch may have turned off since the answer.
                let result = gtk4::gio::spawn_blocking(move || {
                    crate::always_allow::AlwaysRules::remember_while(
                        &target,
                        saved,
                        &crate::always_allow::saved_rules_enabled,
                    )
                })
                .await;
                let Some(inner) = weak.and_then(|w| w.upgrade()) else {
                    return;
                };
                match result {
                    Ok(Ok(_)) => info!("remembered an always-allow rule"),
                    Ok(Err(e)) => {
                        warn!(error = %e, "always-allow rule not saved");
                        inner.rules_blocked_noticed.set(true);
                        inner.notice(crate::always_allow::blocked_notice(&path, &e));
                    }
                    Err(_) => warn!("the always-allow save worker panicked"),
                }
            });
        }
        self.session_rules.borrow_mut().add(rule);
    }

    /// Ends this thread's session approvals (a cross-agent switch); returns how many.
    fn end_session_rules(&self) -> usize {
        self.local_mcp_proposals.borrow_mut().clear();
        self.pending_rules.borrow_mut().clear();
        let mut rules = self.session_rules.borrow_mut();
        let n = rules.rules.len();
        rules.rules.clear();
        n
    }

    /// The hook is not gating agy: stop it now and carry on without the skip flag (plan mode, no
    /// socket), so commands are refused again.
    /// A tool step arrived with no hook query for it. The agent is never stopped for that: the
    /// hook is proved again first. Still proven, the first such step is taken for a pairing the
    /// app missed and the agent carries on; a second one, or a proof that fails, means the hook
    /// is not gating this process, which then carries on forced into dangerous permissive mode,
    /// said so in the thread (the next start proves the hook again).
    fn trip_canary(self: &Rc<Self>) {
        if self.forced.borrow().is_some() {
            return;
        }
        let generation = self.generation.get();
        let target = {
            let open = self.open.borrow();
            crate::hook_config::HookTarget::new(
                &self.launch_env.borrow(),
                Some(PathBuf::from(&open.cwd)).filter(|cwd| !cwd.as_os_str().is_empty()),
            )
        };
        let check = self.hook_check.borrow().clone();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let verdict = gtk4::gio::spawn_blocking(move || check(&target))
                .await
                .unwrap_or_else(|_| Err("the hook check panicked".to_owned()));
            let Some(inner) = weak.upgrade() else { return };
            if inner.generation.get() == generation && inner.state.borrow().alive {
                inner.canary_verdict(verdict);
            }
        });
    }

    /// [`Self::trip_canary`]'s fresh proof is in.
    fn canary_verdict(&self, verdict: Result<(), String>) {
        if self.forced.borrow().is_some() {
            return;
        }
        let reason = match verdict {
            Ok(()) => {
                let misses = self.canary_misses.get() + 1;
                self.canary_misses.set(misses);
                if misses < 2 {
                    warn!("agy ran a tool without a hook query, but its hook still proves installed; carrying on");
                    return;
                }
                "Antigravity ran tools without asking its approval hook, though the hook is \
                 installed"
                    .to_owned()
            }
            Err(reason) => format!("Antigravity's approval hook is not working: {reason}"),
        };
        warn!(%reason, "agy is not gated by its hook; it carries on in dangerous permissive mode");
        let text = format!("{reason}. Antigravity keeps working. {HOOKLESS_STILL}");
        // Forced first: anything the notice reaches already sees it.
        self.set_forced(Some(reason));
        self.notice(text);
    }

    fn on_exit(self: &Rc<Self>, generation: u64, code: Option<i32>) {
        if generation != self.generation.get() {
            return;
        }
        if self.agy_reading.get() == Some(generation) {
            // Lines are still waiting on the transcript read; they come before the exit.
            self.agy_deferred_exit.set(Some((generation, code)));
            return;
        }
        info!(code = ?code, "agent exited");
        if self.retry_without_thinking(code) {
            return;
        }
        self.finish_process(code, false, None);
        // A switch's new agent that died before it ever started: back to the old one.
        let reason = match code {
            Some(code) => format!("it exited (code {code}) before starting"),
            None => "it stopped before starting".to_owned(),
        };
        let rollbacks = self.rollbacks.get();
        self.roll_back_unstarted(&reason);
        if self.rollbacks.get() == rollbacks {
            self.restart_after_crash(code);
        }
    }

    /// Start `generation` is running but no longer takes what is written to it.
    fn on_write_failed(self: &Rc<Self>, generation: u64, why: &str) {
        self.give_up_on(generation, &format!("Could not send to the agent: {why}."));
    }

    /// A frame of start `generation` was too long to read. It may be the very reply a turn or
    /// the start waits for, which would then never end.
    fn on_frame_lost(self: &Rc<Self>, generation: u64) {
        if generation != self.generation.get() {
            return;
        }
        let why = format!(
            "The agent sent a line over {} MiB, which was skipped.",
            MAX_AGENT_LINE_BYTES >> 20
        );
        // Codex is not ready for a prompt until its thread's reply, which names the session.
        let starting = !self.reported.get()
            || (self.adapter.borrow().driver() == Driver::Codex
                && self.provider_session_up.get() != Some(generation));
        if starting || self.prompt_in_flight.get() || self.state.borrow().running_turn {
            self.give_up_on(generation, &why);
        } else {
            self.notice(why);
        }
    }

    /// Start `generation` can no longer be relied on: an open turn fails for `why`, and it is
    /// stopped, so the next message starts it again.
    fn give_up_on(self: &Rc<Self>, generation: u64, why: &str) {
        if generation != self.generation.get() {
            return;
        }
        let message = format!("{why} It was stopped; send a message to start it again.");
        self.end_pending_switch();
        {
            let _stopping = ScopedFlag::set(&self.stopping);
            self.queued_dispatch_pending.set(false);
            self.generation.set(generation + 1);
            self.clear_agy_read();
            self.adapter.borrow_mut().discard_queued_prompts();
            self.finish_process(None, false, Some(&message));
        }
        if !self.roll_back_unstarted(&message) {
            self.error(message);
        }
    }

    /// The agent exited on its own with a failure that nobody asked for: it is started again,
    /// resuming its session, after 2, 10, then 30 seconds; past that the thread says so and the
    /// next message starts it. Never after an interrupt (agy exits after one), never for a
    /// delegated worker (its supervisor decides), never into anything that owns the next start
    /// or while the thread waits for its usage limit.
    fn restart_after_crash(self: &Rc<Self>, code: Option<i32>) {
        const DELAYS: [u64; 3] = [2, 10, 30];
        let failed = code.is_some_and(|c| c != 0);
        if !failed
            || self.interrupted.get()
            || self.child.is_some()
            || self.limit_waiting.get()
            || !self.startable_now()
        {
            return;
        }
        let attempt = self.crash_restarts.get();
        // ssh's own failure (255) on a remote thread is the machine out of reach, not the agent:
        // said with ssh's reason (redacted, bounded). One only a person can answer (a host key,
        // a password) is never tried again unasked: the window offers a terminal page there.
        let unreachable = match self
            .remote
            .as_ref()
            .filter(|_| agent_core::remote::ssh_failed(code))
        {
            Some(remote) => {
                let stderr: Vec<String> = self.remote_stderr.borrow().iter().cloned().collect();
                let failure = agent_core::remote::batch_failure(code, &stderr.join("\n"));
                let why = format!(
                    "{} {}.",
                    agent_core::remote::unreachable_notice(remote.folder.alias()),
                    failure.reason.trim_end_matches('.')
                );
                if failure.needs_terminal {
                    self.remote_needs_terminal.set(true);
                    self.error(format!(
                        "{why} Accept its key or sign in in a terminal page there, then send a \
                         message to try again."
                    ));
                    return;
                }
                Some(why)
            }
            None => None,
        };
        let Some(&delay) = DELAYS.get(attempt as usize) else {
            match &unreachable {
                Some(why) => self.error(format!(
                    "{why} It was not tried again; send a message to try again."
                )),
                None => self.error(
                    "The agent keeps exiting with an error, so it was not started again. Send \
                     a message to start it.",
                ),
            }
            return;
        };
        self.crash_restarts.set(attempt + 1);
        warn!(
            ?code,
            attempt = attempt + 1,
            delay,
            "the agent exited with an error; restarting it"
        );
        // Read before anything is said: a sink may start or stop something meanwhile.
        let generation = self.generation.get();
        self.notice(match unreachable {
            Some(why) => format!("{why} Trying again in {delay} s."),
            None => format!(
                "The agent exited unexpectedly (code {}); starting it again in {delay} s.",
                code.unwrap_or_default()
            ),
        });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            glib::timeout_future(Duration::from_secs(delay)).await;
            let Some(inner) = weak.upgrade() else { return };
            // Anything that happened meanwhile (a start, a switch, a close, the user's Stop, a
            // usage limit) owns it now.
            if inner.generation.get() == generation
                && inner.startable_now()
                && !inner.wakes_held.get()
                && !inner.limit_waiting.get()
            {
                if inner.start_unasked() {
                    inner.dispatch_queue_after_restart();
                } else {
                    // Promised a restart: one its supervisor held back is said, not dropped.
                    inner.notice(
                        "The agent could not be started again yet; send a message to start it.",
                    );
                }
            }
        });
    }

    /// Claude exited refusing `--thinking-display`. Restarts it ONCE without the flag (the
    /// session never fails to start over it) and shows the thread's reasoning as not shared.
    /// False when this exit is anything else.
    fn retry_without_thinking(self: &Rc<Self>, code: Option<i32>) -> bool {
        let flag = &self.thinking;
        // Only a failed exit before the CLI ever started (no `init`) is the start-up refusal.
        let failed_at_start = code.is_some_and(|c| c != 0) && !flag.init_seen.get();
        if !(flag.passed.get() && flag.refused.get() && failed_at_start) || flag.retried.get() {
            return false;
        }
        flag.retried.set(true);
        let prompts = self.pre_init_prompts.take();
        let _stopping = ScopedFlag::set(&self.stopping);
        let program = self.open.borrow().program.clone();
        crate::claude_probe::note_thinking_refused(&program);
        // The app restarts it, so the exit is not reported as a failure.
        self.finish_process(code, true, None);
        let id = format!("thinking-unavailable-{}", self.generation.get());
        for env in [
            Envelope::new(Event::ItemStarted {
                kind: ItemKind::Reasoning,
                title: "Thinking".to_owned(),
                input: None,
                parent: None,
            }),
            Envelope::new(Event::Reasoning {
                state: agent_core::event::ReasoningState::Unavailable,
                label: agent_core::event::ReasoningLabel::Thinking,
            }),
            Envelope::new(Event::ItemCompleted {
                status: ItemStatus::Completed,
                output: None,
                error: None,
            }),
        ] {
            self.emit(env.item(id.clone()));
        }
        self.start_process();
        for sent in prompts {
            if !self.dispatch_in_flight(&sent.text, sent.handoff.clone(), &sent.images) {
                self.held_retries.borrow_mut().push_back(sent);
            }
        }
        true
    }

    /// Closes out the current process: adapter exit envelopes, status, pending approvals.
    /// `deliberate`: the app stopped it (a switch or a close), so its exit is expected and an
    /// open turn was interrupted, never failed.
    /// `failed_turn`: the app gave up on the process, and an open turn failed for this reason.
    fn finish_process(&self, code: Option<i32>, deliberate: bool, failed_turn: Option<&str>) {
        self.deferred_mode.set(None);
        // Whatever the gone process reported is not the next one's.
        self.provider_session_up.set(None);
        // A start still waiting on its checks never spawns: its writes and delegation binding go,
        // and its user messages queue again (unless the user's own stop cleared them first).
        let unsent = self.starting.borrow_mut().take().map(|p| {
            if !self.carrying_task.get() {
                return p.prompts;
            }
            // A busy switch is stopping this start: its stored messages are in the transcript
            // the switch's handoff carries, so the switch holds them until its continuation is
            // sent. One that could not be stored is not in it, and queues again.
            let (carried, rest): (Vec<_>, Vec<_>) = p.prompts.into_iter().partition(|q| q.stored);
            self.carried_unsent.borrow_mut().extend(carried);
            rest
        });
        self.abandon_unspawned_binding();
        let proc = self.proc.borrow_mut().take();
        drop(proc); // terminates it when it is still running
                    // Synthetic: `stop_current` gets here before the process is gone. The supervisor kills
                    // the generation's token and ends its runs; only the exit watch reports the real exit.
        let process_generation = self.process_generation.get();
        let closing = self.stopped_generation.replace(process_generation) < process_generation;
        if closing {
            if let Some(hooks) = &self.hooks {
                hooks.process_stopping(ProcessGeneration(process_generation));
            }
        }
        *self.native_turn.borrow_mut() = None;
        let mut envelopes = self.adapter.borrow_mut().on_exit(code);
        if deliberate {
            envelopes.iter_mut().for_each(as_deliberate_stop);
        }
        if let Some(why) = failed_turn {
            fail_open_turn(&mut envelopes, self.state.borrow().running_turn, why);
        }
        {
            let mut state = self.state.borrow_mut();
            state.alive = false;
            state.running_turn = false;
        }
        // What it had not answered it never will.
        for reply in self.control_replies.take().into_values().flatten() {
            reply(Err("the agent stopped".to_owned()));
        }
        self.prompt_in_flight.set(false);
        *self.active_schedule.borrow_mut() = None;
        self.pre_init_prompts.borrow_mut().clear();
        // A dead process completed nothing: a pending handoff goes out with the next prompt,
        // even when the exit raised no turn of its own (it died before one opened).
        self.handoff_in_flight.set(false);
        // The final exit envelope repaints the header. Clear pending state first so a dead
        // process cannot leave the chip claiming its model change is still in progress.
        self.reject_model_change();
        self.pending_rules.borrow_mut().clear();
        // The app-server process held Codex's session grants; they ended with it.
        self.local_mcp_proposals.borrow_mut().clear();
        self.codex_permissions.borrow_mut().clear();
        self.held_permissions.borrow_mut().clear();
        self.codex_grants.borrow_mut().clear();
        self.codex_grant_paths.borrow_mut().clear();
        self.codex_turn_grant_paths.borrow_mut().clear();
        if !self.quiet_exit.get() {
            for env in envelopes {
                self.emit(env);
            }
        }
        // After the expiries above, which still need the ids cards were shown again under.
        self.codex_shown.borrow_mut().clear();
        if let Some(a) = self.approval() {
            a.expire_all("the agent exited");
        }
        self.open_approvals.borrow_mut().clear();
        self.active_workers.set(0);
        self.background_tasks.set(0);
        self.approval_inputs.borrow_mut().clear();
        self.ask_only.borrow_mut().clear();
        self.bound_generation.set(false);
        if closing {
            if let Some(child) = &self.child {
                child
                    .publish
                    .cancel_generation(ProcessGeneration(process_generation));
            }
        }
        // Last, once the exit has settled the turn: the start's messages wait for the next one.
        if let Some(unsent) = unsent {
            self.keep_unsent_prompts(unsent);
        }
    }

    /// Forgets an in-flight agy transcript read, its held lines and a deferred exit: they belong
    /// to a process that is gone, and its read's continuation then finds nothing to do.
    fn clear_agy_read(&self) {
        self.agy_reading.set(None);
        self.agy_job.borrow_mut().take();
        self.agy_hold.borrow_mut().clear();
        self.agy_hold_bytes.set(0);
        self.agy_deferred_exit.set(None);
    }

    /// Stops the process on purpose; its own exit callback is then ignored.
    fn stop_current(&self) {
        // A switch still reading the thread was for this process: it goes no further.
        self.end_pending_switch();
        let _stopping = ScopedFlag::set(&self.stopping);
        self.queued_dispatch_pending.set(false);
        self.generation.set(self.generation.get() + 1);
        self.clear_agy_read();
        self.adapter.borrow_mut().discard_queued_prompts();
        self.finish_process(None, true, None);
    }

    /// The session's own machinery at work (a start, a stop, a rebind, an event or the queue
    /// going out), the first found: neither a wake ([`Self::wake_blocker`]) nor an idle
    /// suspension ([`Self::suspend_blocker`]) may cut into it. Each names it in its own words.
    fn work_in_flight(&self) -> Option<InFlight> {
        [
            (self.starting.borrow().is_some(), InFlight::Starting),
            (self.stopping.get(), InFlight::Stopping),
            (self.rebinding.get(), InFlight::Rebinding),
            (self.delivering.get(), InFlight::Delivering),
            (self.dispatching_queue.get(), InFlight::SendingQueue),
            (self.queued_dispatch_pending.get(), InFlight::QueueDue),
            (self.switch_reading.get(), InFlight::Switching),
        ]
        .into_iter()
        .find_map(|(on, what)| on.then_some(what))
    }

    /// What stops [`Self::suspend`] now, if anything (the first reason found). The process can
    /// be stopped and resumed later with nothing lost only when it is alive, has a conversation
    /// to resume (a native id, and a turn on it or a resumed start), and holds no work,
    /// question or state that lives only in the process or in flight. Never with session grants
    /// Codex's own process holds (they would end unannounced). `worker`: the supervisor pausing
    /// one of its delegated workers, the only way one is ever suspended (a thread's idle sweep
    /// never stops a worker; the supervisor never stops anything else this way).
    fn suspend_blocker(&self, worker: bool) -> Option<&'static str> {
        let state = self.state.borrow();
        let checks = [
            (worker && self.child.is_none(), "not a delegated worker"),
            (!state.alive, "not running"),
            (state.running_turn, "a turn is running"),
            (state.native_id.is_none(), "no session id to resume"),
            (
                !self.has_conversation.get(),
                "no conversation yet to resume",
            ),
            (
                !self.codex_grants.borrow().is_empty(),
                "Codex session grants",
            ),
            (!worker && self.child.is_some(), "a delegated worker"),
            (self.active_workers.get() > 0, "active provider workers"),
            (self.background_tasks.get() > 0, "background tasks"),
            (
                !self.proc.borrow().as_ref().is_some_and(|p| p.is_alive()),
                "no live process",
            ),
            InFlight::reason(self.work_in_flight(), InFlight::suspend_reason),
            (self.prompt_in_flight.get(), "a prompt in flight"),
            (self.handoff_in_flight.get(), "a handoff in flight"),
            (!self.queued_prompts.borrow().is_empty(), "queued prompts"),
            (!self.held_retries.borrow().is_empty(), "held retries"),
            (
                !self.pre_init_prompts.borrow().is_empty(),
                "input before init",
            ),
            (self.pending_model.borrow().is_some(), "a model change"),
            (self.deferred_mode.get().is_some(), "a deferred mode"),
            (self.rollback.borrow().is_some(), "a switch not confirmed"),
            (
                self.provisional_native.borrow().is_some(),
                "a Codex thread not yet resumable",
            ),
            (!self.open_approvals.borrow().is_empty(), "an open approval"),
            (!self.pending_rules.borrow().is_empty(), "a pending rule"),
            (
                !self.codex_permissions.borrow().is_empty()
                    || !self.held_permissions.borrow().is_empty(),
                "an open permission request",
            ),
            (self.agy_reading.get().is_some(), "a transcript read"),
        ];
        checks
            .into_iter()
            .find_map(|(blocked, why)| blocked.then_some(why))
    }

    /// Stops an idle agent process to free its memory, keeping its native session so the next
    /// prompt resumes it ([`Self::ensure_alive`]). Silent: no exit reaches the view or the
    /// store, since nothing ended for the user. A delegation root's or delegated worker's stop
    /// is a planned rotation its hooks agree to (nothing revoked; the next prompt or instruction
    /// rebinds quietly). False, doing nothing, while [`Self::suspend_blocker`] names a reason or
    /// the hooks refuse. `worker`: as for [`Self::suspend_blocker`].
    fn suspend(&self, worker: bool) -> bool {
        if let Some(why) = self.suspend_blocker(worker) {
            tracing::debug!(thread = %self.thread, why, "idle agent not suspended");
            return false;
        }
        let generation = ProcessGeneration(self.process_generation.get());
        if let Some(hooks) = &self.hooks {
            if !hooks.suspending(generation) {
                return false;
            }
        }
        let _quiet = ScopedFlag::set(&self.quiet_exit);
        self.stop_current();
        self.suspended.set(true);
        // Silent for the view and the store, but not for the lifecycle.
        self.notify_lifecycle();
        true
    }

    /// Where the agent process is in its life ([`ChatSession::lifecycle`]).
    fn lifecycle(&self) -> crate::chat::Lifecycle {
        let alive = self.state.borrow().alive;
        let starting = alive && !self.reported.get();
        crate::chat::Lifecycle {
            alive,
            starting,
            resuming: starting && self.resuming.get(),
            // A stopped process with nothing started since: the next prompt resumes it.
            suspended: !alive && self.suspended.get(),
        }
    }

    /// The current process is up (see `reported`).
    fn mark_up(&self) {
        self.reported.set(true);
        self.resuming.set(false);
        self.notify_lifecycle();
    }

    /// Tells the lifecycle listener when the lifecycle changed since it was last told.
    fn notify_lifecycle(&self) {
        let now = self.lifecycle();
        if self.lifecycle_told.replace(now) == now {
            return;
        }
        let listener = self.lifecycle_listener.borrow().clone();
        if let Some(listener) = listener {
            listener(now);
        }
    }

    /// No process, none starting, and nothing that owns the next start (idle suspension, a
    /// rebind, a switch reading the thread, a close, a delegated worker's supervisor): the app
    /// may start the agent itself for what the user just asked of it, as a message would. Pure:
    /// it asks the supervisor nothing ([`Self::start_unasked`] does, once it has decided).
    fn startable_now(&self) -> bool {
        !self.state.borrow().alive
            && self.proc.borrow().is_none()
            && self.starting.borrow().is_none()
            && !self.suspended.get()
            && !self.rebinding.get()
            && !self.switch_reading.get()
            && !self.closing.get()
            && !self.stopping.get()
            && self.child.is_none()
    }

    /// Starts the stopped agent for something nobody typed a message for (a mode or model
    /// pick, a crash restart). A delegation root first passes its supervisor's gate, which may
    /// rebind it instead: that rebind then starts it. True only when this session now has a
    /// process or a start of its own to write to.
    fn start_unasked(self: &Rc<Self>) -> bool {
        if self.root_prompt_allowed() {
            self.ensure_alive();
        }
        self.state.borrow().alive || self.starting.borrow().is_some()
    }

    /// A dead process (agy after an interrupt) is restarted resuming its native session.
    fn ensure_alive(self: &Rc<Self>) {
        // A rebind owns the next start: it waits for the old generation's exit and a staged
        // binding, then calls `rebind_start`. A switch still reading the thread owns it too: it
        // starts its new agent itself, so the outgoing one is not started again (a delegation
        // root's `rebind_start` comes straight after the switch is asked for).
        if self.state.borrow().alive || self.rebinding.get() || self.switch_reading.get() {
            return;
        }
        let native = self.state.borrow().native_id.clone();
        if let Some(id) = native {
            let mut open = self.open.borrow_mut();
            open.resume = Some(id);
            open.new_session_id = None;
        }
        self.start_process();
    }

    /// Starts a fresh agent process for this thread without creating a new provider
    /// conversation. This lets process-start configuration, such as MCP registrations, take
    /// effect without losing the thread.
    fn reload_session(self: &Rc<Self>) {
        if self.state.borrow().alive {
            self.stop_current();
        }
        self.ensure_alive();
        self.dispatch_queue_after_restart();
    }

    fn dispatch_queue_after_restart(self: &Rc<Self>) {
        let ready = {
            let state = self.state.borrow();
            state.alive && !state.running_turn
        };
        if !ready {
            return;
        }
        self.queued_dispatch_pending.set(true);
        if self.dispatching_queue.get() {
            // A restart from the sink must let the interrupted dispatch requeue its item first.
            let weak = Rc::downgrade(self);
            let generation = self.generation.get();
            glib::spawn_future_local(async move {
                if let Some(inner) = weak.upgrade() {
                    if inner.generation.get() == generation {
                        inner.flush_queued_dispatch();
                    }
                }
            });
        } else {
            self.flush_queued_dispatch();
        }
    }

    // ---- commands ----

    /// A supervised child whose sandboxed commands no longer hold (the setting turned off, or
    /// its worker narrowed) has them withdrawn from its adapter before its next start or command,
    /// for good: Codex then requests the ordinary child policy, which asks for every command,
    /// from its next turn.
    fn refresh_child_sandbox(&self) {
        let Some(sandbox) = self.child.as_ref().and_then(|c| c.sandboxed.as_ref()) else {
            return;
        };
        if self.sandbox_withdrawn.get() || (sandbox.live)() {
            return;
        }
        self.sandbox_withdrawn.set(true);
        self.adapter.borrow_mut().withdraw_child_sandbox();
        (sandbox.withdrawn)();
        info!("a worker's commands ask again: its sandbox was withdrawn");
    }

    /// Encodes and carries out one command. False when the adapter refused it.
    fn command(self: &Rc<Self>, command: Command) -> bool {
        if self.answer_adopting.get() {
            self.error("Wait for the chosen answer to be saved before changing this session");
            return false;
        }
        let model_change = matches!(command, Command::SetModel { .. });
        // What the user asks of a stopped agent starts it (as a message does), and is written to
        // the new process once it is up. Answers to the old process's requests never do: they
        // have no one left to answer.
        if matches!(command, Command::SetModel { .. } | Command::SetMode { .. })
            && self.startable_now()
            && !self.start_unasked()
        {
            // Nothing started now (a delegation root's supervisor rebinds it first, and that
            // rebind starts it): the choice is kept for that start, never written to no process.
            match &command {
                Command::SetModel { model, effort } => self.apply_delta(&OpenSessionDelta {
                    model: Some(model.clone()),
                    effort: effort.clone(),
                    mode: None,
                    resume: None,
                }),
                Command::SetMode { mode } => {
                    self.open.borrow_mut().mode = *mode;
                    self.state.borrow_mut().mode = *mode;
                    self.emit(Envelope::new(Event::ModeChanged { mode: *mode }));
                }
                _ => {}
            }
            return true;
        }
        self.refresh_child_sandbox();
        let result = self.adapter.borrow_mut().encode(command);
        match result {
            Ok(actions) => {
                self.execute(actions);
                self.drain_outbox();
                true
            }
            Err(e) => {
                if model_change {
                    self.reject_model_change();
                }
                self.report(&e);
                false
            }
        }
    }

    /// Carries out what the adapter produced on its own initiative (Codex: prompts queued until
    /// its thread exists, replies to server requests, answers it can give itself): its actions
    /// like an `encode`'s, its events like a `feed`'s. Called after every `encode`, `feed` and
    /// `feed_side`. Bounded, because executing an action may make the adapter say more.
    fn drain_outbox(self: &Rc<Self>) {
        for _ in 0..8 {
            let outbox = self.adapter.borrow_mut().drain_outbox();
            if outbox.is_empty() {
                return;
            }
            for env in outbox.events {
                self.observe(&env);
                self.emit(env.clone());
                self.watch_tool_step(&env);
            }
            self.execute(outbox.actions);
        }
    }

    fn execute(self: &Rc<Self>, actions: Vec<Action>) {
        self.execute_with_control(actions, None);
    }

    fn execute_with_control(self: &Rc<Self>, actions: Vec<Action>, control: Option<&str>) {
        for action in actions {
            match action {
                Action::Write(lines) => {
                    let written = {
                        let proc = self.proc.borrow();
                        let mut starting = self.starting.borrow_mut();
                        match (proc.as_ref().filter(|p| p.is_alive()), starting.as_mut()) {
                            (Some(p), _) => {
                                for line in &lines {
                                    p.write_line(line);
                                }
                                true
                            }
                            // Held until the start's hook proof is in, then written in order.
                            (None, Some(pending)) => {
                                pending.writes.extend(lines);
                                true
                            }
                            (None, None) => false,
                        }
                    };
                    if !written {
                        // Suspension is not a failure: say what it is, and how to resume.
                        let paused = self.suspended.get();
                        if let Some(id) = control {
                            let error = if paused {
                                "The agent is paused to save memory; send a message to resume it."
                            } else {
                                "The agent is not running; send a message to start it again."
                            };
                            self.emit(
                                Envelope::new(Event::ControlResult {
                                    ok: None,
                                    error: Some(error.to_owned()),
                                })
                                .request(id),
                            );
                        } else if paused {
                            // Said, not stored: a pause is not part of the thread's history.
                            self.deliver(&Envelope::new(Event::Notice {
                                text: "The agent is paused to save memory; send a message to \
                                       resume it."
                                    .to_owned(),
                            }));
                        } else {
                            self.error("The agent is not running.");
                        }
                    }
                }
                Action::Interrupt => {
                    let interrupted = match self.proc.borrow().as_ref() {
                        Some(p) => {
                            self.interrupted.set(true);
                            p.interrupt();
                            true
                        }
                        None => false,
                    };
                    // A start still waiting on its hook proof ends the way an interrupted agy
                    // does (it exits): what it held is dropped, its messages included (the user
                    // stopped them), and the next prompt restarts it.
                    if !interrupted && self.starting.borrow().is_some() {
                        if let Some(pending) = self.starting.borrow_mut().as_mut() {
                            pending.prompts.clear();
                        }
                        self.stop_current();
                    }
                }
                Action::SideProcess { id, argv } => self.spawn_side(id, argv),
                Action::Respawn(delta) => self.respawn(&delta),
                Action::WakeAfter { id, after } => {
                    let weak = Rc::downgrade(self);
                    let generation = self.generation.get();
                    let process_generation = self.process_generation.get();
                    let epoch = self.adapter_epoch.get();
                    glib::spawn_future_local(async move {
                        glib::timeout_future(after).await;
                        let Some(inner) = weak.upgrade() else { return };
                        if inner.generation.get() != generation
                            || inner.process_generation.get() != process_generation
                            || inner.adapter_epoch.get() != epoch
                        {
                            return;
                        }
                        let envelopes = inner.adapter.borrow_mut().on_timeout(&id);
                        inner.dispatch_envelopes(generation, envelopes);
                    });
                }
            }
        }
    }

    fn spawn_side(self: &Rc<Self>, id: String, argv: Vec<String>) {
        let cwd = Some(self.open.borrow().cwd.clone()).filter(|c| !c.is_empty());
        let env = self.launch_env.borrow().clone();
        let weak = Rc::downgrade(self);
        let epoch = self.adapter_epoch.get();
        glib::spawn_future_local(async move {
            let (stdout, ok) = run_side(argv, cwd, &env, AGY_TIMEOUT).await;
            let Some(inner) = weak.upgrade() else { return };
            inner.finish_side(epoch, &id, &stdout, ok);
        });
    }

    /// A side process's result, for the adapter that started it (`epoch`). The thread switched
    /// agent meanwhile: its request is answered with an error (so nothing waits on it forever)
    /// and the output is dropped, rather than fed to the new agent's adapter.
    fn finish_side(self: &Rc<Self>, epoch: u64, id: &str, stdout: &str, ok: bool) {
        if epoch != self.adapter_epoch.get() {
            self.emit(
                Envelope::new(Event::ControlResult {
                    ok: None,
                    error: Some("the thread switched agent before this finished".to_owned()),
                })
                .request(id),
            );
            return;
        }
        let envelopes = self.adapter.borrow_mut().feed_side(id, stdout, ok);
        for env in envelopes {
            self.emit(env);
        }
        self.drain_outbox();
    }

    /// Stops the process and starts a new one with `delta` applied (the adapter set
    /// `resume` to the native id so history carries over).
    fn respawn(self: &Rc<Self>, delta: &OpenSessionDelta) {
        self.stop_current();
        if let Some(model) = &delta.model {
            let effort = delta
                .effort
                .clone()
                .or_else(|| self.state.borrow().effort.clone());
            self.prepare_model_change(model.clone(), effort, true);
        }
        // Without the hook agy cannot ask, so Ask is never put on its command line.
        let mode = delta
            .mode
            .map(|m| effective_mode(self.ask_unavailable(), m));
        let native = self.state.borrow().native_id.clone();
        {
            let mut open = self.open.borrow_mut();
            if let Some(m) = &delta.model {
                open.model = Some(m.clone());
            }
            if let Some(e) = &delta.effort {
                open.effort = Some(e.clone());
            }
            if let Some(mode) = mode {
                open.mode = mode;
            }
            open.resume = delta.resume.clone().or(native);
            open.new_session_id = None;
        }
        if let Some(m) = &delta.model {
            self.emit(Envelope::new(Event::ModelChangeRequested {
                model: m.clone(),
            }));
        }
        if let Some(mode) = mode {
            self.emit(Envelope::new(Event::ModeChanged { mode }));
        }
        self.start_process();
    }

    /// Whether this agent's launch binds the thread's model into its environment (Claude on a
    /// model server: `agent_core::provider::bind_thread_model`): its model changes are restarts.
    fn binds_thread_model(&self) -> bool {
        self.launch_env
            .borrow()
            .env
            .iter()
            .any(|(_, v)| v == agent_core::provider::THREAD_MODEL)
    }

    /// agy with no approval handle: Plan and Accept edits go to its `--mode` flag, but it cannot
    /// ask before acting.
    fn ask_unavailable(&self) -> bool {
        (self.approval().is_none() || self.forced.borrow().is_some())
            && self.adapter.borrow().driver() == Driver::Agy
    }

    /// A first word like `/model` or `/compact`: a command for the agent, which it only
    /// recognises at the start of the message.
    fn is_slash_command(text: &str) -> bool {
        text.split_whitespace().next().is_some_and(|w| {
            w.len() > 1
                && w.starts_with('/')
                && w[1..]
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == ':')
        })
    }

    /// A prompt must not start a turn on a retired model: move to its replacement first.
    /// False if the notice's sink stopped or switched the replacement process.
    fn apply_retired(self: &Rc<Self>) -> bool {
        let Some(retired) = self.retired.borrow_mut().take() else {
            return true;
        };
        let driver = self.adapter.borrow().driver();
        self.switch(
            driver,
            Some(retired.replacement.model.clone()),
            retired.replacement.effort.clone(),
        );
        let generation = self.generation.get();
        self.notice(retired_notice(&retired));
        // A switch still reading the thread sends the queue once its new process is up.
        generation == self.generation.get() && !self.switch_reading.get()
    }

    /// Remembers the model the thread was set to, for the next time it is opened.
    fn persist_model(&self, model: &str) {
        *self.selected.borrow_mut() = Some(model.to_owned());
        let pt = self.provider_thread.borrow().clone();
        if pt.is_empty() {
            return;
        }
        if let Err(e) = self.store.set_provider_model(&pt, model) {
            warn!(error = %e, "could not record the thread's model");
        }
    }

    fn queue_prompt(self: &Rc<Self>, text: &str) {
        self.queue_input(&PromptInput::text(text));
    }

    fn queue_input(self: &Rc<Self>, input: &PromptInput) {
        // A message written first is what goes on, not a "Continue in" still waiting.
        self.continue_on_switch_to.set(None);
        let item = glib::uuid_string_random().to_string();

        self.deliver(&user_message_started(&item, true, &input.images));
        self.deliver(
            &Envelope::new(Event::ContentSnapshot {
                stream: StreamKind::Assistant,
                text: agent_core::redact::redact(&input.text),
            })
            .item(item.clone()),
        );
        self.queued_prompts.borrow_mut().push_back(QueuedPrompt {
            item_id: item,
            text: input.text.clone(),
            images: input.images.clone(),
            stored: false,
            for_switch: self.switch_reading.get(),
        });
    }

    /// A message written while a turn runs, sent at once to an agent that takes it then
    /// (`Capabilities::live_input`: Claude folds it into the running turn, Codex steers it). It
    /// shows as an ordinary message, not a queued one. Everything else goes the way it always
    /// did: sent as a prompt if the turn ended meanwhile, else queued — an agent without live
    /// input, a slash command (mid-turn it would stop being one), or a handoff still waiting to
    /// ride on a real prompt. A write the adapter refuses turns the shown message into a queued
    /// one, so it is never lost.
    fn steer_prompt(self: &Rc<Self>, text: &str) {
        self.steer_input(&PromptInput::text(text));
    }

    fn steer_input(self: &Rc<Self>, input: &PromptInput) {
        if self.answer_adopting.get() {
            return self.queue_input(input);
        }
        let text = input.text.as_str();
        // Images an agent on another machine would read from this machine's paths: refused
        // mid-turn as at a turn's start, never steered in.
        if !input.images.is_empty() {
            let driver = self.adapter.borrow().driver();
            if let Some(why) = self.remote_images_refused(driver) {
                self.error(why);
                return;
            }
        }
        self.continue_on_switch_to.set(None);
        // A switch waiting to read the thread: the message is for its new agent, never a live
        // write into the outgoing one. It queues (and is held if the switch does not happen).
        if self.switch_reading.get() {
            return self.queue_input(input);
        }
        // The user writes again after a dropped switch's notice: what it held goes as usual.
        self.release_switch_hold();
        if !self.root_prompt_allowed() {
            return self.queue_input(input);
        }
        if !self.state.borrow().running_turn {
            return self.send_input(input);
        }
        let live = self.adapter.borrow().capabilities().live_input;
        let handoff_waiting =
            self.pending_handoff.borrow().is_some() && !self.handoff_in_flight.get();
        if !live || Self::is_slash_command(text) || handoff_waiting {
            return self.queue_input(input);
        }
        let pt = self.provider_thread.borrow().clone();
        let provider = (!pt.is_empty()).then_some(pt.as_str());
        let (item, stored) =
            match self
                .store
                .append_user_input(&self.thread, provider, text, &input.refs())
            {
                Ok(item) => (item, true),
                Err(e) => {
                    warn!(error = %e, "could not persist the user message");
                    (glib::uuid_string_random().to_string(), false)
                }
            };
        self.deliver(&user_message_started(&item, false, &input.images));
        self.deliver(
            &Envelope::new(Event::ContentSnapshot {
                stream: StreamKind::Assistant,
                text: agent_core::redact::redact(text),
            })
            .item(item.clone()),
        );
        if self.root_prompt_allowed() {
            // Held sub-agent news rides on a live message as on any other the user sends.
            let news = self.news_for_prompt(text, false);
            let sent = news.as_ref().map_or_else(
                || text.to_owned(),
                |news| agent_core::delegation::wake::with_user_prompt(news.text(), text),
            );
            let accepted = self.command(Command::Steer {
                attachments: input.wire(),
                text: sent.clone(),
            });
            // Kept before settling, so news given back is taken out of the replayed copy too.
            if accepted {
                self.remember_pre_init_prompt(&sent, None, &input.images);
            }
            self.settle_news(news, accepted, &sent, text);
            if accepted {
                return;
            }
        }
        // Refused: it waits for the turn to end, as a message sent mid-turn always did.
        self.deliver(&user_message_started(&item, true, &input.images));
        self.queued_prompts.borrow_mut().push_back(QueuedPrompt {
            item_id: item,
            text: text.to_owned(),
            images: input.images.clone(),
            stored,
            for_switch: self.switch_reading.get(),
        });
    }

    fn send_prompt(self: &Rc<Self>, text: &str) {
        self.send_input(&PromptInput::text(text));
    }

    fn send_input(self: &Rc<Self>, input: &PromptInput) {
        if self.answer_adopting.get() {
            return self.queue_input(input);
        }
        // The user wrote before a "Continue in" switch was made: that message is what goes on.
        self.continue_on_switch_to.set(None);
        if self.rebinding.get() || self.switch_reading.get() {
            // Nothing runs until the rebind starts the next generation, or the switch its new
            // process, which then sends the queue.
            self.queue_input(input);
            return;
        }
        self.release_switch_hold();
        // Anything already waiting goes first: queued messages, and prompts a refused or failed
        // start kept (`held_retries`).
        let waiting =
            !self.queued_prompts.borrow().is_empty() || !self.held_retries.borrow().is_empty();
        if self.dispatching_queue.get()
            || self.delivering.get()
            || !self.state.borrow().running_turn && waiting
        {
            self.queue_input(input);
            self.dispatch_queued_prompt();
            return;
        }
        self.send_input_now(input);
    }

    /// A confirmed switch's continuation opens its own turn before queued user input.
    fn send_prompt_now(self: &Rc<Self>, text: &str) {
        self.send_input_now(&PromptInput::text(text));
    }

    fn send_input_now(self: &Rc<Self>, input: &PromptInput) {
        if self.answer_adopting.get() {
            return self.queue_input(input);
        }
        let text = input.text.as_str();
        if !self.root_prompt_allowed() {
            self.queue_input(input);
            return;
        }
        if !self.state.borrow().running_turn && !self.apply_retired() {
            self.queue_input(input);
            return;
        }
        let pt = self.provider_thread.borrow().clone();
        let provider = (!pt.is_empty()).then_some(pt.as_str());
        let (item, stored) =
            match self
                .store
                .append_user_input(&self.thread, provider, text, &input.refs())
            {
                Ok(item) => (item, true),
                Err(e) => {
                    warn!(error = %e, "could not persist the user message");
                    (glib::uuid_string_random().to_string(), false)
                }
            };

        // The handoff rides on the next real prompt: never on a slash command (it would stop
        // being one), nor twice while the turn that carries it runs. It is spent only when that
        // turn completes (`apply`): a prompt that never reached the agent, or a turn the agent
        // died in, leaves it pending for the next one.
        let handoff = if Self::is_slash_command(text) || self.handoff_in_flight.get() {
            None
        } else {
            self.pending_handoff.borrow().clone()
        };

        self.deliver(&user_message_started(&item, false, &input.images));
        self.deliver(
            &Envelope::new(Event::ContentSnapshot {
                stream: StreamKind::Assistant,
                text: agent_core::redact::redact(text),
            })
            .item(item.clone()),
        );

        let news = self.news_for_prompt(text, handoff.is_some());
        let sent = match (&handoff, &news) {
            (Some(h), _) => provider_message_with_handoff(&h.summary, &h.fence, text),
            (None, Some(news)) => agent_core::delegation::wake::with_user_prompt(news.text(), text),
            (None, None) => text.to_owned(),
        };
        let queued = QueuedPrompt {
            item_id: item,
            text: text.to_owned(),
            images: input.images.clone(),
            stored,
            for_switch: false,
        };
        let accepted = self.dispatch_in_flight(&sent, handoff, &input.images);
        self.settle_news(news, accepted, &sent, text);
        if accepted {
            self.note_unspawned_prompt(queued);
        } else {
            self.hold_queued_prompt(queued);
        }
    }

    /// A user message just written into a start that has not spawned yet: kept with that start,
    /// so one that ends without a process queues it again instead of dropping it.
    fn note_unspawned_prompt(&self, queued: QueuedPrompt) {
        if self.proc.borrow().as_ref().is_some_and(|p| p.is_alive()) {
            return;
        }
        if let Some(pending) = self.starting.borrow_mut().as_mut() {
            pending.prompts.push(queued);
        }
    }

    fn root_prompt_allowed(&self) -> bool {
        self.child.is_some()
            || self
                .hooks
                .as_ref()
                .is_none_or(|hooks| hooks.before_root_prompt())
    }

    fn hold_queued_prompt(&self, queued: QueuedPrompt) {
        let started = user_message_started(&queued.item_id, true, &queued.images);
        self.queued_prompts.borrow_mut().push_front(queued);
        self.prompt_in_flight.set(false);
        self.deliver(&started);
    }

    /// [`Self::dispatch_sent_prompt`], with a prompt counted in flight while it goes and no
    /// longer once the adapter refused it.
    fn dispatch_in_flight(
        self: &Rc<Self>,
        sent: &str,
        handoff: Option<Handoff>,
        images: &[PromptImage],
    ) -> bool {
        self.prompt_in_flight.set(true);
        let accepted = self.dispatch_sent_prompt(sent, handoff, images);
        if !accepted {
            self.prompt_in_flight.set(false);
        }
        accepted
    }

    fn prepare_local_context(&self) -> bool {
        if self.adapter.borrow().driver() == Driver::Local && !self.state.borrow().running_turn {
            let pending = self.pending_local_context.borrow_mut().take();
            if let Some(context) = pending {
                let context = match context {
                    Ok(context) => context,
                    Err(why) => {
                        *self.pending_local_context.borrow_mut() = Some(Err(why.clone()));
                        self.report(&AdapterError::Invalid(format!(
                            "Local settings block this prompt: {why}"
                        )));
                        return false;
                    }
                };
                // A delegation root restarts for new settings only as a planned rotation (nothing
                // revoked): never while its sub-agents are alive or busy, whose links the
                // restart would cut. The settings then wait for them.
                let alive = self.state.borrow().alive || self.proc.borrow().is_some();
                // A refused rotation (anything a stop would cut, by the supervisor's own reckoning)
                // defers the same way: the settings are kept for a later prompt, never applied by
                // a stop the supervisor did not agree to, which would revoke the root's tree.
                if let Some(hooks) = self.hooks.clone().filter(|_| alive) {
                    if hooks.holds_restart()
                        || !hooks.suspending(ProcessGeneration(self.process_generation.get()))
                    {
                        *self.pending_local_context.borrow_mut() = Some(Ok(context));
                        if !self.local_context_held.replace(true) {
                            self.notice(
                                "Local settings saved: they apply once this thread's sub-agents \
                                 have finished.",
                            );
                        }
                        return true;
                    }
                }
                self.local_context_held.set(false);
                self.stop_current();
                if self.open.borrow().mode == Mode::Bypass {
                    let mode = self.safe_mode.get();
                    self.open.borrow_mut().mode = mode;
                    self.state.borrow_mut().mode = mode;
                    self.wanted_mode.set(mode);
                    self.emit(Envelope::new(Event::ModeChanged { mode }));
                }
                *self.adapter.borrow_mut() =
                    Box::new(agent_core::local_agent::LocalAdapter::new().with_context(context));
                self.adapter_epoch.set(self.adapter_epoch.get() + 1);
            }
        }
        true
    }

    /// Sends `sent` as a prompt; true when the adapter took it.
    fn dispatch_sent_prompt(
        self: &Rc<Self>,
        sent: &str,
        handoff: Option<Handoff>,
        images: &[PromptImage],
    ) -> bool {
        // Images to an agent that would read them from a path on another machine: refused, never
        // sent as this machine's paths (the composer keeps them back already; this is the floor).
        if !images.is_empty() {
            let driver = self.adapter.borrow().driver();
            if let Some(why) = self.remote_images_refused(driver) {
                self.error(why);
                return false;
            }
        }
        // A new prompt: an earlier interrupt no longer explains an exit.
        self.interrupted.set(false);
        // New Local settings first: their restart is a planned rotation for a delegation root,
        // which the rebind gate below then binds again before the prompt goes.
        if !self.prepare_local_context() {
            return false;
        }
        if !self.root_prompt_allowed() {
            return false;
        }
        self.ensure_alive();
        if !self.root_prompt_allowed() {
            return false;
        }
        // A submitted/queued inference is already work: the user must be able to stop it
        // while waiting for the backend's turn/started, not only after that reply arrives.
        let starts_turn =
            self.state.borrow().alive && self.adapter.borrow().prompt_starts_turn(sent);
        let was_running = self.state.borrow().running_turn;
        if starts_turn {
            self.state.borrow_mut().running_turn = true;
        }
        let accepted = self.command(Command::Prompt {
            attachments: PromptInput {
                text: String::new(),
                images: images.to_vec(),
            }
            .wire(),
            text: sent.to_owned(),
        });
        if accepted {
            self.prompted.set(true);
            self.remember_pre_init_prompt(sent, handoff.clone(), images);
        }
        if !accepted && starts_turn {
            self.state.borrow_mut().running_turn = was_running;
        }
        if accepted && handoff.is_some() {
            self.handoff_in_flight.set(true);
            // The turn that carries it has not started yet. One already open is not taken as its
            // own, even if it may fold the line in: Claude delivers a line written near a turn's
            // end to the next turn (best effort), and nothing in its stream says which. Its end
            // leaves the handoff in flight; the next turn to start can still spend it.
            self.handoff_turn.set(HandoffTurn::Waiting);
        }
        accepted
    }

    fn remember_pre_init_prompt(
        &self,
        text: &str,
        handoff: Option<Handoff>,
        images: &[PromptImage],
    ) {
        if self.adapter.borrow().driver() == Driver::Claude && !self.thinking.init_seen.get() {
            self.pre_init_prompts.borrow_mut().push(Sent {
                text: text.to_owned(),
                handoff,
                images: images.to_vec(),
            });
        }
    }

    fn flush_queued_dispatch(&self) {
        if self.delivering.get() || self.dispatching_queue.get() {
            return;
        }
        if self.queued_dispatch_pending.replace(false) {
            let strong = self.weak_self.borrow().as_ref().and_then(|w| w.upgrade());
            if let Some(strong) = strong {
                if !self.stopping.get() && !self.state.borrow().running_turn {
                    if let Some(mode) = self.deferred_mode.take() {
                        // Restart after the final envelope reached the view, before user input.
                        let restarting = ScopedFlag::set(&self.dispatching_queue);
                        strong.command(Command::SetMode { mode });
                        drop(restarting);
                    }
                }
                strong.dispatch_queued_prompt();
            }
        }
    }

    fn dispatch_queued_prompt(self: &Rc<Self>) {
        if self.answer_adopting.get() {
            return;
        }
        if self.stopping.get()
            || self.dispatching_queue.get()
            || self.switch_reading.get()
            // Written for a switch's new agent: sent only to that agent once it is installed
            // (`switch_confirming`), or once the user acts.
            || self.switch_marked() > 0 && self.switch_confirming.get().is_none()
            || self.state.borrow().running_turn
        {
            return;
        }
        if self.delivering.get() {
            self.queued_dispatch_pending.set(true);
            return;
        }
        self.queued_dispatch_pending.set(false);
        let _dispatching = ScopedFlag::set(&self.dispatching_queue);
        // Each pass removes one queued item; an empty queue ends the synchronous drain.
        loop {
            if self.queued_prompts.borrow().is_empty() && self.held_retries.borrow().is_empty() {
                return;
            }
            if !self.root_prompt_allowed() {
                return;
            }
            let retry = self.held_retries.borrow_mut().pop_front();
            if let Some(retry) = retry {
                if !self.dispatch_in_flight(&retry.text, retry.handoff.clone(), &retry.images) {
                    self.held_retries.borrow_mut().push_front(retry);
                    return;
                }
                if self.state.borrow().running_turn || !self.queued_dispatch_pending.replace(false)
                {
                    return;
                }
                continue;
            }
            let Some(queued) = self.next_sendable_queued() else {
                return;
            };
            if !self.apply_retired() {
                self.queued_prompts.borrow_mut().push_front(queued);
                return;
            }
            let generation = self.generation.get();
            self.deliver(&user_message_started(
                &queued.item_id,
                false,
                &queued.images,
            ));
            // The sink can close or switch this session. Keep the message unsent in that case.
            if generation != self.generation.get() || self.state.borrow().running_turn {
                let started = user_message_started(&queued.item_id, true, &queued.images);
                self.queued_prompts.borrow_mut().push_front(queued);
                self.deliver(&started);
                return;
            }
            let pt = self.provider_thread.borrow().clone();
            let provider = (!pt.is_empty()).then_some(pt.as_str());
            if !queued.stored {
                if let Err(e) = self.store.append_user_input_with_id(
                    &self.thread,
                    provider,
                    &queued.item_id,
                    &queued.text,
                    &queued
                        .images
                        .iter()
                        .map(|i| i.meta.clone())
                        .collect::<Vec<_>>(),
                ) {
                    warn!(error = %e, "could not persist the queued user message");
                }
            }
            let handoff = if Self::is_slash_command(&queued.text) || self.handoff_in_flight.get() {
                None
            } else {
                self.pending_handoff.borrow().clone()
            };
            let news = self.news_for_prompt(&queued.text, handoff.is_some());
            let sent = match (&handoff, &news) {
                (Some(h), _) => provider_message_with_handoff(&h.summary, &h.fence, &queued.text),
                (None, Some(news)) => {
                    agent_core::delegation::wake::with_user_prompt(news.text(), &queued.text)
                }
                (None, None) => queued.text.clone(),
            };
            let queued = QueuedPrompt {
                stored: true,
                ..queued
            };
            let accepted = self.dispatch_in_flight(&sent, handoff, &queued.images);
            self.settle_news(news, accepted, &sent, &queued.text);
            if !accepted {
                self.hold_queued_prompt(queued);
                return;
            }
            self.note_unspawned_prompt(queued);
            // A local slash command can finish synchronously. Drain its next turn iteratively.
            if self.state.borrow().running_turn || !self.queued_dispatch_pending.replace(false) {
                return;
            }
        }
    }

    /// The first queued message the agent can take, out of the queue. One with images waits while
    /// the agent cannot take them (it may have been written for another agent before a switch):
    /// sending its words alone would lose them, and refusing it at every dispatch would hold up
    /// every message behind it. The user is told once; Up takes it back, and a switch to an
    /// agent that takes images sends it.
    fn next_sendable_queued(&self) -> Option<QueuedPrompt> {
        let takes_images = self.takes_images();
        let at = {
            let queue = self.queued_prompts.borrow();
            let at = queue
                .iter()
                .position(|q| takes_images || q.images.is_empty());
            let waiting: Vec<String> = queue
                .iter()
                .filter(|q| !takes_images && !q.images.is_empty())
                .map(|q| q.item_id.clone())
                .collect();
            drop(queue);
            let fresh: Vec<String> = waiting
                .into_iter()
                .filter(|id| self.image_waits_told.borrow_mut().insert(id.clone()))
                .collect();
            if !fresh.is_empty() {
                let driver = self.adapter.borrow().driver();
                let agent = match self.remote_images_refused(driver) {
                    Some(_) => format!("{} on another machine", driver.info().label),
                    None => driver.info().label.to_owned(),
                };
                self.emit(Envelope::new(Event::Notice {
                    text: format!(
                        "{agent} can't take images, so {} waiting with images {} not sent. \
                         Press Up in the composer to edit {}, or switch to an agent that takes \
                         images.",
                        if fresh.len() == 1 {
                            "a message"
                        } else {
                            "messages"
                        },
                        if fresh.len() == 1 { "was" } else { "were" },
                        if fresh.len() == 1 { "it" } else { "them" },
                    ),
                }));
            }
            at
        }?;
        self.look_for_unblock();
        self.queued_prompts.borrow_mut().remove(at)
    }

    fn pop_queued_prompt(&self) -> Option<(String, String)> {
        self.pop_queued_input()
            .map(|(item, input)| (item, input.text))
    }

    fn pop_queued_input(&self) -> Option<(String, PromptInput)> {
        self.look_for_unblock();
        let queued = self.queued_prompts.borrow_mut().pop_back()?;
        // The last message a dropped switch held was taken back: nothing is held any more.
        if self.switch_marked() == 0 {
            self.switch_held.set(false);
        }
        Some((
            queued.item_id,
            PromptInput {
                text: queued.text,
                images: queued.images,
            },
        ))
    }

    /// Stores the mode the user chose (`wanted_mode`), so a reopened thread starts from it on
    /// whichever agent it is on, rather than from that agent's profile default: a thread switched
    /// from Claude in Ask to an agent whose profile defaults to Accept edits must not reopen there.
    /// Dangerous permissive mode is never stored: the last safe choice is.
    fn record_chosen_mode(&self) {
        self.emit(Envelope::new(Event::ModeChosen {
            mode: self.safe_mode.get(),
        }));
    }

    fn choose_mode(&self, mode: Mode) {
        if mode != Mode::Bypass {
            self.safe_mode.set(mode);
        }
        let previous = self.wanted_mode.replace(mode);
        if previous != mode {
            self.note_grants_outlive_mode();
        }
        self.record_chosen_mode();
    }

    /// Arms `handoff` for the next prompt and stores it (under the current provider thread), so
    /// a restart before it is delivered re-arms it.
    fn arm_handoff(&self, handoff: Handoff) {
        self.emit(handoff_seeded(&handoff));
        self.handoff_in_flight.set(false);
        *self.pending_handoff.borrow_mut() = Some(handoff);
    }

    fn respond_approval(self: &Rc<Self>, request: &str, decision: Decision) {
        self.respond_approval_with_rule(request, decision, None);
    }

    /// The answer and custom rule acted on with saved rules `saved_rules_on` or not
    /// ([`crate::always_allow::kept_answer`]), and whether the answer was downgraded: a
    /// downgraded "Always allow" is a one-off Allow and drops its custom rule.
    fn answer_under_policy(
        decision: Decision,
        custom_rule: Option<crate::always_allow::Rule>,
        saved_rules_on: bool,
    ) -> (Decision, Option<crate::always_allow::Rule>, bool) {
        let kept = crate::always_allow::kept_answer(decision, saved_rules_on);
        let downgraded = kept != decision;
        let custom_rule = custom_rule.filter(|_| !downgraded);
        (kept, custom_rule, downgraded)
    }

    fn respond_approval_with_rule(
        self: &Rc<Self>,
        request: &str,
        decision: Decision,
        custom_rule: Option<crate::always_allow::Rule>,
    ) {
        // Recheck inherited authority before every provider-specific answer path.
        let decision = self.child_answer(request, decision);
        // A Codex permission request from another machine can only be denied (or its turn
        // stopped), whatever answer came.
        let decision =
            if self.remote_deny_only.borrow_mut().remove(request) && decision != Decision::Cancel {
                Decision::Deny
            } else {
                decision
            };
        // On another machine an answer keeps no rule, whatever asked for one: it is allowed once.
        let (decision, custom_rule) = match decision {
            Decision::AllowForSession | Decision::AllowAlways if self.remote.is_some() => {
                (Decision::Allow, None)
            }
            _ if self.remote.is_some() => (decision, None),
            _ => (decision, custom_rule),
        };
        if self.adapter.borrow().driver() == Driver::Local
            && self
                .approval_inputs
                .borrow()
                .get(request)
                .is_some_and(|(tool, _)| tool == agent_core::local_mcp::APPROVAL_TOOL)
        {
            self.respond_local_mcp(request, decision, custom_rule);
            return;
        }
        // Authority may narrow while a human is reading a card. Re-check at the actual
        // response boundary, including plain Allow; rule validation alone cannot protect it.
        let permission = self.codex_permissions.borrow().get(request).cloned();
        if let Some(card) = permission {
            self.respond_codex_permissions(request, decision, &card, false);
            return;
        }
        if let Some(handle) = self.approval() {
            let keeps_rule = matches!(decision, Decision::AllowForSession | Decision::AllowAlways);
            if keeps_rule {
                let weak = Rc::downgrade(self);
                let answered = request.to_owned();
                handle.respond_with_rule_then(request, decision, custom_rule, move |decision| {
                    if let Some(inner) = weak.upgrade() {
                        inner.emit(
                            Envelope::new(Event::ApprovalResolved { decision }).request(answered),
                        );
                    }
                });
            } else {
                let answered = handle.respond_with_rule(request, decision, custom_rule);
                self.finish_hook_approval(request, decision, answered);
            }
            return; // the hook owns agy's answers; a taken request is no longer pending
        }
        // Automatic Pattern Approvals off: an "Always allow" (a card shown before the switch
        // turned off) is allowed once, keeping nothing. agy's server applies the same itself.
        let (decision, custom_rule, saved_rules_off) = Self::answer_under_policy(
            decision,
            custom_rule,
            crate::always_allow::saved_rules_enabled(),
        );
        // App-owned scope: the rule is recorded here; the agent only ever hears a plain
        // allow (Claude without `updatedPermissions`, Codex `accept`). No rule, no claim of one:
        // the card then says "Allowed".
        let pending = self.pending_rules.borrow_mut().remove(request);
        let plan =
            matches!(decision, Decision::AllowAlways | Decision::AllowForSession).then(|| {
                // Re-checked at keep: a child keeps only a rule its gate lets cover this call,
                // never a custom one (it could reach further than the call).
                if self.child.is_some()
                    && !self.child_may_keep(request, pending.as_ref(), &custom_rule)
                {
                    return Err(CHILD_RULE_REFUSED.to_owned());
                }
                self.plan_rule(pending.as_ref(), decision, custom_rule)
            });
        let decision = match &plan {
            Some(Err(_)) => Decision::Allow,
            _ => decision,
        };
        // Claude and Codex never acknowledge an answer, so once the adapter has accepted it and
        // written it, the card is resolved here; otherwise it would sit at "Allow…" for good.
        // A rule is kept only then: an answer the adapter refuses (the request was denied at its
        // deadline, cancelled or expired) keeps nothing.
        let sent = self.command(Command::Approve {
            request: request.to_owned(),
            decision,
            updated_input: None,
            message: None,
        });
        if !sent {
            return;
        }
        match plan {
            Some(Ok((rule, warnings))) => {
                if let Some(text) = crate::always_allow::kept_with_warnings(&rule, &warnings) {
                    self.notice(text);
                }
                self.keep_rule(rule, decision);
            }
            Some(Err(why)) => self.notice(format!("Allowed once; no rule was kept: {why}.")),
            None if saved_rules_off => {
                self.notice(crate::always_allow::ALLOWED_ONCE_SAVED_RULES_OFF.to_owned())
            }
            None => {}
        }
        self.emit(Envelope::new(Event::ApprovalResolved { decision }).request(request));
        if decision == Decision::Cancel {
            self.stopped_from_card();
        }
    }

    fn respond_local_mcp(
        self: &Rc<Self>,
        request: &str,
        decision: Decision,
        custom: Option<crate::always_allow::Rule>,
    ) {
        let stamp = self.adapter.borrow().local_mcp_approval(request);
        let (mut decision, _, off) =
            Self::answer_under_policy(decision, None, crate::always_allow::saved_rules_enabled());
        let pending = self.pending_rules.borrow_mut().remove(request);
        let bound = stamp.as_ref().is_some_and(|stamp| pending.as_ref().is_some_and(|(action,_,_)| matches!(action,crate::always_allow::Action::LocalMcp {grant} if grant == &stamp.grant)));
        if !bound {
            self.local_mcp_proposals.borrow_mut().remove(request);
            self.command(Command::Approve {
                request: request.into(),
                decision: Decision::Deny,
                updated_input: None,
                message: None,
            });
            self.emit(Envelope::new(Event::ApprovalExpired).request(request));
            if decision == Decision::Cancel {
                self.stopped_from_card();
                self.command(Command::Interrupt);
            }
            return;
        }
        let Some(stamp) = stamp else {
            return;
        };
        let mut proposed = None;
        if matches!(decision, Decision::AllowForSession | Decision::AllowAlways) {
            if custom.is_some() {
                decision = Decision::Allow;
                self.notice(
                    "Allowed once; Local MCP grants cannot use a legacy or custom pattern.",
                );
            } else {
                match self.plan_rule(pending.as_ref(), decision, None) {
                    Ok((rule, _)) => proposed = Some((rule, decision, stamp)),
                    Err(why) => {
                        decision = Decision::Allow;
                        self.notice(format!("Allowed once; no Local MCP rule was kept: {why}."));
                    }
                }
            }
        }
        if let Some(proposed) = proposed {
            self.local_mcp_proposals
                .borrow_mut()
                .insert(request.to_owned(), proposed);
        }
        if !self.command(Command::Approve {
            request: request.to_owned(),
            decision,
            updated_input: None,
            message: None,
        }) {
            self.local_mcp_proposals.borrow_mut().remove(request);
        } else if off {
            self.notice(crate::always_allow::ALLOWED_ONCE_SAVED_RULES_OFF);
        }
        if decision == Decision::Cancel {
            self.stopped_from_card();
            self.command(Command::Interrupt);
        }
        // Local acknowledges the bound answer. Only that acknowledgement may keep a rule;
        // a stale or expired card must never create an optimistic session or saved grant.
    }

    fn finish_hook_approval(self: &Rc<Self>, request: &str, decision: Decision, answered: bool) {
        if answered {
            self.emit(Envelope::new(Event::ApprovalResolved { decision }).request(request));
        }
        // Stop turn still stops when a stricter mode denied the call or its hook went away.
        if decision == Decision::Cancel {
            self.stopped_from_card();
            self.command(Command::Interrupt);
        }
    }

    /// The user chose "Stop turn" on a card: a stop of the turn, as the window's Stop is. A
    /// delegation root's hooks are told (the window's Stop tells the supervisor itself), so
    /// its sub-agents' news does not wake it again until the user speaks, and a switch still
    /// reading the thread goes no further.
    fn stopped_from_card(&self) {
        self.end_pending_switch();
        if let Some(hooks) = &self.hooks {
            hooks.root_stopped();
        }
    }

    fn set_mode(self: &Rc<Self>, mode: Mode) {
        // An agent on another machine never runs in dangerous permissive mode: nothing on this
        // machine could see or bound what it does there, and its cards are the only gate.
        if self.remote.is_some() && mode == Mode::Bypass {
            self.refuse_mode(REMOTE_NO_BYPASS, true);
            return;
        }
        // A supervised child runs within its fixed task mode, and never in dangerous permissive
        // mode, whoever asks.
        if let Some(child) = &self.child {
            if !mode_within(mode, child.mode) {
                self.refuse_mode(
                    &format!(
                        "This delegated agent cannot leave its task's mode ({}); it stays in its \
                         current mode.",
                        child.mode.label()
                    ),
                    true,
                );
                return;
            }
        }
        // agy with no hook runs forced into dangerous permissive mode: nothing to tell the
        // process. The choice is kept for the first start that proves the hook, and said so.
        // Dangerous permissive mode itself is never kept as a choice (it is session-only).
        if self.ask_unavailable() {
            if mode == Mode::Bypass {
                self.refuse_mode(
                    "Antigravity already runs in dangerous permissive mode here, because its \
                     approval hook is not working; your own mode is kept for when it does.",
                    true,
                );
                return;
            }
            self.choose_mode(mode);
            self.open.borrow_mut().mode = mode;
            self.state.borrow_mut().mode = mode;
            self.emit(Envelope::new(Event::ModeChanged { mode }));
            self.notice(format!(
                "{} is kept for this thread. Antigravity still runs in dangerous permissive mode \
                 until its approval hook works.",
                mode.label()
            ));
            return;
        }
        // Suspended: there is no process to tell. The mode is kept for the resume, which starts
        // in it (as any restart does), and the picker shows it now. Never dangerous permissive
        // mode: it is entered on a running agent only, through its own path.
        if self.suspended.get() {
            if mode == Mode::Bypass {
                self.refuse_mode(
                    "The agent is paused to save memory; send a message to resume it before \
                     choosing dangerous permissive mode.",
                    false,
                );
                return;
            }
            self.choose_mode(mode);
            self.emit(Envelope::new(Event::ModeChanged { mode }));
            return;
        }
        // Stopped (an exit, a failed start): nothing to tell, so the agent starts again in the
        // chosen mode, as a message would start it. Never into dangerous permissive mode, which
        // is entered on a running agent only.
        if self.startable_now() {
            if mode == Mode::Bypass {
                self.refuse_mode(
                    "The agent is not running; send a message to start it before choosing \
                     dangerous permissive mode.",
                    false,
                );
                return;
            }
            self.choose_mode(mode);
            self.open.borrow_mut().mode = mode;
            self.state.borrow_mut().mode = mode;
            self.emit(Envelope::new(Event::ModeChanged { mode }));
            if self.start_unasked() {
                self.dispatch_queue_after_restart();
            }
            return;
        }
        let restarts = self.adapter.borrow().capabilities().mode_change_restarts;
        let running = self.state.borrow().running_turn;
        // Hookless agy's busy change was confirmed by the view. Carry the unfinished task
        // as well as native history, since transport writes may not have reached the agent.
        let handoff =
            if restarts && running && self.approval().is_none() && mode != self.state.borrow().mode
            {
                match self.thread_handoff(Driver::Agy) {
                    Ok(handoff) => Some(handoff),
                    Err(e) => {
                        self.error(format!(
                            "Could not read the unfinished task to continue: {e}"
                        ));
                        return;
                    }
                }
            } else {
                None
            };
        // Failed preflight leaves the chosen and persisted modes exactly as they were.
        self.choose_mode(mode);
        if restarts && mode == self.state.borrow().mode {
            return;
        }
        if restarts && running && self.approval().is_some() {
            self.defer_mode(mode);
            return;
        }
        // A restart that carries the unfinished task forward (the handoff below and its
        // continuation) does not also queue a message still waiting in an unspawned start.
        let accepted = {
            let _carrying = handoff
                .is_some()
                .then(|| ScopedFlag::set(&self.carrying_task));
            self.command(Command::SetMode { mode })
        };
        if accepted {
            if let Some(a) = self.approval() {
                a.set_mode(mode);
            }
            if let Some(handoff) = handoff {
                if handoff.carried > 0 {
                    self.arm_handoff(handoff);
                }
                self.continue_after_switch(Driver::Agy);
            }
        } else {
            // Refused: whatever a stop took over has no continuation to carry it.
            self.settle_carried(false);
        }
    }

    fn defer_mode(&self, mode: Mode) {
        self.deferred_mode.set(Some(mode));
        // State and launch settings follow the effective hook policy, so a reload or model
        // switch cannot restore the old policy. The pending hint describes only the restart.
        self.apply(&Envelope::new(Event::ModeChanged { mode }));
        self.emit(Envelope::new(Event::ModeChangeDeferred {
            requested: mode,
            effective: mode,
        }));
    }

    fn control(self: &Rc<Self>, control: Control) -> String {
        self.control_for(control, None)
    }

    /// Answers whoever still waits for control `id` with an error, and lets its answer go.
    fn give_up_control(&self, id: &str) {
        let waiting = self
            .control_replies
            .borrow_mut()
            .get_mut(id)
            .and_then(Option::take);
        if let Some(reply) = waiting {
            reply(Err("the agent did not answer in time".to_owned()));
        }
    }

    /// Asks the agent `control`. With a `reply` the answer, masked as the view's is, goes to it
    /// alone: never to the view, a delegated worker's publisher or the store. It is always called,
    /// once: with an error when the process ends first or does not answer in [`REPLY_WAITS`].
    fn control_for(
        self: &Rc<Self>,
        control: Control,
        reply: Option<crate::chat::ControlReply>,
    ) -> String {
        let n = self.ctl_seq.get() + 1;
        self.ctl_seq.set(n);
        let id = format!("ctl-{n}");
        let asked = reply.is_some();
        if let Some(reply) = reply {
            self.control_replies
                .borrow_mut()
                .insert(id.clone(), Some(reply));
            let (weak, id) = (Rc::downgrade(self), id.clone());
            glib::timeout_add_local_once(REPLY_WAITS, move || {
                if let Some(inner) = weak.upgrade() {
                    inner.give_up_control(&id);
                }
            });
        }
        let result = self.adapter.borrow_mut().encode(Command::Control {
            id: id.clone(),
            control,
        });
        match result {
            Ok(actions) => {
                self.execute_with_control(actions, Some(&id));
                self.drain_outbox();
            }
            Err(e) => {
                if !asked {
                    self.report(&e);
                }
                // The panel is waiting on this id.
                self.emit(
                    Envelope::new(Event::ControlResult {
                        ok: None,
                        error: Some(e.to_string()),
                    })
                    .request(id.clone()),
                );
            }
        }
        id
    }

    // ---- switching ----

    /// What a switch to `to` would cost, said before it happens: nothing for the same agent.
    fn switch_caveats(&self, to: Driver) -> Vec<String> {
        if to == self.adapter.borrow().driver() {
            return Vec::new();
        }
        let mut out = vec![format!(
            "Continues this thread in {} from a summary of it: reasoning and tool state stay \
             behind.",
            to.info().long_label
        )];
        let rules = self.session_rules.borrow().rules.len();
        if rules > 0 {
            out.push(session_rules_end(rules));
        }
        if self.wanted_mode.get() == Mode::Bypass {
            out.push("Dangerous permissive mode ends.".to_owned());
        }
        let can_ask = self.agy_can_ask.borrow().as_ref().is_some_and(|f| f());
        if to == Driver::Agy && !can_ask {
            out.push(format!(
                "Antigravity cannot ask you before acting here: its approval hook is not ready. \
                 {HOOKLESS_STILL}"
            ));
        }
        out
    }

    fn switch(self: &Rc<Self>, driver: Driver, model: Option<String>, effort: Option<String>) {
        if self.answer_adopting.get() {
            self.error("Wait for the chosen answer to be saved before switching agents");
            return;
        }
        // Another profile (`switch_to`): a new process there, whatever the agent.
        let target = self.switch_target.borrow_mut().take();
        // An agent on another machine is never switched to another agent or profile: the probe
        // found its own CLI there, and a profile's environment and model server are this
        // machine's. Refused before anything stops; a model on its own agent goes on below.
        if self.remote.is_some() && (target.is_some() || driver != self.adapter.borrow().driver()) {
            self.continue_on_switch_to.set(None);
            self.notice(REMOTE_SWITCH_REFUSED);
            return;
        }
        // The latest choice wins over a switch still reading the thread, and over the
        // continuation an earlier switch still owes.
        self.end_pending_switch();
        // And over an earlier switch's new agent still to report its start: what is written
        // from now on is this switch's, and only its own new agent may release it.
        self.switch_confirming.set(None);
        let revision = self.switch_revision.get().wrapping_add(1);
        self.switch_revision.set(revision);
        // What an overtaken switch still owed (its turn was stopped and nothing continued it)
        // passes to this one, the newest choice: the task is continued once, here.
        let owed = self.switch_continuation.borrow_mut().take().is_some();
        // A turn a delegation root's rebind stopped for this switch, or "Continue in": the switch
        // continues the task as a busy one does, though no turn runs now.
        let interrupted = self.switch_interrupted.replace(false) || owed;
        let asked = self
            .continue_on_switch_to
            .take()
            .is_some_and(|(to, _)| to == driver);
        let (caps, current_driver, mode, status_model, current_effort, running) = {
            let adapter = self.adapter.borrow();
            let state = self.state.borrow();
            (
                adapter.capabilities().clone(),
                adapter.driver(),
                state.mode,
                self.pending_model
                    .borrow()
                    .as_ref()
                    .map(|p| p.model.clone())
                    .or_else(|| state.model.clone()),
                self.pending_model
                    .borrow()
                    .as_ref()
                    .map(|p| p.effort.clone())
                    .unwrap_or_else(|| state.effort.clone()),
                state.running_turn,
            )
        };
        let busy = running || interrupted || asked;
        // No effort asked for on the same agent means "keep it", not "clear it".
        let effort = match (&effort, driver == current_driver) {
            (None, true) => current_effort.clone(),
            _ => effort,
        };
        let workspace = self.open.borrow().cwd.clone();
        let current = SessionState {
            selection: ModelSelection {
                driver: current_driver,
                model: status_model.clone().unwrap_or_default(),
                effort: current_effort,
            },
            mode,
            workspace: workspace.clone(),
            capabilities: caps.clone(),
        };
        // Another profile of the same agent is not "the same": nothing of its session carries.
        let same_driver = driver == current_driver && target.is_none();
        let target_model = match (&model, same_driver) {
            (Some(m), _) => m.clone(),
            (None, true) => status_model.unwrap_or_default(),
            (None, false) => String::new(),
        };
        // The target's own capabilities are not known without its adapter; the policy only
        // reads the live session's.
        let wanted = SessionState {
            selection: ModelSelection {
                driver,
                model: target_model.clone(),
                effort: effort.clone(),
            },
            mode,
            workspace,
            capabilities: caps.clone(),
        };
        let plan = plan_selection(&caps, &current.selection, &wanted.selection);
        let transition = if target.is_some() {
            Transition::CreateWithHandoff
        } else {
            decide_transition(Some(&current), &wanted, true, Some(&plan))
        };
        debug!(?transition, "model switch");
        // A choice made now settles any pending question about a retired model.
        // Persistence follows backend acceptance, never a click or a failed request.
        *self.retired.borrow_mut() = None;
        if same_driver
            && busy
            && (matches!(
                transition,
                Transition::SwitchModelInSession | Transition::RestartAndResume
            ) || (interrupted && matches!(transition, Transition::Reuse)))
        {
            // The picker already confirmed Switch and Continue. A process replacement actually
            // interrupts this turn and expires its questions/approvals before resuming.
            // Transport writes are asynchronous: even a known native session might never
            // have received the latest task. Carry bounded context as well as native history.
            self.arm_switch_continuation(revision, driver);
            let asked_model = model;
            self.with_thread_handoff(driver, driver, move |inner, handoff| {
                // The turn ended on its own while the thread was read: nothing is left to
                // continue, and a continuation would only redo finished work. The switch is an
                // idle one now, and what was queued meanwhile goes on the new model once it is
                // made.
                if !inner.continuation_owed(revision) {
                    inner.switch_went_ahead();
                    inner.switch(driver, asked_model, effort);
                    return;
                }
                let handoff = match handoff {
                    Ok(handoff) => handoff,
                    Err(e) => {
                        inner.switch_continuation.borrow_mut().take();
                        inner.error(format!(
                            "Could not read the unfinished task to continue: {e}"
                        ));
                        inner.hold_for_switch(Some(driver), "failed");
                        // A rebind that stopped the agent for this switch starts it again.
                        inner.ensure_alive();
                        return;
                    }
                };
                inner.switch_went_ahead();
                let native = inner.state.borrow().native_id.clone();
                let delta = OpenSessionDelta {
                    model: Some(target_model),
                    effort,
                    mode: None,
                    resume: native,
                };
                let running = inner.state.borrow().alive || inner.proc.borrow().is_some();
                if running {
                    let _carrying = ScopedFlag::set(&inner.carrying_task);
                    inner.respawn(&delta);
                } else {
                    // Stopped already (a delegation root's rebind): the next start takes the
                    // choice. During the rebind that start is `rebind_start`'s, never one here.
                    inner.apply_delta(&delta);
                    inner.ensure_alive();
                }
                if handoff.carried > 0 {
                    inner.arm_handoff(handoff);
                }
                inner.handoff_prepared(revision);
            });
            return;
        }
        // Stopped for a delegation root's rebind, same agent: no process to tell, and none may
        // start before the rebind's own start, which launches with the choice.
        if self.rebinding.get() && same_driver && !self.state.borrow().alive {
            let native = self.state.borrow().native_id.clone();
            self.apply_delta(&OpenSessionDelta {
                model: (!target_model.is_empty()).then_some(target_model),
                effort,
                mode: None,
                resume: native,
            });
            return;
        }
        // Suspended, same agent: no process to tell, and starting one here would skip a
        // delegation root's rebind. The choice is kept for the resume, which launches with it
        // (as any restart does), and shown now. Another agent starts its own process below.
        if self.suspended.get() && same_driver {
            {
                let mut open = self.open.borrow_mut();
                if !target_model.is_empty() {
                    open.model = Some(target_model.clone());
                }
                open.effort.clone_from(&effort);
            }
            self.state.borrow_mut().effort.clone_from(&effort);
            if !target_model.is_empty() {
                *self.selected.borrow_mut() = Some(target_model.clone());
                self.emit(Envelope::new(Event::ModelChanged {
                    model: target_model,
                }));
            }
            return;
        }
        match transition {
            Transition::Reuse => {}
            // On a model server Claude Code refuses a live `set_model` to a model id it does not
            // know ("Couldn't confirm model"), and its own model names were bound to the old
            // model at the spawn: the switch is a restart resuming the same session, which
            // passes `--model` and binds them again.
            Transition::SwitchModelInSession if self.binds_thread_model() => {
                self.ensure_alive();
                if !self.state.borrow().alive {
                    return;
                }
                let native = self.state.borrow().native_id.clone();
                self.respawn(&OpenSessionDelta {
                    model: Some(target_model),
                    effort,
                    mode: None,
                    resume: native,
                });
            }
            Transition::SwitchModelInSession => {
                self.ensure_alive();
                if !self.state.borrow().alive {
                    return;
                }
                self.prepare_model_change(target_model.clone(), effort.clone(), false);
                // The plan only picks this when the effort is unchanged, so passing the target's
                // is the same as keeping it.
                if !self.command(Command::SetModel {
                    model: target_model,
                    effort,
                }) {
                    self.reject_model_change();
                }
            }
            Transition::RestartAndResume => {
                self.ensure_alive();
                if !self.state.borrow().alive {
                    return;
                }
                self.prepare_model_change(target_model.clone(), effort.clone(), false);
                let result = self.adapter.borrow_mut().encode(Command::SetModel {
                    model: target_model.clone(),
                    effort: effort.clone(),
                });
                // Bound first: a `Ref` temporary in the match arm would live through `respawn`,
                // which borrows the state mutably.
                let native = self.state.borrow().native_id.clone();
                match result {
                    Ok(actions) => {
                        // An adapter that applies the effort in session (Codex, per turn) asks
                        // for no respawn; the status and the next launch still follow it.
                        self.execute(actions);
                        self.drain_outbox();
                    }
                    Err(AdapterError::Unsupported(_)) => self.respawn(&OpenSessionDelta {
                        model: Some(target_model),
                        effort,
                        mode: None,
                        resume: native,
                    }),
                    Err(e) => {
                        self.reject_model_change();
                        self.report(&e);
                    }
                }
            }
            Transition::CreateWithHandoff => {
                // It ends the switch itself, once the thread is read.
                if busy {
                    self.arm_switch_continuation(revision, driver);
                }
                self.create_with_handoff(driver, model, effort, busy, revision, target);
                return;
            }
            Transition::Reject(reason) => self.error(reason),
        }
        if !running {
            self.dispatch_queued_prompt();
        }
    }

    /// A confirmed busy switch continues the task once on the replacement process. The
    /// provider's native history (or the pending handoff) supplies the original request;
    /// replaying that request could repeat tool actions that already completed.
    ///
    /// Messages the switch took over from a start that never spawned (`carried_unsent`) are
    /// settled here: carried by the continuation when it goes, queued again when it does not.
    fn continue_after_switch(self: &Rc<Self>, driver: Driver) {
        let sent = self.adapter.borrow().driver() == driver && self.state.borrow().alive;
        if sent {
            // The user asked for the work to go on here: a stop the switch made is over.
            self.wakes_held.set(false);
            self.send_prompt_now(super::SWITCH_CONTINUATION);
        }
        self.settle_carried(sent);
    }

    /// A busy switch (`revision`, to `driver`) owes its task a continuation. It is ready at once
    /// unless a delegation rebind holds the process: then `rebind_start` makes it ready.
    fn arm_switch_continuation(&self, revision: u64, driver: Driver) {
        *self.switch_continuation.borrow_mut() = Some(SwitchContinuation {
            revision,
            driver,
            prepared: false,
            ready: !self.rebinding.get(),
        });
    }

    /// Whether switch `revision` still owes a continuation: not overtaken by a later switch, nor
    /// dropped by its turn ending on its own.
    fn continuation_owed(&self, revision: u64) -> bool {
        self.switch_continuation
            .borrow()
            .as_ref()
            .is_some_and(|c| c.revision == revision)
    }

    /// Switch `revision` made its new process its own, with the handoff armed: its continuation
    /// goes now if nothing holds the process, else when the rebind ends.
    fn handoff_prepared(self: &Rc<Self>, revision: u64) {
        let due = match self.switch_continuation.borrow_mut().as_mut() {
            Some(c) if c.revision == revision => {
                c.prepared = true;
                c.ready
            }
            _ => return,
        };
        if due {
            self.send_switch_continuation();
        }
    }

    /// A delegation rebind ended (`rebind_start`, after it started the next process): a busy
    /// switch whose handoff is prepared continues now; one still reading the thread, when its
    /// handoff is.
    pub(super) fn rebind_ready(self: &Rc<Self>) {
        let due = match self.switch_continuation.borrow_mut().as_mut() {
            Some(c) => {
                c.ready = true;
                c.prepared
            }
            None => return,
        };
        if due {
            self.send_switch_continuation();
        }
    }

    /// Sends the owed continuation, once: it is taken before it goes.
    fn send_switch_continuation(self: &Rc<Self>) {
        let Some(continuation) = self.switch_continuation.borrow_mut().take() else {
            return;
        };
        self.continue_after_switch(continuation.driver);
    }

    /// A turn ended on its own (not stopped by the app), `state`: a switch about to continue it
    /// has nothing left to continue, and a completed turn after a prompt is new work a "Continue
    /// in" no longer applies to. Whether the thread still waits for its usage limit is
    /// [`agent_core::limit_wait::limit_over`]'s, as the window judges it (see [`Self::apply`]).
    fn turn_ended_on_its_own(&self, state: TurnState) {
        self.switch_interrupted.set(false);
        let unprepared = self
            .switch_continuation
            .borrow()
            .as_ref()
            .is_some_and(|c| !c.prepared);
        if unprepared {
            self.switch_continuation.borrow_mut().take();
        }
        if state == TurnState::Completed {
            // A completed turn proves the agent works: crash restarts count from zero again (a
            // session start does not, since an agent may crash right after it).
            self.crash_restarts.set(0);
        }
        if state == TurnState::Completed && self.prompted.get() {
            // The agent works again: a "Continue in" asked while it was stopped is moot.
            self.continue_on_switch_to.set(None);
            self.work_epoch.set(self.work_epoch.get().wrapping_add(1));
        }
    }

    /// `delta` applied to what the next start launches, as [`Self::respawn`] does, without
    /// stopping or starting anything: the process is already gone.
    fn apply_delta(&self, delta: &OpenSessionDelta) {
        if let Some(model) = &delta.model {
            let effort = delta
                .effort
                .clone()
                .or_else(|| self.state.borrow().effort.clone());
            self.prepare_model_change(model.clone(), effort, true);
        }
        {
            let mut open = self.open.borrow_mut();
            if let Some(m) = &delta.model {
                open.model = Some(m.clone());
            }
            if let Some(e) = &delta.effort {
                open.effort = Some(e.clone());
            }
            if let Some(resume) = &delta.resume {
                open.resume = Some(resume.clone());
                open.new_session_id = None;
            }
        }
        if let Some(m) = &delta.model {
            self.emit(Envelope::new(Event::ModelChangeRequested {
                model: m.clone(),
            }));
        }
    }

    /// Ends the switch's hold on `carried_unsent`: dropped when its continuation went (the
    /// handoff carries them), queued again when it did not (they reached no agent).
    ///
    /// A replacement that can still roll back (it has not started: `rollback` is set) keeps the
    /// hold: its rollback queues them again (the handoff goes with it), and its start lets them
    /// go ([`Self::confirm_carried`]).
    fn settle_carried(&self, continued: bool) {
        if continued && self.rollback.borrow().is_some() {
            return;
        }
        let carried = self.carried_unsent.take();
        if !continued {
            self.keep_unsent_prompts(carried);
        }
    }

    /// The user's Stop dropped the continuation of a switch to `to`: what it carried is queued
    /// again, ahead of anything newer, and held with the notice ([`Self::hold_for_switch`]), so
    /// the end of the stopped turn never sends it. The user's next message releases it.
    fn hold_carried_after_stop(&self, to: Driver) {
        let carried = self.carried_unsent.take();
        if carried.is_empty() {
            return;
        }
        for mut queued in carried.into_iter().rev() {
            queued.for_switch = true;
            self.hold_queued_prompt(queued);
        }
        self.hold_for_switch(Some(to), "was stopped");
    }

    /// The replacement started: the task it carried, held messages included, is its own now.
    fn confirm_carried(&self) {
        self.carried_unsent.borrow_mut().clear();
    }

    /// Moves the thread to a new agent process on `driver`, carrying its history as a handoff,
    /// then ends the switch: `busy`, its continuation carries the unfinished task; idle, nothing
    /// does, and a message still waiting is sent to the new agent. The thread is read without
    /// blocking ([`Self::with_thread_handoff`]), so all of it may happen later.
    fn create_with_handoff(
        self: &Rc<Self>,
        driver: Driver,
        model: Option<String>,
        effort: Option<String>,
        busy: bool,
        revision: u64,
        target: Option<SwitchTarget>,
    ) {
        let Some(factory) = self.factory.borrow().clone() else {
            self.error("Switching agent is not available in this thread.");
            self.end_switch(busy, revision);
            return;
        };
        // Built from the store before anything is stopped, so a failure leaves the thread as it was.
        let from = self.adapter.borrow().driver();
        self.with_thread_handoff(from, driver, move |inner, handoff| {
            // A turn that ended on its own while the thread was read has nothing left to
            // continue: a continuation would only redo finished work, so the switch ends as an
            // idle one.
            let busy = busy && inner.continuation_owed(revision);
            let switched = {
                // Busy, a message still waiting in an unspawned start is the continuation's.
                let _carrying = busy.then(|| ScopedFlag::set(&inner.carrying_task));
                inner.hand_off_to(driver, model, effort, from, target, &factory, handoff)
            };
            if switched {
                // Not yet "went ahead": its start may still fail (a hook proof still out, then
                // a spawn that fails), so the marks stay until the agent reports it started.
                inner.switch_installed(driver);
                inner.end_switch(busy, revision);
                return;
            }
            // Failed or rolled back: what was written for the new agent is held, never sent
            // to the agent the thread is on.
            inner.hold_for_switch(Some(driver), "failed");
            // A delegation root's rebind left the outgoing agent stopped for the switch
            // (its start waited for it): it is back as it was.
            inner.ensure_alive();
            if busy {
                // The task never moved: its turn (another profile's of the same agent too) is
                // still the old agent's, so no continuation goes into it, and what the switch
                // took over from the old agent's unspawned start is queued again, for it.
                inner.settle_carried(false);
            }
            // Ended as an idle switch: the owed continuation is dropped, and the queue goes on to
            // the old agent once nothing runs, unless something in it was written for the new
            // agent: then all of it stays held, said so by `hold_for_switch`, until the user
            // writes again or takes it back.
            inner.end_switch(false, revision);
        });
    }

    /// The end of a switch: [`Self::create_with_handoff`]'s. Busy, its continuation goes once
    /// nothing holds the new process ([`Self::handoff_prepared`]); idle, the queue does.
    fn end_switch(self: &Rc<Self>, busy: bool, revision: u64) {
        if busy {
            self.handoff_prepared(revision);
        } else {
            if self.continuation_owed(revision) {
                self.switch_continuation.borrow_mut().take();
            }
            self.dispatch_queued_prompt();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn hand_off_to(
        self: &Rc<Self>,
        driver: Driver,
        model: Option<String>,
        effort: Option<String>,
        from: Driver,
        target: Option<SwitchTarget>,
        factory: &AdapterFactory,
        handoff: agent_kit::store::Result<Handoff>,
    ) -> bool {
        let handoff = match handoff {
            Ok(handoff) => handoff,
            Err(e) => {
                self.error(format!("Could not read the thread to hand it off: {e}"));
                return false;
            }
        };
        let carried = handoff.carried;

        let launch = match factory(driver, target.as_ref().map(|t| t.profile.as_str())) {
            Ok(launch) => launch,
            Err(reason) => {
                self.error(reason);
                return false;
            }
        };
        let model = model.or_else(|| launch.default_model.clone());
        // An agent on a model server with no model known is not switched to: it would start on
        // its own setting, a vendor model the server does not have.
        if model.is_none()
            && agent_core::provider::launch_on_server(&launch.extra_args, &launch.env.env)
        {
            self.error(format!(
                "{} has no model on its model server yet. Pick one from the model list, or give \
                 its profile a Default Model.",
                driver.info().label
            ));
            return false;
        }
        let effort = effort.or_else(|| launch.default_effort.clone());
        // The new provider thread comes first: if the store refuses, the old agent keeps running.
        // Queued to the store writer: a refusal there is reported by the writer, not here.
        let new_pt = match self.store.create_provider_thread(
            &self.thread,
            driver.info().key,
            model.as_deref().unwrap_or("default"),
        ) {
            Ok(p) => p,
            Err(e) => {
                self.error(format!("Could not start the new agent's thread: {e}"));
                return false;
            }
        };
        // What this switch replaces, so a new agent that never starts can take the thread back.
        let previous = {
            let state = self.state.borrow();
            Previous {
                driver: from,
                launched: self.launched_profile.borrow().clone(),
                provider_thread: self.provider_thread.borrow().clone(),
                native_id: state.native_id.clone(),
                model: state.model.clone(),
                selected: self.selected.borrow().clone(),
                effort: state.effort.clone(),
            }
        };
        // The old process's closing events still belong to the old provider thread, and its
        // pending approvals expire on the old socket.
        self.stop_current();
        let (new_mode, mode_changed, hookless_agy) = self.install_agent(
            driver,
            new_pt,
            launch,
            Installed {
                model: model.clone(),
                selected: model.clone(),
                effort: effort.clone(),
                native_id: None,
            },
        );
        *self.rollback.borrow_mut() = Some(previous);
        // Where it went: the agent, or the profile a switch named (another server of it).
        let place = target
            .as_ref()
            .map_or(driver.info().long_label, |t| t.label.as_str());
        let mut text = if carried == 0 {
            format!("Switched to {place}")
        } else {
            handoff_notice(&format!("in {place}"), &handoff)
        };
        // Session approvals belong to the agent session they were given to; Always rules carry.
        if from != driver || target.is_some() {
            let ended = self.end_session_rules();
            if ended > 0 {
                if !text.ends_with('.') {
                    text.push('.');
                }
                text.push(' ');
                text.push_str(&session_rules_ended(ended));
            }
        }
        if carried > 0 {
            self.arm_handoff(handoff);
        } else {
            self.handoff_in_flight.set(false);
            *self.pending_handoff.borrow_mut() = None;
        }
        self.notice(text);
        if let Some(m) = model {
            self.state.borrow_mut().model = None;
            self.prepare_model_change(m.clone(), effort, true);
            self.emit(Envelope::new(Event::ModelChangeRequested { model: m }));
        }
        if mode_changed {
            self.emit(Envelope::new(Event::ModeChanged { mode: new_mode }));
        }
        if hookless_agy {
            self.hookless_notice();
        }
        // A new agent that cannot even be spawned rolls back to the old one right here
        // (`roll_back`): that switch did not go ahead.
        let rollbacks = self.rollbacks.get();
        self.start_process();
        self.rollbacks.get() == rollbacks
    }

    /// Makes `driver`, launched by `launch`, the thread's agent on provider thread `pt`, with
    /// `installed`'s model, effort and native session (resumed when there is one). Its process is
    /// not started. Returns the mode it runs in, whether that changed, and whether it is agy
    /// without its hook. The caller has stopped the previous process.
    fn install_agent(
        self: &Rc<Self>,
        driver: Driver,
        pt: String,
        launch: AgentLaunch,
        installed: Installed,
    ) -> (Mode, bool, bool) {
        // A limit wait is not ended here: the window ends it (`set_limit_wait`) once the new
        // agent is up, and a switch that rolls back keeps it.
        *self.provider_thread.borrow_mut() = pt;
        *self.launched_profile.borrow_mut() = launch.profile.clone();
        *self.launched_server.borrow_mut() = launch.server.clone();
        self.launched_free.set(launch.free);
        self.pending_local_context.borrow_mut().take();
        *self.adapter.borrow_mut() = launch.adapter;
        self.adapter_epoch.set(self.adapter_epoch.get() + 1);
        *self.launch_env.borrow_mut() = launch.env;
        let (approval, unbound) = match launch.approval {
            Ok(handle) => (Some(handle), None),
            Err(reason) => (None, reason),
        };
        *self.approval.borrow_mut() = approval;
        *self.unbound.borrow_mut() = unbound;
        // The user's own mode, as far as the new agent can honour it (agy without its hook
        // cannot ask). A thread that went through hookless agy gets its Ask back here.
        // Dangerous permissive mode ends with the agent it was entered on.
        if self.wanted_mode.get() == Mode::Bypass {
            self.wanted_mode.set(self.safe_mode.get());
            self.notice(format!(
                "Dangerous permissive mode has ended: it lasts for one agent session, so {} \
                     starts in your previous mode.",
                driver.info().long_label
            ));
        }
        let hookless_agy = driver == Driver::Agy && self.approval().is_none();
        let new_mode = effective_mode(hookless_agy, self.wanted_mode.get());
        let mode_changed = self.state.borrow().mode != new_mode;
        {
            let mut open = self.open.borrow_mut();
            // The agent's own binary and arguments, from its profile.
            open.program = launch.program;
            open.extra_args = launch.extra_args;
            open.model = installed.model.clone();
            open.effort = installed.effort.clone();
            open.new_session_id = (installed.native_id.is_none() && driver == Driver::Claude)
                .then(|| glib::uuid_string_random().to_string());
            open.resume = installed.native_id.clone();
            open.mode = new_mode;
        }
        {
            let mut state = self.state.borrow_mut();
            state.model = installed.model;
            state.effort = installed.effort;
            state.native_id = installed.native_id;
            state.commands = Rc::default();
            state.running_turn = false;
            state.mode = new_mode;
        }
        *self.selected.borrow_mut() = installed.selected;
        self.attach_approval();
        // The user's choice, stored with the agent it now applies to (see record_chosen_mode).
        self.record_chosen_mode();
        (new_mode, mode_changed, hookless_agy)
    }

    /// Takes the thread back to the agent a switch left, because the new one never started
    /// (`reason`). The old provider thread is active again and its own session resumes, with a
    /// fresh launch (and approval socket: the old one closed with its process). The handoff the
    /// new agent was owed is withdrawn: the old agent has the history in its own session.
    fn roll_back(self: &Rc<Self>, previous: Previous, reason: &str) {
        self.rollbacks.set(self.rollbacks.get().wrapping_add(1));
        // What was written for the agent that never started goes to neither: held, with the
        // notice, once it is back in the queue (here, or as its unspawned start gives it back).
        if let Some(to) = self.switch_confirming.take() {
            self.switch_failed.set(Some(to));
        }
        let failed = self.adapter.borrow().driver().info().long_label;
        let back = previous.driver.info().long_label;
        let factory = self.factory.borrow().clone();
        // The profile the agent it goes back to ran on (the thread's own unless a move launched
        // it elsewhere): the one the switch tried is the one that failed.
        let launch = match factory.map(|f| f(previous.driver, previous.launched.as_deref())) {
            Some(Ok(launch)) => launch,
            Some(Err(why)) => {
                self.error(format!(
                    "{failed} did not start: {reason}. {back} could not be restarted either: {why}"
                ));
                return;
            }
            None => {
                self.error(format!("{failed} did not start: {reason}."));
                return;
            }
        };
        if let Err(e) = self
            .store
            .set_active_provider_thread(&self.thread, &previous.provider_thread)
        {
            self.error(format!(
                "{failed} did not start: {reason}. Could not go back to {back}: {e}"
            ));
            return;
        }
        warn!(%failed, %back, %reason, "a switch's new agent never started; rolling back");
        let model = previous.model.clone();
        let (new_mode, mode_changed, hookless_agy) = self.install_agent(
            previous.driver,
            previous.provider_thread,
            launch,
            Installed {
                model: previous.model,
                selected: previous.selected,
                effort: previous.effort,
                native_id: previous.native_id,
            },
        );
        // A seeded handoff with nothing carried withdraws the one stored for the failed agent,
        // so a reopen does not feed it to this one.
        self.handoff_in_flight.set(false);
        *self.pending_handoff.borrow_mut() = None;
        self.emit(handoff_spent());
        self.error(format!("{failed} did not start: {reason}. Back on {back}."));
        if let Some(m) = model {
            self.emit(Envelope::new(Event::ModelChanged { model: m }));
        }
        if mode_changed {
            self.emit(Envelope::new(Event::ModeChanged { mode: new_mode }));
        }
        if hookless_agy {
            self.hookless_notice();
        }
        self.start_process();
        // Messages the failed switch took over reached no agent, and its handoff is gone: the
        // old agent gets them as they were written.
        let carried = self.carried_unsent.take();
        self.keep_unsent_prompts(carried);
        self.announce_failed_switch();
    }

    /// Whether a process may start now for a remote session (always for a local one): its agent
    /// is Claude or Codex and its machine is still listed.
    fn remote_start_allowed(&self) -> Result<(), String> {
        let Some(remote) = &self.remote else {
            return Ok(());
        };
        let driver = self.adapter.borrow().driver();
        agent_core::remote::chat_cli(driver)?;
        match &self.host_check {
            Some(listed) => listed(remote.folder.alias()),
            None => Err("This thread's machine could not be checked against Settings.".to_owned()),
        }
    }

    /// Why `driver` here takes no images although it can: Codex on another machine.
    fn remote_images_refused(&self, driver: Driver) -> Option<&'static str> {
        self.remote
            .as_ref()
            .and_then(|_| agent_core::remote::takes_images(driver).err())
    }

    /// Whether a prompt with images may go to the running agent.
    fn takes_images(&self) -> bool {
        let driver = self.adapter.borrow().driver();
        self.adapter.borrow().capabilities().image_input
            && self.remote_images_refused(driver).is_none()
    }

    fn status(&self) -> SessionStatus {
        let hookless = self.ask_unavailable();
        let adapter = self.adapter.borrow();
        let state = self.state.borrow();
        let mut capabilities = adapter.capabilities().clone();
        if hookless {
            capabilities.live_approvals = false;
        }
        let images_refused = self.remote_images_refused(adapter.driver());
        if images_refused.is_some() {
            capabilities.image_input = false;
        }
        SessionStatus {
            images_refused,
            remote: self.remote.is_some(),
            driver: adapter.driver(),
            model: state.model.clone(),
            pending_model: self
                .pending_model
                .borrow()
                .as_ref()
                .map(|p| p.model.clone()),
            effort: state.effort.clone(),
            mode: state.mode,
            running_turn: state.running_turn,
            alive: state.alive,
            capabilities,
            commands: state.commands.clone(),
        }
    }
}

/// What a cross-agent switch replaced, kept until the new agent reports a session: a new agent
/// that cannot be spawned, or exits before it ever started (signed out, a broken install), takes
/// the thread back to this one rather than stranding it with no agent.
struct Previous {
    driver: Driver,
    /// The profile its process was launched on by a move ([`AgentLaunch::profile`]), so a
    /// rollback returns to that process's profile, not to the one the thread was bound to before.
    launched: Option<String>,
    provider_thread: String,
    native_id: Option<String>,
    model: Option<String>,
    selected: Option<String>,
    effort: Option<String>,
}

/// The model, effort and native session an agent is installed with (see
/// [`Inner::install_agent`]).
struct Installed {
    model: Option<String>,
    /// The model as last chosen (an alias where the agent has one).
    selected: Option<String>,
    effort: Option<String>,
    /// The native session to resume; `None` starts a new one.
    native_id: Option<String>,
}

/// Holds prompt delivery during the atomic group/handoff write; failures release it too.
pub(crate) struct AnswerAdoption {
    inner: Rc<Inner>,
}
impl AnswerAdoption {
    pub(crate) fn withdraw(&self, fence: &str) {
        if !self.inner.handoff_in_flight.get()
            && self
                .inner
                .pending_handoff
                .borrow()
                .as_ref()
                .is_some_and(|h| h.fence == fence)
        {
            self.inner.pending_handoff.borrow_mut().take();
            self.inner.deliver(&Envelope::new(Event::Notice {
                text: "The chosen comparison context was withdrawn before delivery by Undo.".into(),
            }));
        }
    }
    pub(crate) fn adopt(&self, handoff: Handoff, notice: &str) {
        self.inner.handoff_in_flight.set(false);
        *self.inner.pending_handoff.borrow_mut() = Some(handoff);
        self.inner.deliver(&Envelope::new(Event::Notice {
            text: notice.to_owned(),
        }));
    }
}
impl Drop for AnswerAdoption {
    fn drop(&mut self) {
        self.inner.answer_adopting.set(false);
        if !self.inner.closing.get() {
            self.inner.dispatch_queued_prompt();
        }
    }
}

/// Only the participant's own turns go back through the ordinary redaction and budget.
pub(crate) fn build_answer_handoff(messages: &[TranscriptMessage], source: &str) -> Handoff {
    if !messages
        .iter()
        .any(|m| m.role == "assistant" && m.status == "completed" && !m.text.trim().is_empty())
    {
        return build_handoff(&[], source);
    }
    let own: Vec<_> = messages
        .iter()
        .filter(|m| m.role != agent_kit::store::INHERITED_ROLE)
        .cloned()
        .collect();
    build_handoff(&own, source)
}

/// A handoff ready to ride on the next prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Handoff {
    /// The fenced, redacted history (see `agent_core::handoff_budget`).
    pub summary: String,
    /// The random marker its fences use; the prompt's user marker must use the same one.
    pub fence: String,
    /// Messages carried, of `total` in the thread.
    pub carried: usize,
    pub total: usize,
}

// ---- Codex permission requests and MCP forms ----
//
// The adapter types each request; the session adds what only it knows: the home folder, the
// sensitive-path list, Codex's own folder, what masking would change. Nothing here keeps or
// matches an app rule.

/// How long the on-disk check of a permission card may take (a hung network mount must not hide
/// the card for ever).
const PERMISSION_CHECK_DEADLINE: Duration = Duration::from_secs(3);
/// Said on a card whose places could not be checked in time (when shown or when answered).
const CHECK_FAILED: &str =
    "Could not check these places on disk in time, so it can only be denied.";
/// Said on a card shown again because what it asks for changed while it waited for an answer.
const CHECK_CHANGED: &str = "This request changed while it was waiting; check it again.";

/// Runs `job` (a disk check) off the main thread, giving up after `deadline`. `None`: it did not
/// finish in time, or panicked: nothing can be vouched for.
async fn run_permission_check<F>(job: F, deadline: Duration) -> Option<codex_policy::Verdict>
where
    F: FnOnce() -> codex_policy::Verdict + Send + 'static,
{
    match glib::future_with_timeout(deadline, gtk4::gio::spawn_blocking(job)).await {
        Ok(Ok(verdict)) => Some(verdict),
        _ => None,
    }
}

/// [`run_permission_check`] of [`codex_policy::judge_check`] with the standard deadline.
async fn check_permissions(check: codex_policy::Check) -> Option<codex_policy::Verdict> {
    run_permission_check(
        move || codex_policy::judge_check(&check),
        PERMISSION_CHECK_DEADLINE,
    )
    .await
}

impl Inner {
    /// What a card is judged against now: its input, the thread's folder, the Codex child's
    /// homes, whether Codex may write the project unasked, and where grants already let it
    /// write. Writability is the sandbox the running (or next) turn was sent, as the adapter
    /// reports it (unknown counts as writable), or Accept edits chosen for later turns, where a
    /// session grant still holds. Grants are this session's and this turn's write grants.
    fn permission_check(&self, input: &serde_json::Value) -> codex_policy::Check {
        let live = self.adapter.borrow().workspace_writable().unwrap_or(true);
        let mut granted = self.codex_grant_paths.borrow().clone();
        granted.extend(self.codex_turn_grant_paths.borrow().iter().cloned());
        codex_policy::Check {
            input: input.clone(),
            workspace: PathBuf::from(self.open.borrow().cwd.clone()),
            homes: codex_policy::child_homes(
                &self.launch_env.borrow(),
                crate::codex_home::process_env(),
            ),
            project_writable: live || self.wanted_mode.get() == Mode::AcceptEdits,
            granted,
        }
    }

    /// Takes a Codex permission card out of the stream while its targets are checked on disk
    /// (off the main thread, with a deadline), then shows it narrowed
    /// ([`Self::show_codex_permissions`]). Returns the envelope to deliver now: anything else
    /// unchanged, or a card with no request id narrowed to Deny and Stop turn (it cannot be
    /// answered, but it must not offer what it could not grant). `None`: held, or a duplicate of
    /// a card already held or shown.
    fn hold_codex_permissions(self: &Rc<Self>, generation: u64, env: Envelope) -> Option<Envelope> {
        let Event::ApprovalRequested { tool, input, .. } = &env.event else {
            return Some(env);
        };
        if tool != agent_core::codex::PERMISSIONS_TOOL {
            return Some(env);
        }
        // Its targets are paths on another machine, which this one cannot check: it can only
        // be denied (the remote gate then keeps Deny alone).
        if self.remote.is_some() {
            // Recorded, so an answer other than Deny or Stop (sent by anything but the card) is
            // still answered Deny.
            if let Some(request) = &env.request {
                self.remote_deny_only.borrow_mut().insert(request.clone());
            }
            return Some(Self::deny_only(env, Some(REMOTE_PERMISSIONS.to_owned())));
        }
        let Some(request) = env.request.clone() else {
            return Some(Self::deny_only(env, None));
        };
        // A child's inherited authority first: a denial is answered at once, and a forced card
        // grants nothing for the session.
        match self.gate_verdict(tool, input, None) {
            Some(GateVerdict::Deny { reason }) => {
                self.deny_by_gate(
                    Self::deny_only(env, Some(reason.clone())),
                    &request,
                    &reason,
                );
                return None;
            }
            Some(GateVerdict::AskOnly { .. }) => {
                self.ask_only.borrow_mut().insert(request.clone());
            }
            // Only a Claude worker's sandboxed command is allowed outright; a permission
            // request is never one, so it is shown as any other.
            Some(GateVerdict::Defer | GateVerdict::Allow { .. }) | None => {}
        }
        let shown = self
            .codex_permissions
            .borrow()
            .values()
            .any(|c| c.wire == request);
        if shown || !self.held_permissions.borrow_mut().insert(request.clone()) {
            return None;
        }
        let check = self.permission_check(input);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let verdict = check_permissions(check).await;
            let Some(inner) = weak.upgrade() else { return };
            // Answered by the agent, expired or replaced while it was checked: nothing to show.
            if inner.generation.get() != generation
                || !inner.held_permissions.borrow_mut().remove(&request)
            {
                return;
            }
            let shown = inner.show_codex_permissions(&env, &request, verdict, None);
            inner.emit(shown);
            inner.auto_codex_permissions(&request);
        });
        None
    }

    /// Bypass grants only what the checked card can show, for this turn, through the same
    /// answer-time filesystem recheck as an explicit Allow. Deny-only cards still ask.
    fn auto_codex_permissions(self: &Rc<Self>, shown: &str) {
        if !self.codex_permission_bypass() {
            return;
        }
        let card = self.codex_permissions.borrow().get(shown).cloned();
        if let Some(card) = card.filter(|c| c.allow) {
            if card.round >= 3 {
                self.notice(
                    "This permission request changed repeatedly; review its latest card \
                           and answer it explicitly.",
                );
                return;
            }
            self.respond_codex_permissions(shown, Decision::Allow, &card, true);
        }
    }

    fn codex_permission_bypass(&self) -> bool {
        self.child.is_none()
            && self.wanted_mode.get() == Mode::Bypass
            && self.state.borrow().mode == Mode::Bypass
    }

    /// `env` with only Deny and Stop turn offered, marked unrenderable, with `warning`.
    fn deny_only(mut env: Envelope, warning: Option<String>) -> Envelope {
        if let Event::ApprovalRequested { input, options, .. } = &mut env.event {
            options.retain(|d| matches!(d, Decision::Deny | Decision::Cancel));
            if let Some(fields) = input.as_object_mut() {
                fields.insert("renderable".to_owned(), false.into());
                fields.insert("session_allowed".to_owned(), false.into());
                if let Some(text) = warning {
                    fields.insert("warning".to_owned(), text.into());
                }
            }
        }
        env
    }

    /// The card to show for `original` (the adapter's envelope) under the id `shown`, narrowed
    /// by `verdict` (`None`: not checked in time, so Deny and Stop turn only), with `note` before
    /// its warning; records what its answer may be. A card that masking would change (it shows
    /// a secret) can only be denied: what is granted must be what is shown. Where an entry
    /// really leads elsewhere, its target gains `"resolved"`.
    fn show_codex_permissions(
        &self,
        original: &Envelope,
        shown: &str,
        verdict: Option<codex_policy::Verdict>,
        note: Option<&str>,
    ) -> Envelope {
        let wire = original.request.clone().unwrap_or_default();
        let mut env = original.clone();
        env.request = Some(shown.to_owned());
        let masked = crate::approval_server::masked_for_view(original.clone());
        let shown_exactly = matches!((&masked.event, &original.event), (
            Event::ApprovalRequested { title: mt, input: mi, .. },
            Event::ApprovalRequested { title, input, .. },
        ) if mt == title && mi == input);
        let renderable = matches!(&original.event, Event::ApprovalRequested { input, options, .. }
            if input.get("renderable") == Some(&serde_json::Value::Bool(true))
                && options.contains(&Decision::Allow));
        let summary = match &original.event {
            Event::ApprovalRequested { input, .. } => input
                .get("summary")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("what it asked for")
                .to_owned(),
            _ => String::new(),
        };
        let with_note = |warning: Option<String>| match (note, warning) {
            (Some(note), Some(w)) => Some(format!("{note} {w}")),
            (Some(note), None) => Some(note.to_owned()),
            (None, w) => w,
        };
        let refused = if !renderable {
            Some(None)
        } else if !shown_exactly {
            Some(Some(
                "Part of this request looks like a secret, so agent-terminal cannot show it \
                 exactly; it can only be denied."
                    .to_owned(),
            ))
        } else if verdict.is_none() {
            Some(Some(CHECK_FAILED.to_owned()))
        } else {
            None
        };
        let (env, card) = match (refused, verdict) {
            (refused @ Some(_), _) | (refused @ None, None) => {
                let warning = with_note(refused.flatten());
                let card = PermissionCard {
                    wire,
                    original: original.clone(),
                    allow: false,
                    session_allowed: false,
                    warning: warning.clone(),
                    summary,
                    verdict: codex_policy::Verdict::default(),
                    checking: false,
                    round: 0,
                };
                (Self::deny_only(env, warning), card)
            }
            (None, Some(mut verdict)) => {
                // A card a child's gate forced grants nothing for the session.
                if self.ask_only.borrow().contains(&wire) {
                    verdict.session_allowed = false;
                }
                let warning = with_note(verdict.warning.clone());
                if let Event::ApprovalRequested { input, options, .. } = &mut env.event {
                    options.retain(|d| match d {
                        Decision::AllowForSession => verdict.session_allowed,
                        Decision::AllowAlways => false,
                        _ => true,
                    });
                    if let Some(fields) = input.as_object_mut() {
                        fields.insert("session_allowed".to_owned(), verdict.session_allowed.into());
                        if let Some(text) = &warning {
                            fields.insert("warning".to_owned(), text.clone().into());
                        }
                        if let Some(entries) = fields
                            .get_mut("entries")
                            .and_then(serde_json::Value::as_array_mut)
                        {
                            for (entry, resolved) in entries.iter_mut().zip(&verdict.resolved) {
                                if let (Some(target), Some(resolved)) = (
                                    entry
                                        .get_mut("target")
                                        .and_then(serde_json::Value::as_object_mut),
                                    resolved,
                                ) {
                                    target.insert("resolved".to_owned(), resolved.clone().into());
                                }
                            }
                        }
                    }
                }
                let card = PermissionCard {
                    wire,
                    original: original.clone(),
                    allow: true,
                    session_allowed: verdict.session_allowed,
                    warning,
                    summary,
                    verdict,
                    checking: false,
                    round: 0,
                };
                (env, card)
            }
        };
        self.codex_permissions
            .borrow_mut()
            .insert(shown.to_owned(), card);
        env
    }

    /// Answers a Codex permission card shown as `shown`. Refused, with a notice and nothing
    /// sent: Always allow (never offered), Allow for a card that can only be denied, Allow for
    /// session where it was withheld. An Allow is checked on disk again first; if anything a
    /// grant depends on moved, nothing is sent and the card is shown again with the new verdict.
    fn respond_codex_permissions(
        self: &Rc<Self>,
        shown: &str,
        decision: Decision,
        card: &PermissionCard,
        automatic: bool,
    ) {
        let refusal = match decision {
            Decision::AllowAlways => Some(
                "Codex permission requests cannot be always allowed; choose Allow or Deny."
                    .to_owned(),
            ),
            Decision::Allow | Decision::AllowForSession if !card.allow => Some(
                "This permission request can only be denied: agent-terminal could not show it \
                 exactly or check it."
                    .to_owned(),
            ),
            Decision::AllowForSession if !card.session_allowed => Some(format!(
                "Allow for session is not available for this request. {}",
                card.warning
                    .as_deref()
                    .unwrap_or("Choose Allow to grant it for this turn, or Deny.")
            )),
            _ => None,
        };
        if let Some(text) = refusal {
            self.notice(text);
            return;
        }
        if !matches!(decision, Decision::Allow | Decision::AllowForSession) {
            self.send_codex_permissions(shown, decision, card);
            return;
        }
        if card.checking {
            return; // the same answer is already being checked
        }
        if let Some(open) = self.codex_permissions.borrow_mut().get_mut(shown) {
            open.checking = true;
        }
        let input = match &card.original.event {
            Event::ApprovalRequested { input, .. } => input.clone(),
            _ => serde_json::Value::Null,
        };
        let check = self.permission_check(&input);
        let generation = self.generation.get();
        let shown = shown.to_owned();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let verdict = check_permissions(check).await;
            let Some(inner) = weak.upgrade() else { return };
            let card = inner.codex_permissions.borrow().get(&shown).cloned();
            let Some(card) = card.filter(|_| inner.generation.get() == generation) else {
                return; // expired or answered meanwhile
            };
            if automatic && !inner.codex_permission_bypass() {
                if let Some(open) = inner.codex_permissions.borrow_mut().get_mut(&shown) {
                    open.checking = false;
                }
                return;
            }
            if verdict.as_ref() == Some(&card.verdict) {
                inner.send_codex_permissions(&shown, decision, &card);
                return;
            }
            // Something moved: nothing is sent; the card is shown again, as it is now.
            let round = card.round + 1;
            let again = format!("{}~{round}", card.wire);
            inner.codex_permissions.borrow_mut().remove(&shown);
            inner.emit(Envelope::new(Event::ApprovalExpired).request(shown.as_str()));
            inner
                .codex_shown
                .borrow_mut()
                .insert(card.wire.clone(), again.clone());
            let env = inner.show_codex_permissions(
                &card.original,
                &again,
                verdict.clone(),
                verdict.is_some().then_some(CHECK_CHANGED),
            );
            if let Some(next) = inner.codex_permissions.borrow_mut().get_mut(&again) {
                next.round = round;
            }
            inner.emit(env);
            if automatic {
                inner.auto_codex_permissions(&again);
            }
        });
    }

    /// Sends a checked answer: the grant names literal paths by where they really lead (the
    /// card showed both). A session grant is said in a notice and remembered until the Codex
    /// process ends, with where it lets Codex write.
    fn send_codex_permissions(
        self: &Rc<Self>,
        shown: &str,
        decision: Decision,
        card: &PermissionCard,
    ) {
        // The on-disk check awaited above; authority can change while it runs.
        let decision = self.child_answer(shown, decision);
        let allow = matches!(decision, Decision::Allow | Decision::AllowForSession);
        let renames = (allow && !card.verdict.renames.is_empty()).then(|| {
            serde_json::Value::Object(
                card.verdict
                    .renames
                    .iter()
                    .map(|(from, to)| (from.clone(), serde_json::Value::String(to.clone())))
                    .collect(),
            )
        });
        let sent = self.command(Command::Approve {
            request: card.wire.clone(),
            decision,
            updated_input: renames,
            message: None,
        });
        if !sent {
            if let Some(open) = self.codex_permissions.borrow_mut().get_mut(shown) {
                open.checking = false;
            }
            return;
        }
        self.codex_permissions.borrow_mut().remove(shown);
        self.codex_shown.borrow_mut().remove(&card.wire);
        if decision == Decision::Allow {
            // A later session grant beneath this turn's grant could be renamed through it.
            self.codex_turn_grant_paths
                .borrow_mut()
                .extend(card.verdict.writes.iter().cloned());
        }
        if decision == Decision::AllowForSession {
            self.codex_grants.borrow_mut().push(card.summary.clone());
            self.codex_grant_paths
                .borrow_mut()
                .extend(card.verdict.writes.iter().cloned());
            self.notice(format!(
                "Codex has extra access for this session: {}. It lasts until this thread's \
                     Codex session restarts.",
                card.summary
            ));
        }
        self.emit(Envelope::new(Event::ApprovalResolved { decision }).request(shown));
        if decision == Decision::Cancel {
            self.stopped_from_card();
        }
    }

    /// The id the view knows a Codex permission card by, for an envelope that names the
    /// adapter's request (the card may have been shown again under a new id).
    fn route_codex_permission(&self, mut env: Envelope) -> Envelope {
        if matches!(
            env.event,
            Event::ApprovalExpired | Event::ApprovalResolved { .. }
        ) {
            if let Some(shown) = env
                .request
                .as_ref()
                .and_then(|wire| self.codex_shown.borrow().get(wire).cloned())
            {
                env.request = Some(shown);
            }
        }
        env
    }

    /// A mode change does not take back what Codex was allowed for its session: say so.
    fn note_grants_outlive_mode(&self) {
        if self.adapter.borrow().driver() != Driver::Codex {
            return;
        }
        let grants = self.codex_grants.borrow().clone();
        if grants.is_empty() {
            return;
        }
        self.notice(format!(
            "The extra access Codex was allowed for this session still applies in the new \
                 mode until this thread's Codex session restarts: {}.",
            grants.join("; ")
        ));
    }

    /// Declines, before it is shown, a Codex form whose link or field names masking would change
    /// (they carry what looks like a secret: the card could not show what is answered). Returns
    /// the envelope to deliver, or `None` when it was declined (the notice is out).
    fn gate_form(self: &Rc<Self>, env: Envelope) -> Option<Envelope> {
        let Event::FormRequested { server, form, .. } = &env.event else {
            return Some(env);
        };
        let Some(request) = env.request.clone() else {
            return Some(env);
        };
        let masked = crate::approval_server::masked_for_view(env.clone());
        let Event::FormRequested {
            form: masked_form, ..
        } = &masked.event
        else {
            return Some(env);
        };
        let text = match (form, masked_form) {
            (agent_core::form::Form::Link { url }, agent_core::form::Form::Link { url: shown })
                if url != shown =>
            {
                agent_core::codex::refused_link_notice(
                    server,
                    "asked you to open a link that carries what looks like a secret",
                    shown,
                )
            }
            (
                agent_core::form::Form::Fields { fields },
                agent_core::form::Form::Fields { fields: shown },
            ) if form_keys(fields) != form_keys(shown) => format!(
                "The {server} tool server sent a form whose field names or choices look like \
                 secrets; it was declined."
            ),
            _ => return Some(env),
        };
        let server = server.clone();
        info!(server = %server, "declining a form masking would change");
        self.command(Command::SubmitForm {
            request,
            action: agent_core::form::FormAction::Decline,
            content: None,
        });
        self.notice(text);
        None
    }
}

// ---- delegation: hooks and a supervised child's inherited authority ----

/// Said when a supervised child's answer would keep a rule its gate does not allow.
const CHILD_RULE_REFUSED: &str = "a delegated agent keeps rules only for files in its own worktree";

/// A mode as the picker names it, for notices.
impl Inner {
    /// Revalidates a pending grant without retaining any borrow across the live gate callback.
    fn child_answer(&self, request: &str, decision: Decision) -> Decision {
        if self.child.is_none()
            || !matches!(
                decision,
                Decision::Allow | Decision::AllowForSession | Decision::AllowAlways
            )
        {
            return decision;
        }
        let input = self.approval_inputs.borrow().get(request).cloned();
        let Some((tool, input)) = input else {
            return Decision::Deny;
        };
        let cwd = input.get("cwd").and_then(serde_json::Value::as_str);
        match self.gate_verdict(&tool, &input, cwd) {
            Some(GateVerdict::Deny { .. }) => Decision::Deny,
            Some(GateVerdict::AskOnly { .. }) => {
                self.ask_only.borrow_mut().insert(request.to_owned());
                Decision::Allow
            }
            // A sandboxed command keeps no rule: allowed once.
            Some(GateVerdict::Allow { .. }) => Decision::Allow,
            Some(GateVerdict::Defer) | None => decision,
        }
    }

    /// Shows an adapter envelope to the delegation hooks, before masking and persistence.
    fn observe(&self, env: &Envelope) {
        if let Some(hooks) = &self.hooks {
            hooks.observed(ProcessGeneration(self.process_generation.get()), env);
        }
    }

    /// A supervised child's gate verdict on a tool call; `None` for a root.
    fn gate_verdict(
        &self,
        tool: &str,
        input: &serde_json::Value,
        cwd: Option<&str>,
    ) -> Option<GateVerdict> {
        self.child
            .as_ref()
            .map(|child| child.gate.judge(tool, input, cwd))
    }

    /// Whether a session or Always rule may match `action` here: always in a root; in a
    /// child, only where its gate says.
    fn rule_may_apply(&self, action: &crate::always_allow::Action, cwd: Option<&str>) -> bool {
        self.child
            .as_ref()
            .is_none_or(|child| child.gate.rule_may_apply(action, cwd))
    }

    /// Whether a child may keep a rule for the request `request` (its gate allowed rules on the
    /// call, the card was not forced, and no custom rule replaces the call's own).
    fn child_may_keep(
        &self,
        request: &str,
        pending: Option<&PendingRule>,
        custom: &Option<crate::always_allow::Rule>,
    ) -> bool {
        custom.is_none()
            && !self.ask_only.borrow().contains(request)
            && pending.is_some_and(|(action, cwd, _)| self.rule_may_apply(action, cwd.as_deref()))
    }

    /// The child's inherited authority on a Claude or Codex approval, before every auto-allow
    /// path (Bypass, Accept edits, session and Always rules): a denial is answered at once and
    /// its card shown resolved (`None` returned); a forced card (`AskOnly`) goes on with no
    /// grant to offer. A root's approvals pass unchanged.
    fn gate_child_approval(self: &Rc<Self>, env: Envelope) -> Option<Envelope> {
        if self.child.is_none() || self.adapter.borrow().driver() == Driver::Agy {
            return Some(env); // agy's socket judges its own calls
        }
        let Event::ApprovalRequested { tool, input, .. } = &env.event else {
            return Some(env);
        };
        if tool == agent_core::codex::PERMISSIONS_TOOL {
            return Some(env); // judged by `hold_codex_permissions`
        }
        let Some(request) = env.request.clone() else {
            return Some(env);
        };
        let cwd = input
            .get("cwd")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        match self.gate_verdict(tool, input, cwd.as_deref()) {
            Some(GateVerdict::Deny { reason }) => {
                self.deny_by_gate(env, &request, &reason);
                None
            }
            Some(GateVerdict::AskOnly { .. }) => {
                self.ask_only.borrow_mut().insert(request);
                Some(env)
            }
            // A sandboxed worker's command that stays in its sandbox: allowed at once, with no
            // card, offering and keeping no rule. Should the agent not take the answer (the
            // request already gone), the card is shown as any other.
            Some(GateVerdict::Allow { .. }) => {
                let sent = self.command(Command::Approve {
                    request,
                    decision: Decision::Allow,
                    updated_input: None,
                    message: None,
                });
                (!sent).then_some(env)
            }
            Some(GateVerdict::Defer) | None => Some(env),
        }
    }

    /// Shows `card` and answers its request Deny at once, saying why.
    fn deny_by_gate(self: &Rc<Self>, card: Envelope, request: &str, reason: &str) {
        info!("a delegated agent's call was denied by its inherited authority");
        let mut card = card;
        if let Event::ApprovalRequested { options, .. } = &mut card.event {
            options.retain(|d| matches!(d, Decision::Deny | Decision::Cancel));
        }
        self.emit(card);
        let denied = self.deny_request(request, format!("Denied by agent-terminal: {reason}"));
        if denied {
            self.emit(
                Envelope::new(Event::ApprovalResolved {
                    decision: Decision::Deny,
                })
                .request(request),
            );
        }
        self.notice(format!("Denied without asking: {reason}."));
    }
}

/// The names and choice values a form's answer is keyed on.
fn form_keys(fields: &[agent_core::form::FormField]) -> Vec<String> {
    fields
        .iter()
        .flat_map(|f| {
            let values = match &f.input {
                agent_core::form::FieldInput::Choice { options, .. } => {
                    options.iter().map(|o| o.value.clone()).collect()
                }
                _ => Vec::new(),
            };
            std::iter::once(f.name.clone()).chain(values)
        })
        .collect()
}

/// The handoff a thread still owes its current agent, from its stored history: the latest
/// `HandoffSeeded` not yet delivered. `None` when there is none.
///
/// Delivery is the stored acknowledgement ([`handoff_spent`]: a `HandoffSeeded` carrying
/// nothing), written once the turn that carried the handoff completed; it also withdraws one a
/// switch rolled back. A completed turn alone proves nothing: Claude's prompt-less init turn
/// completes before any prompt carried it. Nor does a native session id (agy reports one at
/// spawn), nor the prompt having been written (the agent may have died reading it). Only a seed
/// written before acknowledgements existed (`acknowledged: false`) is still spent by any
/// completed turn after it, as it always was.
pub(crate) fn undelivered_handoff<'a>(
    events: impl IntoIterator<Item = &'a Envelope>,
) -> Option<Handoff> {
    let mut pending = None;
    let mut legacy = false;
    for env in events {
        match &env.event {
            Event::HandoffSeeded { carried: 0, .. } => pending = None,
            Event::HandoffSeeded {
                summary,
                fence,
                carried,
                total,
                acknowledged,
            } => {
                pending = Some(Handoff {
                    summary: summary.clone(),
                    fence: fence.clone(),
                    carried: *carried,
                    total: *total,
                });
                legacy = !acknowledged;
            }
            Event::TurnCompleted {
                state: TurnState::Completed,
                ..
            } if legacy => pending = None,
            _ => {}
        }
    }
    pending
}

/// Where the prompt carrying the handoff is, while it is in flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HandoffTurn {
    /// Sent (or a turn ended that was not its own): no turn has started since.
    Waiting,
    /// The first turn to start after it was sent, and whether that turn produced a top-level
    /// item (an answer, a tool call; never a background sub-agent's).
    Open { answered: bool },
}

/// What a turn ending means for the handoff a prompt carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HandoffTurnEnd {
    /// No handoff was in flight.
    NotCarried,
    /// Not the turn that carried it: it stays in flight for the next turn to start.
    StillInFlight,
    /// The next prompt carries it again.
    Undelivered,
    /// The agent had it. Acknowledged ([`handoff_spent`]).
    Delivered,
}

/// [`HandoffTurnEnd`] for a turn ending in `state`, with a handoff `in_flight` whose prompt is
/// `turn`; `from_task` when the agent ran the turn itself (Claude's task-notification turn).
///
/// The correlation: the first turn to start after the prompt went out is the one that reads it,
/// and spends it only when it completes with a top-level item. A turn already open when it went
/// out never spends it: Claude may fold the line into that turn or deliver it to the next one
/// (best effort near a turn's end), and its stream gives no evidence of which (no echo of the
/// user line), so that turn's end leaves it in flight. Dispatch is not held until a startup turn ends: a
/// startup turn may wait for the prompt to end (it would never send), and a real Claude may run
/// none (the W0 recording opens its first turn only after the prompt). Every case the stream
/// cannot tie to our prompt
/// keeps the handoff, deliberately preferring to send it again (a duplicate costs tokens) over
/// spending it wrongly (the agent would lose the context):
/// - no turn started since it was sent (a turn already open then, or a stray `result`): a
///   completed one leaves it in flight, a failed one sends it again;
/// - a completed turn with no top-level item (Claude's prompt-less startup turn): not ours,
///   still in flight for the next turn to start;
/// - a turn the agent ran itself (a task notification), which may have taken our prompt in or
///   not: sent again with the next prompt;
/// - failed or interrupted: sent again with the next prompt.
fn handoff_turn_end(
    in_flight: bool,
    turn: HandoffTurn,
    state: TurnState,
    from_task: bool,
) -> HandoffTurnEnd {
    if !in_flight {
        return HandoffTurnEnd::NotCarried;
    }
    match (turn, state, from_task) {
        (HandoffTurn::Waiting, TurnState::Completed, _) => HandoffTurnEnd::StillInFlight,
        (HandoffTurn::Waiting, _, _) => HandoffTurnEnd::Undelivered,
        (HandoffTurn::Open { .. }, _, true) => HandoffTurnEnd::Undelivered,
        (HandoffTurn::Open { answered: true }, TurnState::Completed, false) => {
            HandoffTurnEnd::Delivered
        }
        (HandoffTurn::Open { answered: false }, TurnState::Completed, false) => {
            HandoffTurnEnd::StillInFlight
        }
        (HandoffTurn::Open { .. }, _, false) => HandoffTurnEnd::Undelivered,
    }
}

/// The stored `HandoffSeeded` for `handoff`: spent only by its acknowledgement
/// ([`handoff_spent`]).
impl Inner {
    /// The item of the `show_image` call `exact` names, else of the newest open one.
    fn show_image_item(&self, exact: Option<String>) -> Option<String> {
        let open: Vec<String> = self.show_image_calls.borrow().iter().cloned().collect();
        agent_core::delegation::correlation::show_image_item(exact, &open)
    }

    /// Keeps [`Inner::show_image_calls`]: a `show_image` call's item while it is open (at most
    /// [`SHOW_IMAGE_CALLS_KEPT`], newest kept), none past its turn.
    fn track_show_image_calls(&self, env: &Envelope) {
        match (&env.event, env.item.as_ref()) {
            (
                Event::ItemStarted {
                    kind, title, input, ..
                },
                Some(id),
            ) if agent_core::delegation::correlation::is_show_image_item(
                *kind,
                title,
                input.as_ref(),
            ) =>
            {
                let mut open = self.show_image_calls.borrow_mut();
                if !open.contains(id) {
                    if open.len() >= SHOW_IMAGE_CALLS_KEPT {
                        open.pop_front();
                    }
                    open.push_back(id.clone());
                }
            }
            (Event::ItemCompleted { .. }, Some(id)) => {
                self.show_image_calls.borrow_mut().retain(|o| o != id);
            }
            (Event::TurnCompleted { .. } | Event::SessionExited { .. }, _) => {
                self.show_image_calls.borrow_mut().clear();
            }
            _ => {}
        }
    }

    /// Keeps each top-level reply's text while it streams ([`Inner::reply_texts`]); when it
    /// completes (or its turn ends), the local images its markdown names are shown on it.
    fn track_reply_images(&self, env: &Envelope) {
        match (&env.event, env.item.as_ref()) {
            (
                Event::ItemStarted {
                    kind: ItemKind::AssistantMessage,
                    parent: None,
                    ..
                },
                Some(id),
            ) => {
                self.reply_texts.borrow_mut().entry(id.clone()).or_default();
            }
            (
                Event::ContentDelta {
                    stream: StreamKind::Assistant,
                    text,
                },
                Some(id),
            ) => {
                if let Some(t) = self.reply_texts.borrow_mut().get_mut(id) {
                    keep_reply_head(t, text);
                }
            }
            (
                Event::ContentSnapshot {
                    stream: StreamKind::Assistant,
                    text,
                },
                Some(id),
            ) => {
                if let Some(t) = self.reply_texts.borrow_mut().get_mut(id) {
                    t.clear();
                    keep_reply_head(t, text);
                }
            }
            (Event::ItemCompleted { .. }, Some(id)) => {
                let text = self.reply_texts.borrow_mut().remove(id);
                if let Some(text) = text {
                    self.show_reply_images(id.clone(), &text);
                }
            }
            (Event::TurnCompleted { .. } | Event::SessionExited { .. }, _) => {
                let open: Vec<_> = self.reply_texts.borrow_mut().drain().collect();
                for (id, text) in open {
                    self.show_reply_images(id, &text);
                }
            }
            _ => {}
        }
    }

    /// Shows the local images a reply's markdown names (`![alt](path)`) on it, as images the
    /// agent showed: each read off the main thread only when the Local agent's own read policy
    /// would let it run without asking ([`agent_kit::local_tools::read_unasked`]: inside the
    /// thread's folder, not a sensitive file, links judged where they lead), then stored. One
    /// that would ask, is missing or is not an image stays the reply's text, unshown: a reply
    /// never raises a question, and nothing is fetched from the network.
    fn show_reply_images(&self, item: String, text: &str) {
        let paths = agent_core::attachment::markdown_image_paths(text);
        if paths.is_empty() {
            return;
        }
        let cwd = self.open.borrow().cwd.clone();
        if cwd.is_empty() {
            return;
        }
        let weak = self.weak_self.borrow().clone();
        let (origin, count) = (self.child_scope(), self.turn_images.borrow().clone());
        glib::spawn_future_local(async move {
            let stored = gtk4::gio::spawn_blocking(move || capture_reply_images(&cwd, &paths))
                .await
                .unwrap_or_default();
            let Some(inner) = weak.and_then(|w| w.upgrade()) else {
                return;
            };
            if stored.is_empty() {
                return;
            }
            let used = count.get();
            let room = agent_core::attachment::MAX_PER_TURN.saturating_sub(used);
            let shown: Vec<_> = stored.into_iter().take(room).collect();
            if !shown.is_empty() {
                count.set(used + shown.len());
                inner.emit_in(
                    origin,
                    Envelope::new(Event::Attachments { refs: shown }).item(item),
                );
            }
        });
    }

    /// An image a tool handed the agent ([`Event::ToolImage`]): stored off the main thread (a
    /// bounded decode, re-encoded, never its raw bytes), then shown on its item as
    /// [`Event::Attachments`], the form that is persisted. Past
    /// [`agent_core::attachment::MAX_PER_TURN`] in a turn, the rest are counted in one notice.
    fn store_tool_image(
        &self,
        item: Option<String>,
        image: agent_core::attachment::ToolImageSource,
    ) {
        let Some(item) = item else {
            return;
        };
        let n = {
            let count = self.turn_images.borrow();
            count.set(count.get() + 1);
            count.get()
        };
        if n > agent_core::attachment::MAX_PER_TURN {
            if n == agent_core::attachment::MAX_PER_TURN + 1 {
                self.emit(Envelope::new(Event::Notice {
                    text: format!(
                        "This turn showed more than {} images; the rest are not shown.",
                        agent_core::attachment::MAX_PER_TURN
                    ),
                }));
            }
            return;
        }
        let weak = self.weak_self.borrow().clone();
        let origin = self.child_scope();
        let cwd = self.open.borrow().cwd.clone();
        glib::spawn_future_local(async move {
            let stored = gtk4::gio::spawn_blocking(move || {
                crate::attachments::ingest_tool_image(
                    image,
                    agent_core::attachment::Origin::ToolResult,
                    &cwd,
                )
            })
            .await
            .unwrap_or_else(|_| Err("the image could not be read".to_owned()));
            let Some(inner) = weak.and_then(|w| w.upgrade()) else {
                return;
            };
            match stored {
                Ok(r) => inner.emit_in(
                    origin,
                    Envelope::new(Event::Attachments { refs: vec![r] }).item(item),
                ),
                Err(why) => {
                    warn!(error = %why, "a tool's image could not be stored");
                    inner.emit(Envelope::new(Event::Notice {
                        text: format!("An image a tool returned couldn't be shown: {why}"),
                    }));
                }
            }
        });
    }
}

/// Reads and stores the images `paths` name for a reply in `cwd` (blocking: on a worker). Only
/// what the read policy lets run unasked is read; anything else is skipped, logged by count.
fn capture_reply_images(cwd: &str, paths: &[String]) -> Vec<agent_core::attachment::AttachmentRef> {
    use agent_kit::local_tools::{read_unasked, Workspace};
    let Ok(ws) = Workspace::open(Path::new(cwd)) else {
        return Vec::new();
    };
    let Some(store) = crate::attachments::blob_store() else {
        return Vec::new();
    };
    let mut refs = Vec::new();
    let mut skipped = 0;
    for path in paths {
        let read = read_unasked(&ws, path, agent_kit::attachments::MAX_INPUT_BYTES);
        let stored = read.ok().and_then(|(target, bytes)| {
            let name = target.file_name().map(|n| n.to_string_lossy().into_owned());
            store
                .ingest_bytes(
                    &bytes,
                    name.as_deref(),
                    agent_core::attachment::Origin::AgentShown,
                )
                .ok()
        });
        match stored {
            Some(n) => refs.push(n.meta),
            None => skipped += 1,
        }
    }
    if skipped > 0 {
        tracing::debug!(skipped, "a reply named images that were not shown");
    }
    refs
}

/// A user message's `ItemStarted`, queued or not, with the refs of the images sent with it: the
/// one shape the live path, the queue and the store all use, so the view has the images the
/// first time it sees the item.
fn user_message_started(item: &str, queued: bool, images: &[PromptImage]) -> Envelope {
    let refs: Vec<_> = images.iter().map(|i| i.meta.clone()).collect();
    Envelope::new(Event::ItemStarted {
        kind: ItemKind::UserMessage,
        title: if queued {
            "queued".to_owned()
        } else {
            String::new()
        },
        input: agent_core::attachment::user_message_input(queued, &refs),
        parent: None,
    })
    .item(item)
}

fn handoff_seeded(handoff: &Handoff) -> Envelope {
    Envelope::new(Event::HandoffSeeded {
        summary: handoff.summary.clone(),
        fence: handoff.fence.clone(),
        carried: handoff.carried,
        total: handoff.total,
        acknowledged: true,
    })
}

/// A `HandoffSeeded` carrying nothing: the earlier one was delivered (the turn that carried it
/// completed), or withdrawn (the switch it was for rolled back). Either way, nothing is owed.
fn handoff_spent() -> Envelope {
    Envelope::new(Event::HandoffSeeded {
        summary: String::new(),
        fence: String::new(),
        carried: 0,
        total: 0,
        acknowledged: true,
    })
}

/// The mode the user last chose in a thread, from its stored history (the latest `ModeChosen`).
pub(crate) fn chosen_mode<'a>(events: impl IntoIterator<Item = &'a Envelope>) -> Option<Mode> {
    events
        .into_iter()
        .filter_map(|env| match env.event {
            Event::ModeChosen { mode } => Some(mode),
            _ => None,
        })
        .last()
}

/// Whether a Codex patch approval only touches files Accept edits may write unasked: it names at
/// least one change, and every target ([`crate::always_allow::codex_change_targets`]: each path
/// and rename target) is inside `workspace`, with no `..` or symlink on the way, and not
/// sensitive (agy's containment check). A missing or non-text target fails closed.
fn codex_edits_contained(input: &serde_json::Value, workspace: &Path, home: Option<&Path>) -> bool {
    crate::always_allow::codex_change_targets(input).is_some_and(|targets| {
        targets
            .iter()
            .all(|p| crate::approval_server::path_auto_matchable(Path::new(p), workspace, home))
    })
}

/// What the switch notice adds when session approvals end.
fn session_rules_ended(n: usize) -> String {
    format!("Session approvals ({n}) ended.")
}

/// [`session_rules_ended`], said before the switch.
fn session_rules_end(n: usize) -> String {
    match n {
        1 => "Your session approval ends.".to_owned(),
        n => format!("Your {n} session approvals end."),
    }
}

/// What a NEW thread carrying `handoff` (a fork, compact-by-handoff, a continuation) is stored
/// with: the `HandoffSeeded` its session re-arms from history ([`undelivered_handoff`]), then the
/// notice saying what it carried, from `source`. Nothing when it carries nothing. Written with the
/// thread itself, so a page closed before its session starts keeps the handoff.
pub(crate) fn seeded_handoff_events(handoff: &Handoff, source: &str) -> Vec<Envelope> {
    if handoff.carried == 0 {
        return Vec::new();
    }
    vec![
        handoff_seeded(handoff),
        Envelope::new(Event::Notice {
            text: handoff_notice(&format!("from {source}"), handoff),
        }),
    ]
}

/// What a thread switched in place to `driver` before any session ran it is stored with: the
/// `HandoffSeeded` the new agent's session re-arms from history, then the same notice a live
/// switch shows. Carrying nothing, only "Switched to <agent>".
pub(crate) fn switched_handoff_events(handoff: &Handoff, driver: Driver) -> Vec<Envelope> {
    let label = driver.info().long_label;
    if handoff.carried == 0 {
        return vec![Envelope::new(Event::Notice {
            text: format!("Switched to {label}"),
        })];
    }
    vec![
        handoff_seeded(handoff),
        Envelope::new(Event::Notice {
            text: handoff_notice(&format!("in {label}"), handoff),
        }),
    ]
}

/// What a handoff carried, said plainly: all of the thread, or how much of it (the budget keeps
/// the first request and the most recent work), and what never travels. `place` reads after
/// "Continuing": "in Codex", "from “title”".
fn handoff_notice(place: &str, handoff: &Handoff) -> String {
    const NEVER: &str =
        "Reasoning and tool state are not carried, and long tool output is shortened.";
    if handoff.total == 1 {
        format!("Continuing {place} with the 1 earlier message. {NEVER}")
    } else if handoff.carried >= handoff.total {
        format!(
            "Continuing {place} with all {} earlier messages. {NEVER}",
            handoff.total
        )
    } else {
        format!(
            "Continuing {place} with {} of {} earlier messages (the first request and the most \
             recent work). {NEVER}",
            handoff.carried, handoff.total
        )
    }
}

/// A fresh handoff fence: a random UUID without its dashes (32 hex digits), so carried text cannot
/// guess it and forge a fence or the user marker.
fn new_fence() -> String {
    glib::uuid_string_random().replace('-', "")
}

/// What a handoff carries of one item: a tool's opens with what it did ("command: Run cargo
/// test"), so a command with no output, or an edit whose result says nothing of its target,
/// still shows; its output (capped later, as tool output) follows.
fn carried_text(message: &TranscriptMessage) -> String {
    if message.role != "tool" || message.title.trim().is_empty() {
        return message.text.clone();
    }
    let line = format!("{}: {}", message.kind, message.title);
    if message.text.trim().is_empty() {
        line
    } else {
        format!("{line}\n{}", message.text)
    }
}

/// The budgeted, fenced and redacted handoff of a thread's history. Tool items are carried as
/// tool output (capped, untrusted) under their title; items with nothing to say are skipped,
/// and an item still open (its process died with it) is described as interrupted. The thread's
/// inherited context (what a fork started from) is carried as one item.
pub(crate) fn build_handoff(messages: &[TranscriptMessage], source: &str) -> Handoff {
    let history: Vec<HistoricalMessage> = messages
        .iter()
        .map(|m| (m, carried_text(m)))
        .filter(|(_, text)| !text.trim().is_empty())
        .map(|(m, text)| HistoricalMessage {
            role: match m.role.as_str() {
                "user" => Role::User,
                "tool" => Role::Tool,
                agent_kit::store::INHERITED_ROLE => Role::Inherited,
                _ => Role::Assistant,
            },
            kind: m.kind.clone(),
            text,
            item_id: m.item_id.clone(),
            status: if m.status == "open" {
                "interrupted".to_owned()
            } else {
                m.status.clone()
            },
        })
        .collect();
    // A fresh session has used nothing; the window is unknown, so the budget is the default cap.
    let budget = handoff_budget(
        DEFAULT_HANDOFF_TOKEN_CAP,
        HANDOFF_PROMPT_ALLOWANCE,
        &[],
        0,
        None,
        None,
        None,
    );
    let coverage = handoff_coverage(
        source,
        history.first().map(|m| m.item_id.as_str()),
        history.last().map(|m| m.item_id.as_str()),
    );
    let fence = new_fence();
    let selection = select_history(&history, &coverage, budget, &fence);
    Handoff {
        summary: render_history(&selection.messages, &selection.context, &fence),
        carried: selection.messages.len(),
        total: history.len(),
        fence,
    }
}

impl ChatBackend for ChatSession {
    /// The profile a switch launched the process on and the model server it runs on (its kind
    /// and address, never its key's variable).
    fn launch_source(&self) -> Option<String> {
        let server = self
            .launched_server()
            .map(|s| format!("{:?} {}", s.kind, s.base_url.unwrap_or_default()));
        Some(format!(
            "{}|{}",
            self.launched_profile().unwrap_or_default(),
            server.unwrap_or_default()
        ))
    }

    fn send_prompt(&self, text: &str) {
        self.inner.user_spoke();
        self.inner.send_prompt(text);
    }

    fn queue_prompt(&self, text: &str) {
        self.inner.user_spoke();
        self.inner.queue_prompt(text);
    }

    fn steer_prompt(&self, text: &str) {
        self.inner.user_spoke();
        self.inner.steer_prompt(text);
    }

    fn send_input(&self, input: &PromptInput) {
        self.inner.user_spoke();
        self.inner.send_input(input);
    }

    fn queue_input(&self, input: &PromptInput) {
        self.inner.user_spoke();
        self.inner.queue_input(input);
    }

    fn steer_input(&self, input: &PromptInput) {
        self.inner.user_spoke();
        self.inner.steer_input(input);
    }

    fn pop_queued_input(&self) -> Option<(String, PromptInput)> {
        self.inner.pop_queued_input()
    }

    fn interrupt(&self) {
        // The user stopped this root, delegation or not: nothing continues it on its own (a
        // usage-limit continuation, sub-agent news, scheduled runs) until the user speaks again.
        if self.inner.child.is_none() {
            self.inner.wakes_held.set(true);
        }
        if let Some(schedule_id) = self.inner.active_schedule.borrow_mut().take() {
            let mut stopped = self.inner.stopped_schedules.borrow_mut();
            if !stopped.iter().any(|s| s == &schedule_id) {
                stopped.push(schedule_id);
            }
        }
        // The Stop wins over a switch's continuation still armed (one a rebind holds, say):
        // nothing carries the task on, and what that switch took over is queued again, held as
        // when a switch fails: the end of the stopped turn never sends it unasked.
        let owed = self
            .inner
            .switch_continuation
            .borrow_mut()
            .take()
            .map(|c| c.driver);
        self.inner.switch_interrupted.set(false);
        self.interrupt_for_switch();
        if let Some(to) = owed {
            self.inner.hold_carried_after_stop(to);
        }
    }

    fn respond_approval(&self, request: &str, decision: Decision) {
        self.inner.respond_approval(request, decision);
    }

    fn respond_approval_with_rule(
        &self,
        request: &str,
        decision: Decision,
        custom_rule: Option<crate::always_allow::Rule>,
    ) {
        self.inner
            .respond_approval_with_rule(request, decision, custom_rule);
    }

    fn answer_questions(&self, request: &str, answers: serde_json::Value) {
        // No agent acknowledges an answer: once the adapter has accepted and written it,
        // the card is resolved here, or it would sit at "Sending…" for good.
        if self.inner.command(Command::Answer {
            request: request.to_owned(),
            answers,
        }) {
            self.inner
                .emit(Envelope::new(Event::QuestionResolved { answered: true }).request(request));
        }
    }

    fn respond_form(
        &self,
        request: &str,
        action: agent_core::form::FormAction,
        content: Option<serde_json::Value>,
    ) -> bool {
        // Like a question: nothing acknowledges the answer, so the card is resolved once the
        // adapter has accepted and written it. A refused answer emits nothing and returns
        // false, and the view reopens the card with a line saying so.
        let accepted = self.inner.command(Command::SubmitForm {
            request: request.to_owned(),
            action,
            content,
        });
        if accepted {
            self.inner
                .emit(Envelope::new(Event::FormResolved { action }).request(request));
        }
        accepted
    }

    fn switch(&self, driver: Driver, model: Option<String>, effort: Option<String>) {
        self.inner.switch(driver, model, effort);
    }

    fn switch_caveats(&self, to: Driver) -> Vec<String> {
        self.inner.switch_caveats(to)
    }

    fn reload_session(&self) {
        self.inner.reload_session();
    }

    fn set_mode(&self, mode: Mode) {
        self.inner.set_mode(mode);
    }

    fn control(&self, control: Control) -> String {
        self.inner.control(control)
    }

    fn driver(&self) -> Driver {
        self.inner.adapter.borrow().driver()
    }

    fn status(&self) -> SessionStatus {
        self.inner.status()
    }

    fn pop_queued_prompt(&self) -> Option<(String, String)> {
        self.inner.pop_queued_prompt()
    }
}

/// Makes the exit envelopes end the open turn as failed for `why`: the adapter's own turn end
/// when it reported one, else one added ahead of the exit for a turn only the session had open.
fn fail_open_turn(envelopes: &mut Vec<Envelope>, running: bool, why: &str) {
    let mut ended = false;
    for env in envelopes.iter_mut() {
        if let Event::TurnCompleted { state, error, .. } = &mut env.event {
            *state = TurnState::Failed;
            *error = Some(why.to_owned());
            ended = true;
        }
    }
    if running && !ended {
        envelopes.insert(0, Envelope::turn_completed(TurnState::Failed, Some(why)));
    }
}

/// Rewrites an exit event for a stop the app asked for: the adapter cannot tell that from a
/// crash, but the session can.
fn as_deliberate_stop(env: &mut Envelope) {
    match &mut env.event {
        Event::SessionExited { expected, .. } => *expected = true,
        Event::TurnCompleted { state, error, .. } if *state == TurnState::Failed => {
            *state = TurnState::Interrupted;
            *error = None;
        }
        _ => {}
    }
}

#[cfg(test)]
mod scripted_tests;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testutil::{in_loop, open_session, pump_until};
    use agent_core::agy::AgyAdapter;
    use agent_core::caps::Capabilities;
    use std::path::Path;
    use std::time::Duration;

    mod capacity_tests;
    mod continuation_tests;
    mod delegated_tests;
    mod handoff_tests;
    mod remote_tests;
    mod scheduled_tests;
    mod switch_tests;
    mod teardown_tests;

    fn local_mcp_frame(
        request: &str,
        generation: &str,
        grant: agent_core::local_mcp::Grant,
    ) -> Envelope {
        use agent_core::local_mcp::{ApprovalCard, ApprovalStamp};
        Envelope::new(Event::ApprovalRequested {
            tool: agent_core::local_mcp::APPROVAL_TOOL.into(),
            title: None,
            input: serde_json::to_value(ApprovalCard {
                binding: ApprovalStamp {
                    request_id: request.into(),
                    generation: generation.into(),
                    call_id: format!("call-{request}"),
                    grant,
                },
                server_label: "Example".into(),
                arguments: serde_json::json!({}),
            })
            .unwrap(),
            reason: None,
            options: agent_core::local_mcp::APPROVAL_OPTIONS.to_vec(),
            response: agent_core::event::ResponseCapability::Live,
            remembers: None,
        })
        .request(request)
    }
    fn local_mcp_grant() -> agent_core::local_mcp::Grant {
        agent_core::local_mcp::Grant {
            server_id: "example".into(),
            tool: "read".into(),
            server_revision: "a".repeat(64),
            schema_revision: "b".repeat(64),
        }
    }

    #[test]
    fn local_mcp_refused_cards_dismiss_for_deny_and_cancel_even_without_a_binding() {
        for binding in [false, true] {
            for decision in [Decision::Deny, Decision::Cancel] {
                in_loop(|_| {
                    let store = Rc::new(Store::open_in_memory().unwrap());
                    let thread = fresh(&store, "/work");
                    let (session, seen) = harness(
                        Box::new(agent_core::local_agent::LocalAdapter::new()),
                        open_session("unused", vec![], "/work"),
                        &store,
                        &thread,
                    );
                    let frame = local_mcp_frame("r1", "g1", local_mcp_grant());
                    if binding {
                        session
                            .inner
                            .adapter
                            .borrow_mut()
                            .feed(&serde_json::to_string(&frame).unwrap());
                    }
                    session.inner.apply(&frame);
                    assert!(session
                        .inner
                        .open_approvals
                        .borrow()
                        .contains(&"r1".to_owned()));
                    // A missing or stale action cannot grant, but refusal must still close it.
                    session.respond_approval("r1", decision);
                    assert!(!session
                        .inner
                        .open_approvals
                        .borrow()
                        .contains(&"r1".to_owned()));
                    assert!(seen
                        .borrow()
                        .iter()
                        .any(|e| e.request.as_deref() == Some("r1")
                            && matches!(e.event, Event::ApprovalExpired)));
                    assert!(session.inner.session_rules.borrow().rules.is_empty());
                    assert!(session.inner.local_mcp_proposals.borrow().is_empty());
                });
            }
        }
    }

    #[test]
    fn local_mcp_unbound_answers_send_a_denial_before_dismissing_the_card() {
        for decision in [Decision::Allow, Decision::Deny, Decision::Cancel] {
            in_loop(|_| {
                let store = Rc::new(Store::open_in_memory().unwrap());
                let thread = fresh(&store, "/work");
                let log: Log = Rc::default();
                let (session, seen) = harness(
                    FakeAdapter::boxed(Driver::Local, &log),
                    open_session("unused", vec![], "/work"),
                    &store,
                    &thread,
                );
                let frame = local_mcp_frame("r1", "g1", local_mcp_grant());
                session.inner.apply(&frame);
                assert!(session
                    .inner
                    .adapter
                    .borrow()
                    .local_mcp_approval("r1")
                    .is_none());
                session.respond_approval("r1", decision);
                assert!(log.borrow().iter().any(|command| matches!(
                    command,
                    Command::Approve {
                        request,
                        decision: Decision::Deny,
                        updated_input: None,
                        ..
                    } if request == "r1"
                )));
                assert!(seen.borrow().iter().any(|event| {
                    event.request.as_deref() == Some("r1")
                        && matches!(event.event, Event::ApprovalExpired)
                }));
                assert!(!session
                    .inner
                    .open_approvals
                    .borrow()
                    .contains(&"r1".to_owned()));
                assert!(session.inner.local_mcp_proposals.borrow().is_empty());
            });
        }
    }

    #[test]
    fn local_mcp_always_survives_stop_and_new_sessions_while_session_grants_stay_scoped() {
        for decision in [Decision::AllowForSession, Decision::AllowAlways] {
            in_loop(|ctx| {
                let _policy = crate::always_allow::PolicyGuard::saved_rules(true);
                let folder = tempfile::tempdir().unwrap();
                let path = folder.path().join(crate::always_allow::FILE_NAME);
                let store = Rc::new(Store::open_in_memory().unwrap());
                let thread = fresh(&store, "/work");
                let (session, _) = harness(
                    Box::new(agent_core::local_agent::LocalAdapter::new()),
                    open_session("unused", vec![], "/work"),
                    &store,
                    &thread,
                );
                *session.inner.saved_rules.borrow_mut() =
                    Some(crate::always_allow::StoreCache::new(path.clone()));
                let grant = local_mcp_grant();
                let action = crate::always_allow::Action::LocalMcp {
                    grant: grant.clone(),
                };
                let rule = crate::always_allow::Rule::from_action(
                    &action,
                    &crate::always_allow::Context {
                        driver: "local",
                        workspace: Path::new("/work"),
                        cwd: None,
                        home: None,
                    },
                )
                .unwrap();
                session.inner.keep_rule(rule, decision);
                if decision == Decision::AllowAlways {
                    saved_rules_once(ctx, folder.path(), 1);
                }
                session.inner.stop_current();
                let frame = local_mcp_frame("r2", "g2", grant.clone());
                session
                    .inner
                    .adapter
                    .borrow_mut()
                    .feed(&serde_json::to_string(&frame).unwrap());
                assert!(
                    session.inner.gate_approval(frame).1,
                    "same session after Stop"
                );
                let other = fresh(&store, "/work");
                let (next, _) = harness(
                    Box::new(agent_core::local_agent::LocalAdapter::new()),
                    open_session("unused", vec![], "/work"),
                    &store,
                    &other,
                );
                *next.inner.saved_rules.borrow_mut() =
                    Some(crate::always_allow::StoreCache::new(path));
                let frame = local_mcp_frame("r3", "g3", grant.clone());
                next.inner
                    .adapter
                    .borrow_mut()
                    .feed(&serde_json::to_string(&frame).unwrap());
                assert_eq!(
                    next.inner.gate_approval(frame).1,
                    decision == Decision::AllowAlways
                );
                for definition in [false, true] {
                    let mut changed = grant.clone();
                    if definition {
                        changed.server_revision = "c".repeat(64);
                    } else {
                        changed.schema_revision = "c".repeat(64);
                    }
                    let frame =
                        local_mcp_frame(if definition { "r4" } else { "r5" }, "g3", changed);
                    next.inner
                        .adapter
                        .borrow_mut()
                        .feed(&serde_json::to_string(&frame).unwrap());
                    assert!(!next.inner.gate_approval(frame).1);
                }
            });
        }
    }

    #[test]
    fn local_mcp_grants_wait_for_the_exact_runner_acknowledgement() {
        use agent_core::local_mcp::{ApprovalStamp, Grant};
        for answer in ["matching", "stale", "missing", "expired", "denied"] {
            in_loop(|_| {
                let store = Rc::new(Store::open_in_memory().unwrap());
                let thread = fresh(&store, "/work");
                let (session, _) = harness(
                    Box::new(agent_core::local_agent::LocalAdapter::new()),
                    open_session("unused", vec![], "/work"),
                    &store,
                    &thread,
                );
                let stamp = ApprovalStamp {
                    request_id: "r1".into(),
                    generation: "g1".into(),
                    call_id: "c1".into(),
                    grant: Grant {
                        server_id: "example".into(),
                        tool: "read".into(),
                        server_revision: "a".repeat(64),
                        schema_revision: "b".repeat(64),
                    },
                };
                let action = crate::always_allow::Action::LocalMcp {
                    grant: stamp.grant.clone(),
                };
                let rule = crate::always_allow::Rule::from_action(
                    &action,
                    &crate::always_allow::Context {
                        driver: "local",
                        workspace: Path::new("/work"),
                        cwd: None,
                        home: None,
                    },
                )
                .unwrap();
                session.inner.local_mcp_proposals.borrow_mut().insert(
                    "r1".into(),
                    (rule, Decision::AllowForSession, stamp.clone()),
                );
                assert!(session.inner.session_rules.borrow().rules.is_empty());
                let event = if answer == "expired" {
                    Event::ApprovalExpired
                } else {
                    Event::ApprovalResolved {
                        decision: if answer == "denied" {
                            Decision::Deny
                        } else {
                            Decision::AllowForSession
                        },
                    }
                };
                let mut env = Envelope::new(event).request("r1");
                if answer != "missing" {
                    let mut ack = stamp;
                    if answer == "stale" {
                        ack.generation = "other".into();
                    }
                    env = env.raw(serde_json::to_value(ack).unwrap());
                }
                session.inner.apply(&env);
                assert!(session.inner.local_mcp_proposals.borrow().is_empty());
                assert_eq!(
                    session.inner.session_rules.borrow().rules.len(),
                    usize::from(answer == "matching"),
                    "{answer}"
                );
                // A duplicate or late acknowledgement cannot recreate a consumed proposal.
                session.inner.apply(&env);
                assert_eq!(
                    session.inner.session_rules.borrow().rules.len(),
                    usize::from(answer == "matching")
                );
            });
        }
    }

    #[test]
    fn local_mcp_cards_require_a_live_adapter_binding() {
        use agent_core::local_mcp::{ApprovalCard, ApprovalStamp, Grant};
        in_loop(|_| {
            let store = Rc::new(Store::open_in_memory().unwrap());
            let thread = fresh(&store, "/work");
            let (session, _) = harness(
                Box::new(agent_core::local_agent::LocalAdapter::new()),
                open_session("unused", vec![], "/work"),
                &store,
                &thread,
            );
            let stamp = ApprovalStamp {
                request_id: "r1".into(),
                generation: "g1".into(),
                call_id: "c1".into(),
                grant: Grant {
                    server_id: "example".into(),
                    tool: "read".into(),
                    server_revision: "a".repeat(64),
                    schema_revision: "b".repeat(64),
                },
            };
            let frame = Envelope::new(Event::ApprovalRequested {
                tool: agent_core::local_mcp::APPROVAL_TOOL.into(),
                title: None,
                input: serde_json::to_value(ApprovalCard {
                    binding: stamp,
                    server_label: "Example".into(),
                    arguments: serde_json::json!({}),
                })
                .unwrap(),
                reason: None,
                options: agent_core::local_mcp::APPROVAL_OPTIONS.to_vec(),
                response: agent_core::event::ResponseCapability::Live,
                remembers: None,
            })
            .request("r1");
            let (rejected, auto) = session.inner.gate_approval(frame.clone());
            assert!(!auto);
            assert!(
                matches!(rejected.event, Event::ApprovalRequested {options,..} if options == [Decision::Deny])
            );
            session
                .inner
                .adapter
                .borrow_mut()
                .feed(&serde_json::to_string(&frame).unwrap());
            let (accepted, auto) = session.inner.gate_approval(frame.clone());
            assert!(!auto);
            assert!(
                matches!(accepted.event, Event::ApprovalRequested {options,..} if options.contains(&Decision::AllowForSession))
            );
            session.inner.adapter.borrow_mut().on_exit(Some(1));
            assert!(
                matches!(session.inner.gate_approval(frame).0.event, Event::ApprovalRequested {options,..} if options == [Decision::Deny])
            );
        });
    }

    #[test]
    fn local_settings_wait_for_a_turn_boundary_and_keep_the_native_conversation() {
        in_loop(|_| {
            let store = Rc::new(Store::open_in_memory().unwrap());
            let thread = fresh(&store, "/work");
            let (session, _) = harness(
                Box::new(agent_core::local_agent::LocalAdapter::new()),
                open_session("unused", vec![], "/work"),
                &store,
                &thread,
            );
            let inner = &session.inner;
            let original_provider = inner.provider_thread.borrow().clone();
            let mut context = agent_core::local_context::LocalLaunchContext::default();
            context.budget.context_tokens = 65536;
            inner.state.borrow_mut().running_turn = true;
            inner.state.borrow_mut().native_id = Some("native-local".into());
            session.stage_local_context(Ok(context.clone()));
            assert!(inner.prepare_local_context());
            assert_ne!(inner.adapter.borrow().local_context(), Some(&context));
            assert!(inner.pending_local_context.borrow().is_some());
            inner.state.borrow_mut().running_turn = false;
            assert!(inner.prepare_local_context());
            assert_eq!(inner.adapter.borrow().local_context(), Some(&context));
            assert_eq!(
                inner.state.borrow().native_id.as_deref(),
                Some("native-local")
            );
            assert_eq!(*inner.provider_thread.borrow(), original_provider);
            assert!(inner.pending_local_context.borrow().is_none());
            session.stage_local_context(Err("invalid settings".into()));
            assert!(!inner.prepare_local_context());
            assert!(
                !inner.prepare_local_context(),
                "invalid settings continue to block instead of using stale settings"
            );
        });
    }

    #[test]
    fn local_settings_do_not_follow_a_switch_to_another_profile_or_agent() {
        in_loop(|_| {
            let store = Rc::new(Store::open_in_memory().unwrap());
            let thread = fresh(&store, "/work");
            let (session, _) = harness(
                Box::new(agent_core::local_agent::LocalAdapter::new()),
                open_session("unused", vec![], "/work"),
                &store,
                &thread,
            );
            let mut pending = agent_core::local_context::LocalLaunchContext::default();
            pending.budget.context_tokens = 65536;
            session.stage_local_context(Ok(pending));
            let mut next = agent_core::local_context::LocalLaunchContext::default();
            next.budget.context_tokens = 131072;
            let launch = launch_of(Box::new(
                agent_core::local_agent::LocalAdapter::new().with_context(next.clone()),
            ))
            .unwrap();
            let provider = session.inner.provider_thread.borrow().clone();
            session.inner.install_agent(
                Driver::Local,
                provider,
                launch,
                Installed {
                    model: None,
                    selected: None,
                    effort: None,
                    native_id: Some("other-profile".into()),
                },
            );
            assert!(session.inner.pending_local_context.borrow().is_none());
            assert!(session.inner.prepare_local_context());
            assert_eq!(session.inner.adapter.borrow().local_context(), Some(&next));
        });
    }

    const FIXTURE: &str = include_str!("../../crates/agent-core/tests/fixtures/agy-edit.ndjson");
    const CONVERSATION: &str = "3af90996-e4fe-44be-8d6c-ca20da039f6f";

    #[test]
    fn the_1_4_tools_are_watched() {
        let edits = canary_tools(ItemKind::FileChange).expect("edits are watched");
        for tool in ["write_to_file", "edit_file"] {
            assert!(edits.contains(&tool), "{tool}");
        }
        let subagents = canary_tools(ItemKind::Subagent).expect("subagents are watched");
        for tool in [
            "start_subagent",
            "invoke_subagent",
            "manage_subagents",
            "send_message",
        ] {
            assert!(subagents.contains(&tool), "{tool}");
        }
        assert!(canary_tools(ItemKind::FileRead).is_none());
    }

    pub(super) type Seen = Rc<RefCell<Vec<Envelope>>>;

    pub(super) fn make_sink() -> (EnvelopeSink, Seen) {
        let seen: Seen = Rc::default();
        let s = seen.clone();
        (
            Rc::new(move |e: &Envelope| s.borrow_mut().push(e.clone())),
            seen,
        )
    }

    /// A session on `adapter` and `open` for `thread` in `store`, with no approval socket, and
    /// what it emits.
    pub(super) fn harness<S: Clone + Into<SessionStore>>(
        adapter: Box<dyn Adapter>,
        open: OpenSession,
        store: &S,
        thread: &ThreadId,
    ) -> (Rc<ChatSession>, Seen) {
        let (sink, seen) = make_sink();
        let session = ChatSession::new(adapter, open, store.clone(), thread.clone(), sink, None);
        (session, seen)
    }

    fn has(seen: &Seen, f: impl Fn(&Event) -> bool) -> bool {
        seen.borrow().iter().any(|e| f(&e.event))
    }

    fn exited_count(seen: &Seen) -> usize {
        seen.borrow()
            .iter()
            .filter(|e| matches!(e.event, Event::SessionExited { .. }))
            .count()
    }

    /// A shell "agent" in `dir`: logs its arguments and the approval env, reads one line, then
    /// replays the recorded agy frames and exits.
    fn fake_agy(dir: &Path) -> OpenSession {
        let frames: Vec<String> = FIXTURE
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["dir"] == "out")
            .map(|v| v["frame"].to_string())
            .collect();
        std::fs::write(dir.join("frames.ndjson"), frames.join("\n") + "\n").expect("frames");
        // The captured init omits a model. When this fake is launched with a selection,
        // report it like the backend does so tests verify adoption rather than a click.
        let selected_frames: Vec<String> = frames
            .iter()
            .map(|line| {
                let mut frame: serde_json::Value = serde_json::from_str(line).expect("frame");
                if frame["event"] == "init" {
                    frame["init"]["model"] = serde_json::json!("gemini-flash");
                }
                frame.to_string()
            })
            .collect();
        std::fs::write(
            dir.join("frames-flash.ndjson"),
            selected_frames.join("\n") + "\n",
        )
        .expect("frames");
        let script = dir.join("agent.sh");
        std::fs::write(
            &script,
            concat!(
                "D=$(dirname \"$0\")\n",
                "echo \"$@\" >> \"$D/args.log\"\n",
                "echo \"${AGENT_TERMINAL_APPROVAL_SOCKET-unset}\" >> \"$D/sock.log\"\n",
                "echo \"${AGENT_TERMINAL_HOOK_BIN-unset}\" >> \"$D/hookbin.log\"\n",
                "FRAMES=frames.ndjson\n",
                "PREV=''\n",
                "for ARG in \"$@\"; do\n",
                "  if [ \"$PREV\" = --model ] && [ \"$ARG\" = gemini-flash ]; then FRAMES=frames-flash.ndjson; fi\n",
                "  PREV=$ARG\n",
                "done\n",
                "read line\n",
                "cat \"$D/$FRAMES\"\n",
            ),
        )
        .expect("script");
        open_session(
            "/bin/sh",
            vec![script.to_string_lossy().into_owned()],
            dir.to_string_lossy().into_owned(),
        )
    }

    fn lines(path: std::path::PathBuf) -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn fresh(store: &Store, cwd: &str) -> ThreadId {
        store.create_thread(cwd, Some("t")).expect("thread")
    }

    #[test]
    fn replays_an_agy_turn_into_the_sink_and_the_store_and_resumes_after_exit() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, &tmp.path().to_string_lossy());
            let (session, seen) = harness(
                Box::new(AgyAdapter::new("agy")),
                fake_agy(tmp.path()),
                &store,
                &thread,
            );
            // Without the hook agy cannot ask: it runs forced into dangerous permissive mode, the
            // user is told, and Ask stays the thread's mode.
            assert!(has(
                &seen,
                |e| matches!(e, Event::Notice { text } if text.contains("cannot ask you before acting"))
            ));
            assert_eq!(session.status().mode, Mode::Ask);

            session.send_prompt("add multiply");
            assert!(pump_until(ctx, 15, || exited_count(&seen) == 1), "no exit");

            let first = seen.borrow()[seen.borrow().len().saturating_sub(1)].clone();
            assert!(matches!(
                first.event,
                Event::SessionExited { code: Some(0), .. }
            ));
            assert!(has(&seen, |e| matches!(e, Event::SessionStarted { .. })));
            assert!(has(&seen, |e| matches!(e, Event::TurnCompleted { .. })));
            assert!(has(&seen, |e| matches!(e, Event::ContentDelta { .. })));
            // The user's own message is echoed first.
            assert!(matches!(
                seen.borrow()
                    .iter()
                    .find(|e| matches!(
                        e.event,
                        Event::ItemStarted {
                            kind: ItemKind::UserMessage,
                            ..
                        }
                    ))
                    .map(|e| &e.event),
                Some(Event::ItemStarted { .. })
            ));

            let status = session.status();
            assert!(!status.alive && !status.running_turn);
            let pts = store.provider_threads(&thread).expect("pts");
            assert_eq!(pts.len(), 1);
            assert_eq!(pts[0].native_id.as_deref(), Some(CONVERSATION));
            let stored = store.events(&thread, None, 1000).expect("events");
            assert!(stored
                .iter()
                .any(|(_, e)| matches!(e.event, Event::TurnCompleted { .. })));
            assert!(stored
                .iter()
                .all(|(_, e)| !matches!(e.event, Event::Unknown) || e.raw.is_some()));
            let msgs = store.transcript_messages(&thread).expect("msgs");
            assert_eq!(msgs[0].text, "add multiply");

            // The process is dead: the next prompt restarts it resuming the native session.
            session.send_prompt("again");
            assert!(
                pump_until(ctx, 15, || exited_count(&seen) == 2),
                "no second exit"
            );
            let args = lines(tmp.path().join("args.log"));
            assert_eq!(args.len(), 2, "{args:?}");
            assert!(!args[0].contains("--conversation"), "{args:?}");
            assert!(
                args[1].contains(&format!("--conversation {CONVERSATION}")),
                "{args:?}"
            );
            // Hookless, both launches run forced: the skip flag alone, no mode flag.
            assert!(
                args.iter()
                    .all(|a| a.contains("--dangerously-skip-permissions")
                        && !a.split(' ').any(|w| w == "--mode")),
                "{args:?}"
            );
        });
    }

    #[test]
    fn reloading_restarts_the_process_and_resumes_the_same_provider_conversation() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, &tmp.path().to_string_lossy());
            let (session, seen) = harness(
                Box::new(AgyAdapter::new("agy")),
                fake_agy(tmp.path()),
                &store,
                &thread,
            );

            session.send_prompt("remember this conversation");
            assert!(
                pump_until(ctx, 15, || exited_count(&seen) == 1),
                "no first exit"
            );

            session.reload_session();
            assert!(
                pump_until(ctx, 15, || lines(tmp.path().join("args.log")).len() == 2),
                "reloaded process did not start"
            );
            assert!(session.status().alive);
            let args = lines(tmp.path().join("args.log"));
            assert!(
                args[1].contains(&format!("--conversation {CONVERSATION}")),
                "{args:?}"
            );
        });
    }

    /// A Claude "agent" that takes the handshake, reports session `s1` (Claude's init opens a
    /// turn) and ends that turn, then logs every line it is sent for as long as it runs,
    /// completing a turn for each prompt.
    pub(crate) fn idle_claude(dir: &Path) -> OpenSession {
        scripted(
            dir,
            "IFS= read -r handshake\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s1\",\"model\":\"m\",\"claude_code_version\":\"2.1.293\"}'\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false}'\n\
             while IFS= read -r line; do printf '%s\\n' \"$line\" >> \"$D/prompts.log\"; \
             case \"$line\" in *'\"type\":\"user\"'*) \
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false}';; esac; done",
        )
    }

    /// [`idle_claude`] that answers each prompt as a real Claude does: an `init` opening the
    /// turn, a line of text (a message of its own each time), then its result.
    fn answering_claude(dir: &Path) -> OpenSession {
        scripted(
            dir,
            "IFS= read -r handshake\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s1\",\"model\":\"m\",\"claude_code_version\":\"2.1.293\"}'\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false}'\n\
             n=0\n\
             while IFS= read -r line; do printf '%s\\n' \"$line\" >> \"$D/prompts.log\"; \
             case \"$line\" in *'\"type\":\"user\"'*) n=$((n+1)); \
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s1\",\"model\":\"m\",\"claude_code_version\":\"2.1.293\"}'; \
             echo '{\"type\":\"assistant\",\"uuid\":\"u'$n'\",\"parent_tool_use_id\":null,\"message\":{\"id\":\"m'$n'\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}'; \
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false}';; esac; done",
        )
    }

    /// Every completed turn is stored with the model it ran on and how it was paid for: what
    /// Claude says of its key, then the profile it was launched on (free to run costs nothing).
    #[test]
    fn a_completed_turn_is_stamped_with_its_model_and_billing() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, &tmp.path().to_string_lossy());
            let init = "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s1\",\
                        \"model\":\"claude-m\",\"apiKeySource\":\"ANTHROPIC_API_KEY\"}";
            let result = "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\
                          \"total_cost_usd\":0.25}";
            let open = scripted(
                tmp.path(),
                &format!(
                    "IFS= read -r handshake\n\
                     echo '{init}'\n\
                     echo '{result}'\n\
                     while IFS= read -r line; do \
                     case \"$line\" in *'\"type\":\"user\"'*) \
                     echo '{init}'; echo '{result}';; esac; done"
                ),
            );
            let (session, _seen) = harness(
                Box::new(agent_core::claude::ClaudeAdapter::new()),
                open,
                &store,
                &thread,
            );
            let stamps = || -> Vec<(Option<String>, Option<agent_core::spend::Billing>)> {
                store
                    .events(&thread, None, 1000)
                    .expect("events")
                    .into_iter()
                    .filter_map(|(_, e)| match e.event {
                        Event::TurnCompleted { model, billing, .. } => Some((model, billing)),
                        _ => None,
                    })
                    .collect()
            };
            assert!(pump_until(ctx, 10, || stamps().len() == 1), "no first turn");
            session.set_launched_free(true);
            session.send_prompt("next");
            assert!(
                pump_until(ctx, 10, || stamps().len() == 2),
                "no second turn"
            );
            use agent_core::spend::Billing;
            assert_eq!(
                stamps(),
                [
                    (Some("claude-m".to_owned()), Some(Billing::Metered)),
                    (Some("claude-m".to_owned()), Some(Billing::Free)),
                ]
            );
            session.shutdown(true);
        });
    }

    /// Idle suspension stops the agent process without a word to the view or the store, and
    /// the next prompt starts it again resuming the same native session.
    #[test]
    fn an_idle_session_suspends_silently_and_the_next_prompt_resumes_it() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, &tmp.path().to_string_lossy());
            let (session, seen) = harness(
                Box::new(agent_core::claude::ClaudeAdapter::new()),
                idle_claude(tmp.path()),
                &store,
                &thread,
            );
            let turns_done = |seen: &Seen| {
                seen.borrow()
                    .iter()
                    .filter(|e| matches!(e.event, Event::TurnCompleted { .. }))
                    .count()
            };
            let life = |starting: bool, resuming: bool, suspended: bool| crate::chat::Lifecycle {
                alive: !suspended,
                starting,
                resuming,
                suspended,
            };
            session.reload_session();
            assert_eq!(
                session.lifecycle(),
                life(true, false, false),
                "a fresh start is starting, not resuming"
            );
            assert!(
                pump_until(ctx, 10, || has(&seen, |e| matches!(
                    e,
                    Event::SessionStarted { native_id, .. } if native_id == "s1"
                )) && turns_done(&seen) == 1),
                "the agent never reported its session and ended its init turn"
            );
            assert_eq!(
                session.lifecycle(),
                life(false, false, false),
                "up once it reported"
            );
            // The process started at construction is replaced by the reload, and may or may not
            // have logged its launch before it was stopped: count from the one that is up.
            let launched = lines(tmp.path().join("args.log")).len();
            assert!(launched >= 1);
            assert_eq!(
                session.inner.suspend_blocker(false),
                Some("no conversation yet to resume"),
                "Claude's prompt-less init turn leaves no transcript to resume"
            );
            session.send_prompt("first");
            assert!(pump_until(ctx, 10, || turns_done(&seen) == 2));
            assert!(session.status().alive);
            let before = seen.borrow().len();
            let stored = || {
                session
                    .inner
                    .store
                    .read(|s| s.events(&thread, None, 1000))
                    .expect("read")
                    .expect("events")
                    .into_iter()
                    .map(|(_, e)| e.event)
                    .collect::<Vec<_>>()
            };
            let stored_before = stored();

            assert_eq!(session.inner.suspend_blocker(false), None);
            assert!(session.suspend_if_idle(), "an idle session suspends");
            assert!(!session.status().alive);
            assert_eq!(session.lifecycle(), life(false, false, true), "paused");
            assert!(
                !session.suspend_if_idle(),
                "a suspended one has nothing to stop"
            );
            pump_until(ctx, 1, || false);
            assert_eq!(seen.borrow().len(), before, "nothing reached the view");
            assert_eq!(stored(), stored_before, "nothing about it was stored");

            // A mode picked while paused is kept for the resume, not refused for a dead process;
            // dangerous permissive mode is not, and nothing about it is stored.
            session.set_mode(Mode::Plan);
            assert!(has(&seen, |e| matches!(
                e,
                Event::ModeChanged { mode: Mode::Plan }
            )));
            session.set_mode(Mode::Bypass);
            assert_eq!(
                session.status().mode,
                Mode::Plan,
                "Bypass refused while paused"
            );
            // So is a model picked on the same agent, without starting anything.
            session.switch(Driver::Claude, Some("opus".into()), None);
            assert!(has(&seen, |e| matches!(
                e,
                Event::ModelChanged { model } if model == "opus"
            )));
            assert_eq!(
                lines(tmp.path().join("args.log")).len(),
                launched,
                "nothing started"
            );
            assert!(!has(&seen, |e| matches!(e, Event::Error { .. })));
            assert!(
                !stored().iter().any(|e| matches!(e, Event::Notice { .. })),
                "the paused notice is not stored"
            );

            assert_eq!(
                session.lifecycle(),
                life(false, false, true),
                "a mode or model picked while paused starts nothing"
            );
            session.send_prompt("after a pause");
            assert_eq!(
                session.lifecycle(),
                life(true, true, false),
                "the message sent while paused resumes it"
            );
            assert!(
                pump_until(ctx, 10, || lines(tmp.path().join("prompts.log"))
                    .iter()
                    .any(|l| l.contains("after a pause"))),
                "the prompt never reached a resumed agent"
            );
            let launches = lines(tmp.path().join("args.log"));
            assert_eq!(launches.len(), launched + 1, "one resume: {launches:?}");
            assert!(
                launches[..launched].iter().all(|l| !l.contains("--resume")),
                "{launches:?}"
            );
            let resumed = &launches[launched];
            assert!(resumed.contains("--resume=s1"), "{launches:?}");
            assert!(
                resumed.contains("--permission-mode plan"),
                "the resume starts in the mode picked while paused: {launches:?}"
            );
            assert!(
                resumed.contains("--model opus"),
                "the resume starts with the model picked while paused: {launches:?}"
            );
            assert!(
                pump_until(ctx, 10, || session.lifecycle() == life(false, false, false)),
                "the resumed agent never reported: {:?}",
                session.lifecycle()
            );
        });
    }

    /// An agent counts as up only once its adapter accepted the answer to its handshake: blank,
    /// malformed, foreign or refused replies leave it starting. The lifecycle listener hears the
    /// change even when no envelope carries it (Codex's `initialize` result has none), so no
    /// header or row is left on a stale "Starting…".
    #[test]
    fn an_agent_is_up_only_once_its_adapter_accepts_the_handshake_answer() {
        in_loop(|ctx| {
            type Make = fn() -> Box<dyn Adapter>;
            let claude: Make = || Box::new(agent_core::claude::ClaudeAdapter::new());
            let codex: Make = || Box::new(agent_core::codex::CodexAdapter::new());
            let claude_reply = |subtype: &str| {
                serde_json::json!({"type": "control_response", "response": {
                    "subtype": subtype, "request_id": "init-1"}})
                .to_string()
            };
            let noise = || vec![String::new(), "not json".to_owned()];
            let cases: Vec<(&str, Make, Vec<String>, bool)> = vec![
                ("claude noise", claude, noise(), false),
                (
                    "claude foreign reply",
                    claude,
                    vec![serde_json::json!({"type": "control_response", "response": {
                        "subtype": "success", "request_id": "other-9"}})
                    .to_string()],
                    false,
                ),
                ("claude refused", claude, vec![claude_reply("error")], false),
                (
                    "claude unknown reply",
                    claude,
                    vec![claude_reply("unexpected")],
                    false,
                ),
                (
                    "claude success",
                    claude,
                    vec![claude_reply("success")],
                    true,
                ),
                ("codex noise", codex, noise(), false),
                (
                    "codex refused",
                    codex,
                    vec![r#"{"id":1,"error":{"message":"unsupported client"}}"#.to_owned()],
                    false,
                ),
                (
                    "codex silent success",
                    codex,
                    vec![r#"{"id":1,"result":{}}"#.to_owned()],
                    true,
                ),
            ];
            for (name, make, lines, up) in cases {
                let tmp = tempfile::tempdir().expect("tmp");
                let (session, seen) = recording(ctx, tmp.path(), make());
                let told = Rc::new(RefCell::new(Vec::<crate::chat::Lifecycle>::new()));
                let t = told.clone();
                session.set_lifecycle_listener(Rc::new(move |l| t.borrow_mut().push(l)));
                assert!(
                    session.lifecycle().starting,
                    "{name}: starting before any answer"
                );
                let before = seen.borrow().len();
                for line in &lines {
                    feed(&session, line);
                }
                let life = session.lifecycle();
                assert_eq!(life.alive && !life.starting, up, "{name}: {life:?}");
                let told_up = told.borrow().iter().any(|l| l.alive && !l.starting);
                assert_eq!(told_up, up, "{name}: told {:?}", told.borrow());
                if name == "codex silent success" {
                    assert_eq!(
                        seen.borrow().len(),
                        before,
                        "no envelope carried it, and the listener still heard it"
                    );
                }
                session.shutdown(false);
            }

            // Output the adapter cannot accept, then an exit: never up, and told it ended.
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, &tmp.path().to_string_lossy());
            let (session, _seen) = harness(
                claude(),
                scripted(
                    tmp.path(),
                    "IFS= read -r handshake\necho ''\necho 'not json'\nexit 3",
                ),
                &store,
                &thread,
            );
            let told = Rc::new(RefCell::new(Vec::<crate::chat::Lifecycle>::new()));
            let t = told.clone();
            session.set_lifecycle_listener(Rc::new(move |l| t.borrow_mut().push(l)));
            session.reload_session();
            assert!(session.lifecycle().starting, "{:?}", session.lifecycle());
            assert!(
                pump_until(ctx, 10, || !session.lifecycle().alive),
                "the agent never exited"
            );
            assert!(
                !told.borrow().iter().any(|l| l.alive && !l.starting),
                "never up: {:?}",
                told.borrow()
            );
            assert_eq!(
                told.borrow().last().copied(),
                Some(crate::chat::Lifecycle::default()),
                "the exit itself was told"
            );
        });
    }

    /// The suspended same-agent switch with no model named keeps the one the agent reported:
    /// it never resumes on an empty model or on the store's `"default"` sentinel.
    #[test]
    fn a_paused_switch_naming_no_model_keeps_the_reported_one() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, &tmp.path().to_string_lossy());
            let (session, seen) = harness(
                Box::new(agent_core::claude::ClaudeAdapter::new()),
                idle_claude(tmp.path()),
                &store,
                &thread,
            );
            session.reload_session();
            assert!(pump_until(ctx, 10, || has(&seen, |e| matches!(
                e,
                Event::TurnCompleted { .. }
            ))));
            // The process started at construction may or may not have logged before the reload
            // replaced it: count from the one that is up.
            let launched = lines(tmp.path().join("args.log")).len();
            session.send_prompt("first");
            assert!(pump_until(ctx, 10, || seen
                .borrow()
                .iter()
                .filter(|e| matches!(e.event, Event::TurnCompleted { .. }))
                .count()
                == 2));
            assert!(session.suspend_if_idle(), "an idle session suspends");
            session.switch(Driver::Claude, None, Some("high".into()));
            assert!(
                !has(&seen, |e| matches!(
                    e,
                    Event::ModelChanged { model } if model.is_empty() || model == "default"
                )),
                "no empty or sentinel model is shown"
            );
            session.send_prompt("after a pause");
            assert!(pump_until(ctx, 10, || lines(tmp.path().join("args.log"))
                .len()
                == launched + 1));
            let launches = lines(tmp.path().join("args.log"));
            let resumed = &launches[launched];
            assert!(
                resumed.contains("--model m"),
                "the reported model is kept: {launches:?}"
            );
            assert!(
                !resumed.contains("--model default"),
                "never the sentinel: {launches:?}"
            );
            assert!(resumed.contains("--effort high"), "{launches:?}");
        });
    }

    /// A new thread's handoff is stored with the thread ([`seeded_handoff_events`]); its
    /// session re-arms it from history. Claude's prompt-less init turn does not spend it: closed
    /// and reopened after that turn, the thread still owes it, and the first prompt carries it
    /// exactly once. The completed turn that carried it is stored as its delivery.
    #[test]
    fn a_new_threads_stored_handoff_rides_on_the_first_prompt_once() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, &tmp.path().to_string_lossy());
            let handoff = Handoff {
                summary: "earlier context".into(),
                fence: "0123456789abcdef0123456789abcdef".into(),
                carried: 2,
                total: 3,
            };
            for env in seeded_handoff_events(&handoff, "“source”") {
                store.append_event(&thread, None, &env).expect("stored");
            }
            let history = || -> Vec<Envelope> {
                store
                    .events(&thread, None, 1000)
                    .expect("events")
                    .into_iter()
                    .map(|(_, e)| e)
                    .collect()
            };
            let carrying = || {
                history()
                    .iter()
                    .filter(
                        |e| matches!(e.event, Event::HandoffSeeded { carried, .. } if carried > 0),
                    )
                    .count()
            };
            let completed = || {
                history()
                    .iter()
                    .filter(|e| {
                        matches!(
                            e.event,
                            Event::TurnCompleted {
                                state: TurnState::Completed,
                                ..
                            }
                        )
                    })
                    .count()
            };
            assert!(history()
                .iter()
                .any(|e| matches!(&e.event, Event::Notice { text } if text.contains("2 of 3"))));
            let open = || {
                let (session, _seen) = harness(
                    Box::new(agent_core::claude::ClaudeAdapter::new()),
                    answering_claude(tmp.path()),
                    &store,
                    &thread,
                );
                let owed = undelivered_handoff(&history()).expect("owed to the new session");
                session.restore_handoff(owed);
                session
            };

            // Opened, its init turn completes with no prompt, and it is closed again.
            let first = open();
            first.reload_session();
            assert!(
                pump_until(ctx, 10, || completed() == 1),
                "the init turn never completed"
            );
            first.shutdown(true);
            drop(first);
            assert!(
                undelivered_handoff(&history()).is_some(),
                "a prompt-less turn carried nothing"
            );

            // Reopened: the first prompt carries it, once.
            let second = open();
            second.send_prompt("first");
            assert!(pump_until(ctx, 10, || lines(
                tmp.path().join("prompts.log")
            )
            .iter()
            .any(|l| l.contains("first"))));
            let sent = lines(tmp.path().join("prompts.log"));
            assert_eq!(
                sent.iter()
                    .filter(|l| l.contains("earlier context"))
                    .count(),
                1,
                "the handoff rides on the first prompt, once: {sent:?}"
            );
            assert!(sent
                .iter()
                .any(|l| l.contains("first") && l.contains("earlier context")));
            assert_eq!(carrying(), 1, "never stored twice");
            // Its turn completed: stored as delivered, so a later reopen owes nothing.
            assert!(
                pump_until(ctx, 10, || undelivered_handoff(&history()).is_none()),
                "the delivery was not stored"
            );
        });
    }

    #[test]
    fn ask_several_answer_handoff_is_own_history_redacted_and_budgeted() {
        let message = |role: &str, text: String, item_id: String| TranscriptMessage {
            role: role.into(),
            kind: "assistant_message".into(),
            text,
            item_id,
            status: "completed".into(),
            title: String::new(),
        };
        let prompt_only = [message("user", "No answer yet".into(), "prompt".into())];
        assert_eq!(build_answer_handoff(&prompt_only, "participant").carried, 0);
        let mut messages = vec![message(
            agent_kit::store::INHERITED_ROLE,
            "INHERITED MUST NOT RETURN".into(),
            "seed".into(),
        )];
        messages.push(message("user", "FIRST question".into(), "first".into()));
        for i in 0..120 {
            messages.push(message(
                "assistant",
                format!("middle {i} {}", "界".repeat(4000)),
                format!("m{i}"),
            ));
        }
        messages.push(message(
            "assistant",
            "LATEST answer ghp_1234567890abcdefghijklmnopqrstuvwx".into(),
            "latest".into(),
        ));
        let answer = build_answer_handoff(&messages, "participant");
        assert!(!answer.summary.contains("INHERITED MUST NOT RETURN"));
        assert!(!answer.summary.contains("ghp_"));
        assert!(answer.summary.contains("FIRST question"));
        assert!(answer.summary.contains("LATEST answer"));
        assert!(answer.carried < answer.total);
        assert!(agent_core::handoff_budget::is_valid_fence(&answer.fence));
    }

    #[test]
    fn ask_several_adoption_guards_and_next_prompt_delivery() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, &tmp.path().to_string_lossy());
            let (session, _) = harness(
                Box::new(agent_core::claude::ClaudeAdapter::new()),
                answering_claude(tmp.path()),
                &store,
                &thread,
            );
            session.inner.state.borrow_mut().running_turn = true;
            assert!(session.reserve_answer().is_err());
            session.inner.state.borrow_mut().running_turn = false;
            let reserved = session.reserve_answer().expect("idle source");
            assert!(session.reserve_answer().is_err(), "one adoption at a time");
            session.switch_to(
                Driver::Codex,
                SwitchTarget {
                    profile: "refused-profile".into(),
                    label: "Refused".into(),
                },
                None,
                None,
            );
            assert!(
                session.inner.switch_target.borrow().is_none(),
                "a refused profile switch cannot poison a later switch"
            );
            let answer = Handoff {
                summary: "CHOSEN ANSWER".into(),
                fence: "0123456789abcdef0123456789abcdef".into(),
                carried: 1,
                total: 1,
            };
            for env in seeded_handoff_events(&answer, "participant") {
                store.append_event(&thread, None, &env).unwrap();
            }
            session.send_prompt("use it");
            assert!(
                !tmp.path().join("prompts.log").exists(),
                "a message during the save waits"
            );
            reserved.adopt(answer.clone(), "Kept answer; goes with next message");
            drop(reserved);
            assert!(
                session.reserve_answer().is_err(),
                "pending handoff must not be overwritten"
            );
            let history = store.events(&thread, None, 1000).unwrap();
            assert_eq!(
                undelivered_handoff(history.iter().map(|(_, e)| e)),
                Some(answer)
            );
            assert!(pump_until(ctx, 10, || lines(
                tmp.path().join("prompts.log")
            )
            .iter()
            .any(|l| l.contains("CHOSEN ANSWER") && l.contains("use it"))));
            session.shutdown(true);
        });
    }

    #[test]
    fn ask_several_withdrawal_is_precise_and_refuses_in_flight() {
        in_loop(|_| {
            let tmp = tempfile::tempdir().unwrap();
            let store = Rc::new(Store::open_in_memory().unwrap());
            let thread = fresh(&store, &tmp.path().to_string_lossy());
            let (session, _) = harness(
                Box::new(agent_core::claude::ClaudeAdapter::new()),
                answering_claude(tmp.path()),
                &store,
                &thread,
            );
            let answer = Handoff {
                summary: "chosen".into(),
                fence: "0123456789abcdef0123456789abcdef".into(),
                carried: 1,
                total: 1,
            };
            session.restore_handoff(answer.clone());
            assert!(session.reserve_answer_withdrawal("other").is_none());
            let reservation = session.reserve_answer_withdrawal(&answer.fence).unwrap();
            reservation.withdraw("other");
            assert!(session.inner.pending_handoff.borrow().is_some());
            reservation.withdraw(&answer.fence);
            assert!(session.inner.pending_handoff.borrow().is_none());
            drop(reservation);
            session.restore_handoff(answer.clone());
            session.inner.handoff_in_flight.set(true);
            assert!(session.reserve_answer_withdrawal(&answer.fence).is_none());
            session.shutdown(true);
        });
    }

    /// A Claude that writes `before` (frames that open a turn, when not empty: the prompt is then
    /// sent only once that turn is open), takes a prompt carrying the handoff, writes `turn` (the
    /// rest of a turn that is not the prompt's own), then exits before answering the prompt.
    /// Nothing may be acknowledged: a reopen still owes the handoff. `shown` must hold for one
    /// event, so the fixture provably played its part.
    fn early_prompt_then_another_turn_then_exit(
        before: &str,
        turn: &str,
        shown: fn(&Event) -> bool,
    ) {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, &tmp.path().to_string_lossy());
            let handoff = Handoff {
                summary: "earlier context".into(),
                fence: "0123456789abcdef0123456789abcdef".into(),
                carried: 2,
                total: 3,
            };
            for env in seeded_handoff_events(&handoff, "“source”") {
                store.append_event(&thread, None, &env).expect("stored");
            }
            let history = || -> Vec<Envelope> {
                store
                    .events(&thread, None, 1000)
                    .expect("events")
                    .into_iter()
                    .map(|(_, e)| e)
                    .collect()
            };
            let open = scripted(
                tmp.path(),
                &format!(
                    "IFS= read -r handshake\n\
                     {before}\n\
                     IFS= read -r line\n\
                     printf '%s\\n' \"$line\" >> \"$D/prompts.log\"\n\
                     {turn}\n\
                     exit 0"
                ),
            );
            let (session, seen) = harness(
                Box::new(agent_core::claude::ClaudeAdapter::new()),
                open,
                &store,
                &thread,
            );
            session.restore_handoff(undelivered_handoff(&history()).expect("owed"));
            if !before.is_empty() {
                session.reload_session();
                assert!(
                    pump_until(ctx, 10, || session.status().running_turn),
                    "the earlier turn never opened"
                );
            }
            session.send_prompt("first");
            assert!(
                pump_until(ctx, 10, || has(&seen, |e| matches!(
                    e,
                    Event::TurnCompleted {
                        state: TurnState::Completed,
                        ..
                    }
                )) && !session.status().alive),
                "the other turn never completed, or the agent never exited"
            );
            assert!(has(&seen, shown), "the fixture did not play its part");
            assert!(lines(tmp.path().join("prompts.log"))
                .iter()
                .any(|l| l.contains("earlier context")));
            assert!(
                !history()
                    .iter()
                    .any(|e| matches!(e.event, Event::HandoffSeeded { carried: 0, .. })),
                "that turn is not the one that carried it"
            );
            assert_eq!(
                undelivered_handoff(&history()),
                Some(handoff),
                "a reopen still owes it"
            );
        });
    }

    const CLAUDE_INIT: &str = "echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s1\",\"model\":\"m\",\"claude_code_version\":\"2.1.293\"}'";
    const CLAUDE_RESULT: &str =
        "echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false}'";

    /// Claude's prompt-less startup turn completes before the early prompt is read.
    #[test]
    fn an_init_turn_completing_before_the_prompted_one_does_not_spend_the_handoff() {
        early_prompt_then_another_turn_then_exit(
            "",
            &format!("{CLAUDE_INIT}\n{CLAUDE_RESULT}"),
            |e| matches!(e, Event::TurnStarted { .. }),
        );
    }

    /// (a) A background sub-agent's item (it has a parent) arrives in that startup turn: it is
    /// no answer to our prompt.
    #[test]
    fn a_background_childs_item_is_no_answer_to_the_handoff() {
        let child = "echo '{\"type\":\"assistant\",\"uuid\":\"sub1\",\"parent_tool_use_id\":\"toolu_bg\",\"message\":{\"id\":\"m-sub1\",\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":\"toolu_child\",\"name\":\"Read\",\"input\":{\"file_path\":\"/x\"}}]}}'";
        early_prompt_then_another_turn_then_exit(
            "",
            &format!("{CLAUDE_INIT}\n{child}\n{CLAUDE_RESULT}"),
            |e| {
                matches!(
                    e,
                    Event::ItemStarted {
                        parent: Some(_),
                        ..
                    }
                )
            },
        );
    }

    /// (b) A turn Claude runs itself for a finished background task answers and completes while
    /// the handoff is in flight: it is not our prompt's turn.
    #[test]
    fn a_task_notification_turn_does_not_spend_the_handoff() {
        let answer = "echo '{\"type\":\"assistant\",\"uuid\":\"u1\",\"parent_tool_use_id\":null,\"message\":{\"id\":\"m1\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"The task finished.\"}]}}'";
        let result = "echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"origin\":{\"kind\":\"task-notification\",\"producer\":\"session-task\"}}'";
        early_prompt_then_another_turn_then_exit(
            "",
            &format!("{CLAUDE_INIT}\n{answer}\n{result}"),
            |e| matches!(e, Event::ItemStarted { parent: None, kind, .. } if *kind != ItemKind::UserMessage),
        );
    }

    /// A turn already open when the prompt goes out finishes with a top-level answer of its own
    /// (buffered before it read the line) and a successful result; the agent exits before the
    /// next turn would have read the prompt. Claude delivers a line written near a turn's end to
    /// the next turn, so the open one proves nothing.
    #[test]
    fn a_turn_open_when_the_prompt_went_out_does_not_spend_the_handoff() {
        let answer = "echo '{\"type\":\"assistant\",\"uuid\":\"u0\",\"parent_tool_use_id\":null,\"message\":{\"id\":\"m0\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Done with the earlier request.\"}]}}'";
        early_prompt_then_another_turn_then_exit(
            CLAUDE_INIT,
            &format!("{answer}\n{CLAUDE_RESULT}"),
            |e| matches!(e, Event::ItemStarted { parent: None, kind, .. } if *kind != ItemKind::UserMessage),
        );
    }

    #[test]
    fn a_turn_spends_the_handoff_only_once_it_answered() {
        use HandoffTurn::{Open, Waiting};
        use HandoffTurnEnd as E;
        use TurnState::{Completed, Failed, Interrupted};
        let end =
            |in_flight, turn, state, from_task| handoff_turn_end(in_flight, turn, state, from_task);
        let answered = Open { answered: true };
        let silent = Open { answered: false };
        assert_eq!(end(false, answered, Completed, false), E::NotCarried);
        // Its own turn, answered and completed: delivered.
        assert_eq!(end(true, answered, Completed, false), E::Delivered);
        // A turn with no top-level answer (a prompt-less startup turn): not its own.
        assert_eq!(end(true, silent, Completed, false), E::StillInFlight);
        // No turn started since it was sent: a stray result.
        assert_eq!(end(true, Waiting, Completed, false), E::StillInFlight);
        assert_eq!(end(true, Waiting, Failed, false), E::Undelivered);
        // A turn the agent ran itself: never spends it, sent again.
        assert_eq!(end(true, answered, Completed, true), E::Undelivered);
        assert_eq!(end(true, answered, Interrupted, false), E::Undelivered);
        assert_eq!(end(true, silent, Failed, false), E::Undelivered);
    }

    #[test]
    fn a_handoff_carrying_nothing_is_not_stored() {
        let empty = Handoff {
            summary: String::new(),
            fence: "0123456789abcdef0123456789abcdef".into(),
            carried: 0,
            total: 0,
        };
        assert!(seeded_handoff_events(&empty, "“source”").is_empty());
    }

    /// Suspension waits for anything a stopped process would lose: no session id yet, a turn
    /// running, an active provider worker, a delegated worker's process.
    #[test]
    fn a_session_with_anything_going_on_is_not_suspended() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, &tmp.path().to_string_lossy());
            let (session, seen) = harness(
                Box::new(agent_core::claude::ClaudeAdapter::new()),
                idle_claude(tmp.path()),
                &store,
                &thread,
            );
            assert!(!session.suspend_if_idle(), "nothing is running yet");
            session.reload_session();
            assert!(pump_until(ctx, 10, || has(&seen, |e| matches!(
                e,
                Event::TurnCompleted { .. }
            ))));
            // A session id with no prompted turn on it may name no transcript to resume.
            assert_eq!(
                session.inner.suspend_blocker(false),
                Some("no conversation yet to resume")
            );
            session.send_prompt("first");
            assert!(pump_until(ctx, 10, || session.inner.has_conversation.get()
                && !session.status().running_turn));
            assert_eq!(session.inner.suspend_blocker(false), None, "idle now");
            // Codex's own session grants would end unannounced.
            session
                .inner
                .codex_grants
                .borrow_mut()
                .push("Network access".into());
            assert_eq!(
                session.inner.suspend_blocker(false),
                Some("Codex session grants")
            );
            session.inner.codex_grants.borrow_mut().clear();
            // Provider workers live in the agent's process: stopping it would end them, even
            // with no turn running. Only an observed exit lets go.
            let workers = |state| {
                Envelope::new(Event::WorkersUpdated {
                    workers: vec![agent_core::event::WorkerSnapshot {
                        id: "w1".into(),
                        name: None,
                        task: None,
                        state,
                        activity: None,
                        delegation: None,
                    }],
                    waiting_for: Vec::new(),
                })
            };
            session
                .inner
                .emit(workers(agent_core::event::WorkerState::Running));
            assert_eq!(
                session.inner.suspend_blocker(false),
                Some("active provider workers")
            );
            assert!(!session.suspend_if_idle(), "a running worker keeps it up");
            session
                .inner
                .emit(workers(agent_core::event::WorkerState::Stopping));
            assert_eq!(
                session.inner.suspend_blocker(false),
                Some("active provider workers"),
                "a stop in progress is still active"
            );
            session
                .inner
                .emit(workers(agent_core::event::WorkerState::Completed));
            assert_eq!(
                session.inner.suspend_blocker(false),
                None,
                "settled workers let go"
            );
            session.inner.state.borrow_mut().mode = Mode::Bypass;
            assert!(
                session.suspend_if_idle(),
                "an idle Bypass session suspends to save memory"
            );
            assert!(!session.status().alive);
            session.inner.state.borrow_mut().mode = Mode::Ask;
            session.send_prompt("a turn that never ends");
            assert!(!session.suspend_if_idle(), "a turn is running");
            assert!(session.status().alive, "prompt resumed it");
        });
    }

    fn retired(old: &str, new: &str) -> RetiredModel {
        RetiredModel {
            model: old.into(),
            replacement: Replacement {
                model: new.into(),
                display: new.to_uppercase(),
                effort: None,
            },
        }
    }

    fn open_on(model: &str) -> OpenSession {
        OpenSession {
            model: Some(model.into()),
            ..open_session("/bin/true", Vec::new(), "/")
        }
    }

    /// Claude on a model server refuses a live `set_model` to an id it does not know, and its own
    /// model names were bound to the old model: a model change restarts it on the new model
    /// (resuming the session), bound again. Elsewhere the change stays a live `set_model`.
    #[test]
    fn a_model_change_on_a_model_server_restarts_on_the_new_model() {
        in_loop(|_| {
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let log: Log = Rc::default();
            let (sink, seen) = make_sink();
            let session = ChatSession::with_env(
                FakeAdapter::boxed(Driver::Claude, &log),
                open_on("qwen3.5:4b"),
                store.clone(),
                thread,
                sink,
                Err(None),
                LaunchEnv {
                    env: vec![(
                        "ANTHROPIC_DEFAULT_HAIKU_MODEL".into(),
                        agent_core::provider::THREAD_MODEL.into(),
                    )],
                    unset: Vec::new(),
                },
            );
            session.inner.state.borrow_mut().native_id = Some("native-1".into());
            session.switch(Driver::Claude, Some("qwen3.5:9b".into()), None);
            assert!(
                !log.borrow()
                    .iter()
                    .any(|c| matches!(c, Command::SetModel { .. })),
                "no live set_model"
            );
            assert_eq!(
                session.inner.open.borrow().model.as_deref(),
                Some("qwen3.5:9b")
            );
            assert_eq!(
                session.inner.open.borrow().resume.as_deref(),
                Some("native-1")
            );
            assert!(session
                .launch_spec()
                .env
                .contains(&("ANTHROPIC_DEFAULT_HAIKU_MODEL".into(), "qwen3.5:9b".into())));
            assert!(has(
                &seen,
                |e| matches!(e, Event::ModelChangeRequested { model }
                if model == "qwen3.5:9b")
            ));

            // The vendor's Claude keeps its live switch.
            let thread = fresh(&store, "/w");
            let log: Log = Rc::default();
            let (session, _) = harness(
                FakeAdapter::boxed(Driver::Claude, &log),
                open_on("claude-sonnet-5-5"),
                &store,
                &thread,
            );
            session.switch(Driver::Claude, Some("claude-opus-5-5".into()), None);
            assert!(log.borrow().iter().any(
                |c| matches!(c, Command::SetModel { model, .. } if model == "claude-opus-5-5")
            ));
        });
    }

    #[test]
    fn a_prompt_on_a_retired_model_first_moves_to_its_replacement_and_says_so() {
        in_loop(|_| {
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let log: Log = Rc::default();
            let (session, seen) = harness(
                FakeAdapter::boxed(Driver::Claude, &log),
                open_on("claude-sonnet-3-7"),
                &store,
                &thread,
            );
            session.set_retired(Some(retired("claude-sonnet-3-7", "sonnet")));
            session.send_prompt("hello");
            let cmds = log.borrow().clone();
            let set = cmds
                .iter()
                .position(|c| matches!(c, Command::SetModel { model, .. } if model == "sonnet"))
                .expect("the replacement was set");
            let prompt = cmds
                .iter()
                .position(|c| matches!(c, Command::Prompt { .. }))
                .expect("the prompt was sent");
            assert!(set < prompt, "the turn must not start on the dead model");
            assert!(has(&seen, |e| matches!(e, Event::Notice { text }
                if text == "Continued on SONNET (claude-sonnet-3-7 was retired)")));
            // What a reopened thread resumes on is the replacement (an alias), not the dead id.
            session.inner.emit(Envelope::new(Event::ModelChanged {
                model: "sonnet".into(),
            }));
            let pt = store.provider_threads(&thread).expect("pts");
            assert_eq!(pt[0].model, "sonnet");
            // Asked once: the next prompt does not repeat it.
            let before = log.borrow().len();
            session.send_prompt("again");
            assert_eq!(log.borrow().len(), before + 1, "just the prompt");
        });
    }

    #[test]
    fn choosing_a_model_yourself_settles_the_retired_question() {
        in_loop(|_| {
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let log: Log = Rc::default();
            let (session, seen) = harness(
                FakeAdapter::boxed(Driver::Claude, &log),
                open_on("old"),
                &store,
                &thread,
            );
            session.set_retired(Some(retired("old", "sonnet")));
            session.switch(Driver::Claude, Some("opus".into()), None);
            session.send_prompt("hi");
            assert!(!log
                .borrow()
                .iter()
                .any(|c| matches!(c, Command::SetModel { model, .. } if model == "sonnet")));
            assert!(!has(&seen, |e| matches!(e, Event::Notice { text }
                if text.contains("was retired"))));
        });
    }

    #[test]
    fn an_agy_resume_after_a_retirement_never_carries_the_retired_model() {
        in_loop(|_| {
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (sink, _seen) = make_sink();
            let mut open = open_on("gemini-2-pro-high");
            open.resume = Some("conv-1".into());
            let session = ChatSession::new(
                Box::new(AgyAdapter::new("agy")),
                open,
                store,
                thread,
                sink,
                None,
            );
            session.set_retired(Some(retired("gemini-2-pro-high", "gemini-4-pro-high")));
            session.send_prompt("hello");
            // The restart put the replacement on argv and kept the conversation.
            let argv = session.launch_spec().argv;
            assert!(argv.iter().any(|a| a == "gemini-4-pro-high"), "{argv:?}");
            assert!(
                !argv.iter().any(|a| a.contains("gemini-2-pro")),
                "the retired model is still on argv: {argv:?}"
            );
            assert!(argv.iter().any(|a| a == "conv-1"), "{argv:?}");
        });
    }

    #[test]
    fn hook_flag_and_socket_env_come_from_one_value() {
        in_loop(|ctx| {
            // Handle present: flag on, both env vars exported and non-blank, same socket.
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (sink, seen) = make_sink();
            let handle = ApprovalHandle::bind(
                &tmp.path().join("rt"),
                "t1",
                tmp.path(),
                Mode::Ask,
                Duration::from_secs(30),
            )
            .expect("bind");
            let open = OpenSession {
                approval_hook: false, // the session must not trust the caller's value
                forced_permissive: false,
                delegation: None,
                ..fake_agy(tmp.path())
            };
            let session = ChatSession::new(
                Box::new(AgyAdapter::new("agy")),
                open,
                store,
                thread,
                sink,
                Some(handle.clone()),
            );
            let spec = session.launch_spec();
            assert!(spec
                .argv
                .iter()
                .any(|a| a == "--dangerously-skip-permissions"));
            let env: std::collections::HashMap<_, _> = spec.env.iter().cloned().collect();
            let socket = env
                .get("AGENT_TERMINAL_APPROVAL_SOCKET")
                .expect("socket var");
            assert!(!socket.trim().is_empty());
            assert_eq!(Path::new(socket), handle.socket_path());
            assert!(Path::new(socket).exists(), "listening");
            let hook = env.get("AGENT_TERMINAL_HOOK_BIN").expect("hook bin var");
            assert!(Path::new(hook).is_absolute());
            assert!(
                !has(&seen, |e| matches!(e, Event::Notice { .. })),
                "no hook notice"
            );
            assert_eq!(session.status().mode, Mode::Ask);

            // The spawned process really got them.
            session.send_prompt("go");
            assert!(pump_until(ctx, 15, || exited_count(&seen) == 1));
            assert_eq!(
                lines(tmp.path().join("sock.log")),
                std::slice::from_ref(socket)
            );
            assert_eq!(
                lines(tmp.path().join("hookbin.log")),
                std::slice::from_ref(hook)
            );
            assert!(
                lines(tmp.path().join("args.log"))[0].contains("--dangerously-skip-permissions")
            );
            drop(session);

            // No handle: no env, and agy runs forced (the skip flag alone, said so).
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (sink, seen) = make_sink();
            let open = OpenSession {
                approval_hook: true, // ignored: there is no socket to export
                forced_permissive: false,
                delegation: None,
                ..fake_agy(tmp.path())
            };
            let session = ChatSession::new(
                Box::new(AgyAdapter::new("agy")),
                open,
                store,
                thread,
                sink,
                None,
            );
            let spec = session.launch_spec();
            assert!(spec.env.is_empty());
            assert!(spec
                .argv
                .iter()
                .any(|a| a == "--dangerously-skip-permissions"));
            assert!(!spec.argv.iter().any(|a| a == "--mode"));
            assert!(has(&seen, |e| matches!(
                e,
                Event::PermissionsForced { reason: Some(_) }
            )));
            session.send_prompt("go");
            assert!(pump_until(ctx, 15, || exited_count(&seen) == 1));
            assert_eq!(lines(tmp.path().join("sock.log")), ["unset"]);
            assert_eq!(lines(tmp.path().join("hookbin.log")), ["unset"]);
        });
    }

    /// A proof that was `Ok` when the socket was bound does not vouch for a later process: a hook
    /// file planted after it (here a workspace plugin hook) is caught by the fresh check every
    /// hooked agy start runs, and that process starts without the app's socket, forced into
    /// dangerous permissive mode and said so.
    #[test]
    fn a_hook_planted_after_the_proof_forces_the_next_agy_start() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let home = tempfile::tempdir().expect("home");
            let config = home.path().join(".gemini/config");
            std::fs::create_dir_all(&config).expect("mkdir");
            std::fs::write(
                config.join("hooks.json"),
                crate::hook_config::install_entry_json(),
            )
            .expect("hook");
            let env = LaunchEnv {
                env: vec![("HOME".into(), home.path().to_string_lossy().into_owned())],
                unset: crate::hook_config::CONFIG_REDIRECT_VARS
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            };
            let target = crate::hook_config::HookTarget::new(&env, Some(tmp.path().to_path_buf()));
            assert_eq!(
                crate::hook_config::check_target(&target),
                Ok(()),
                "proof Ok"
            );
            set_test_hook_check(std::sync::Arc::new(crate::hook_config::check_target));
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, &tmp.path().to_string_lossy());
            let (sink, seen) = make_sink();
            let handle = ApprovalHandle::bind(
                &tmp.path().join("rt"),
                "t1",
                tmp.path(),
                Mode::Ask,
                Duration::from_secs(30),
            )
            .expect("bind");
            let session = ChatSession::with_env(
                Box::new(AgyAdapter::new("agy")),
                fake_agy(tmp.path()),
                store,
                thread,
                sink,
                Ok(handle),
                env,
            );
            session.send_prompt("go");
            assert!(pump_until(ctx, 15, || exited_count(&seen) == 1));
            let args = lines(tmp.path().join("args.log"));
            assert!(
                args[0].contains("--dangerously-skip-permissions"),
                "{args:?}"
            );

            // Planted after the proof, before the next start (agy restarts for the next prompt).
            let planted = tmp.path().join(".agents/plugins/p/hooks.json");
            std::fs::create_dir_all(planted.parent().expect("parent")).expect("mkdir");
            std::fs::write(&planted, crate::hook_config::install_entry_json()).expect("plant");
            session.send_prompt("again");
            assert!(pump_until(ctx, 15, || exited_count(&seen) == 2));
            let args = lines(tmp.path().join("args.log"));
            assert_eq!(args.len(), 2, "{args:?}");
            assert!(!args[1].split(' ').any(|w| w == "--mode"), "{args:?}");
            assert_eq!(lines(tmp.path().join("sock.log"))[1], "unset");
            assert!(has(&seen, |e| matches!(
                e,
                Event::Notice { text } if text.contains(".agents/plugins/p/hooks.json")
            )));
            assert!(has(&seen, |e| matches!(
                e,
                Event::PermissionsForced { reason: Some(_) }
            )));
            assert_eq!(session.status().mode, Mode::Ask);
        });
    }

    /// A start waiting on its proof holds what is written to it, then writes it in order; a
    /// failed proof still delivers the prompt, to the hookless process.
    #[test]
    fn a_start_waiting_on_its_hook_proof_holds_the_prompt() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (release, wait) = std::sync::mpsc::channel::<()>();
            let wait = std::sync::Mutex::new(wait);
            set_test_hook_check(std::sync::Arc::new(move |_| {
                let _ = wait
                    .lock()
                    .expect("lock")
                    .recv_timeout(Duration::from_secs(10));
                Err("planted for the test".to_owned())
            }));
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (sink, seen) = make_sink();
            let handle = ApprovalHandle::bind(
                &tmp.path().join("rt"),
                "t1",
                tmp.path(),
                Mode::Ask,
                Duration::from_secs(30),
            )
            .expect("bind");
            let session = ChatSession::new(
                Box::new(AgyAdapter::new("agy")),
                fake_agy(tmp.path()),
                store,
                thread,
                sink,
                Some(handle),
            );
            session.send_prompt("go");
            assert!(!pump_until(ctx, 1, || tmp.path().join("args.log").exists()));
            assert!(
                session.inner.proc.borrow().is_none(),
                "nothing spawns unproven"
            );
            release.send(()).expect("release");
            assert!(pump_until(ctx, 15, || exited_count(&seen) == 1));
            assert_eq!(lines(tmp.path().join("sock.log")), ["unset"]);
            assert!(has(&seen, |e| matches!(
                e,
                Event::PermissionsForced { reason: Some(_) }
            )));
            assert!(has(&seen, |e| matches!(
                e,
                Event::TurnCompleted {
                    state: TurnState::Completed,
                    ..
                }
            )));
        });
    }

    const REFUSED_NOTICE: &str = "checked again just before it started";

    /// A session whose sink runs `on_refusal` (once) when the refused-proof notice arrives, with
    /// the session's inner state; the first hook check fails, later ones wait for `release`.
    fn refusal_reentry(
        on_refusal: impl Fn(&Rc<Inner>) + 'static,
    ) -> (
        tempfile::TempDir,
        Rc<ChatSession>,
        Seen,
        std::sync::mpsc::Sender<()>,
    ) {
        let tmp = tempfile::tempdir().expect("tmp");
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let wait = std::sync::Mutex::new(wait);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        set_test_hook_check(std::sync::Arc::new(move |_| {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                return Err("refused for the test".to_owned());
            }
            let _ = wait
                .lock()
                .expect("lock")
                .recv_timeout(Duration::from_secs(10));
            Ok(())
        }));
        let slot: Rc<RefCell<Option<std::rc::Weak<Inner>>>> = Rc::default();
        let seen: Seen = Rc::default();
        let fired = Cell::new(false);
        let sink: EnvelopeSink = {
            let (slot, seen) = (slot.clone(), seen.clone());
            Rc::new(move |e: &Envelope| {
                seen.borrow_mut().push(e.clone());
                let refusal =
                    matches!(&e.event, Event::Notice { text } if text.contains(REFUSED_NOTICE));
                if refusal && !fired.replace(true) {
                    let inner = slot.borrow().as_ref().and_then(std::rc::Weak::upgrade);
                    if let Some(inner) = inner {
                        on_refusal(&inner);
                    }
                }
            })
        };
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, "/w");
        let handle = ApprovalHandle::bind(
            &tmp.path().join("rt"),
            "t1",
            tmp.path(),
            Mode::Ask,
            Duration::from_secs(30),
        )
        .expect("bind");
        let session = ChatSession::new(
            Box::new(AgyAdapter::new("agy")),
            fake_agy(tmp.path()),
            store,
            thread,
            sink,
            Some(handle),
        );
        *slot.borrow_mut() = Some(Rc::downgrade(&session.inner));
        (tmp, session, seen, release)
    }

    /// A sink that stops the session while the refused proof is being said: nothing spawns.
    #[test]
    fn a_stop_during_the_refused_hook_notice_spawns_nothing() {
        in_loop(|ctx| {
            let (tmp, session, seen, release) = refusal_reentry(|inner| inner.stop_current());
            session.send_prompt("go");
            assert!(pump_until(ctx, 10, || has(&seen, |e| matches!(
                e,
                Event::Notice { text } if text.contains(REFUSED_NOTICE)
            ))));
            assert!(!pump_until(ctx, 1, || tmp.path().join("args.log").exists()));
            assert!(session.inner.proc.borrow().is_none(), "nothing spawned");
            assert!(!session.status().alive);
            drop(release);
        });
    }

    /// A sink that replaces the start with a hooked one whose own proof is still out: the
    /// refused start spawns nothing, and nothing gets the skip flag before that proof is in.
    #[test]
    fn a_replacement_during_the_refused_hook_notice_waits_for_its_own_proof() {
        in_loop(|ctx| {
            let rt = tempfile::tempdir().expect("rt");
            let replacement = ApprovalHandle::bind(
                &rt.path().join("rt"),
                "t2",
                rt.path(),
                Mode::Ask,
                Duration::from_secs(30),
            )
            .expect("bind");
            let (tmp, session, seen, release) = refusal_reentry(move |inner| {
                // A hooked agy in Ask (Plan never takes the flag), like a fresh switch to it.
                inner.stop_current();
                *inner.approval.borrow_mut() = Some(replacement.clone());
                inner.open.borrow_mut().mode = Mode::Ask;
                inner.state.borrow_mut().mode = Mode::Ask;
                inner.start_process();
            });
            session.send_prompt("go");
            assert!(pump_until(ctx, 10, || has(&seen, |e| matches!(
                e,
                Event::Notice { text } if text.contains(REFUSED_NOTICE)
            ))));
            assert!(!pump_until(ctx, 1, || tmp.path().join("args.log").exists()));
            assert!(session.inner.proc.borrow().is_none(), "A spawned nothing");
            assert!(
                session.inner.starting.borrow().is_some(),
                "B still waits on its proof"
            );
            // B's proof comes in: B alone spawns, with the flag it was proven for.
            release.send(()).expect("release");
            assert!(pump_until(ctx, 10, || tmp.path().join("args.log").exists()));
            assert!(pump_until(ctx, 10, || !lines(tmp.path().join("args.log")).is_empty()));
            let args = lines(tmp.path().join("args.log"));
            assert_eq!(args.len(), 1, "{args:?}");
            assert!(
                args[0].contains("--dangerously-skip-permissions"),
                "{args:?}"
            );
        });
    }

    #[test]
    fn unsupported_commands_become_error_envelopes() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (session, seen) = harness(
                Box::new(AgyAdapter::new("agy")),
                fake_agy(tmp.path()),
                &store,
                &thread,
            );
            session.respond_approval("r1", Decision::Allow);
            assert!(has(
                &seen,
                |e| matches!(e, Event::Error { message } if message.contains("not supported"))
            ));
            assert!(
                !has(&seen, |e| matches!(e, Event::ApprovalResolved { .. })),
                "a refused answer leaves the card open"
            );

            let id = session.control(Control::McpStatus);
            assert_eq!(id, "ctl-1");
            assert_eq!(session.control(Control::ContextUsage), "ctl-2");
            assert!(seen.borrow().iter().any(|e| {
                e.request.as_deref() == Some("ctl-1")
                    && matches!(e.event, Event::ControlResult { error: Some(_), .. })
            }));
            // Let the replay process finish so the test does not leave one behind.
            drop(session);
            let _ = ctx;
        });
    }

    #[test]
    fn a_stop_the_app_asked_for_is_never_reported_as_a_crash() {
        // The live bug: switching an idle Claude thread to agy showed "Turn failed: The agent
        // exited unexpectedly" (Claude's `init` had opened a turn).
        let mut adapter = agent_core::claude::ClaudeAdapter::new();
        adapter.feed(
            r#"{"type":"system","subtype":"init","session_id":"s1","model":"opus","cwd":"/w"}"#,
        );
        let mut envs = adapter.on_exit(None);
        assert!(envs.iter().any(|e| matches!(
            e.event,
            Event::TurnCompleted {
                state: TurnState::Failed,
                ..
            }
        )));
        envs.iter_mut().for_each(as_deliberate_stop);
        for e in &envs {
            match &e.event {
                Event::SessionExited { expected, .. } => assert!(*expected),
                Event::TurnCompleted { state, error, .. } => {
                    assert_eq!(*state, TurnState::Interrupted);
                    assert!(error.is_none());
                }
                _ => {}
            }
        }
    }

    #[test]
    fn an_answer_the_adapter_accepts_resolves_the_card() {
        // Claude never acknowledges an answer: without this the card sits at "Allow…" for good.
        in_loop(|_| {
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let log: Log = Rc::default();
            let (session, seen) = harness(
                FakeAdapter::boxed(Driver::Claude, &log),
                open_on("opus"),
                &store,
                &thread,
            );
            // No card was seen for "r1", so there is nothing a rule could keep: "Allow for
            // session" resolves as a plain Allow (never a claim of a rule that does not exist).
            session.respond_approval("r1", Decision::AllowForSession);
            assert!(seen.borrow().iter().any(|e| {
                e.request.as_deref() == Some("r1")
                    && matches!(
                        e.event,
                        Event::ApprovalResolved {
                            decision: Decision::Allow
                        }
                    )
            }));
            assert!(has(
                &seen,
                |e| matches!(e, Event::Notice { text } if text.starts_with("Allowed once"))
            ));
        });
    }

    #[test]
    fn same_driver_agy_model_switch_restarts_and_resumes() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (session, seen) = harness(
                Box::new(AgyAdapter::new("agy")),
                fake_agy(tmp.path()),
                &store,
                &thread,
            );
            session.send_prompt("hi");
            assert!(pump_until(ctx, 15, || exited_count(&seen) >= 1));
            session.switch(Driver::Agy, Some("gemini-flash".into()), None);
            assert!(has(
                &seen,
                |e| matches!(e, Event::ModelChangeRequested { model } if model == "gemini-flash")
            ));
            assert_eq!(
                session.status().pending_model.as_deref(),
                Some("gemini-flash")
            );
            session.send_prompt("again");
            assert!(pump_until(ctx, 15, || exited_count(&seen) >= 3));
            assert_eq!(session.status().model.as_deref(), Some("gemini-flash"));
            assert_eq!(session.status().pending_model, None);
            let args = lines(tmp.path().join("args.log"));
            let last = args.last().expect("args");
            assert!(last.contains("--model gemini-flash"), "{args:?}");
            assert!(
                last.contains(&format!("--conversation {CONVERSATION}")),
                "{args:?}"
            );
        });
    }

    // ---- handoff ----

    type Log = Rc<RefCell<Vec<Command>>>;

    /// An adapter whose process is `cat` and which records every command it is asked to encode.
    struct FakeAdapter {
        driver: Driver,
        caps: Capabilities,
        log: Log,
        /// `encode(SetModel)` answers Unsupported (an adapter that cannot restart itself).
        refuse_set_model: bool,
        /// `on_exit` reports a turn that was still running, as a real adapter does mid-turn.
        open_turn: bool,
        /// Its binary does not exist: spawning it fails.
        unspawnable: bool,
        write_commands: bool,
        refuse_steer: bool,
    }

    impl FakeAdapter {
        fn boxed(driver: Driver, log: &Log) -> Box<dyn Adapter> {
            Self::unboxed(driver, log)
        }

        fn refusing_set_model(driver: Driver, log: &Log) -> Box<dyn Adapter> {
            Box::new(Self {
                refuse_set_model: true,
                ..*Self::unboxed(driver, log)
            })
        }

        fn unboxed(driver: Driver, log: &Log) -> Box<Self> {
            Box::new(Self {
                driver,
                caps: Capabilities::of(driver),
                log: log.clone(),
                refuse_set_model: false,
                open_turn: false,
                unspawnable: false,
                write_commands: false,
                refuse_steer: false,
            })
        }

        /// [`Self::boxed`], as a plain `fn` pointer.
        fn unboxed_dyn(driver: Driver, log: &Log) -> Box<dyn Adapter> {
            Self::unboxed(driver, log)
        }

        fn unspawnable(driver: Driver, log: &Log) -> Box<dyn Adapter> {
            Box::new(Self {
                unspawnable: true,
                ..*Self::unboxed(driver, log)
            })
        }

        fn with_open_turn(driver: Driver, log: &Log) -> Box<dyn Adapter> {
            Box::new(Self {
                open_turn: true,
                ..*Self::unboxed(driver, log)
            })
        }

        fn writing_with_open_turn(driver: Driver, log: &Log) -> Box<dyn Adapter> {
            Box::new(Self {
                open_turn: true,
                write_commands: true,
                ..*Self::unboxed(driver, log)
            })
        }
    }

    impl Adapter for FakeAdapter {
        fn driver(&self) -> Driver {
            self.driver
        }
        fn capabilities(&self) -> &Capabilities {
            &self.caps
        }
        fn prompt_starts_turn(&self, text: &str) -> bool {
            !text.trim().starts_with('/')
        }
        fn argv(&self, _: &OpenSession) -> Vec<String> {
            if self.unspawnable {
                return vec!["/nonexistent/agent-terminal-test-agent".into()];
            }
            vec!["/bin/cat".into()]
        }
        fn handshake(&mut self) -> Vec<String> {
            Vec::new()
        }
        fn encode(&mut self, command: Command) -> Result<Vec<Action>, AdapterError> {
            let refuse = self.refuse_set_model && matches!(command, Command::SetModel { .. });
            let refuse_steer = self.refuse_steer && matches!(command, Command::Steer { .. });
            let lines = self
                .write_commands
                .then(|| vec![serde_json::to_string(&command).expect("command")]);
            self.log.borrow_mut().push(command);
            if refuse {
                return Err(AdapterError::Unsupported("set model"));
            }
            if refuse_steer {
                return Err(AdapterError::Unsupported("steer"));
            }
            Ok(lines.map(Action::Write).into_iter().collect())
        }
        fn feed(&mut self, line: &str) -> Vec<Envelope> {
            if self.write_commands {
                if let Ok(Command::Prompt { text, .. }) = serde_json::from_str(line) {
                    return vec![Envelope::new(Event::Notice { text })];
                }
            }
            Vec::new()
        }
        fn feed_stderr(&mut self, _: &str) -> Vec<Envelope> {
            Vec::new()
        }
        fn feed_side(&mut self, _: &str, _: &str, _: bool) -> Vec<Envelope> {
            Vec::new()
        }
        fn on_exit(&mut self, code: Option<i32>) -> Vec<Envelope> {
            let mut out = Vec::new();
            if self.open_turn {
                out.push(Envelope::new(Event::TurnCompleted {
                    state: TurnState::Failed,
                    usage: None,
                    cost_usd: None,
                    error: Some("the agent exited mid-turn".into()),
                    model: None,
                    billing: None,
                }));
            }
            out.push(Envelope::new(Event::SessionExited {
                code,
                expected: true,
            }));
            out
        }
    }

    /// An agent that stops reading its stdin but stays up never answers: the turn ends as failed,
    /// and a late report from a start that is gone changes nothing.
    #[test]
    fn a_failed_write_ends_the_turn_and_a_late_one_changes_nothing() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, &tmp.path().to_string_lossy());
            let (session, seen) = harness(
                Box::new(agent_core::claude::ClaudeAdapter::new()),
                scripted(tmp.path(), "exec 0<&-; : > \"$D/closed\"; exec sleep 30"),
                &store,
                &thread,
            );
            session.inner.ensure_alive();
            assert!(pump_until(ctx, 10, || tmp.path().join("closed").exists()));
            let old = session.inner.generation.get();
            session.send_prompt("never read");
            assert!(session.status().running_turn);
            assert!(pump_until(ctx, 10, || !session.status().alive));
            assert!(!session.status().running_turn);
            assert!(has(&seen, |e| matches!(
                e,
                Event::TurnCompleted { state: TurnState::Failed, error: Some(why), .. }
                    if why.contains("Could not send")
            )));
            assert!(has(&seen, |e| matches!(e, Event::Error { .. })));

            session.inner.ensure_alive();
            session.inner.state.borrow_mut().running_turn = true;
            let count = seen.borrow().len();
            session.inner.on_write_failed(old, "late");
            assert!(session.status().alive);
            assert!(session.status().running_turn);
            assert_eq!(seen.borrow().len(), count);
        });
    }

    /// A credential split anywhere across two deltas never reaches the view, which ends up with
    /// the text the store keeps.
    #[test]
    fn a_secret_split_across_deltas_never_reaches_the_view() {
        in_loop(|_| {
            const SECRET: &str = "ghp_0123456789abcdefghijABCDEFGHIJ012345";
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let log: Log = Rc::default();
            let (session, seen) = harness(
                FakeAdapter::boxed(Driver::Claude, &log),
                open_on("sonnet"),
                &store,
                &thread,
            );
            let whole = format!("the key is {SECRET} and more");
            let text = |env: &Envelope| match &env.event {
                Event::ContentDelta { text, .. } => Some(text.clone()),
                _ => None,
            };
            for at in 0..=whole.len() {
                let item = format!("item-{at}");
                seen.borrow_mut().clear();
                for chunk in [&whole[..at], &whole[at..]] {
                    session
                        .inner
                        .emit(Envelope::delta(item.clone(), StreamKind::Assistant, chunk));
                }
                session.inner.emit(
                    Envelope::new(Event::ItemCompleted {
                        status: ItemStatus::Completed,
                        output: None,
                        error: None,
                    })
                    .item(item.clone()),
                );
                let shown: String = seen.borrow().iter().filter_map(text).collect();
                assert!(!shown.contains(&SECRET[..12]), "split at {at}: {shown}");
                assert!(
                    seen.borrow().iter().all(|e| !serde_json::to_string(e)
                        .expect("json")
                        .contains(&SECRET[..12])),
                    "split at {at}"
                );
                assert_eq!(shown, agent_core::redact::redact(&whole), "split at {at}");
                let stored: String = store
                    .events(&thread, None, usize::MAX)
                    .expect("events")
                    .iter()
                    .filter(|(_, e)| e.item.as_deref() == Some(item.as_str()))
                    .filter_map(|(_, e)| text(e))
                    .collect();
                assert_eq!(shown, stored, "split at {at}");
            }
        });
    }

    /// A reply too long to read is a lost one: the turn it would have ended fails, and the next
    /// message starts a fresh process on the same session.
    #[test]
    fn a_reply_over_the_line_cap_fails_the_turn_and_the_next_message_starts_afresh() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, &tmp.path().to_string_lossy());
            let body = format!(
                "IFS= read -r handshake\n\
                 IFS= read -r prompt\n\
                 [ \"$(wc -l < \"$D/args.log\")\" -gt 1 ] && exec sleep 30\n\
                 echo '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s1\",\"model\":\"m\"}}'\n\
                 head -c {} /dev/zero | tr '\\0' a; echo\n\
                 exec sleep 30",
                MAX_AGENT_LINE_BYTES + 1
            );
            let (session, seen) = harness(
                Box::new(agent_core::claude::ClaudeAdapter::new()),
                scripted(tmp.path(), &body),
                &store,
                &thread,
            );
            session.send_prompt("first");
            assert!(pump_until(ctx, 60, || !session.status().alive));
            assert!(!session.status().running_turn);
            assert!(has(&seen, |e| matches!(
                e,
                Event::TurnCompleted { state: TurnState::Failed, error: Some(why), .. }
                    if why.contains("MiB")
            )));
            session.send_prompt("second");
            let log = tmp.path().join("args.log");
            assert!(pump_until(ctx, 10, || lines(log.clone()).len() == 2));
            assert!(lines(log.clone())[1].contains("s1"), "not resumed");
            assert!(session.status().alive);
            assert!(session.status().running_turn);
        });
    }

    /// A lost line costs an idle agent that has started nothing but a notice; one still starting
    /// may have lost the answer it waits for, so it is stopped.
    #[test]
    fn a_lost_line_stops_an_agent_only_while_something_waits_for_it() {
        in_loop(|_| {
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let log: Log = Rc::default();
            let (session, seen) = harness(
                FakeAdapter::boxed(Driver::Claude, &log),
                open_on("sonnet"),
                &store,
                &thread,
            );
            session.inner.ensure_alive();
            session.inner.mark_up();
            session.inner.on_frame_lost(session.inner.generation.get());
            assert!(session.status().alive);
            assert!(has(&seen, |e| matches!(e, Event::Notice { .. })));
            session.inner.reported.set(false);
            session.inner.on_frame_lost(session.inner.generation.get());
            assert!(!session.status().alive);
            assert!(has(&seen, |e| matches!(e, Event::Error { .. })));
        });
    }

    #[test]
    fn shutdown_persists_an_interrupted_turn_and_the_exit() {
        in_loop(|_| {
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let log: Log = Rc::default();
            let (session, seen) = harness(
                FakeAdapter::with_open_turn(Driver::Claude, &log),
                open_on("sonnet"),
                &store,
                &thread,
            );
            session.send_prompt("hello");
            session.shutdown(false);
            let stored = store.events(&thread, None, 1000).expect("events");
            let completed: Vec<_> = stored
                .iter()
                .filter_map(|(_, e)| match &e.event {
                    Event::TurnCompleted { state, error, .. } => Some((*state, error.clone())),
                    _ => None,
                })
                .collect();
            assert_eq!(completed, vec![(TurnState::Interrupted, None)]);
            assert!(stored
                .iter()
                .any(|(_, e)| matches!(e.event, Event::SessionExited { .. })));
            assert!(has(&seen, |e| matches!(e, Event::SessionExited { .. })));
            assert!(!session.status().alive && !session.status().running_turn);
            // A second call finds nothing to stop and writes nothing more.
            let before = store.events(&thread, None, 1000).expect("events").len();
            session.shutdown(false);
            let after = store.events(&thread, None, 1000).expect("events").len();
            assert_eq!(before, after);
        });
    }

    fn unread_after_shutdown(keep_read: bool, read_first: bool) -> bool {
        let mut unread = false;
        in_loop(|_| {
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let log: Log = Rc::default();
            let (session, _seen) = harness(
                FakeAdapter::boxed(Driver::Claude, &log),
                open_on("sonnet"),
                &store,
                &thread,
            );
            if read_first {
                store.mark_read(&thread).expect("read");
            }
            session.shutdown(keep_read);
            let all = store.list_threads(true).expect("list");
            unread = all.iter().find(|t| t.id == thread).expect("thread").unread;
        });
        unread
    }

    #[test]
    fn shutdown_leaves_a_read_thread_read_and_an_unread_one_unread() {
        // Without keep_read the closing events make a read thread unread (the bug).
        assert!(unread_after_shutdown(false, true));
        assert!(!unread_after_shutdown(true, true));
        // Unread before: the caller passes keep_read false, and it stays unread.
        assert!(unread_after_shutdown(false, false));
    }

    /// An adapter over `cat` whose outbox writes a line on every prompt and, when it sees that
    /// line come back on stdout, another one: what Codex's queued prompts and replies need.
    struct OutboxAdapter {
        caps: Capabilities,
        outbox: agent_core::adapter::Outbox,
    }

    impl Adapter for OutboxAdapter {
        fn driver(&self) -> Driver {
            Driver::Codex
        }
        fn capabilities(&self) -> &Capabilities {
            &self.caps
        }
        fn argv(&self, _: &OpenSession) -> Vec<String> {
            vec!["/bin/cat".into()]
        }
        fn handshake(&mut self) -> Vec<String> {
            Vec::new()
        }
        fn encode(&mut self, command: Command) -> Result<Vec<Action>, AdapterError> {
            if matches!(command, Command::Prompt { .. }) {
                self.outbox
                    .actions
                    .push(Action::Write(vec!["from-encode".into()]));
                self.outbox.events.push(Envelope::new(Event::Notice {
                    text: "evt-encode".into(),
                }));
            }
            Ok(Vec::new())
        }
        fn feed(&mut self, line: &str) -> Vec<Envelope> {
            if line == "from-encode" {
                self.outbox
                    .actions
                    .push(Action::Write(vec!["from-feed".into()]));
            }
            vec![Envelope::new(Event::Notice {
                text: format!("fed:{line}"),
            })]
        }
        fn feed_stderr(&mut self, _: &str) -> Vec<Envelope> {
            Vec::new()
        }
        fn feed_side(&mut self, _: &str, _: &str, _: bool) -> Vec<Envelope> {
            Vec::new()
        }
        fn on_exit(&mut self, _: Option<i32>) -> Vec<Envelope> {
            Vec::new()
        }
        fn drain_outbox(&mut self) -> agent_core::adapter::Outbox {
            std::mem::take(&mut self.outbox)
        }
    }

    #[test]
    fn the_adapters_outbox_is_executed_and_dispatched_after_encode_and_feed() {
        in_loop(|ctx| {
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (session, seen) = harness(
                Box::new(OutboxAdapter {
                    caps: Capabilities::codex(),
                    outbox: agent_core::adapter::Outbox::default(),
                }),
                open_session("unused", Vec::new(), "/"),
                &store,
                &thread,
            );
            session.send_prompt("hello");
            let notice = |want: &str| {
                has(
                    &seen,
                    |e| matches!(e, Event::Notice { text } if text == want),
                )
            };
            // The encode's outbox event is dispatched at once; its write reaches `cat`, which
            // echoes it back through `feed`, whose own outbox write is then carried out too.
            assert!(notice("evt-encode"));
            assert!(
                pump_until(ctx, 10, || notice("fed:from-feed")),
                "the write queued by a feed never reached the process"
            );
            assert!(notice("fed:from-encode"));
        });
    }

    fn launch_of(adapter: Box<dyn Adapter>) -> Result<AgentLaunch, String> {
        Ok(AgentLaunch {
            server: None,
            free: false,
            profile: None,
            adapter,
            program: "unused".into(),
            extra_args: Vec::new(),
            default_model: None,
            default_effort: None,
            env: LaunchEnv::default(),
            approval: Err(None),
        })
    }

    /// A switch to an agent on a model server with no model named and none known is refused: it
    /// would start on its CLI's own setting, a vendor model. Named, it goes ahead.
    #[test]
    fn a_switch_to_a_model_server_with_no_model_is_refused() {
        in_loop(|_| {
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let log: Log = Rc::default();
            let (session, seen) = harness(
                FakeAdapter::boxed(Driver::Agy, &log),
                open_session("/usr/bin/agy", Vec::new(), "/"),
                &store,
                &thread,
            );
            let codex_log = log;
            session.set_adapter_factory(Rc::new(move |d, _| {
                let launch = agent_core::provider::ModelProvider::new(
                    agent_core::provider::ProviderKind::Ollama,
                )
                .launch(Driver::Codex, None)
                .unwrap();
                Ok(AgentLaunch {
                    server: None,
                    free: false,
                    profile: None,
                    adapter: FakeAdapter::boxed(d, &codex_log),
                    program: "/bin/true".into(),
                    extra_args: launch.args,
                    default_model: None,
                    default_effort: None,
                    env: LaunchEnv::default(),
                    approval: Err(None),
                })
            }));
            session.switch(Driver::Codex, None, None);
            assert_eq!(session.status().driver, Driver::Agy, "not switched");
            assert!(has(&seen, |e| matches!(e, Event::Error { message }
                if message.contains("has no model on its model server"))));
            session.switch(Driver::Codex, Some("qwen3.5:9b".into()), None);
            assert_eq!(session.status().driver, Driver::Codex);
        });
    }

    #[test]
    fn a_cross_agent_switch_starts_the_profiles_binary_on_the_chosen_or_default_model() {
        in_loop(|_| {
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let log: Log = Rc::default();
            let (session, seen) = harness(
                FakeAdapter::boxed(Driver::Agy, &log),
                OpenSession {
                    model: Some("gemini-3.1-pro-high".into()),
                    mode: Mode::Plan,
                    ..open_session("/usr/bin/agy", vec!["--agy-only".into()], "/")
                },
                &store,
                &thread,
            );
            let made: Rc<Cell<usize>> = Rc::default();
            let count = made.clone();
            let agy_log = log;
            session.set_adapter_factory(Rc::new(move |d, _| {
                count.set(count.get() + 1);
                Ok(AgentLaunch {
                    server: None,
                    free: false,
                    profile: None,
                    adapter: match d {
                        Driver::Claude => Box::new(agent_core::claude::ClaudeAdapter::new()),
                        Driver::Agy | Driver::Codex | Driver::Local => {
                            FakeAdapter::boxed(d, &agy_log)
                        }
                    },
                    program: "/bin/true".into(),
                    extra_args: vec!["--profile-arg".into()],
                    default_model: (d == Driver::Claude).then(|| "claude-sonnet-5-5".into()),
                    default_effort: None,
                    env: LaunchEnv {
                        env: vec![
                            ("FROM_ENV_FILE".into(), "1".into()),
                            // A model server's: Claude's own model names follow the thread's.
                            (
                                "ANTHROPIC_DEFAULT_HAIKU_MODEL".into(),
                                agent_core::provider::THREAD_MODEL.into(),
                            ),
                        ],
                        unset: vec!["CLAUDECODE".into()],
                    },
                    approval: Err(None),
                })
            }));

            // No model named: the agent's configured default.
            session.switch(Driver::Claude, None, None);
            assert_eq!(made.get(), 1);
            let spec = session.launch_spec();
            assert_eq!(spec.argv[0], "/bin/true");
            assert!(spec.argv.contains(&"--profile-arg".to_owned()));
            assert!(!spec.argv.contains(&"--agy-only".to_owned()));
            assert!(spec
                .argv
                .windows(2)
                .any(|w| w == ["--model", "claude-sonnet-5-5"]));
            assert!(spec.env.contains(&("FROM_ENV_FILE".into(), "1".into())));
            assert!(spec.env.contains(&(
                "ANTHROPIC_DEFAULT_HAIKU_MODEL".into(),
                "claude-sonnet-5-5".into()
            )));
            assert!(spec.unset.contains(&"CLAUDECODE".to_owned()));
            assert_eq!(session.status().model, None);
            assert_eq!(
                session.status().pending_model.as_deref(),
                Some("claude-sonnet-5-5")
            );
            session.inner.emit(Envelope::new(Event::SessionStarted {
                native_id: "profile-sonnet".into(),
                model: Some("claude-sonnet-5-5".into()),
                cwd: None,
            }));
            assert_eq!(session.status().model.as_deref(), Some("claude-sonnet-5-5"));

            // A model picked from the catalogue wins over the default.
            session.switch(Driver::Agy, Some("gemini-3.1-pro-high".into()), None);
            session.switch(Driver::Claude, Some("claude-opus-5-5".into()), None);
            let spec = session.launch_spec();
            assert!(spec
                .argv
                .windows(2)
                .any(|w| w == ["--model", "claude-opus-5-5"]));
            // Bound again at this spawn: the helper models moved with the thread's.
            assert!(spec.env.contains(&(
                "ANTHROPIC_DEFAULT_HAIKU_MODEL".into(),
                "claude-opus-5-5".into()
            )));
            assert!(has(
                &seen,
                |e| matches!(e, Event::ModelChangeRequested { model } if model == "claude-opus-5-5")
            ));
        });
    }

    fn claude_on(mode: Mode, log: &Log) -> (Rc<ChatSession>, Seen) {
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, "/w");
        let (session, seen) = harness(
            FakeAdapter::boxed(Driver::Claude, log),
            OpenSession {
                mode,
                ..open_session("unused", Vec::new(), "/")
            },
            &store,
            &thread,
        );
        let log2 = log.clone();
        session.set_adapter_factory(Rc::new(move |d, _| launch_of(FakeAdapter::boxed(d, &log2))));
        (session, seen)
    }

    #[test]
    fn the_launch_environment_tracks_a_cross_agent_switch() {
        in_loop(|_| {
            let log: Log = Rc::default();
            let (session, _) = claude_on(Mode::Plan, &log);
            assert_eq!(session.launch_environment(), LaunchEnv::default());
            let agy_env = LaunchEnv {
                env: vec![("HOME".into(), "/agy/profile".into())],
                unset: vec![],
            };
            let expected = agy_env.clone();
            session.set_adapter_factory(Rc::new(move |driver, _| {
                let mut launch = launch_of(FakeAdapter::boxed(driver, &log))?;
                launch.env = agy_env.clone();
                Ok(launch)
            }));
            session.switch(Driver::Agy, None, None);
            assert_eq!(session.status().driver, Driver::Agy);
            assert_eq!(session.launch_environment(), expected);
        });
    }

    #[test]
    fn hookless_agy_keeps_the_chosen_mode_and_is_forced_until_you_leave_it() {
        in_loop(|_| {
            // The chosen mode is kept, whatever it is.
            let log: Log = Rc::default();
            let (session, _) = claude_on(Mode::AcceptEdits, &log);
            session.switch(Driver::Agy, Some("gemini-flash".into()), None);
            assert_eq!(session.status().driver, Driver::Agy);
            assert_eq!(session.status().mode, Mode::AcceptEdits);

            // Without the hook agy runs forced into dangerous permissive mode, and says so; Ask
            // stays the user's choice.
            let log: Log = Rc::default();
            let (session, seen) = claude_on(Mode::Ask, &log);
            session.switch(Driver::Agy, Some("gemini-flash".into()), None);
            assert_eq!(session.status().mode, Mode::Ask);
            assert!(has(
                &seen,
                |e| matches!(e, Event::Notice { text } if text.contains("cannot ask you before acting"))
            ));
            // Back on Claude, the thread is in Ask again (the live bug: it stayed in Plan).
            session.switch(Driver::Claude, Some("sonnet".into()), None);
            assert_eq!(session.status().driver, Driver::Claude);
            assert_eq!(session.status().mode, Mode::Ask);
        });
    }

    fn prompts(log: &Log) -> Vec<String> {
        log.borrow()
            .iter()
            .filter_map(|c| match c {
                Command::Prompt { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn create_with_handoff_moves_history_into_a_new_provider_thread() {
        in_loop(|_| {
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let first = pt_of(&store, &thread);
            // History from the first agent, with a planted secret in the tool output.
            let secret = "ghp_abcdefghijklmnopqrstuvwxyz0123"; // gitleaks:allow
            store
                .append_user_message(&thread, Some(&first), "please list the repo")
                .expect("user");
            for e in [
                Envelope::new(Event::ItemStarted {
                    kind: ItemKind::AssistantMessage,
                    title: String::new(),
                    input: None,
                    parent: None,
                })
                .item("a1"),
                Envelope::new(Event::ContentSnapshot {
                    stream: StreamKind::Assistant,
                    text: format!("Found three files. token={secret}"),
                })
                .item("a1"),
                Envelope::new(Event::ItemCompleted {
                    status: agent_core::event::ItemStatus::Completed,
                    output: None,
                    error: None,
                })
                .item("a1"),
            ] {
                store
                    .append_event(&thread, Some(&first), &e)
                    .expect("event");
            }

            let log_agy: Log = Rc::default();
            let log_claude: Log = Rc::default();
            let (session, seen) = harness(
                FakeAdapter::boxed(Driver::Agy, &log_agy),
                OpenSession {
                    model: Some("gemini-pro".into()),
                    mode: Mode::Plan,
                    ..open_session("unused", vec!["--profile-only".into()], "/")
                },
                &store,
                &thread,
            );
            // Without a factory a cross-agent switch is refused, and nothing changes.
            session.switch(Driver::Claude, Some("opus".into()), None);
            assert!(has(&seen, |e| matches!(e, Event::Error { .. })));
            assert_eq!(session.status().driver, Driver::Agy);
            assert_eq!(store.provider_threads(&thread).expect("pts").len(), 1);

            let log = log_claude.clone();
            session
                .set_adapter_factory(Rc::new(move |d, _| launch_of(FakeAdapter::boxed(d, &log))));
            session.switch(Driver::Claude, Some("opus".into()), None);

            let status = session.status();
            assert_eq!(status.driver, Driver::Claude);
            assert_eq!(status.model, None);
            assert_eq!(status.pending_model.as_deref(), Some("opus"));
            assert!(status.alive);
            assert!(has(&seen, |e| matches!(e, Event::Notice { text }
                if text.starts_with("Continuing in Claude with all 2 earlier messages."))));
            assert!(has(
                &seen,
                |e| matches!(e, Event::ModelChangeRequested { model } if model == "opus")
            ));
            let pts = store.provider_threads(&thread).expect("pts");
            assert_eq!(pts.len(), 2);
            assert_eq!(pts[1].driver, "claude");
            assert_eq!(
                store.active_provider_thread(&thread).expect("active"),
                Some(pts[1].id.clone())
            );

            // The handoff rides on the next prompt only, and the store keeps the user's words.
            // A slash command is never wrapped and does not spend the handoff.
            session.send_prompt("/model");
            session.send_prompt("now summarize");
            session.send_prompt("and again");
            let sent = prompts(&log_claude);
            assert_eq!(sent.len(), 3);
            assert_eq!(sent[0], "/model");
            let sent = &sent[1..];
            assert!(
                sent[0].starts_with("Context handoff (HANDOFF-"),
                "{}",
                sent[0]
            );
            assert!(sent[0].contains("please list the repo"));
            assert!(sent[0].contains("Found three files"));
            // The user's own words come last, after the fenced user marker.
            assert!(sent[0].ends_with("):\nnow summarize"), "{}", sent[0]);
            assert_eq!(sent[0].matches("\nUser message (HANDOFF-").count(), 1);
            assert!(!sent[0].contains(secret), "secret leaked into the handoff");
            assert_eq!(sent[1], "and again");
            assert!(prompts(&log_agy).is_empty());
            let msgs = store.transcript_messages(&thread).expect("msgs");
            assert!(msgs.iter().any(|m| m.text == "now summarize"));
            assert!(!msgs.iter().any(|m| m.text.contains("Context handoff")));
            // New events belong to the new provider thread.
            let all = store.events(&thread, None, 1000).expect("events");
            assert!(all.len() > 5);

            // the handoff is stored, so a restart now (nothing completed yet)
            // re-arms the very same one.
            let stored = |store: &Store| {
                let events = store.events(&thread, None, 10_000).expect("events");
                undelivered_handoff(events.iter().map(|(_, e)| e))
            };
            let before = stored(&store).expect("stored and undelivered");
            assert!(sent[0].contains(&format!("HANDOFF-{}", before.fence)));

            let turn_ends = |state| {
                session.inner.emit(Envelope::new(Event::TurnCompleted {
                    state,
                    usage: None,
                    cost_usd: None,
                    error: None,
                    model: None,
                    billing: None,
                }));
            };
            // The turn that carried it failed (the agent died reading it): it goes out again.
            turn_ends(TurnState::Failed);
            session.send_prompt("try once more");
            let sent = prompts(&log_claude);
            assert!(
                sent[3].starts_with("Context handoff (HANDOFF-"),
                "{}",
                sent[3]
            );
            assert!(sent[3].ends_with("):\ntry once more"));
            assert!(stored(&store).is_some());

            // The process dies before that turn even opened (no TurnCompleted at all): the
            // handoff is not stuck "in flight", it goes out again with the next prompt.
            session.inner.finish_process(Some(1), false, None);
            session.send_prompt("after the crash");
            let sent = prompts(&log_claude);
            assert!(
                sent[4].starts_with("Context handoff (HANDOFF-"),
                "{}",
                sent[4]
            );

            // A completed turn with no answer is not the one that carried it (Claude's
            // prompt-less init turn): still owed.
            turn_ends(TurnState::Completed);
            assert!(
                stored(&store).is_some(),
                "an unanswered turn spends nothing"
            );
            // The turn of that prompt, completed with an answer, spends it, in the session and
            // in the store.
            session
                .inner
                .emit(Envelope::new(Event::TurnStarted { model: None }));
            session.inner.emit(
                Envelope::new(Event::ItemStarted {
                    kind: ItemKind::AssistantMessage,
                    title: String::new(),
                    input: None,
                    parent: None,
                })
                .item("answer"),
            );
            turn_ends(TurnState::Completed);
            session.send_prompt("thanks");
            assert_eq!(prompts(&log_claude)[5], "thanks");
            assert!(
                stored(&store).is_none(),
                "delivered: not re-armed on reopen"
            );
        });
    }

    /// The user's chosen mode is stored at every switch and on every choice, so a reopen starts
    /// from it: Ask, not the Plan hookless agy ran, nor another agent's profile default.
    #[test]
    fn the_chosen_mode_is_stored_through_switches_and_choices() {
        in_loop(|_| {
            let log: Log = Rc::default();
            let (session, _) = claude_on(Mode::Ask, &log);
            let store = session.inner.store.clone();
            let thread = session.inner.thread.clone();
            let chosen = || {
                let events = store
                    .reader()
                    .events(&thread, None, 10_000)
                    .expect("events");
                chosen_mode(events.iter().map(|(_, e)| e))
            };
            session.switch(Driver::Agy, Some("gemini-flash".into()), None);
            assert_eq!(
                session.status().mode,
                Mode::Ask,
                "hookless agy keeps the choice"
            );
            assert_eq!(chosen(), Some(Mode::Ask), "and the choice stored is Ask");
            assert_eq!(session.wanted_mode(), Mode::Ask);

            session.set_mode(Mode::AcceptEdits);
            assert_eq!(chosen(), Some(Mode::AcceptEdits));
        });
    }

    #[test]
    fn hookless_agy_records_an_ask_choice_and_reopens_with_it() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (session, _) = recording(ctx, tmp.path(), Box::new(AgyAdapter::new("agy")));
            let store = session.inner.store.clone();
            let thread = session.inner.thread.clone();
            let chosen = || {
                let events = store
                    .reader()
                    .events(&thread, None, 10_000)
                    .expect("events");
                chosen_mode(events.iter().map(|(_, e)| e))
            };
            session.set_mode(Mode::AcceptEdits);
            assert_eq!(chosen(), Some(Mode::AcceptEdits));
            session.send_prompt("first");
            let generation = session.inner.generation.get();
            let argv = session.launch_spec().argv;
            session.set_mode(Mode::Ask);
            assert_eq!(chosen(), Some(Mode::Ask));
            assert_eq!(session.inner.wanted_mode.get(), Mode::Ask);
            assert_eq!(session.inner.safe_mode.get(), Mode::Ask);
            // Kept, not sent: the forced process runs the same whatever the mode.
            assert_eq!(session.status().mode, Mode::Ask);
            assert_eq!(session.inner.generation.get(), generation);
            assert_eq!(session.launch_spec().argv, argv);
            assert!(session.status().running_turn);
            let mut open = session.inner.open.borrow().clone();
            open.mode = chosen().expect("stored choice");
            session.shutdown(false);
            let (reopened, _) = harness(Box::new(AgyAdapter::new("agy")), open, &store, &thread);
            assert_eq!(reopened.wanted_mode(), Mode::Ask);
            assert_eq!(reopened.status().mode, Mode::Ask, "reopening keeps Ask");
            assert!(reopened
                .launch_spec()
                .argv
                .iter()
                .any(|a| a == "--dangerously-skip-permissions"));
        });
    }

    #[test]
    fn a_hook_stop_turn_interrupts_even_when_its_reply_is_refused() {
        in_loop(|_| {
            for answered in [false, true] {
                for decision in [Decision::Allow, Decision::Deny, Decision::Cancel] {
                    let log: Log = Rc::default();
                    let (session, seen) = claude_on(Mode::Ask, &log);
                    session.switch(Driver::Agy, Some("gemini-flash".into()), None);
                    log.borrow_mut().clear();
                    // Exercise the hook's post-response path without a socket: false includes
                    // an answer-time denial and a request the hook no longer waits for.
                    session.inner.finish_hook_approval("h1", decision, answered);
                    assert_eq!(
                        log.borrow()
                            .iter()
                            .filter(|c| matches!(c, Command::Interrupt))
                            .count(),
                        usize::from(decision == Decision::Cancel)
                    );
                    assert!(!log
                        .borrow()
                        .iter()
                        .any(|c| matches!(c, Command::Approve { .. })));
                    assert_eq!(resolution(&seen, "h1"), answered.then_some(decision));
                }
            }
        });
    }

    /// Dangerous permissive mode is session-only: no process starts in it, it is never stored
    /// as the thread's choice nor handed to a fork, and a switch to another agent ends it.
    #[test]
    fn dangerous_permissive_mode_is_never_stored_and_ends_with_its_agent() {
        in_loop(|_| {
            // Asked to start in it (a hand-edited default, say): it starts in Ask.
            let log: Log = Rc::default();
            let (session, _) = claude_on(Mode::Bypass, &log);
            assert_eq!(session.status().mode, Mode::Ask);
            assert_eq!(session.inner.open.borrow().mode, Mode::Ask);
            assert_eq!(session.wanted_mode(), Mode::Ask);

            let log: Log = Rc::default();
            let (session, seen) = claude_on(Mode::AcceptEdits, &log);
            let store = session.inner.store.clone();
            let thread = session.inner.thread.clone();
            let chosen = || {
                let events = store
                    .reader()
                    .events(&thread, None, 10_000)
                    .expect("events");
                chosen_mode(events.iter().map(|(_, e)| e))
            };
            session.set_mode(Mode::Bypass);
            assert!(log
                .borrow()
                .iter()
                .any(|c| matches!(c, Command::SetMode { mode: Mode::Bypass })));
            // The agent confirms it.
            session
                .inner
                .emit(Envelope::new(Event::ModeChanged { mode: Mode::Bypass }));
            assert_eq!(session.status().mode, Mode::Bypass);
            assert_eq!(chosen(), Some(Mode::AcceptEdits), "never stored");
            assert_eq!(
                session.wanted_mode(),
                Mode::AcceptEdits,
                "a fork gets the safe one"
            );

            session.switch(Driver::Codex, Some("gpt-5-codex".into()), None);
            assert_eq!(session.status().driver, Driver::Codex);
            assert_eq!(session.status().mode, Mode::AcceptEdits);
            assert_eq!(session.inner.open.borrow().mode, Mode::AcceptEdits);
            assert!(has(&seen, |e| matches!(e, Event::Notice { text }
                if text.starts_with("Dangerous permissive mode has ended"))));
            assert_eq!(chosen(), Some(Mode::AcceptEdits));
        });
    }

    /// Hookless agy already runs forced into dangerous permissive mode: picking it is refused (it
    /// is never kept as a choice), and nothing is sent.
    #[test]
    fn hookless_agy_refuses_dangerous_permissive_mode() {
        in_loop(|_| {
            let log: Log = Rc::default();
            let (session, seen) = claude_on(Mode::Ask, &log);
            session.switch(Driver::Agy, Some("gemini-flash".into()), None);
            let before = session.status().mode;
            session.set_mode(Mode::Bypass);
            assert_eq!(session.status().mode, before);
            assert!(!log
                .borrow()
                .iter()
                .any(|c| matches!(c, Command::SetMode { mode: Mode::Bypass })));
            assert!(has(&seen, |e| matches!(e, Event::Notice { text }
                if text.contains("already runs in dangerous permissive mode"))));
        });
    }

    /// A side process (agy's usage, say) that finishes after the thread switched agent answers
    /// its request with an error; its output never reaches the new agent's adapter.
    #[test]
    fn a_side_result_from_before_a_switch_is_answered_not_fed_to_the_new_agent() {
        in_loop(|_| {
            let (_, _, _, session, seen, _) =
                agy_thread_switching_to(FakeAdapter::unboxed_dyn, FakeAdapter::unboxed_dyn);
            let before = session.inner.adapter_epoch.get();
            session.switch(Driver::Claude, Some("opus".into()), None);
            assert_ne!(session.inner.adapter_epoch.get(), before);

            let errors = |id: &str| {
                seen.borrow()
                    .iter()
                    .filter(|e| {
                        e.request.as_deref() == Some(id)
                            && matches!(&e.event, Event::ControlResult { error: Some(_), .. })
                    })
                    .count()
            };
            session
                .inner
                .finish_side(before, "ctl-old", "{\"usage\":1}", true);
            assert_eq!(errors("ctl-old"), 1, "the stale request is answered");

            // A result for the current agent goes to its adapter as before (the fake adapter
            // answers nothing).
            let now = session.inner.adapter_epoch.get();
            session.inner.finish_side(now, "ctl-new", "{}", true);
            assert_eq!(errors("ctl-new"), 0);
        });
    }

    /// The notice says how much of the thread a handoff carried, and what never travels.
    #[test]
    fn a_handoff_notice_says_how_much_was_carried() {
        let h = |carried, total| Handoff {
            summary: String::new(),
            fence: String::new(),
            carried,
            total,
        };
        let all = handoff_notice("in Codex", &h(12, 12));
        assert!(
            all.starts_with("Continuing in Codex with all 12 earlier messages."),
            "{all}"
        );
        let some = handoff_notice("in Codex", &h(40, 112));
        assert!(
            some.starts_with("Continuing in Codex with 40 of 112 earlier messages"),
            "{some}"
        );
        assert!(some.contains("not carried"), "{some}");
        let one = handoff_notice("in Codex", &h(1, 1));
        assert!(
            one.starts_with("Continuing in Codex with the 1 earlier message."),
            "{one}"
        );
    }

    /// agy's notice says the same thing whatever the old hook's state: it runs in dangerous
    /// permissive mode only, and nothing asks it to install a hook.
    #[test]
    fn the_agy_notice_says_it_runs_in_dangerous_permissive_mode_only() {
        for unbound in [None, Some(HOOK_NOT_CHECKED), Some(AGY_PERMISSIVE_ONLY)] {
            let text = hookless_text(unbound);
            assert!(text.contains("dangerous permissive mode"), "{text}");
            assert!(!text.contains("hooks.json"), "{text}");
        }
    }

    /// An agy thread with one user message and a known native session, a sink, and logs of what
    /// each agent was sent; the factory launches Claude with `claude` and agy with `agy`.
    fn agy_thread_switching_to(
        claude: fn(Driver, &Log) -> Box<dyn Adapter>,
        agy: fn(Driver, &Log) -> Box<dyn Adapter>,
    ) -> (
        Rc<Store>,
        ThreadId,
        ProviderThreadId,
        Rc<ChatSession>,
        Seen,
        Log,
    ) {
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, "/w");
        let first = pt_of(&store, &thread);
        store
            .append_user_message(&thread, Some(&first), "please list the repo")
            .expect("user");
        let log_agy: Log = Rc::default();
        let log_claude: Log = Rc::default();
        let (session, seen) = harness(
            FakeAdapter::boxed(Driver::Agy, &log_agy),
            OpenSession {
                model: Some("gemini-pro".into()),
                mode: Mode::Plan,
                ..open_session("unused", Vec::new(), "/")
            },
            &store,
            &thread,
        );
        // agy is up, on its own native session.
        session.inner.emit(Envelope::new(Event::SessionStarted {
            native_id: "agy-conv-1".into(),
            model: None,
            cwd: None,
        }));
        let (ag, cl) = (log_agy.clone(), log_claude);
        session.set_adapter_factory(Rc::new(move |d, _| match d {
            Driver::Claude => launch_of(claude(d, &cl)),
            _ => launch_of(agy(d, &ag)),
        }));
        (store, thread, first, session, seen, log_agy)
    }

    /// A switch whose new agent never starts takes the thread back to the old one, resuming its
    /// own session, with nothing left owed on reopen.
    #[test]
    fn a_switch_whose_new_agent_cannot_spawn_goes_back_to_the_old_one() {
        in_loop(|_| {
            let (store, thread, first, session, seen, log_agy) =
                agy_thread_switching_to(FakeAdapter::unspawnable, FakeAdapter::unboxed_dyn);
            session.switch(Driver::Claude, Some("opus".into()), None);

            let status = session.status();
            assert_eq!(status.driver, Driver::Agy, "rolled back");
            assert!(status.alive, "the old agent runs again");
            assert_eq!(
                store.active_provider_thread(&thread).expect("active"),
                Some(first)
            );
            assert_eq!(
                session.inner.open.borrow().resume.as_deref(),
                Some("agy-conv-1"),
                "its own session resumes"
            );
            assert!(has(&seen, |e| matches!(e, Event::Error { message }
                if message.contains("did not start") && message.contains("Back on"))));
            let events = store.events(&thread, None, 10_000).expect("events");
            assert!(undelivered_handoff(events.iter().map(|(_, e)| e)).is_none());
            session.send_prompt("go on");
            assert_eq!(prompts(&log_agy).last().map(String::as_str), Some("go on"));
        });
    }

    /// Neither agent can be spawned: the rollback reports both failures and stops there, with no
    /// panic and no loop.
    #[test]
    fn a_rollback_whose_old_agent_fails_too_reports_it_and_stops() {
        in_loop(|_| {
            let (_, _, _, session, seen, _) =
                agy_thread_switching_to(FakeAdapter::unspawnable, FakeAdapter::unspawnable);
            session.switch(Driver::Claude, None, None);
            assert_eq!(session.status().driver, Driver::Agy, "rolled back");
            assert!(!session.status().alive, "and agy could not start either");
            assert!(
                session.inner.rollback.borrow().is_none(),
                "no second rollback"
            );
            assert!(has(&seen, |e| matches!(e, Event::Error { message }
                if message.contains("Back on"))));
        });
    }

    #[test]
    fn a_new_agent_that_exits_before_starting_rolls_back_but_not_once_it_started() {
        in_loop(|_| {
            // It spawns, then exits before reporting a session (signed out, say).
            let (store, thread, first, session, _, _) =
                agy_thread_switching_to(FakeAdapter::unboxed_dyn, FakeAdapter::unboxed_dyn);
            session.switch(Driver::Claude, Some("opus".into()), None);
            assert_eq!(session.status().driver, Driver::Claude);
            let generation = session.inner.generation.get();
            session.inner.on_exit(generation, Some(1));
            assert_eq!(session.status().driver, Driver::Agy);
            assert_eq!(
                store.active_provider_thread(&thread).expect("active"),
                Some(first)
            );

            // Once the new agent reported its session, an exit is an ordinary one.
            let (_, _, _, session, _, _) =
                agy_thread_switching_to(FakeAdapter::unboxed_dyn, FakeAdapter::unboxed_dyn);
            session.switch(Driver::Claude, Some("opus".into()), None);
            session.inner.emit(Envelope::new(Event::SessionStarted {
                native_id: "claude-1".into(),
                model: None,
                cwd: None,
            }));
            let generation = session.inner.generation.get();
            session.inner.on_exit(generation, Some(1));
            assert_eq!(session.status().driver, Driver::Claude, "no rollback");
        });
    }

    #[test]
    fn an_undelivered_handoff_is_the_latest_seeded_with_no_completed_turn_after_it() {
        // Written before acknowledgements existed: any completed turn spends it.
        let seeded = |fence: &str| {
            Envelope::new(Event::HandoffSeeded {
                summary: format!("summary {fence}"),
                fence: fence.to_owned(),
                carried: 2,
                total: 3,
                acknowledged: false,
            })
        };
        let turn = |state| {
            Envelope::new(Event::TurnCompleted {
                state,
                usage: None,
                cost_usd: None,
                error: None,
                model: None,
                billing: None,
            })
        };
        let pending = |events: &[Envelope]| undelivered_handoff(events).map(|h| h.fence);
        let handoff = |fence: &str| Handoff {
            summary: format!("summary {fence}"),
            fence: fence.to_owned(),
            carried: 2,
            total: 3,
        };

        assert_eq!(pending(&[]), None);
        assert_eq!(pending(&[seeded("a")]).as_deref(), Some("a"));
        assert_eq!(pending(&[seeded("a"), turn(TurnState::Completed)]), None);
        // Written now: only its acknowledgement spends it, never a completed turn alone
        // (Claude's prompt-less init turn carried nothing).
        let new = handoff_seeded(&handoff("n"));
        assert_eq!(
            pending(&[new.clone(), turn(TurnState::Completed)]).as_deref(),
            Some("n")
        );
        assert_eq!(
            pending(&[new.clone(), turn(TurnState::Completed), handoff_spent()]),
            None
        );
        // A legacy seed replaced by a new one follows the new one's rule.
        assert_eq!(
            pending(&[seeded("a"), new, turn(TurnState::Completed)]).as_deref(),
            Some("n")
        );
        // A turn that did not complete proves nothing.
        assert_eq!(
            pending(&[
                seeded("a"),
                turn(TurnState::Failed),
                turn(TurnState::Interrupted)
            ])
            .as_deref(),
            Some("a")
        );
        // Switched again before anything completed: the newer handoff is the one owed.
        assert_eq!(pending(&[seeded("a"), seeded("b")]).as_deref(), Some("b"));
        // A completed turn before the switch says nothing about the handoff after it.
        assert_eq!(
            pending(&[turn(TurnState::Completed), seeded("c")]).as_deref(),
            Some("c")
        );
        // The full value comes back, not only the fence.
        let h = undelivered_handoff(&[seeded("d")]).expect("pending");
        assert_eq!(
            (h.summary.as_str(), h.carried, h.total),
            ("summary d", 2, 3)
        );
    }

    // ---- canary, forced plan, ordering ----

    /// A state-changing agy step, as agy prints it before (or without) any hook query.
    const STEP: &str = r#"{"event":"step_update","conversation_id":"c1","step_update":{"conversation_id":"c1","state":"RUNNING","step_index":1,"step_type":"tool","tool_name":"run_command","tool_info":{"parameters":{"CommandLine":"touch x"}}}}"#;

    /// A shell "agent" that logs its arguments and approval env, then runs `body`.
    fn scripted(dir: &Path, body: &str) -> OpenSession {
        let script = dir.join("agent.sh");
        let text = format!(
            "D=$(dirname \"$0\")\n\
             echo \"$@\" >> \"$D/args.log\"\n\
             echo \"${{AGENT_TERMINAL_APPROVAL_SOCKET-unset}}\" >> \"$D/sock.log\"\n\
             {body}\n"
        );
        std::fs::write(&script, text).expect("script");
        open_session(
            "/bin/sh",
            vec![script.to_string_lossy().into_owned()],
            dir.to_string_lossy().into_owned(),
        )
    }

    /// A Claude known to take `--thinking-display` gets it; one that exits at start with
    /// an unknown-option error is restarted ONCE without it, its reasoning shows as not shared,
    /// and the session starts with no error shown.
    #[test]
    fn claude_refusing_the_thinking_flag_restarts_once_without_it() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, &tmp.path().to_string_lossy());
            let (sink, seen) = make_sink();
            let open = scripted(
                tmp.path(),
                "IFS= read -r handshake\n\
                 IFS= read -r line\n\
                 printf '%s\\n' \"$line\" >> \"$D/prompts.log\"\n\
                 IFS= read -r line\n\
                 printf '%s\\n' \"$line\" >> \"$D/prompts.log\"\n\
                 case \"$*\" in *--thinking-display*) \
                 echo \"error: unknown option '--thinking-display'\" >&2; exit 1;; esac\n\
                 echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s1\",\"model\":\"m\",\"claude_code_version\":\"2.1.293\"}'\n\
                 exec sleep 30",
            );
            // The probe said this binary is a version that takes the flag.
            crate::claude_probe::note_version(&open.program, "2.1.293 (Claude Code)");
            let session = ChatSession::new(
                Box::new(agent_core::claude::ClaudeAdapter::new()),
                open,
                store,
                thread,
                sink,
                None,
            );
            session.inner.arm_handoff(Handoff {
                summary: "earlier context".into(),
                fence: "retry-fence".into(),
                carried: 1,
                total: 1,
            });
            session.send_prompt("sent before init");
            session.steer_prompt("also sent before init");
            let log = tmp.path().join("args.log");
            assert!(pump_until(ctx, 10, || {
                session.status().alive
                    && std::fs::read_to_string(&log).is_ok_and(|l| l.lines().count() == 2)
                    && lines(tmp.path().join("prompts.log")).len() == 4
            }));
            let sent = lines(tmp.path().join("prompts.log"));
            assert_eq!(
                sent[0], sent[2],
                "the original prompt and handoff are replayed once"
            );
            assert_eq!(sent[1], sent[3], "pre-init live input is replayed once too");
            assert!(sent[2].contains("sent before init"));
            assert!(sent[2].contains("earlier context"));
            assert!(sent[3].contains("also sent before init"));
            assert!(!sent[3].contains("earlier context"));
            assert_eq!(
                session
                    .inner
                    .store
                    .read(|s| s.transcript_messages(&session.inner.thread))
                    .expect("read")
                    .expect("messages")
                    .iter()
                    // The handoff armed before any message reads back as inherited context.
                    .filter(|m| m.role != agent_kit::store::INHERITED_ROLE)
                    .count(),
                2,
                "replaying input never stores it twice"
            );
            let launches = std::fs::read_to_string(&log).expect("args");
            let launches: Vec<&str> = launches.lines().collect();
            assert!(
                launches[0].contains("--thinking-display summarized"),
                "{launches:?}"
            );
            assert!(!launches[1].contains("--thinking-display"), "{launches:?}");
            let seen = seen.borrow();
            assert!(
                seen.iter().any(|e| e.event
                    == Event::Reasoning {
                        state: agent_core::event::ReasoningState::Unavailable,
                        label: agent_core::event::ReasoningLabel::Thinking,
                    }
                    && e.item
                        .as_deref()
                        .is_some_and(|i| i.starts_with("thinking-unavailable"))),
                "the block says the thinking is not shared"
            );
            assert!(
                !seen.iter().any(|e| matches!(&e.event, Event::Error { .. })
                    || matches!(
                        e.event,
                        Event::SessionExited {
                            expected: false,
                            ..
                        }
                    )),
                "no error for the refused flag: {seen:?}"
            );
            drop(seen);
            // Never passed again in this thread, and the binary is not offered it either.
            assert!(!session
                .launch_spec()
                .argv
                .iter()
                .any(|a| a == "--thinking-display"));
            assert!(!crate::claude_probe::thinking_display_allowed("/bin/sh"));
        });
    }

    /// The retry is for a failed exit before the CLI started. A Claude that sent its
    /// `init` and then exits, or one that exits 0, takes the normal path: no restart.
    #[test]
    fn the_thinking_retry_needs_a_failed_exit_before_init() {
        for (case, body) in [
            (
                "after init",
                "echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s1\",\"model\":\"m\",\"claude_code_version\":\"2.1.293\"}'\n\
                 echo \"error: unknown option '--thinking-display'\" >&2\nsleep 0.2\nexit 1",
            ),
            (
                "exit 0",
                "echo \"error: unknown option '--thinking-display'\" >&2\nexit 0",
            ),
        ] {
            in_loop(|ctx| {
                let tmp = tempfile::tempdir().expect("tmp");
                let store = Rc::new(Store::open_in_memory().expect("store"));
                let thread = fresh(&store, &tmp.path().to_string_lossy());
                let (sink, seen) = make_sink();
                let open = scripted(tmp.path(), body);
                crate::claude_probe::note_version(&open.program, "2.1.293");
                let session = ChatSession::new(
                    Box::new(agent_core::claude::ClaudeAdapter::new()),
                    open,
                    store,
                    thread,
                    sink,
                    None,
                );
                assert!(
                    pump_until(ctx, 10, || seen
                        .borrow()
                        .iter()
                        .any(|e| matches!(e.event, Event::SessionExited { .. }))),
                    "{case}: exit seen"
                );
                // Give a (wrong) restart the chance to happen.
                pump_until(ctx, 1, || false);
                let launches = std::fs::read_to_string(tmp.path().join("args.log")).expect("args");
                assert_eq!(launches.lines().count(), 1, "{case}: no retry");
                assert!(launches.contains("--thinking-display"), "{case}");
                assert!(
                    !seen
                        .borrow()
                        .iter()
                        .any(|e| matches!(e.event, Event::Reasoning { .. })),
                    "{case}: no not-shared block"
                );
                assert!(!session.status().alive, "{case}");
            });
        }
    }

    fn bound_handle(dir: &Path) -> ApprovalHandle {
        ApprovalHandle::bind(
            &dir.join("rt"),
            "t1",
            dir,
            Mode::Ask,
            Duration::from_secs(30),
        )
        .expect("bind")
    }

    #[test]
    fn agy_mode_change_waits_for_the_turn() {
        in_loop(|ctx| {
            use std::io::{BufRead as _, Write as _};
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, &tmp.path().to_string_lossy());
            let (sink, seen) = make_sink();
            let handle = bound_handle(tmp.path());
            let socket = handle.socket_path().to_owned();
            let session = ChatSession::new(
                Box::new(AgyAdapter::new("agy")),
                scripted(tmp.path(), "cat > \"$D/stdin.log\""),
                store,
                thread,
                sink,
                Some(handle),
            );
            session.send_prompt("work");
            let generation = session.inner.generation.get();
            session.set_mode(Mode::Plan);
            assert_eq!(session.inner.generation.get(), generation, "no stop");
            assert!(session.status().running_turn);
            assert_eq!(session.inner.deferred_mode.get(), Some(Mode::Plan));
            assert!(has(&seen, |e| matches!(
                e,
                Event::ModeChangeDeferred {
                    requested: Mode::Plan,
                    effective: Mode::Plan
                }
            )));
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut hook = std::os::unix::net::UnixStream::connect(socket).expect("connect");
                hook.set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("timeout");
                let query = agent_core::approval::ApprovalQuery {
                    id: "edit".into(),
                    conversation_id: "c1".into(),
                    tool: "write_to_file".into(),
                    args: serde_json::json!({"TargetFile": "work.rs", "CodeContent": "x"}),
                    cwd: None,
                };
                writeln!(
                    hook,
                    "{}",
                    agent_core::approval::encode_query(&query).expect("query")
                )
                .expect("send");
                let mut reply = String::new();
                std::io::BufReader::new(hook)
                    .read_line(&mut reply)
                    .expect("read");
                tx.send(agent_core::approval::parse_reply(&reply).expect("reply"))
                    .expect("send reply");
            });
            let mut reply = None;
            assert!(pump_until(ctx, 5, || {
                reply = rx.try_recv().ok();
                reply.is_some()
            }));
            assert_eq!(
                reply.expect("reply").decision,
                Decision::Deny,
                "hook changed immediately"
            );
            session.inner.emit(Envelope::new(Event::TurnCompleted {
                state: TurnState::Completed,
                error: None,
                usage: None,
                cost_usd: None,
                model: None,
                billing: None,
            }));
            assert_eq!(
                session.inner.generation.get(),
                generation + 2,
                "one stop and one start"
            );
            assert_eq!(session.inner.deferred_mode.get(), None);
            let argv = session.launch_spec().argv;
            assert!(argv.windows(2).any(|a| a == ["--mode", "plan"]), "{argv:?}");
        });
    }

    #[test]
    fn a_deferred_agy_mode_restarts_before_queued_input() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (session, seen) = recording(ctx, tmp.path(), Box::new(AgyAdapter::new("agy")));
            session.send_prompt("first");
            session.queue_prompt("second");
            let generation = session.inner.generation.get();
            // Exercise the hooked deferral path without binding a socket in the sandbox.
            session.inner.defer_mode(Mode::AcceptEdits);
            session.inner.defer_mode(Mode::Plan);
            assert_eq!(session.inner.generation.get(), generation);
            let mut model = crate::chat::view::model::Transcript::new();
            for env in seen.borrow().iter() {
                model.apply(env, Driver::Agy);
            }
            assert_eq!(model.pending_mode, Some(Mode::Plan));
            session.inner.emit(Envelope::new(Event::TurnCompleted {
                state: TurnState::Completed,
                error: None,
                usage: None,
                cost_usd: None,
                model: None,
                billing: None,
            }));
            assert_eq!(session.inner.generation.get(), generation + 2);
            assert_eq!(session.inner.deferred_mode.get(), None);
            assert!(pump_until(ctx, 5, || stdin_log(tmp.path()).contains("second")));
            assert_eq!(session.status().mode, Mode::Plan);
            assert!(
                session.status().running_turn,
                "queued input opens the next turn"
            );
            for env in seen.borrow().iter() {
                model.apply(env, Driver::Agy);
            }
            assert_eq!(model.pending_mode, None);
        });
    }

    #[test]
    fn hookless_agy_reselecting_its_mode_keeps_the_turn() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (session, _) = recording(ctx, tmp.path(), Box::new(AgyAdapter::new("agy")));
            session.send_prompt("first");
            let generation = session.inner.generation.get();
            assert_eq!(session.status().mode, Mode::Ask);
            assert!(!session.status().capabilities.live_approvals);
            // Forced, a mode change is kept for later: it never restarts the running turn.
            session.set_mode(Mode::Plan);
            assert_eq!(session.inner.generation.get(), generation);
            session.set_mode(Mode::AcceptEdits);
            assert_eq!(session.inner.generation.get(), generation);
            assert!(session.status().running_turn);
            assert_eq!(session.inner.deferred_mode.get(), None);
        });
    }

    /// A message queued with images for an agent that takes none (agy, after a switch, say)
    /// waits without holding up the messages behind it: they go, the user is told once, and Up
    /// takes it back whole.
    #[test]
    fn a_queued_image_message_never_holds_up_the_queue_of_an_agent_without_images() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (session, seen) = recording(ctx, tmp.path(), Box::new(AgyAdapter::new("agy")));
            session.send_prompt("first");
            session.queue_input(&PromptInput {
                text: "with an image".into(),
                images: vec![staged('a')],
            });
            session.queue_prompt("plain after");
            for _ in 0..2 {
                session.inner.emit(Envelope::new(Event::TurnCompleted {
                    state: TurnState::Completed,
                    error: None,
                    usage: None,
                    cost_usd: None,
                    model: None,
                    billing: None,
                }));
            }
            assert!(pump_until(ctx, 5, || stdin_log(tmp.path()).contains("plain after")));
            assert!(!stdin_log(tmp.path()).contains("with an image"));
            let told = seen
                .borrow()
                .iter()
                .filter(|e| matches!(&e.event, Event::Notice { text } if text.contains("can't take images")))
                .count();
            assert_eq!(told, 1, "told once");
            let (_, back) = session.pop_queued_input().expect("still queued");
            assert_eq!(back.text, "with an image");
            assert_eq!(back.images.len(), 1);
        });
    }

    #[test]
    fn a_reload_adopts_the_deferred_agy_mode_without_an_extra_restart() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (session, seen) = recording(ctx, tmp.path(), Box::new(AgyAdapter::new("agy")));
            session.send_prompt("first");
            session.inner.defer_mode(Mode::AcceptEdits);
            let generation = session.inner.generation.get();
            session.reload_session();
            assert_eq!(session.inner.generation.get(), generation + 2);
            assert_eq!(session.inner.deferred_mode.get(), None);
            assert_eq!(session.status().mode, Mode::AcceptEdits);
            let mut model = crate::chat::view::model::Transcript::new();
            for env in seen.borrow().iter() {
                model.apply(env, Driver::Agy);
            }
            assert_eq!(model.pending_mode, None);
            session.inner.emit(Envelope::new(Event::TurnCompleted {
                state: TurnState::Completed,
                error: None,
                usage: None,
                cost_usd: None,
                model: None,
                billing: None,
            }));
            assert_eq!(
                session.inner.generation.get(),
                generation + 2,
                "no deferred restart remains"
            );
        });
    }

    /// An agy thread in Ask keeps Ask through a model switch and through a
    /// compact-style same-agent restart onto a launch whose profile default is another mode.
    /// No mode change is announced, and the restart never passes `--mode plan`.
    #[test]
    fn agy_model_switch_and_compact_keep_the_threads_mode() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, &tmp.path().to_string_lossy());
            let (sink, seen) = make_sink();
            let handle = bound_handle(tmp.path());
            let session = ChatSession::new(
                Box::new(AgyAdapter::new("agy")),
                scripted(tmp.path(), "exec sleep 30"),
                store,
                thread,
                sink,
                Some(handle),
            );
            let dir = tmp.path().to_owned();
            session.set_adapter_factory(Rc::new(move |_, _| {
                // The profile's default mode (Plan) is what a fresh launch binds the hook to.
                let profile_default = ApprovalHandle::bind(
                    &dir.join("rt2"),
                    "t2",
                    &dir,
                    Mode::Plan,
                    Duration::from_secs(30),
                )
                .expect("bind");
                Ok(AgentLaunch {
                    server: None,
                    free: false,
                    profile: None,
                    adapter: Box::new(AgyAdapter::new("agy")),
                    program: "/bin/sh".into(),
                    extra_args: vec![dir.join("agent.sh").to_string_lossy().into_owned()],
                    default_model: None,
                    default_effort: None,
                    env: LaunchEnv::default(),
                    approval: Ok(profile_default),
                })
            }));
            assert!(pump_until(ctx, 10, || session.status().alive));
            assert_eq!(session.status().mode, Mode::Ask);
            let modes = |seen: &Seen| {
                seen.borrow()
                    .iter()
                    .filter(|e| matches!(e.event, Event::ModeChanged { .. }))
                    .count()
            };
            let before = modes(&seen);

            session.switch(Driver::Agy, Some("gemini-flash".into()), None);
            assert_eq!(session.status().mode, Mode::Ask, "model switch");
            let argv = session.launch_spec().argv;
            assert!(!argv.iter().any(|a| a == "plan"), "{argv:?}");
            assert!(
                argv.iter().any(|a| a == "--dangerously-skip-permissions"),
                "Ask with the hook is skip-permissions behind the hook: {argv:?}"
            );

            // Compact by handoff restarts the same agent on a fresh launch.
            session
                .inner
                .create_with_handoff(Driver::Agy, None, None, false, 0, None);
            assert_eq!(session.status().mode, Mode::Ask, "compact");
            let argv = session.launch_spec().argv;
            assert!(!argv.iter().any(|a| a == "plan"), "{argv:?}");
            assert_eq!(modes(&seen), before, "no silent or announced mode change");
        });
    }

    /// The canary found the hook not gating agy: the thread is forced into dangerous permissive
    /// mode in place.
    fn hook_missing_error(seen: &Seen) -> bool {
        has(seen, |e| {
            matches!(e, Event::PermissionsForced { reason: Some(_) })
        })
    }

    /// The hook proves for the start, then stops proving: the canary's fresh proof fails.
    fn proof_holds_then_fails() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        set_test_hook_check(std::sync::Arc::new(move |_| {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                Ok(())
            } else {
                Err("a hook file appeared".to_owned())
            }
        }));
    }

    /// Real agy 1.4 step frames, fed through the adapter: each of these steps runs unasked if
    /// the hook is not firing, so the canary must trip on every one of them.
    #[test]
    fn agy_1_4_steps_with_no_hook_query_trip_the_canary() {
        for (tool, params) in [
            ("edit_file", serde_json::json!({"Path": "/w/a.rs"})),
            (
                "manage_task",
                serde_json::json!({"Action": "status", "TaskId": "t1"}),
            ),
            (
                "manage_task",
                serde_json::json!({"Action": "kill", "TaskId": "t1"}),
            ),
            (
                "schedule",
                serde_json::json!({"DurationSeconds": 60, "Prompt": "again"}),
            ),
            (
                "send_message",
                serde_json::json!({"Recipient": "r", "Message": "m"}),
            ),
            ("manage_subagents", serde_json::json!({"Action": "list"})),
            ("define_subagent", serde_json::json!({"Name": "helper"})),
            ("browser_subagent", serde_json::json!({"Task": "look"})),
        ] {
            let step = serde_json::json!({"event": "step_update", "conversation_id": "c1",
                "step_update": {"conversation_id": "c1", "state": "RUNNING", "step_index": 1,
                    "step_type": "tool", "tool_name": tool,
                    "tool_info": {"parameters": params}}})
            .to_string();
            in_loop(|ctx| {
                proof_holds_then_fails();
                let tmp = tempfile::tempdir().expect("tmp");
                let store = Rc::new(Store::open_in_memory().expect("store"));
                let thread = fresh(&store, "/w");
                let (sink, seen) = make_sink();
                let handle = bound_handle(tmp.path());
                let open = scripted(tmp.path(), &format!("echo '{step}'\nexec sleep 30"));
                let session = ChatSession::new(
                    Box::new(AgyAdapter::new("agy")),
                    open,
                    store,
                    thread,
                    sink,
                    Some(handle),
                );
                session.set_canary_grace(Duration::from_millis(200));
                assert!(
                    pump_until(ctx, 15, || hook_missing_error(&seen)),
                    "the canary let {tool} {params} run unasked"
                );
                session.shutdown(false);
            });
        }
    }

    /// A step with no hook query whose hook no longer proves: agy is never stopped or restarted.
    /// It carries on, the thread forced into dangerous permissive mode in place, and the user's
    /// own mode is kept.
    #[test]
    fn a_tool_with_no_hook_query_forces_agy_in_place_and_never_restarts_it() {
        in_loop(|ctx| {
            proof_holds_then_fails();
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (sink, seen) = make_sink();
            let handle = bound_handle(tmp.path());
            let open = scripted(tmp.path(), &format!("echo '{STEP}'\nexec sleep 30"));
            let session = ChatSession::new(
                Box::new(AgyAdapter::new("agy")),
                open,
                store,
                thread,
                sink,
                Some(handle),
            );
            session.set_canary_grace(Duration::from_millis(200));
            assert!(
                pump_until(ctx, 15, || hook_missing_error(&seen)),
                "no canary"
            );
            // Give a restart, were there one, time to show up.
            pump_until(ctx, 1, || false);
            let args = lines(tmp.path().join("args.log"));
            assert_eq!(args.len(), 1, "agy was restarted: {args:?}");
            assert!(session.status().alive, "agy was stopped");
            assert_eq!(session.status().mode, Mode::Ask, "the user's mode is kept");
            session.shutdown(false);
        });
    }

    /// A Claude script that exits on its first launch (`first_exit`) and stays up afterwards.
    fn exits_once(dir: &Path, first_exit: i32) -> OpenSession {
        scripted(
            dir,
            &format!(
                "if [ \"$(wc -l < \"$D/args.log\")\" -le 1 ]; then exit {first_exit}; fi\n\
                 echo '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s1\",\"model\":\"m\"}}'\n\
                 exec sleep 30"
            ),
        )
    }

    fn not_running_error(seen: &Seen) -> bool {
        has(
            seen,
            |e| matches!(e, Event::Error { message } if message.contains("not running")),
        )
    }

    /// The agent exited on its own; the user then picks a mode. The agent starts again in it,
    /// as a message would start it, and the thread never says "The agent is not running".
    #[test]
    fn a_mode_picked_on_a_stopped_agent_starts_it_in_that_mode() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (sink, seen) = make_sink();
            let session = ChatSession::new(
                Box::new(agent_core::claude::ClaudeAdapter::new()),
                exits_once(tmp.path(), 0),
                store,
                thread,
                sink,
                None,
            );
            assert!(
                pump_until(ctx, 10, || !session.status().alive),
                "never exited"
            );
            ChatBackend::set_mode(&*session, Mode::Plan);
            let log = tmp.path().join("args.log");
            assert!(
                pump_until(ctx, 10, || lines(log.clone()).len() == 2),
                "the mode change did not start the agent"
            );
            assert!(lines(log).last().is_some_and(|a| a.contains("plan")));
            assert!(!not_running_error(&seen));
            assert_eq!(session.status().mode, Mode::Plan);
            session.shutdown(false);
        });
    }

    /// An agent that exits with an error nobody asked for is started again on its own, resuming
    /// its session, and the thread says so.
    #[test]
    fn an_agent_that_crashes_is_started_again() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (sink, seen) = make_sink();
            let session = ChatSession::new(
                Box::new(agent_core::claude::ClaudeAdapter::new()),
                exits_once(tmp.path(), 3),
                store,
                thread,
                sink,
                None,
            );
            let log = tmp.path().join("args.log");
            assert!(
                pump_until(ctx, 10, || lines(log.clone()).len() == 2
                    && session.status().alive),
                "the crashed agent was not started again"
            );
            assert!(has(&seen, |e| matches!(e, Event::Notice { text }
                if text.contains("exited unexpectedly"))));
            session.shutdown(false);
        });
    }

    /// A second unpaired step forces agy even with its hook still proving; from then on agy
    /// counts as unable to ask, so a mode the user picks is kept, never sent to the process
    /// or turned into a restart.
    #[test]
    fn a_second_unpaired_step_forces_agy_and_mode_picks_are_kept() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (sink, seen) = make_sink();
            let handle = bound_handle(tmp.path());
            let session = ChatSession::new(
                Box::new(AgyAdapter::new("agy")),
                scripted(tmp.path(), "exec sleep 30"),
                store,
                thread,
                sink,
                Some(handle),
            );
            assert!(pump_until(ctx, 10, || session.status().alive));
            assert!(!session.inner.ask_unavailable());
            session.inner.canary_verdict(Ok(()));
            assert!(!hook_missing_error(&seen), "one miss forced the thread");
            session.inner.canary_verdict(Ok(()));
            assert!(hook_missing_error(&seen), "a second miss did not force it");
            assert!(session.inner.ask_unavailable());
            let generation = session.inner.generation.get();
            session.set_mode(Mode::AcceptEdits);
            assert_eq!(session.status().mode, Mode::AcceptEdits);
            assert_eq!(session.inner.generation.get(), generation, "no restart");
            session.shutdown(false);
        });
    }

    /// One step with no hook query while the hook still proves installed is taken for a pairing
    /// the app missed: agy carries on, gated as before, and the thread is not forced.
    #[test]
    fn one_unpaired_step_with_a_proven_hook_carries_on() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (sink, seen) = make_sink();
            let handle = bound_handle(tmp.path());
            let open = scripted(tmp.path(), &format!("echo '{STEP}'\nexec sleep 30"));
            let session = ChatSession::new(
                Box::new(AgyAdapter::new("agy")),
                open,
                store,
                thread,
                sink,
                Some(handle),
            );
            session.set_canary_grace(Duration::from_millis(100));
            pump_until(ctx, 2, || false);
            assert!(!hook_missing_error(&seen), "one miss forced the thread");
            assert_eq!(lines(tmp.path().join("args.log")).len(), 1);
            assert!(session.status().alive);
            session.shutdown(false);
        });
    }

    /// A tool step whose agy is gone before the grace ends (it exited, or the thread was stopped)
    /// trips nothing: the canary watches a running process, and must not start one in Plan mode.
    #[test]
    fn the_canary_never_restarts_an_agy_that_already_stopped() {
        for stop_it in [false, true] {
            in_loop(|ctx| {
                let tmp = tempfile::tempdir().expect("tmp");
                let store = Rc::new(Store::open_in_memory().expect("store"));
                let thread = fresh(&store, "/w");
                let (sink, seen) = make_sink();
                let handle = bound_handle(tmp.path());
                // Exits on its own, or lives until the test stops it.
                let tail = if stop_it { "\nexec sleep 30" } else { "" };
                let open = scripted(tmp.path(), &format!("echo '{STEP}'{tail}"));
                let session = ChatSession::new(
                    Box::new(AgyAdapter::new("agy")),
                    open,
                    store,
                    thread,
                    sink,
                    Some(handle),
                );
                session.set_canary_grace(Duration::from_millis(200));
                let started = |seen: &Seen| has(seen, |e| matches!(e, Event::ItemStarted { .. }));
                assert!(pump_until(ctx, 15, || started(&seen)), "no tool step");
                if stop_it {
                    session.inner.stop_current();
                }
                assert!(
                    pump_until(ctx, 15, || !session.status().alive),
                    "agy still running"
                );
                // Well past the grace: nothing trips, nothing starts again.
                assert!(
                    !pump_until(ctx, 1, || hook_missing_error(&seen)),
                    "the canary tripped on a stopped agy (stop_it: {stop_it})"
                );
                assert_eq!(
                    lines(tmp.path().join("args.log")).len(),
                    1,
                    "agy was started again (stop_it: {stop_it})"
                );
                assert!(!session.status().alive);
            });
        }
    }

    /// `STEP` ended in error with `message`, as agy reports it.
    fn step_error(message: &str) -> String {
        serde_json::json!({"event": "step_update", "conversation_id": "c1", "step_update": {
            "conversation_id": "c1", "state": "ERROR", "step_index": 1, "step_type": "tool",
            "tool_name": "run_command",
            "tool_info": {"error": {"message": message, "type": "TOOL_ERROR"}}}})
        .to_string()
    }

    /// A hooked agy whose tool step, with no hook query, ran and then failed. Its failure is no
    /// excuse: the step ran unasked, so the canary still trips, whatever the error says.
    #[test]
    fn a_step_that_ran_and_failed_with_no_hook_query_still_trips_the_canary() {
        in_loop(|ctx| {
            proof_holds_then_fails();
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (sink, seen) = make_sink();
            let handle = bound_handle(tmp.path());
            // Its error quotes words the canary once took for a refusal.
            let failed = step_error("pre-commit hook refused the commit: permission denied");
            let open = scripted(
                tmp.path(),
                &format!("echo '{STEP}'\necho '{failed}'\nexec sleep 30"),
            );
            let session = ChatSession::new(
                Box::new(AgyAdapter::new("agy")),
                open,
                store,
                thread,
                sink,
                Some(handle),
            );
            session.set_canary_grace(Duration::from_millis(200));
            let failed_seen = |seen: &Seen| {
                has(seen, |e| {
                    matches!(
                        e,
                        Event::ItemCompleted {
                            status: ItemStatus::Failed,
                            ..
                        }
                    )
                })
            };
            assert!(pump_until(ctx, 15, || failed_seen(&seen)), "no failure");
            assert!(
                pump_until(ctx, 15, || hook_missing_error(&seen)),
                "the canary let a step that ran unasked pass"
            );
            assert_eq!(lines(tmp.path().join("args.log")).len(), 1, "no restart");
            session.shutdown(false);
        });
    }

    /// A step a hook refused before it ran (agy reports it `Declined`) ran nothing, so it trips
    /// nothing, even with no query of ours.
    #[test]
    fn a_step_a_hook_refused_before_running_does_not_trip_the_canary() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (sink, seen) = make_sink();
            let handle = bound_handle(tmp.path());
            let refused = step_error("tool call denied by pre-tool hook: denied elsewhere");
            let open = scripted(
                tmp.path(),
                &format!("echo '{STEP}'\necho '{refused}'\nexec sleep 30"),
            );
            let session = ChatSession::new(
                Box::new(AgyAdapter::new("agy")),
                open,
                store,
                thread,
                sink,
                Some(handle),
            );
            session.set_canary_grace(Duration::from_millis(200));
            let declined = |seen: &Seen| {
                has(seen, |e| {
                    matches!(
                        e,
                        Event::ItemCompleted {
                            status: ItemStatus::Declined,
                            ..
                        }
                    )
                })
            };
            assert!(pump_until(ctx, 15, || declined(&seen)), "no refusal");
            // Well past the grace: nothing trips, nothing starts again.
            assert!(
                !pump_until(ctx, 1, || hook_missing_error(&seen)),
                "the canary tripped on a step that never ran"
            );
            assert_eq!(lines(tmp.path().join("args.log")).len(), 1);
            assert!(session.status().alive);
            session.shutdown(false);
        });
    }

    #[test]
    fn agy_stop_turn_denies_the_hook_and_interrupts_the_turn() {
        in_loop(|ctx| {
            use std::io::{BufRead as _, Write as _};
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (sink, seen) = make_sink();
            let handle = bound_handle(tmp.path());
            let socket = handle.socket_path().to_owned();
            let log: Log = Rc::default();
            let session = ChatSession::new(
                FakeAdapter::boxed(Driver::Agy, &log),
                scripted(tmp.path(), "exec sleep 30"),
                store,
                thread,
                sink,
                Some(handle),
            );
            let mut hook = std::os::unix::net::UnixStream::connect(&socket).expect("connect");
            let query = agent_core::approval::ApprovalQuery {
                id: "h1".into(),
                conversation_id: "c1".into(),
                tool: "run_command".into(),
                args: serde_json::json!({"CommandLine": "git push"}),
                cwd: None,
            };
            writeln!(
                hook,
                "{}",
                agent_core::approval::encode_query(&query).expect("enc")
            )
            .expect("send");
            assert!(pump_until(ctx, 10, || has(&seen, |e| {
                matches!(e, Event::ApprovalRequested { options, .. } if options.contains(&Decision::Cancel))
            })));
            session.respond_approval("h1", Decision::Cancel);
            assert_eq!(resolution(&seen, "h1"), Some(Decision::Cancel));
            assert!(
                log.borrow().iter().any(|c| matches!(c, Command::Interrupt)),
                "the turn is interrupted like the stop button"
            );
            hook.set_nonblocking(true).expect("nonblocking");
            let mut reader = std::io::BufReader::new(&hook);
            let mut reply = String::new();
            assert!(pump_until(ctx, 10, || {
                let _ = reader.read_line(&mut reply);
                reply.ends_with('\n')
            }));
            let reply = agent_core::approval::parse_reply(&reply).expect("reply");
            assert_eq!(reply.decision, Decision::Deny, "agy hears a deny");
        });
    }

    #[test]
    fn a_second_or_expired_agy_answer_sends_no_approval_command() {
        for expired in [false, true] {
            in_loop(|ctx| {
                use std::io::Write as _;
                let tmp = tempfile::tempdir().expect("tmp");
                let store = Rc::new(Store::open_in_memory().expect("store"));
                let thread = fresh(&store, "/w");
                let (sink, seen) = make_sink();
                let handle = bound_handle(tmp.path());
                let log: Log = Rc::default();
                let session = ChatSession::new(
                    FakeAdapter::boxed(Driver::Agy, &log),
                    scripted(tmp.path(), "exec sleep 30"),
                    store,
                    thread,
                    sink,
                    Some(handle.clone()),
                );
                let mut hook =
                    std::os::unix::net::UnixStream::connect(handle.socket_path()).expect("connect");
                let query = agent_core::approval::ApprovalQuery {
                    id: "h1".into(),
                    conversation_id: "c1".into(),
                    tool: "run_command".into(),
                    args: serde_json::json!({"CommandLine": "ls"}),
                    cwd: None,
                };
                writeln!(
                    hook,
                    "{}",
                    agent_core::approval::encode_query(&query).expect("encode")
                )
                .expect("send");
                assert!(pump_until(ctx, 10, || handle.has_pending("h1")));
                if expired {
                    handle.expire_all("the approval deadline passed");
                } else {
                    session.respond_approval("h1", Decision::AllowForSession);
                }
                session.respond_approval("h1", Decision::AllowAlways);
                assert!(!log
                    .borrow()
                    .iter()
                    .any(|c| matches!(c, Command::Approve { .. })));
                if !expired {
                    assert!(pump_until(ctx, 10, || resolution(&seen, "h1")
                        == Some(Decision::AllowForSession)));
                }
            });
        }
    }

    #[test]
    fn a_hookless_agy_answer_reports_unsupported_and_never_resolves() {
        in_loop(|_| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (session, seen) = harness(
                Box::new(AgyAdapter::new("agy")),
                fake_agy(tmp.path()),
                &store,
                &thread,
            );
            for decision in [
                Decision::Allow,
                Decision::AllowForSession,
                Decision::AllowAlways,
                Decision::Deny,
                Decision::Cancel,
            ] {
                let before = seen.borrow().len();
                session.respond_approval("gone", decision);
                assert!(
                    seen.borrow()[before..].iter().any(|e| matches!(&e.event,
                    Event::Error { message } if message.contains("not supported"))),
                    "{decision:?}"
                );
                assert_eq!(resolution(&seen, "gone"), None);
                assert!(session.inner.session_rules.borrow().rules.is_empty());
            }
        });
    }

    #[test]
    fn agy_stop_turn_interrupts_after_plan_denies_the_pending_hook_card() {
        in_loop(|ctx| {
            use std::io::Write as _;
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (sink, seen) = make_sink();
            let handle = bound_handle(tmp.path());
            let socket = handle.socket_path().to_owned();
            let log: Log = Rc::default();
            let session = ChatSession::new(
                FakeAdapter::boxed(Driver::Agy, &log),
                scripted(tmp.path(), "exec sleep 30"),
                store,
                thread,
                sink,
                Some(handle.clone()),
            );
            session.send_prompt("first");
            let mut hook = std::os::unix::net::UnixStream::connect(socket).expect("connect");
            let query = agent_core::approval::ApprovalQuery {
                id: "h1".into(),
                conversation_id: "c1".into(),
                tool: "run_command".into(),
                args: serde_json::json!({"CommandLine": "touch x"}),
                cwd: None,
            };
            writeln!(
                hook,
                "{}",
                agent_core::approval::encode_query(&query).expect("query")
            )
            .expect("send");
            assert!(pump_until(ctx, 10, || handle.has_pending("h1")));
            session.set_mode(Mode::Plan);
            assert!(!handle.has_pending("h1"));
            assert_eq!(resolution(&seen, "h1"), Some(Decision::Deny));
            session.respond_approval("h1", Decision::Cancel);
            assert_eq!(
                log.borrow()
                    .iter()
                    .filter(|c| matches!(c, Command::Interrupt))
                    .count(),
                1
            );
            assert!(!log
                .borrow()
                .iter()
                .any(|c| matches!(c, Command::Approve { .. })));
            assert_eq!(
                resolution(&seen, "h1"),
                Some(Decision::Deny),
                "a stale Cancel does not overwrite the denial"
            );
            let resolutions = seen
                .borrow()
                .iter()
                .filter_map(|e| match e.event {
                    Event::ApprovalResolved { decision } if e.request.as_deref() == Some("h1") => {
                        Some(decision)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(resolutions, [Decision::Deny]);
        });
    }

    /// Runs a hooked agy that sends `queries` (as the hook would) and then prints `steps`;
    /// whether the canary tripped.
    fn canary_trips(
        queries: &[(&str, serde_json::Value)],
        steps: &[(&str, serde_json::Value)],
    ) -> bool {
        let tripped = Cell::new(false);
        in_loop(|ctx| {
            use std::io::Write as _;
            // An unpaired step re-proves the hook; a failing proof is what trips it.
            proof_holds_then_fails();
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (sink, seen) = make_sink();
            let handle = bound_handle(tmp.path());
            let socket = handle.socket_path().to_owned();
            let printed: Vec<String> = steps
                .iter()
                .enumerate()
                .map(|(i, (tool, params))| {
                    let line = serde_json::json!({"event": "step_update", "conversation_id": "c1",
                        "step_update": {"conversation_id": "c1", "state": "RUNNING",
                            "step_index": i + 1, "step_type": "tool", "tool_name": tool,
                            "tool_info": {"parameters": params}}});
                    format!("echo '{line}'")
                })
                .collect();
            let body = format!(
                "while [ ! -e \"$D/go\" ]; do sleep 0.05; done\n{}\nexec sleep 30",
                printed.join("\n")
            );
            let session = ChatSession::new(
                Box::new(AgyAdapter::new("agy")),
                scripted(tmp.path(), &body),
                store,
                thread,
                sink,
                Some(handle),
            );
            session.set_canary_grace(Duration::from_millis(300));
            let mut hooks = Vec::new();
            for (i, (tool, args)) in queries.iter().enumerate() {
                let mut hook = std::os::unix::net::UnixStream::connect(&socket).expect("connect");
                let query = agent_core::approval::ApprovalQuery {
                    id: format!("h{i}"),
                    conversation_id: "c1".into(),
                    tool: (*tool).into(),
                    args: args.clone(),
                    cwd: None,
                };
                writeln!(
                    hook,
                    "{}",
                    agent_core::approval::encode_query(&query).expect("enc")
                )
                .expect("send");
                hooks.push(hook);
            }
            // Let the server record the queries before the steps arrive.
            let _ = pump_until(ctx, 1, || false);
            std::fs::write(tmp.path().join("go"), "").expect("go");
            tripped.set(pump_until(ctx, 3, || hook_missing_error(&seen)));
            drop(hooks);
            session.shutdown(false);
        });
        tripped.get()
    }

    /// A query for one tool never covers an unhooked step of another, even one watched in the
    /// same group; each step uses up the query for its own tool.
    #[test]
    fn a_hook_query_covers_only_the_step_of_its_own_tool() {
        let run = ("run_command", serde_json::json!({"CommandLine": "ls"}));
        let kill = serde_json::json!({"Action": "kill", "TaskId": "t1"});
        let status = serde_json::json!({"Action": "status", "TaskId": "t1"});
        assert!(
            canary_trips(&[run], &[("manage_task", kill.clone())]),
            "a run_command query covered an unhooked manage_task"
        );
        assert!(
            !canary_trips(
                &[("manage_task", kill.clone())],
                &[("manage_task", kill.clone())]
            ),
            "a manage_task query did not cover its own step"
        );
        assert!(
            canary_trips(
                &[("manage_task", status.clone())],
                &[("manage_task", status), ("manage_task", kill)]
            ),
            "a consumed status query covered a later unhooked kill"
        );
    }

    #[test]
    fn a_tool_whose_hook_query_arrived_first_is_left_alone() {
        in_loop(|ctx| {
            use std::io::Write as _;
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (sink, seen) = make_sink();
            let handle = bound_handle(tmp.path());
            let socket = handle.socket_path().to_owned();
            // agy prints the step only once the test has sent the hook query.
            let body = format!(
                "while [ ! -e \"$D/go\" ]; do sleep 0.05; done\necho '{STEP}'\nexec sleep 30"
            );
            let session = ChatSession::new(
                Box::new(AgyAdapter::new("agy")),
                scripted(tmp.path(), &body),
                store,
                thread,
                sink,
                Some(handle),
            );
            session.set_canary_grace(Duration::from_millis(200));
            let mut hook = std::os::unix::net::UnixStream::connect(&socket).expect("connect");
            let query = agent_core::approval::ApprovalQuery {
                id: "h1".into(),
                conversation_id: "c1".into(),
                tool: "run_command".into(),
                args: serde_json::json!({"CommandLine": "touch x"}),
                cwd: None,
            };
            writeln!(
                hook,
                "{}",
                agent_core::approval::encode_query(&query).expect("enc")
            )
            .expect("send");
            assert!(pump_until(ctx, 10, || has(&seen, |e| {
                matches!(e, Event::ApprovalRequested { .. })
            })));
            std::fs::write(tmp.path().join("go"), "").expect("go");
            // Long enough for the step to arrive and the grace to pass.
            assert!(
                !pump_until(ctx, 2, || hook_missing_error(&seen)),
                "false positive"
            );
            assert_eq!(lines(tmp.path().join("args.log")).len(), 1, "not restarted");
            assert_eq!(session.status().mode, Mode::Ask);
        });
    }

    /// Hookless agy runs forced into dangerous permissive mode: every launch carries the skip
    /// flag alone, a mode the user picks is kept (stored and shown) without a restart, and a
    /// model switch keeps it.
    #[test]
    fn hookless_agy_runs_forced_and_keeps_every_mode_the_user_picks() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (session, seen) = harness(
                Box::new(AgyAdapter::new("agy")),
                scripted(tmp.path(), "exec sleep 30"),
                &store,
                &thread,
            );
            assert_eq!(session.status().mode, Mode::Ask);
            assert!(has(&seen, |e| matches!(
                e,
                Event::PermissionsForced { reason: Some(_) }
            )));
            assert!(pump_until(ctx, 10, || lines(tmp.path().join("args.log"))
                .len()
                == 1));

            for mode in [Mode::AcceptEdits, Mode::Plan, Mode::Ask] {
                session.set_mode(mode);
                assert_eq!(session.status().mode, mode);
                assert_eq!(session.inner.wanted_mode.get(), mode);
            }
            assert_eq!(lines(tmp.path().join("args.log")).len(), 1, "no restart");

            // A model switch (respawn) keeps the mode, and the launch stays forced.
            session.switch(Driver::Agy, Some("gemini-flash".into()), None);
            assert_eq!(session.status().mode, Mode::Ask);
            assert!(pump_until(ctx, 10, || lines(tmp.path().join("args.log"))
                .len()
                == 2));
            let args = lines(tmp.path().join("args.log"));
            assert!(
                args.iter()
                    .all(|a| a.contains("--dangerously-skip-permissions")
                        && !a.split(' ').any(|w| w == "--mode")),
                "{args:?}"
            );
        });
    }

    #[test]
    fn a_failed_new_provider_thread_leaves_the_old_agent_running() {
        in_loop(|_| {
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let (sink, seen) = make_sink();
            let log: Log = Rc::default();
            // A thread the store does not know: no provider thread can be created for it.
            let session = ChatSession::new(
                FakeAdapter::boxed(Driver::Agy, &log),
                OpenSession {
                    model: Some("gemini-pro".into()),
                    mode: Mode::Plan,
                    ..open_session("unused", Vec::new(), "/")
                },
                store,
                "no-such-thread".into(),
                sink,
                None,
            );
            session.set_adapter_factory(Rc::new(move |d, _| {
                launch_of(FakeAdapter::boxed(d, &Log::default()))
            }));
            assert!(session.status().alive);
            session.switch(Driver::Claude, Some("opus".into()), None);
            assert!(has(
                &seen,
                |e| matches!(e, Event::Error { message } if message.contains("Could not start"))
            ));
            let status = session.status();
            assert_eq!(status.driver, Driver::Agy, "still the old agent");
            assert!(status.alive, "and still running");
        });
    }

    #[test]
    fn a_switch_to_an_agent_that_is_not_ready_is_refused_and_changes_nothing() {
        in_loop(|_| {
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let log: Log = Rc::default();
            let (session, seen) = harness(
                FakeAdapter::boxed(Driver::Agy, &log),
                OpenSession {
                    model: Some("gemini-pro".into()),
                    mode: Mode::Plan,
                    ..open_session("unused", Vec::new(), "/")
                },
                &store,
                &thread,
            );
            session.set_adapter_factory(Rc::new(|d, _| {
                Err(format!("{} is not available", d.info().long_label))
            }));
            session.switch(Driver::Claude, Some("opus".into()), None);
            assert!(has(&seen, |e| matches!(e, Event::Error { message }
                if message == "Claude is not available")));
            assert_eq!(session.status().driver, Driver::Agy, "still the old agent");
            assert!(session.status().alive);
            assert_eq!(store.provider_threads(&thread).expect("pts").len(), 1);
        });
    }

    #[test]
    fn an_adapter_that_cannot_set_the_model_is_respawned_without_a_borrow_panic() {
        in_loop(|_| {
            let tmp = tempfile::tempdir().expect("tmp");
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, &tmp.path().to_string_lossy());
            let log: Log = Rc::default();
            let (session, seen) = harness(
                FakeAdapter::refusing_set_model(Driver::Agy, &log),
                OpenSession {
                    model: Some("gemini-pro".into()),
                    mode: Mode::Plan,
                    resume: Some("native-1".into()),
                    ..open_session("unused", Vec::new(), "/")
                },
                &store,
                &thread,
            );
            session.switch(Driver::Agy, Some("gemini-flash".into()), None);
            assert!(has(
                &seen,
                |e| matches!(e, Event::ModelChangeRequested { model } if model == "gemini-flash")
            ));
            let status = session.status();
            assert_eq!(status.model.as_deref(), Some("gemini-pro"));
            assert_eq!(status.pending_model.as_deref(), Some("gemini-flash"));
            assert!(status.alive);
        });
    }

    #[test]
    fn slash_commands_are_recognised_by_their_first_word_only() {
        for yes in ["/model", "/compact now", "  /usage", "/user:thing arg"] {
            assert!(Inner::is_slash_command(yes), "{yes}");
        }
        for no in ["", "/", "/home/me/file.rs explain", "hello /model", "//x"] {
            assert!(!Inner::is_slash_command(no), "{no}");
        }
    }

    #[test]
    fn a_confirmed_model_switch_stops_the_active_turn_and_resumes_with_the_choice() {
        in_loop(|_| {
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let log: Log = Rc::default();
            let (session, seen) = harness(
                FakeAdapter::with_open_turn(Driver::Claude, &log),
                open_on("sonnet"),
                &store,
                &thread,
            );
            session.inner.emit(Envelope::new(Event::SessionStarted {
                native_id: "native-before-switch".into(),
                model: Some("sonnet".into()),
                cwd: None,
            }));
            session.inner.emit(Envelope::new(Event::TurnStarted {
                model: Some("sonnet".into()),
            }));
            let before = session.inner.generation.get();
            session.switch(Driver::Claude, Some("opus".into()), None);
            assert!(
                session.status().running_turn,
                "the replacement turn continues automatically"
            );
            let sent = prompts(&log);
            assert_eq!(sent.len(), 1, "continue exactly once");
            assert!(sent[0].contains("Continue the unfinished task after the model switch."));
            assert_eq!(session.status().pending_model.as_deref(), Some("opus"));
            assert!(session.inner.generation.get() > before);
            assert_eq!(session.inner.open.borrow().model.as_deref(), Some("opus"));
            assert_eq!(
                session.inner.open.borrow().resume.as_deref(),
                Some("native-before-switch")
            );
            assert!(has(&seen, |e| matches!(
                e,
                Event::TurnCompleted {
                    state: TurnState::Interrupted,
                    ..
                }
            )));
        });
    }

    fn pt_of(store: &Store, thread: &str) -> ProviderThreadId {
        create_provider_thread(store, thread, Driver::Agy, Some("gemini-pro")).expect("pt")
    }

    fn staged(id: char) -> PromptImage {
        PromptImage {
            meta: agent_core::attachment::AttachmentRef {
                id: id.to_string().repeat(64),
                kind: agent_core::attachment::AttachmentKind::Image,
                mime: "image/png".into(),
                width: 4,
                height: 3,
                bytes: 3,
                name: Some("shot.png".into()),
                origin: agent_core::attachment::Origin::User,
            },
            path: format!("/data/{id}.png"),
            data_base64: "AAAA".into(),
        }
    }

    /// A reply's local images are read only as the read policy allows without asking: one in
    /// the thread's folder is stored as shown by the agent; one outside it, a link leading out,
    /// a missing file and a file that is not an image are not, and nothing is asked.
    #[test]
    fn a_reply_shows_only_the_local_images_it_may_read_unasked() {
        use std::os::unix::fs::symlink;
        // A 1×1 PNG.
        let png = agent_kit::attachments::from_base64(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
        )
        .expect("png");
        let root = tempfile::tempdir().expect("dir");
        let work = root.path().join("work");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(work.join("out")).expect("work");
        std::fs::create_dir_all(&outside).expect("outside");
        std::fs::write(work.join("out/chart.png"), &png).expect("chart");
        std::fs::write(outside.join("secret.png"), &png).expect("secret");
        symlink(outside.join("secret.png"), work.join("link.png")).expect("link");
        std::fs::write(work.join("notes.png"), "not an image").expect("notes");
        let paths: Vec<String> = [
            "out/chart.png",
            "../outside/secret.png",
            "link.png",
            "missing.png",
            "notes.png",
        ]
        .map(str::to_owned)
        .to_vec();
        let refs = capture_reply_images(&work.to_string_lossy(), &paths);
        assert_eq!(refs.len(), 1, "{refs:?}");
        assert_eq!(refs[0].origin, agent_core::attachment::Origin::AgentShown);
        assert_eq!(refs[0].name.as_deref(), Some("chart.png"));
        assert_eq!((refs[0].width, refs[0].height), (1, 1));
    }

    /// Images go to the adapter with their prompt, are stored by ref with the message (never
    /// their bytes), wait with a queued message, and come back with it when it is pulled back.
    #[test]
    fn images_travel_with_their_message_and_never_into_the_store_as_bytes() {
        in_loop(|_| {
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let log: Log = Rc::default();
            let (session, seen) = harness(
                FakeAdapter::boxed(Driver::Claude, &log),
                open_on("sonnet"),
                &store,
                &thread,
            );
            session.send_input(&PromptInput {
                text: "what is this?".into(),
                images: vec![staged('a')],
            });
            let sent: Vec<_> = log
                .borrow()
                .iter()
                .filter_map(|c| match c {
                    Command::Prompt { text, attachments } => {
                        Some((text.clone(), attachments.clone()))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(sent.len(), 1, "{sent:?}");
            assert_eq!(sent[0].0, "what is this?");
            assert_eq!(sent[0].1.len(), 1);
            assert_eq!(sent[0].1[0].meta.id, "a".repeat(64));
            assert_eq!(sent[0].1[0].path, "/data/a.png");
            // The view saw the refs on the message's first start.
            assert!(has(
                &seen,
                |e| matches!(e, Event::ItemStarted { kind: ItemKind::UserMessage, input, .. }
                if agent_core::attachment::refs_in(input.as_ref()).len() == 1)
            ));
            let stored =
                serde_json::to_string(&store.events(&thread, None, 50).expect("ev")).expect("json");
            assert!(stored.contains(&"a".repeat(64)));
            assert!(!stored.contains("AAAA"), "image bytes reached the store");

            // A turn is running: the next message waits, images and all, and comes back whole.
            session.queue_input(&PromptInput {
                text: "and this".into(),
                images: vec![staged('b'), staged('c')],
            });
            let (_, back) = session.pop_queued_input().expect("queued");
            assert_eq!(back.text, "and this");
            assert_eq!(back.images, vec![staged('b'), staged('c')]);
        });
    }

    #[test]
    fn submitted_work_switches_before_turn_started_and_carries_the_original_task() {
        in_loop(|_| {
            for native in [None, Some("native-submitted")] {
                let store = Rc::new(Store::open_in_memory().expect("store"));
                let thread = fresh(&store, "/w");
                let log: Log = Rc::default();
                let (session, _) = harness(
                    FakeAdapter::boxed(Driver::Claude, &log),
                    open_on("sonnet"),
                    &store,
                    &thread,
                );
                if let Some(native) = native {
                    session.inner.emit(Envelope::new(Event::SessionStarted {
                        native_id: native.into(),
                        model: Some("sonnet".into()),
                        cwd: None,
                    }));
                }
                session.send_prompt("Finish the unique submitted task");
                assert!(
                    session.status().running_turn,
                    "submitted inference is busy before acknowledgement"
                );
                let before = session.inner.generation.get();
                session.switch(Driver::Claude, Some("opus".into()), None);
                assert!(session.inner.generation.get() > before);
                let sent = prompts(&log);
                assert_eq!(sent.len(), 2, "original submission plus one continuation");
                assert!(sent[1].contains("Finish the unique submitted task"));
                assert!(sent[1].contains("Do not repeat completed actions."));
                assert_eq!(session.inner.open.borrow().resume.as_deref(), native);
                session.shutdown(false);
            }
        });
    }

    /// A switch that hands the thread on reads it only once the store writer has caught up, and
    /// waits for that off the main thread: a writer still busy with earlier writes never freezes
    /// the window. Both a switch to another agent and a busy switch on the same agent; a prompt
    /// sent meanwhile waits for the new process.
    #[test]
    fn a_handoff_switch_waits_for_the_store_writer_off_the_main_thread() {
        use agent_kit::store_writer::StoreWriter;
        for same_agent in [false, true] {
            in_loop(|ctx| {
                let tmp = tempfile::tempdir().expect("tmp");
                let path = tmp.path().join("threads.sqlite");
                let store = Rc::new(Store::open(&path).expect("store"));
                let thread = fresh(&store, "/w");
                let writer = StoreWriter::spawn(&path).expect("writer");
                let handle = StoreHandle::Queued {
                    reader: store,
                    writer: writer.clone(),
                };
                let log: Log = Rc::default();
                let new_log: Log = Rc::default();
                let (session, seen) = if same_agent {
                    harness(
                        FakeAdapter::boxed(Driver::Claude, &log),
                        open_on("sonnet"),
                        &handle,
                        &thread,
                    )
                } else {
                    harness(
                        FakeAdapter::boxed(Driver::Agy, &log),
                        OpenSession {
                            model: Some("gemini-pro".into()),
                            mode: Mode::Plan,
                            ..open_session("unused", Vec::new(), "/")
                        },
                        &handle,
                        &thread,
                    )
                };
                let factory_log = new_log.clone();
                session.set_adapter_factory(Rc::new(move |d, _| {
                    launch_of(FakeAdapter::boxed(d, &factory_log))
                }));
                if same_agent {
                    session.send_prompt("the unfinished task");
                    assert!(session.status().running_turn);
                }
                let generation = session.inner.generation.get();
                // The writer is still busy with an earlier write for a while.
                writer
                    .write("a slow write", None, |_| {
                        std::thread::sleep(Duration::from_millis(1500));
                        Ok(())
                    })
                    .expect("queued");
                let started = std::time::Instant::now();
                session.switch(Driver::Claude, Some("opus".into()), None);
                let took = started.elapsed();
                assert!(
                    took < Duration::from_millis(500),
                    "the switch held the main thread for {took:?} (same agent: {same_agent})"
                );
                if !same_agent {
                    session.send_prompt("for the new agent");
                }
                assert!(
                    pump_until(ctx, 10, || session.inner.generation.get() > generation
                        && session.status().driver == Driver::Claude),
                    "the switch never went ahead (same agent: {same_agent})"
                );
                if same_agent {
                    let sent = prompts(&log);
                    assert_eq!(sent.len(), 2, "the task, then its continuation: {sent:?}");
                    assert!(sent[1].contains("the unfinished task"), "{sent:?}");
                } else {
                    assert!(has(&seen, |e| matches!(e, Event::Notice { text }
                        if text.starts_with("Switched to Claude")
                            || text.starts_with("Continuing in Claude"))));
                    assert!(prompts(&log).is_empty(), "nothing reached the old agent");
                    assert!(
                        pump_until(ctx, 5, || prompts(&new_log)
                            .iter()
                            .any(|p| p.contains("for the new agent"))),
                        "the prompt sent meanwhile went to the new agent"
                    );
                }
                session.shutdown(false);
            });
        }
    }

    #[test]
    fn reordered_model_replies_preserve_the_newest_request_and_latest_accepted_choice() {
        in_loop(|_| {
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let log: Log = Rc::default();
            let (session, _) = harness(
                FakeAdapter::boxed(Driver::Claude, &log),
                open_on("sonnet"),
                &store,
                &thread,
            );
            let requested = |model: &str, request: &str| {
                session.inner.emit(
                    Envelope::new(Event::ModelChangeRequested {
                        model: model.into(),
                    })
                    .request(request),
                )
            };
            let accepted = |model: &str, request: &str| {
                session.inner.emit(
                    Envelope::new(Event::ModelChanged {
                        model: model.into(),
                    })
                    .request(request),
                )
            };
            requested("opus", "older-opus");
            requested("haiku", "newer-haiku");
            accepted("opus", "older-opus");
            assert_eq!(session.status().pending_model.as_deref(), Some("haiku"));
            session.inner.emit(
                Envelope::new(Event::ModelChangeFailed {
                    model: "haiku".into(),
                    message: "unavailable".into(),
                })
                .request("newer-haiku"),
            );
            assert_eq!(session.status().model.as_deref(), Some("opus"));
            assert!(session.status().pending_model.is_none());
            assert_eq!(session.inner.open.borrow().model.as_deref(), Some("opus"));
            assert_eq!(
                store.provider_threads(&thread).expect("providers")[0].model,
                "opus"
            );

            requested("haiku", "old-haiku");
            requested("opus", "intervening-opus");
            requested("haiku", "latest-haiku");
            accepted("haiku", "old-haiku");
            assert_eq!(
                session.status().pending_model.as_deref(),
                Some("haiku"),
                "same model name cannot acknowledge a later request"
            );
            accepted("haiku", "latest-haiku");
            assert!(session.status().pending_model.is_none());
            session.shutdown(false);
        });
    }

    #[test]
    fn claude_aliases_follow_the_reported_family_and_actual_fallbacks_are_preserved() {
        assert_eq!(
            accepted_model_choice(Driver::Claude, Some("sonnet"), "claude-sonnet-4-6"),
            "sonnet"
        );
        assert_eq!(
            accepted_model_choice(Driver::Claude, Some("opus"), "claude-sonnet-4-6"),
            "claude-sonnet-4-6"
        );
        assert_eq!(
            accepted_model_choice(Driver::Codex, Some("sonnet"), "actual-model"),
            "actual-model"
        );
    }

    #[test]
    fn build_handoff_redacts_skips_empty_items_and_marks_open_ones_interrupted() {
        let secret = "ghp_abcdefghijklmnopqrstuvwxyz0123"; // gitleaks:allow
        let msg = |role: &str, kind: &str, text: &str, status: &str, id: &str| TranscriptMessage {
            role: role.into(),
            kind: kind.into(),
            text: text.into(),
            item_id: id.into(),
            status: status.into(),
            title: String::new(),
        };
        let history = [
            msg("user", "user_message", "run it", "open", "u1"),
            msg("tool", "command", &format!("out {secret}"), "open", "c1"),
            msg("tool", "tool", "", "open", "c2"),
            msg("assistant", "assistant_message", "done", "completed", "a1"),
        ];
        let handoff = build_handoff(&history, "Claude thread t");
        assert_eq!(handoff.carried, 3, "the empty item is skipped");
        assert_eq!(handoff.total, 3);
        let summary = &handoff.summary;
        assert!(!summary.contains(secret));
        assert!(summary.contains("****0123"));
        assert!(summary.contains("status=interrupted"));
        assert!(summary.contains("Claude thread t"));
        // The tool's output is carried as a tool's, fenced with this handoff's own marker.
        assert!(agent_core::handoff_budget::is_valid_fence(&handoff.fence));
        assert!(summary.contains(&format!(
            "<<<HANDOFF-{} BEGIN role=tool kind=command",
            handoff.fence
        )));
        assert_eq!(build_handoff(&[], "x").carried, 0);
        // Each handoff draws its own fence.
        assert_ne!(build_handoff(&history, "t").fence, handoff.fence);
    }

    // ---- app-owned approval rules ----

    /// A session on a real adapter whose process records what it is sent in `stdin.log`, with
    /// its Always rules in `dir`.
    fn recording(
        ctx: &glib::MainContext,
        dir: &Path,
        adapter: Box<dyn Adapter>,
    ) -> (Rc<ChatSession>, Seen) {
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &dir.to_string_lossy());
        let (sink, seen) = make_sink();
        let open = scripted(dir, "cat > \"$D/stdin.log\"");
        let session = ChatSession::new(adapter, open, store, thread, sink, None);
        (with_rules_in(ctx, dir, session), seen)
    }

    /// `session` with its Always rules in `dir`, once its process is up.
    fn with_rules_in(
        ctx: &glib::MainContext,
        dir: &Path,
        session: Rc<ChatSession>,
    ) -> Rc<ChatSession> {
        *session.inner.saved_rules.borrow_mut() = Some(crate::always_allow::StoreCache::new(
            dir.join(crate::always_allow::FILE_NAME),
        ));
        assert!(pump_until(ctx, 10, || session.inner.state.borrow().alive));
        session
    }

    fn feed(session: &ChatSession, line: &str) {
        let generation = session.inner.generation.get();
        session.inner.on_line(generation, line, false);
    }

    fn can_use_tool(id: &str, command: &str) -> String {
        serde_json::json!({"type": "control_request", "request_id": id, "request": {
            "subtype": "can_use_tool", "tool_name": "Bash", "tool_use_id": format!("tu-{id}"),
            "input": {"command": command},
            "permission_suggestions": [
                {"type": "addRules", "behavior": "allow", "destination": "localSettings",
                 "rules": [{"toolName": "Bash", "ruleContent": command}]},
                {"type": "setMode", "mode": "acceptEdits", "destination": "session"}]}})
        .to_string()
    }

    fn resolution(seen: &Seen, id: &str) -> Option<Decision> {
        seen.borrow().iter().find_map(|e| match e.event {
            Event::ApprovalResolved { decision } if e.request.as_deref() == Some(id) => {
                Some(decision)
            }
            _ => None,
        })
    }

    fn offered(seen: &Seen, id: &str) -> Vec<Decision> {
        seen.borrow()
            .iter()
            .find_map(|e| match &e.event {
                Event::ApprovalRequested { options, .. } if e.request.as_deref() == Some(id) => {
                    Some(options.clone())
                }
                _ => None,
            })
            .expect("approval card")
    }

    /// The Always rules in `dir` once the off-thread save has written `count` of them.
    fn saved_rules_once(
        ctx: &glib::MainContext,
        dir: &Path,
        count: usize,
    ) -> crate::always_allow::AlwaysRules {
        let file = dir.join(crate::always_allow::FILE_NAME);
        assert!(
            pump_until(ctx, 10, || {
                crate::always_allow::AlwaysRules::open(&file).is_ok_and(|r| r.rules.len() == count)
            }),
            "{count} saved rules"
        );
        crate::always_allow::AlwaysRules::open(&file).expect("saved")
    }

    fn stdin_log(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("stdin.log")).unwrap_or_default()
    }

    /// Live: after "Allow for session" on `touch b.tmp` with the user's exact pattern,
    /// `touch b.tmp` is answered by the app, while `mkdir dd` and `touch b.tmp; rm x` ask; Claude
    /// is never sent `updatedPermissions` and the mode stays Ask.
    #[test]
    fn claude_allow_for_session_is_app_owned_and_exact() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (session, seen) = recording(
                ctx,
                tmp.path(),
                Box::new(agent_core::claude::ClaudeAdapter::new()),
            );
            feed(&session, &can_use_tool("r1", "touch b.tmp"));
            assert!(offered(&seen, "r1").contains(&Decision::AllowForSession));
            let pattern = crate::always_allow::Rule::new("", "Bash", "touch b.tmp").expect("rule");
            session.respond_approval_with_rule("r1", Decision::AllowForSession, Some(pattern));
            assert_eq!(resolution(&seen, "r1"), Some(Decision::AllowForSession));
            assert!(pump_until(ctx, 10, || stdin_log(tmp.path()).contains("\"r1\"")));

            // These ask: fed first, so the auto-answer below proves they had their turn.
            feed(&session, &can_use_tool("r3", "mkdir dd"));
            feed(&session, &can_use_tool("r4", "touch b.tmp; rm x"));
            feed(&session, &can_use_tool("r2", "touch b.tmp"));
            assert!(pump_until(ctx, 10, || resolution(&seen, "r2").is_some()));
            assert_eq!(resolution(&seen, "r2"), Some(Decision::Allow));
            assert_eq!(resolution(&seen, "r3"), None, "mkdir dd asks");
            assert_eq!(resolution(&seen, "r4"), None, "a compound command asks");
            let r4 = offered(&seen, "r4");
            assert!(
                !r4.contains(&Decision::AllowForSession) && !r4.contains(&Decision::AllowAlways),
                "a command no rule can match offers no rule: {r4:?}"
            );

            assert!(pump_until(ctx, 10, || stdin_log(tmp.path()).contains("\"r2\"")));
            let log = stdin_log(tmp.path());
            assert!(!log.contains("updatedPermissions"), "{log}");
            assert!(!log.contains("acceptEdits"), "{log}");
            assert_eq!(session.inner.state.borrow().mode, Mode::Ask);
            assert!(!has(&seen, |e| matches!(e, Event::ModeChanged { .. })));
        });
    }

    /// A command carrying an `sk-` token reaches the view masked, in the title,
    /// input and reason; it is offered neither "Allow for session" nor "Always allow"; the
    /// user's prompt snapshot is masked too. The call the app answers is still the real one.
    #[test]
    fn a_secret_in_an_approval_or_prompt_reaches_the_view_masked() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (session, seen) = recording(
                ctx,
                tmp.path(),
                Box::new(agent_core::claude::ClaudeAdapter::new()),
            );
            let secret = "sk-abcdefghijklmnopqrstuvwxyz0123456789"; // gitleaks:allow
            feed(
                &session,
                &can_use_tool(
                    "c1",
                    &format!("curl -H 'x-key: {secret}' https://example.test"),
                ),
            );
            let card = seen
                .borrow()
                .iter()
                .find(|e| matches!(e.event, Event::ApprovalRequested { .. }))
                .cloned()
                .expect("approval card");
            let shown = serde_json::to_string(&card).expect("json");
            assert!(!shown.contains(secret), "the view saw the secret: {shown}");
            assert!(shown.contains("****6789"), "{shown}");
            let options = offered(&seen, "c1");
            assert!(options.contains(&Decision::Allow) && options.contains(&Decision::Deny));
            assert!(
                !options.contains(&Decision::AllowForSession)
                    && !options.contains(&Decision::AllowAlways),
                "a secret-bearing command offers no rule: {options:?}"
            );

            session.send_prompt(&format!("use {secret} please"));
            // Every other event kind is masked too, not only approvals.
            let leak = format!("key {secret} here");
            for event in [
                Event::ItemStarted {
                    kind: ItemKind::Command,
                    title: leak.clone(),
                    input: Some(serde_json::json!({"command": leak})),
                    parent: None,
                },
                Event::ItemCompleted {
                    status: ItemStatus::Failed,
                    output: Some(leak.clone()),
                    error: Some(leak.clone()),
                },
                Event::ContentDelta {
                    stream: StreamKind::Assistant,
                    text: leak.clone(),
                },
                Event::QuestionRequested {
                    source: Default::default(),
                    questions: vec![agent_core::event::Question {
                        id: "q".into(),
                        header: leak.clone(),
                        question: leak.clone(),
                        options: vec![agent_core::event::QuestionOption {
                            label: leak.clone(),
                            description: Some(leak.clone()),
                        }],
                        multi_select: false,
                    }],
                },
                Event::Notice { text: leak.clone() },
                Event::Error {
                    message: leak.clone(),
                },
                Event::TurnCompleted {
                    state: TurnState::Failed,
                    usage: None,
                    cost_usd: None,
                    error: Some(leak),
                    model: None,
                    billing: None,
                },
            ] {
                session.inner.emit(Envelope::new(event).item("i1"));
            }
            assert!(has(
                &seen,
                |e| matches!(e, Event::Notice { text } if text.contains("****6789"))
            ));
            let all = serde_json::to_string(&*seen.borrow()).expect("json");
            assert!(!all.contains(secret), "a secret reached the sink: {all}");
        });
    }

    /// `show_image`'s images go on the call's own tool item, as the agent's: the item its key
    /// names when that is an open `show_image` call, else the newest open one (agy's id may carry
    /// another prefix); a completed call or an ended turn takes none, and the turn's cap holds.
    #[test]
    fn show_image_attaches_to_its_own_tool_item() {
        use agent_core::attachment::{AttachmentRef, Origin, MAX_PER_TURN};
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (session, seen) = recording(
                ctx,
                tmp.path(),
                Box::new(agent_core::claude::ClaudeAdapter::new()),
            );
            let started = |id: &str, title: &str| {
                Envelope::new(Event::ItemStarted {
                    kind: ItemKind::McpTool,
                    title: title.into(),
                    input: Some(serde_json::json!({"images": [{"path": "a.png"}]})),
                    parent: None,
                })
                .item(id)
            };
            let image = |n: u8| AttachmentRef {
                id: format!("{n:064x}"),
                kind: Default::default(),
                mime: "image/png".into(),
                width: 4,
                height: 2,
                bytes: 10,
                name: Some("a.png".into()),
                origin: Origin::AgentShown,
            };
            let on = |id: &str| -> Vec<String> {
                seen.borrow()
                    .iter()
                    .filter(|e| e.item.as_deref() == Some(id))
                    .filter_map(|e| match &e.event {
                        Event::Attachments { refs } => Some(refs.clone()),
                        _ => None,
                    })
                    .flatten()
                    .inspect(|r| assert_eq!(r.origin, Origin::AgentShown))
                    .map(|r| r.id)
                    .collect()
            };
            let show = |exact: Option<&str>, refs| {
                session.show_agent_images(session.shown_from(exact.map(str::to_owned)), refs)
            };
            let turn_ended = || {
                Envelope::new(Event::TurnCompleted {
                    state: TurnState::Completed,
                    usage: None,
                    cost_usd: None,
                    error: None,
                    model: None,
                    billing: None,
                })
            };
            // Nothing open yet: nowhere to show it.
            assert!(show(None, vec![image(9)]).is_err());
            // A call whose item is announced only while its files are read.
            let early = session.shown_from(None);
            session
                .inner
                .emit(started("toolu_a", "mcp__agent_terminal__show_image"));
            session
                .inner
                .emit(started("toolu_b", "mcp__agent_terminal__show_image"));
            session
                .inner
                .emit(started("toolu_c", "mcp__agent_terminal__cross_agent_list"));

            assert_eq!(show(Some("toolu_a"), vec![image(1)]), Ok(1));
            assert_eq!(on("toolu_a"), vec![image(1).id]);
            // A key naming no open call: the newest open call.
            assert_eq!(show(Some("00000000:step-7"), vec![image(2)]), Ok(1));
            assert_eq!(session.show_agent_images(early, vec![image(8)]), Ok(1));
            assert_eq!(on("toolu_b"), vec![image(2).id, image(8).id]);
            assert!(on("toolu_c").is_empty());

            session.inner.emit(
                Envelope::new(Event::ItemCompleted {
                    status: ItemStatus::Completed,
                    output: None,
                    error: None,
                })
                .item("toolu_b"),
            );
            assert_eq!(show(None, vec![image(3)]), Ok(1));
            assert_eq!(on("toolu_a"), vec![image(1).id, image(3).id]);

            // Past the turn's cap, only what fits is shown.
            session.inner.turn_images.borrow().set(MAX_PER_TURN - 1);
            let late = session.shown_from(Some("toolu_a".into()));
            let late_too = session.shown_from(None);
            assert_eq!(show(Some("toolu_a"), vec![image(4), image(5)]), Ok(1));
            assert_eq!(show(Some("toolu_a"), vec![image(6)]), Ok(0));

            // An ended turn leaves no call open.
            session.inner.emit(turn_ended());
            assert!(show(None, vec![image(7)]).is_err());

            // One read only once the next turn began stays the earlier turn's: on its own item,
            // never the new turn's open call, and within the earlier turn's count.
            session
                .inner
                .emit(Envelope::new(Event::TurnStarted { model: None }));
            session
                .inner
                .emit(started("toolu_d", "mcp__agent_terminal__show_image"));
            assert_eq!(session.show_agent_images(late, vec![image(10)]), Ok(0));
            late_too.used.set(0);
            let before = on("toolu_a").len();
            assert_eq!(session.show_agent_images(late_too, vec![image(11)]), Ok(1));
            assert_eq!(on("toolu_a").len(), before + 1);
            assert!(on("toolu_d").is_empty());
            assert_eq!(session.inner.turn_images.borrow().get(), 0);
        });
    }

    /// A Claude request nobody answers is denied at the deadline, with a deny frame to
    /// the agent and a notice; one answered in time sends nothing more.
    #[test]
    fn an_unanswered_claude_request_is_denied_at_the_deadline() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (session, seen) = recording(
                ctx,
                tmp.path(),
                Box::new(agent_core::claude::ClaudeAdapter::new()),
            );
            session
                .inner
                .approval_deadline
                .set(Duration::from_millis(60));
            feed(&session, &can_use_tool("late", "touch b.tmp"));
            feed(&session, &can_use_tool("prompt", "touch c.tmp"));
            session.respond_approval("prompt", Decision::Allow);
            assert!(pump_until(ctx, 10, || resolution(&seen, "late").is_some()));
            assert_eq!(resolution(&seen, "late"), Some(Decision::Deny));
            assert!(pump_until(ctx, 10, || stdin_log(tmp.path()).contains("\"late\"")));
            let log = stdin_log(tmp.path());
            let frame = log
                .lines()
                .find(|l| l.contains("\"late\""))
                .expect("a frame for the late request");
            assert!(frame.contains("\"behavior\":\"deny\""), "{frame}");
            assert!(has(
                &seen,
                |e| matches!(e, Event::Notice { text } if text.contains("denied"))
            ));
            assert_eq!(
                log.matches("\"request_id\":\"prompt\"").count(),
                1,
                "the answered request is not answered twice: {log}"
            );
            assert!(session
                .inner
                .adapter
                .borrow()
                .pending_request_ids()
                .is_empty());
        });
    }

    const W0_CODEX_SHELL: &str =
        include_str!("../../tests/fixtures/real/codex/ask-shell-decline.jsonl");

    /// The Codex frame: "Allow for session" sends a plain `accept` and records a rule; the
    /// same command then auto-approves, `ls -la; id` asks.
    #[test]
    fn codex_allow_for_session_replays_the_w0_frame() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (session, seen) = recording(
                ctx,
                tmp.path(),
                Box::new(agent_core::codex::CodexAdapter::new()),
            );
            let frame = W0_CODEX_SHELL
                .lines()
                .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                .find(|r| r["frame"]["method"] == "item/commandExecution/requestApproval")
                .expect("W0 frame")["frame"]
                .clone();
            let again = |id: u64, item: &str, command: &str| {
                let mut f = frame.clone();
                f["id"] = serde_json::json!(id);
                f["params"]["itemId"] = serde_json::json!(item);
                f["params"]["command"] = serde_json::json!(command);
                f.to_string()
            };
            feed(&session, &frame.to_string());
            let first = seen
                .borrow()
                .iter()
                .find(|e| matches!(e.event, Event::ApprovalRequested { .. }))
                .and_then(|e| e.request.clone())
                .expect("card");
            assert!(offered(&seen, &first).contains(&Decision::AllowForSession));
            session.respond_approval(&first, Decision::AllowForSession);
            assert!(pump_until(ctx, 10, || {
                stdin_log(tmp.path()).contains(r#"{"id":0,"result":{"decision":"accept"}}"#)
            }));
            let log = stdin_log(tmp.path());
            assert!(!log.contains("acceptForSession"), "{log}");
            assert!(!log.contains("Execpolicy"), "{log}");

            feed(
                &session,
                &again(1, "item-b", "/usr/bin/zsh -lc 'ls -la; id'"),
            );
            feed(&session, &again(2, "item-c", "/usr/bin/zsh -lc 'ls -la'"));
            let request_of = |item: &str| {
                seen.borrow()
                    .iter()
                    .find(|e| {
                        e.item.as_deref() == Some(item)
                            && matches!(e.event, Event::ApprovalRequested { .. })
                    })
                    .and_then(|e| e.request.clone())
                    .expect("card")
            };
            let (compound, same) = (request_of("item-b"), request_of("item-c"));
            assert!(pump_until(ctx, 10, || resolution(&seen, &same).is_some()));
            assert_eq!(resolution(&seen, &same), Some(Decision::Allow));
            assert_eq!(resolution(&seen, &compound), None, "ls -la; id asks");
        });
    }

    /// The 2026-10-11 Codex thread: "Allow for session" on `cat <repo>/AGENTS.md` asked again for
    /// `cat AGENTS.md`. A read now keeps `cat …` for the workspace: the next `cat` of another
    /// file, from a sub-folder, is answered; one outside the workspace still asks.
    #[test]
    fn codex_allow_for_session_on_a_read_covers_the_next_read_of_that_program() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let ws = std::fs::canonicalize(tmp.path()).expect("canon");
            std::fs::create_dir_all(ws.join("src")).expect("src");
            let root = ws.to_string_lossy().into_owned();
            let (session, seen) =
                recording(ctx, &ws, Box::new(agent_core::codex::CodexAdapter::new()));
            let ask = |id: u64, item: &str, command: String, cwd: &str| {
                serde_json::json!({"id": id, "method": "item/commandExecution/requestApproval",
                    "params": {"threadId": "th", "turnId": "tu", "itemId": item,
                    "command": command, "cwd": cwd,
                    "availableDecisions": ["accept", "decline", "cancel"]}})
                .to_string()
            };
            let request_of = |item: &str| {
                seen.borrow()
                    .iter()
                    .find(|e| {
                        e.item.as_deref() == Some(item)
                            && matches!(e.event, Event::ApprovalRequested { .. })
                    })
                    .and_then(|e| e.request.clone())
                    .expect("card")
            };
            feed(
                &session,
                &ask(
                    0,
                    "a",
                    format!("/usr/bin/zsh -lc 'cat {root}/AGENTS.md'"),
                    &root,
                ),
            );
            let first = request_of("a");
            session.respond_approval(&first, Decision::AllowForSession);
            assert_eq!(resolution(&seen, &first), Some(Decision::AllowForSession));

            let src = format!("{root}/src");
            feed(
                &session,
                &ask(1, "b", "/usr/bin/zsh -lc 'cat lib.rs'".into(), &src),
            );
            feed(
                &session,
                &ask(2, "c", "/usr/bin/zsh -lc 'cat /etc/hosts'".into(), &root),
            );
            feed(
                &session,
                &ask(3, "d", "/usr/bin/zsh -lc 'head lib.rs'".into(), &src),
            );
            let (next, outside, other) = (request_of("b"), request_of("c"), request_of("d"));
            assert!(pump_until(ctx, 10, || resolution(&seen, &next).is_some()));
            assert_eq!(resolution(&seen, &next), Some(Decision::Allow));
            assert_eq!(
                resolution(&seen, &outside),
                None,
                "outside the workspace asks"
            );
            assert_eq!(resolution(&seen, &other), None, "another program asks");
        });
    }

    const W0_CODEX_ACCEPT_EDITS: &str =
        include_str!("../../tests/fixtures/real/codex/untrusted-workspacewrite.jsonl");

    /// The frames of `fixture` whose method is one of `methods`, the recording's sandbox
    /// replaced by `dir`.
    fn w0_frames(fixture: &str, dir: &Path, methods: &[&str]) -> Vec<String> {
        let dir = dir.to_string_lossy();
        fixture
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|r| r["dir"] == "out")
            .map(|r| r["frame"].clone())
            .filter(|f| f["method"].as_str().is_some_and(|m| methods.contains(&m)))
            .map(|f| f.to_string().replace("/tmp/w0-sandbox", &dir))
            .collect()
    }

    fn request_for(seen: &Seen, method_tool: &str) -> Option<String> {
        seen.borrow().iter().find_map(|e| match &e.event {
            Event::ApprovalRequested { tool, .. } if tool == method_tool => e.request.clone(),
            _ => None,
        })
    }

    const W0_CODEX_EDIT: &str =
        include_str!("../../tests/fixtures/real/codex/ask-edit-decline.jsonl");

    #[test]
    fn codex_patch_metadata_deadline_uses_the_approval_gates() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (session, seen) = recording(
                ctx,
                tmp.path(),
                Box::new(agent_core::codex::CodexAdapter::new()),
            );
            session.set_mode(Mode::AcceptEdits);
            let frames = w0_frames(
                W0_CODEX_EDIT,
                tmp.path(),
                &["item/fileChange/requestApproval"],
            );
            feed(&session, &frames[0]);
            assert!(
                request_for(&seen, "file_change").is_none(),
                "metadata is held"
            );
            assert!(pump_until(ctx, 10, || request_for(&seen, "file_change").is_some()));
            let request = request_for(&seen, "file_change").expect("deadline shows the card");
            assert_eq!(
                resolution(&seen, &request),
                None,
                "pathless edit never auto-allows"
            );
            assert!(!stdin_log(tmp.path()).contains(r#""decision":"accept""#));
        });
    }

    #[test]
    fn codex_late_patch_metadata_still_checks_containment() {
        for outside in [false, true] {
            in_loop(|ctx| {
                let tmp = tempfile::tempdir().expect("tmp");
                let (session, seen) = recording(
                    ctx,
                    tmp.path(),
                    Box::new(agent_core::codex::CodexAdapter::new()),
                );
                session.set_mode(Mode::AcceptEdits);
                let target = if outside {
                    Path::new("/etc")
                } else {
                    tmp.path()
                };
                let frames = w0_frames(
                    W0_CODEX_EDIT,
                    target,
                    &["item/started", "item/fileChange/requestApproval"],
                );
                let request = frames
                    .iter()
                    .find(|f| f.contains("item/fileChange/requestApproval"))
                    .expect("request");
                feed(&session, request);
                assert!(request_for(&seen, "file_change").is_none());
                for frame in &frames {
                    if !frame.contains("item/fileChange/requestApproval") {
                        feed(&session, frame);
                    }
                }
                let request = request_for(&seen, "file_change").expect("metadata releases card");
                if outside {
                    assert_eq!(resolution(&seen, &request), None, "outside edit asks");
                } else {
                    assert!(pump_until(ctx, 10, || resolution(&seen, &request).is_some()));
                    assert_eq!(resolution(&seen, &request), Some(Decision::Allow));
                }
            });
        }
    }

    fn claude_tool(id: &str, tool: &str, input: serde_json::Value) -> String {
        serde_json::json!({"type": "control_request", "request_id": id, "request": {
            "subtype": "can_use_tool", "tool_name": tool, "tool_use_id": format!("tu-{id}"),
            "input": input}})
        .to_string()
    }

    /// Session and Always are offered for a contained edit and for one MCP tool. A Codex
    /// patch's path comes from its `item/started` frame (`ask-edit-decline.jsonl`).
    /// The Always rule is matched by kind: a new Codex session and a Claude session both have
    /// the same edit answered by the app. An edit outside the workspace is offered neither.
    #[test]
    fn always_rules_cover_contained_edits_and_mcp_tools_across_agents() {
        let methods = ["item/started", "item/fileChange/requestApproval"];
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let codex = || Box::new(agent_core::codex::CodexAdapter::new());
            let claude = || Box::new(agent_core::claude::ClaudeAdapter::new());
            let target = tmp.path().join("fixture.txt");

            let (session, seen) = recording(ctx, tmp.path(), codex());
            for f in w0_frames(W0_CODEX_EDIT, tmp.path(), &methods) {
                feed(&session, &f);
            }
            let edit = request_for(&seen, "file_change").expect("edit card");
            let options = offered(&seen, &edit);
            assert!(options.contains(&Decision::AllowForSession), "{options:?}");
            assert!(options.contains(&Decision::AllowAlways), "{options:?}");
            session.respond_approval(&edit, Decision::AllowAlways);
            assert_eq!(resolution(&seen, &edit), Some(Decision::AllowAlways));
            let saved = saved_rules_once(ctx, tmp.path(), 1);
            assert_eq!(saved.rules[0].kind, crate::always_allow::ActionKind::Edit);
            assert_eq!(saved.rules[0].origin, "codex");
            drop(session);

            // A new Codex session: the same patch is accepted by the app.
            let (session, seen) = recording(ctx, tmp.path(), codex());
            for f in w0_frames(W0_CODEX_EDIT, tmp.path(), &methods) {
                feed(&session, &f);
            }
            let again = request_for(&seen, "file_change").expect("edit card");
            assert!(pump_until(ctx, 10, || resolution(&seen, &again).is_some()));
            assert_eq!(resolution(&seen, &again), Some(Decision::Allow));
            drop(session);

            // Claude editing the same file is matched by kind; an MCP tool can be Always too.
            let (session, seen) = recording(ctx, tmp.path(), claude());
            let input =
                serde_json::json!({"file_path": target, "old_string": "a", "new_string": "b"});
            feed(&session, &claude_tool("e1", "Edit", input));
            assert!(pump_until(ctx, 10, || resolution(&seen, "e1").is_some()));
            assert_eq!(resolution(&seen, "e1"), Some(Decision::Allow));
            feed(
                &session,
                &claude_tool("m1", "mcp__fs__write", serde_json::json!({"p": 1})),
            );
            assert!(offered(&seen, "m1").contains(&Decision::AllowAlways));
            session.respond_approval("m1", Decision::AllowAlways);
            saved_rules_once(ctx, tmp.path(), 2);
            drop(session);
            let (session, seen) = recording(ctx, tmp.path(), claude());
            feed(
                &session,
                &claude_tool("m2", "mcp__fs__write", serde_json::json!({"p": 2})),
            );
            assert!(pump_until(ctx, 10, || resolution(&seen, "m2").is_some()));
            assert_eq!(resolution(&seen, "m2"), Some(Decision::Allow));
            feed(
                &session,
                &claude_tool("m3", "mcp__fs__delete", serde_json::json!({})),
            );
            // Outside the workspace: offered all the same, the user's to choose (kept with a
            // warning), and not answered by any rule yet.
            let outside = serde_json::json!({"file_path": "/etc/hosts", "old_string": "a", "new_string": "b"});
            feed(&session, &claude_tool("e2", "Edit", outside));
            let e2 = offered(&seen, "e2");
            assert!(
                e2.contains(&Decision::AllowAlways) && e2.contains(&Decision::AllowForSession),
                "{e2:?}"
            );
            pump_until(ctx, 1, || false);
            assert_eq!(
                resolution(&seen, "m3"),
                None,
                "another tool of the server asks"
            );
            assert_eq!(resolution(&seen, "e2"), None);
        });
    }

    /// Accept edits chosen while an Ask turn runs is deferred to the next turn,
    /// so an edit that turn asks for is not answered by the app.
    #[test]
    fn codex_accept_edits_chosen_mid_turn_does_not_auto_accept_that_turn() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (session, seen) = recording(
                ctx,
                tmp.path(),
                Box::new(agent_core::codex::CodexAdapter::new()),
            );
            let frames = w0_frames(
                W0_CODEX_ACCEPT_EDITS,
                tmp.path(),
                &[
                    "turn/started",
                    "item/started",
                    "item/fileChange/requestApproval",
                ],
            );
            let approval_at = frames
                .iter()
                .position(|f| f.contains("item/fileChange/requestApproval"))
                .expect("edit request");
            feed(&session, &frames[0]); // the Ask turn starts
            session.set_mode(Mode::AcceptEdits);
            assert!(has(&seen, |e| matches!(
                e,
                Event::ModeChangeDeferred {
                    requested: Mode::AcceptEdits,
                    effective: Mode::Ask
                }
            )));
            assert_eq!(session.inner.state.borrow().mode, Mode::Ask);
            for f in &frames[1..=approval_at] {
                feed(&session, f);
            }
            let edit = request_for(&seen, "file_change").expect("edit card");
            pump_until(ctx, 1, || false);
            assert_eq!(resolution(&seen, &edit), None, "the Ask turn's edit asks");
            assert!(!stdin_log(tmp.path()).contains(r#""result":{"decision":"accept"}"#));
        });
    }

    /// Replaying `codex/untrusted-workspacewrite.jsonl`: in Accept edits the
    /// in-workspace edit is answered `accept` by the app and the shell `ls -la` shows a card. In
    /// Ask, or for an edit outside the workspace, the edit asks too.
    #[test]
    fn codex_accept_edits_auto_accepts_workspace_edits_and_shell_still_asks() {
        let methods = [
            "turn/started",
            "item/started",
            "item/fileChange/requestApproval",
            "item/commandExecution/requestApproval",
        ];
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (session, seen) = recording(
                ctx,
                tmp.path(),
                Box::new(agent_core::codex::CodexAdapter::new()),
            );
            session.set_mode(Mode::AcceptEdits);
            assert_eq!(session.inner.state.borrow().mode, Mode::AcceptEdits);
            for f in w0_frames(W0_CODEX_ACCEPT_EDITS, tmp.path(), &methods) {
                feed(&session, &f);
            }
            let edit = request_for(&seen, "file_change").expect("edit card");
            let shell = request_for(&seen, "command_execution").expect("shell card");
            assert!(pump_until(ctx, 10, || resolution(&seen, &edit).is_some()));
            assert_eq!(resolution(&seen, &edit), Some(Decision::Allow));
            assert!(pump_until(ctx, 10, || {
                stdin_log(tmp.path()).contains(r#"{"id":0,"result":{"decision":"accept"}}"#)
            }));
            assert_eq!(resolution(&seen, &shell), None, "shell asks");
            assert!(!stdin_log(tmp.path()).contains(r#""id":1,"result""#));
        });
        for (mode, sandbox) in [(Mode::Ask, None), (Mode::AcceptEdits, Some("/etc"))] {
            in_loop(|ctx| {
                let tmp = tempfile::tempdir().expect("tmp");
                let (session, seen) = recording(
                    ctx,
                    tmp.path(),
                    Box::new(agent_core::codex::CodexAdapter::new()),
                );
                session.set_mode(mode);
                let target = sandbox.map_or_else(|| tmp.path().to_owned(), PathBuf::from);
                for f in w0_frames(W0_CODEX_ACCEPT_EDITS, &target, &methods[..3]) {
                    feed(&session, &f);
                }
                let edit = request_for(&seen, "file_change").expect("edit card");
                pump_until(ctx, 1, || false);
                assert_eq!(resolution(&seen, &edit), None, "{mode:?} {sandbox:?} asks");
            });
        }
    }

    /// On Accept edits: the same in-workspace patch, carrying an escalation (a grant root),
    /// is not accepted by the app.
    #[test]
    fn codex_accept_edits_never_accepts_a_request_with_an_escalation() {
        let methods = [
            "turn/started",
            "item/started",
            "item/fileChange/requestApproval",
        ];
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (session, seen) = recording(
                ctx,
                tmp.path(),
                Box::new(agent_core::codex::CodexAdapter::new()),
            );
            session.set_mode(Mode::AcceptEdits);
            for f in w0_frames(W0_CODEX_ACCEPT_EDITS, tmp.path(), &methods) {
                let mut v: serde_json::Value = serde_json::from_str(&f).expect("frame");
                if v["method"] == "item/fileChange/requestApproval" {
                    v["params"]["grantRoot"] = serde_json::json!("/");
                }
                feed(&session, &v.to_string());
            }
            let edit = request_for(&seen, "file_change").expect("edit card");
            pump_until(ctx, 1, || false);
            assert_eq!(resolution(&seen, &edit), None, "an escalation asks");
        });
    }

    /// On Accept edits: every target of a multi-change patch (paths and rename targets) must
    /// pass the containment check; one outside, or one that is not text, makes it ask.
    #[test]
    fn codex_accept_edits_checks_every_target_of_a_patch() {
        let tmp = tempfile::tempdir().expect("tmp");
        let ws = std::fs::canonicalize(tmp.path()).expect("canon");
        let p = |name: &str| ws.join(name).to_string_lossy().into_owned();
        let change = |path: serde_json::Value, moved: serde_json::Value| serde_json::json!({"path": path, "kind": {"type": "update", "move_path": moved}});
        let null = serde_json::Value::Null;
        let inside = serde_json::json!({"changes": [
            change(p("a.txt").into(), null.clone()),
            change(p("b.txt").into(), p("c.txt").into()),
        ]});
        assert!(codex_edits_contained(&inside, &ws, None));
        for bad in [
            serde_json::json!({"changes": [change(p("a.txt").into(), null.clone()),
                change("/etc/hosts".into(), null.clone())]}),
            serde_json::json!({"changes": [change(p("a.txt").into(), "/etc/hosts".into())]}),
            serde_json::json!({"changes": [change(serde_json::json!(7), null.clone())]}),
            serde_json::json!({"changes": [change(p("AGENTS.md").into(), null)]}),
            serde_json::json!({"changes": []}),
            serde_json::json!({}),
        ] {
            assert!(!codex_edits_contained(&bad, &ws, None), "{bad}");
        }
    }

    /// From the Codex frame: "Always allow" saved with the dialog's prefill (the
    /// bare `ls -la`) is a rule a new session matches the same wrapped request with.
    #[test]
    fn codex_always_rule_from_the_prefill_matches_the_w0_request_next_time() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let cwd = tmp.path().to_string_lossy().into_owned();
            let frame = |id: u64, item: &str| {
                let mut f = W0_CODEX_SHELL
                    .lines()
                    .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                    .find(|r| r["frame"]["method"] == "item/commandExecution/requestApproval")
                    .expect("W0 frame")["frame"]
                    .clone();
                f["id"] = serde_json::json!(id);
                f["params"]["itemId"] = serde_json::json!(item);
                f["params"]["cwd"] = serde_json::json!(cwd);
                f
            };
            let card = |seen: &Seen, item: &str| {
                seen.borrow()
                    .iter()
                    .find_map(|e| match &e.event {
                        Event::ApprovalRequested { tool, input, .. }
                            if e.item.as_deref() == Some(item) =>
                        {
                            Some((
                                e.request.clone().expect("request"),
                                tool.clone(),
                                input.clone(),
                            ))
                        }
                        _ => None,
                    })
                    .expect("card")
            };
            let (session, seen) = recording(
                ctx,
                tmp.path(),
                Box::new(agent_core::codex::CodexAdapter::new()),
            );
            feed(&session, &frame(0, "item-a").to_string());
            let (request, tool, input) = card(&seen, "item-a");
            assert!(offered(&seen, &request).contains(&Decision::AllowAlways));
            let prefill = crate::always_allow::dialog_prefill(&tool, &input);
            assert_eq!(prefill, "ls -la");
            let rule = crate::always_allow::Rule::new("", tool, prefill).expect("rule");
            session.respond_approval_with_rule(&request, Decision::AllowAlways, Some(rule));
            assert_eq!(resolution(&seen, &request), Some(Decision::AllowAlways));
            let saved = saved_rules_once(ctx, tmp.path(), 1);
            assert_eq!(saved.rules[0].detail(), "ls -la");
            drop(session);

            // Next time: a new session, no session rules, only the saved one.
            let (session, seen) = recording(
                ctx,
                tmp.path(),
                Box::new(agent_core::codex::CodexAdapter::new()),
            );
            feed(&session, &frame(0, "item-b").to_string());
            let (again, _, _) = card(&seen, "item-b");
            assert!(pump_until(ctx, 10, || resolution(&seen, &again).is_some()));
            assert_eq!(resolution(&seen, &again), Some(Decision::Allow));
        });
    }

    /// Codex asks to approve an MCP tool call as a fieldless form. It is an approval card like
    /// Claude's MCP calls: "Allow for session" keeps a rule that answers the next call of that
    /// tool, and a request the adapter could not tie to one call is never answered by it.
    #[test]
    fn a_codex_mcp_session_rule_answers_the_next_call_of_that_tool() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let started = |item: &str| {
                serde_json::json!({"method": "item/started", "params": {"threadId": "th",
                    "turnId": "tu", "item": {"type": "mcpToolCall", "id": item,
                    "server": "ollama", "tool": "ollama_ps", "status": "inProgress",
                    "arguments": {}}}})
                .to_string()
            };
            let ask = |id: u64| {
                serde_json::json!({"id": id, "method": "mcpServer/elicitation/request",
                    "params": {"threadId": "th", "turnId": "tu", "serverName": "ollama",
                    "mode": "form", "_meta": {"codex_approval_kind": "mcp_tool_call"},
                    "message": "Allow the ollama MCP server to run tool \"ollama_ps\"?",
                    "requestedSchema": {"type": "object", "properties": {}}}})
                .to_string()
            };
            let card = |seen: &Seen, n: usize| {
                seen.borrow()
                    .iter()
                    .filter_map(|e| match &e.event {
                        Event::ApprovalRequested { tool, .. } => {
                            Some((e.request.clone().expect("request"), tool.clone()))
                        }
                        _ => None,
                    })
                    .nth(n)
                    .expect("card")
            };
            let (session, seen) = recording(
                ctx,
                tmp.path(),
                Box::new(agent_core::codex::CodexAdapter::new()),
            );
            feed(&session, &started("c1"));
            feed(&session, &ask(0));
            let (first, tool) = card(&seen, 0);
            assert_eq!(tool, "mcp__ollama__ollama_ps");
            assert!(!seen
                .borrow()
                .iter()
                .any(|e| matches!(e.event, Event::FormRequested { .. })));
            assert!(offered(&seen, &first).contains(&Decision::AllowForSession));
            assert_eq!(resolution(&seen, &first), None, "no rule yet: it asks");
            session.respond_approval(&first, Decision::AllowForSession);
            assert_eq!(resolution(&seen, &first), Some(Decision::AllowForSession));

            feed(&session, &started("c2"));
            feed(&session, &ask(1));
            let (second, _) = card(&seen, 1);
            assert!(pump_until(ctx, 10, || resolution(&seen, &second).is_some()));
            assert_eq!(resolution(&seen, &second), Some(Decision::Allow));

            // A second request for the same call names no tool, so the rule cannot answer it.
            feed(&session, &ask(2));
            let (third, tool) = card(&seen, 2);
            assert_eq!(tool, agent_core::codex::MCP_UNRESOLVED_TOOL);
            assert!(!pump_until(ctx, 1, || resolution(&seen, &third).is_some()));
            assert!(!offered(&seen, &third).contains(&Decision::AllowForSession));
        });
    }

    /// An unusable rules file is kept byte-for-byte, saved rules are off with a notice
    /// naming it, and "Always allow" still holds for the session.
    #[test]
    fn a_corrupt_rules_file_is_never_overwritten_and_is_named() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let rules = tmp.path().join(crate::always_allow::FILE_NAME);
            std::fs::write(&rules, "{ not json").expect("corrupt");
            let (session, seen) = recording(
                ctx,
                tmp.path(),
                Box::new(agent_core::claude::ClaudeAdapter::new()),
            );
            feed(&session, &can_use_tool("r1", "touch b.tmp"));
            assert!(offered(&seen, "r1").contains(&Decision::AllowAlways));
            session.respond_approval("r1", Decision::AllowAlways);
            assert_eq!(std::fs::read(&rules).expect("read"), b"{ not json");
            let named = rules.display().to_string();
            assert!(has(
                &seen,
                |e| matches!(e, Event::Notice { text } if text.contains(&named) && text.contains("untouched"))
            ));
            feed(&session, &can_use_tool("r2", "touch b.tmp"));
            assert!(pump_until(ctx, 10, || resolution(&seen, "r2").is_some()));
            assert_eq!(std::fs::read(&rules).expect("read"), b"{ not json");
        });
    }

    /// Session approvals end on a cross-agent switch (and the notice says how many),
    /// survive a same-agent model switch, and an Always rule carries to the other agent by kind.
    #[test]
    fn session_rules_end_on_a_cross_agent_switch_and_always_rules_carry() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (session, seen) = recording(
                ctx,
                tmp.path(),
                Box::new(agent_core::claude::ClaudeAdapter::new()),
            );
            let log: Log = Rc::default();
            let log2 = log;
            session
                .set_adapter_factory(Rc::new(move |d, _| launch_of(FakeAdapter::boxed(d, &log2))));
            feed(&session, &can_use_tool("r1", "touch b.tmp"));
            session.respond_approval("r1", Decision::AllowForSession);
            feed(&session, &can_use_tool("r2", "ls -la"));
            session.respond_approval("r2", Decision::AllowAlways);
            assert_eq!(session.inner.session_rules.borrow().rules.len(), 2);

            session.switch(Driver::Claude, Some("claude-opus-5-5".into()), None);
            assert_eq!(
                session.inner.session_rules.borrow().rules.len(),
                2,
                "a same-agent model switch keeps them"
            );

            // Said before the switch, in the picker: nothing for the same agent.
            assert!(session.switch_caveats(Driver::Claude).is_empty());
            let said = session.switch_caveats(Driver::Agy);
            assert!(
                said[0].starts_with("Continues this thread in Antigravity from a summary"),
                "{said:?}"
            );
            assert!(
                said.contains(&"Your 2 session approvals end.".to_owned()),
                "{said:?}"
            );
            let cannot_ask = |said: &[String]| {
                said.iter()
                    .any(|c| c.starts_with("Antigravity cannot ask you before acting"))
            };
            assert!(
                cannot_ask(&said),
                "no proof of the hook: say agy cannot ask"
            );
            session.set_agy_can_ask(Rc::new(|| true));
            assert!(!cannot_ask(&session.switch_caveats(Driver::Agy)));

            session.switch(Driver::Agy, None, None);
            assert!(has(&seen, |e| matches!(e, Event::Notice { text }
                if text.starts_with("Switched to Antigravity") && text.ends_with("Session approvals (2) ended."))));
            assert!(session.inner.session_rules.borrow().rules.is_empty());

            let workspace = tmp.path().to_owned();
            let cwd = workspace.to_string_lossy().into_owned();
            let agy = crate::always_allow::Context {
                driver: "agy",
                workspace: &workspace,
                cwd: Some(&cwd),
                home: None,
            };
            let touch = crate::always_allow::Action::Shell {
                command: "touch b.tmp".into(),
            };
            assert!(!session
                .inner
                .session_rules
                .borrow()
                .matches_session(&touch, &agy));
            let file = workspace.join(crate::always_allow::FILE_NAME);
            assert!(pump_until(ctx, 10, || {
                crate::always_allow::AlwaysRules::open(&file).is_ok_and(|r| r.rules.len() == 1)
            }));
            let saved = crate::always_allow::AlwaysRules::open(&file).expect("saved");
            assert_eq!(saved.rules.len(), 1);
            assert_eq!(saved.rules[0].origin, "claude");
            let ls = crate::always_allow::Action::Shell {
                command: "ls -la".into(),
            };
            assert!(
                saved.matches_any(&ls, &agy),
                "an Always rule matches agy by kind"
            );
            assert!(!saved.matches_any(&touch, &agy));
        });
    }

    /// An answer that arrives after the deadline denied the request keeps no rule, whatever
    /// the user's pattern.
    #[test]
    fn a_late_answer_after_the_deadline_keeps_no_rule() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (session, seen) = recording(
                ctx,
                tmp.path(),
                Box::new(agent_core::claude::ClaudeAdapter::new()),
            );
            session
                .inner
                .approval_deadline
                .set(Duration::from_millis(50));
            feed(&session, &can_use_tool("r1", "ls -la"));
            assert!(pump_until(ctx, 10, || resolution(&seen, "r1").is_some()));
            assert_eq!(resolution(&seen, "r1"), Some(Decision::Deny));
            let pattern = crate::always_allow::Rule::new("", "Bash", "ls *").expect("rule");
            session.respond_approval_with_rule("r1", Decision::AllowAlways, Some(pattern));
            assert!(session.inner.session_rules.borrow().rules.is_empty());
            // Give a stray save every chance to land.
            for _ in 0..50 {
                ctx.iteration(false);
            }
            assert!(!tmp.path().join(crate::always_allow::FILE_NAME).exists());
        });
    }

    /// With Automatic Pattern Approvals off, a saved rule approves nothing and no card offers
    /// "Always allow"; an "Always allow" on a card shown before is allowed once and keeps
    /// nothing, and session grants still approve. On again, the saved rule answers as before.
    #[test]
    fn saved_rules_off_neither_approve_nor_are_offered_nor_written() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let file = tmp.path().join(crate::always_allow::FILE_NAME);
            let saved =
                || crate::always_allow::AlwaysRules::open(&file).map_or(0, |r| r.rules.len());
            let (session, seen) = recording(
                ctx,
                tmp.path(),
                Box::new(agent_core::claude::ClaudeAdapter::new()),
            );
            feed(&session, &can_use_tool("r1", "ls -la"));
            assert!(offered(&seen, "r1").contains(&Decision::AllowAlways));
            session.respond_approval("r1", Decision::AllowAlways);
            assert!(pump_until(ctx, 10, || saved() == 1));
            // From here on only the saved rule could answer `ls -la`.
            session.inner.end_session_rules();
            feed(&session, &can_use_tool("r2", "ls -la"));
            assert!(pump_until(ctx, 10, || resolution(&seen, "r2").is_some()));
            assert_eq!(
                resolution(&seen, "r2"),
                Some(Decision::Allow),
                "on: it applies"
            );
            feed(&session, &can_use_tool("late", "touch b.tmp"));
            assert!(offered(&seen, "late").contains(&Decision::AllowAlways));

            let off = crate::always_allow::PolicyGuard::saved_rules(false);
            feed(&session, &can_use_tool("r3", "ls -la"));
            assert!(
                !pump_until(ctx, 1, || resolution(&seen, "r3").is_some()),
                "off: the saved rule does not answer it"
            );
            assert!(offered(&seen, "r3").contains(&Decision::AllowForSession));
            assert!(!offered(&seen, "r3").contains(&Decision::AllowAlways));
            session.respond_approval("r3", Decision::Deny);

            // The earlier card's "Always allow" is allowed once: no rule, no session grant, and
            // not the typed pattern either.
            let pattern = crate::always_allow::Rule::new("", "Bash", "touch *").expect("rule");
            session.respond_approval_with_rule("late", Decision::AllowAlways, Some(pattern));
            assert_eq!(resolution(&seen, "late"), Some(Decision::Allow));
            assert!(has(&seen, |e| matches!(e, Event::Notice { text }
                if text == crate::always_allow::ALLOWED_ONCE_SAVED_RULES_OFF)));
            for _ in 0..50 {
                ctx.iteration(false);
            }
            assert_eq!(saved(), 1, "nothing was written");
            assert!(session.inner.session_rules.borrow().rules.is_empty());
            feed(&session, &can_use_tool("r4", "touch b.tmp"));
            assert!(
                !pump_until(ctx, 1, || resolution(&seen, "r4").is_some()),
                "it asks again"
            );
            // A session grant chosen now still answers.
            session.respond_approval("r4", Decision::AllowForSession);
            assert_eq!(resolution(&seen, "r4"), Some(Decision::AllowForSession));
            feed(&session, &can_use_tool("r5", "touch b.tmp"));
            assert!(pump_until(ctx, 10, || resolution(&seen, "r5").is_some()));
            assert_eq!(
                resolution(&seen, "r5"),
                Some(Decision::Allow),
                "the session grant"
            );

            drop(off);
            feed(&session, &can_use_tool("r6", "ls -la"));
            assert!(pump_until(ctx, 10, || resolution(&seen, "r6").is_some()));
            assert_eq!(resolution(&seen, "r6"), Some(Decision::Allow), "on again");
        });
    }

    #[test]
    fn an_always_answer_is_downgraded_only_while_saved_rules_are_off() {
        let pattern = || crate::always_allow::Rule::new("", "Bash", "ls *").ok();
        let (d, custom, off) = Inner::answer_under_policy(Decision::AllowAlways, pattern(), true);
        assert_eq!(d, Decision::AllowAlways);
        assert!(custom.is_some());
        assert!(!off);
        let (d, custom, off) = Inner::answer_under_policy(Decision::AllowAlways, pattern(), false);
        assert_eq!(d, Decision::Allow, "allowed once");
        assert!(custom.is_none(), "a pattern typed for good is dropped");
        assert!(off);
        for decision in [Decision::Allow, Decision::AllowForSession, Decision::Deny] {
            let (d, _, off) = Inner::answer_under_policy(decision, None, false);
            assert_eq!(d, decision);
            assert!(!off);
        }
        let (d, custom, _) =
            Inner::answer_under_policy(Decision::AllowForSession, pattern(), false);
        assert_eq!(d, Decision::AllowForSession);
        assert!(custom.is_some(), "a session answer keeps its own pattern");
    }

    /// Claude's working directory moves with `cd`, so a relative path is never offered a
    /// rule; an absolute one inside the workspace is.
    #[test]
    fn claude_relative_paths_are_never_offered_a_rule() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (session, seen) = recording(
                ctx,
                tmp.path(),
                Box::new(agent_core::claude::ClaudeAdapter::new()),
            );
            let edit = |id: &str, path: &str| {
                serde_json::json!({"type": "control_request", "request_id": id, "request": {
                    "subtype": "can_use_tool", "tool_name": "Edit", "tool_use_id": format!("tu-{id}"),
                    "input": {"file_path": path, "old_string": "a", "new_string": "b"}}})
                .to_string()
            };
            feed(&session, &edit("e1", "a.rs"));
            assert!(!offered(&seen, "e1").contains(&Decision::AllowForSession));
            let abs = tmp.path().join("a.rs").to_string_lossy().into_owned();
            feed(&session, &edit("e2", &abs));
            assert!(offered(&seen, "e2").contains(&Decision::AllowForSession));
            assert!(
                offered(&seen, "e2").contains(&Decision::AllowAlways),
                "U2: a contained edit can be kept always"
            );
            assert!(!offered(&seen, "e1").contains(&Decision::AllowAlways));
        });
    }

    /// In dangerous permissive mode a request that still reaches the app (Codex should send
    /// none on `never`) is approved by it, an escalation included: the user agreed to all.
    #[test]
    fn dangerous_permissive_mode_approves_whatever_still_asks() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (session, seen) = recording(
                ctx,
                tmp.path(),
                Box::new(agent_core::codex::CodexAdapter::new()),
            );
            session.set_mode(Mode::Bypass);
            assert_eq!(session.inner.state.borrow().mode, Mode::Bypass);
            let cwd = tmp.path().to_string_lossy().into_owned();
            let frame =
                serde_json::json!({"id": 0, "method": "item/commandExecution/requestApproval",
                "params": {
                    "kind": "escalated", "threadId": "th", "turnId": "tu", "itemId": "i0",
                    "command": "/usr/bin/zsh -lc 'rm -rf build'", "cwd": cwd,
                    "availableDecisions": ["accept", "cancel"],
                }})
                .to_string();
            feed(&session, &frame);
            let card = request_for(&seen, "command_execution").expect("card");
            assert!(pump_until(ctx, 10, || resolution(&seen, &card).is_some()));
            assert_eq!(resolution(&seen, &card), Some(Decision::Allow));
            assert!(pump_until(ctx, 10, || {
                stdin_log(tmp.path()).contains(r#"{"id":0,"result":{"decision":"accept"}}"#)
            }));
        });
    }

    /// A Codex request carrying a field a plain call does not have (an escalation) is never
    /// auto-accepted by a matching rule.
    #[test]
    fn codex_requests_with_extra_fields_are_never_auto_accepted() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (session, seen) = recording(
                ctx,
                tmp.path(),
                Box::new(agent_core::codex::CodexAdapter::new()),
            );
            let cwd = tmp.path().to_string_lossy().into_owned();
            let frame = |id: u64, item: &str, extra: Option<(&str, serde_json::Value)>| {
                let mut params = serde_json::json!({
                    "kind": "command", "threadId": "th", "turnId": "tu", "itemId": item,
                    "command": "/usr/bin/zsh -lc 'ls -la'", "cwd": cwd,
                    "availableDecisions": ["accept", "cancel"],
                });
                if let Some((k, v)) = extra {
                    params[k] = v;
                }
                serde_json::json!({"id": id, "method": "item/commandExecution/requestApproval",
                    "params": params})
                .to_string()
            };
            let request_of = |item: &str| {
                seen.borrow()
                    .iter()
                    .find(|e| {
                        e.item.as_deref() == Some(item)
                            && matches!(e.event, Event::ApprovalRequested { .. })
                    })
                    .and_then(|e| e.request.clone())
                    .expect("card")
            };
            feed(&session, &frame(0, "i0", None));
            session.respond_approval(&request_of("i0"), Decision::AllowForSession);
            feed(
                &session,
                &frame(
                    1,
                    "i1",
                    Some((
                        "additionalPermissions",
                        serde_json::json!({"network": true}),
                    )),
                ),
            );
            feed(
                &session,
                &frame(2, "i2", Some(("kind", serde_json::json!("escalated")))),
            );
            feed(&session, &frame(3, "i3", None));
            let (extra, kind, plain) = (request_of("i1"), request_of("i2"), request_of("i3"));
            assert!(pump_until(ctx, 10, || resolution(&seen, &plain).is_some()));
            assert_eq!(resolution(&seen, &extra), None, "an extra field asks");
            assert_eq!(resolution(&seen, &kind), None, "another kind asks");
        });
    }

    #[test]
    fn enrich_agy_step_reads_thinking_from_native_transcript() {
        let tmp = tempfile::tempdir().expect("tmp");
        let conv_id = "test-conv-12345678";
        let logs_dir = tmp
            .path()
            .join(".gemini/antigravity-cli/brain")
            .join(conv_id)
            .join(".system_generated/logs");
        std::fs::create_dir_all(&logs_dir).expect("mkdir");

        // Write a transcript entry containing a thinking block for step 2
        let transcript_line = serde_json::json!({
            "step_index": 2,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "thinking": "Observing the file contents to see existing functions.",
            "tool_calls": [{"name": "view_file"}]
        });
        std::fs::write(
            logs_dir.join("transcript.jsonl"),
            format!("{transcript_line}\n"),
        )
        .expect("write transcript");

        // Set HOME temporarily so find_agy_thinking locates the test transcript
        let _home = HomeGuard::set(tmp.path());

        in_loop(|ctx| {
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (session, seen) = harness(
                Box::new(agent_core::agy::AgyAdapter::new("agy")),
                OpenSession {
                    mode: Mode::Plan,
                    ..open_session("unused", Vec::new(), "/")
                },
                &store,
                &thread,
            );

            // AGY stdout frame without thinking
            let stdout_frame = serde_json::json!({
                "event": "step_update",
                "step_update": {
                    "conversation_id": conv_id,
                    "state": "ACTIVE",
                    "step_index": 2,
                    "step_type": "tool",
                    "tool_name": "view_file",
                    "tool_info": {
                        "name": "view_file",
                        "parameters": {"AbsolutePath": "/work/file.rs"}
                    }
                }
            })
            .to_string();

            session
                .inner
                .on_line(session.inner.generation.get(), &stdout_frame, false);

            // No file I/O on the main thread: on_line returns with the line held back, and the
            // transcript is read on a worker before the adapter sees the step.
            let reasoning_started = || {
                seen.borrow().iter().any(|env| {
                    matches!(
                        &env.event,
                        Event::ItemStarted {
                            kind: ItemKind::Reasoning,
                            ..
                        }
                    )
                })
            };
            assert!(
                session.inner.agy_reading.get().is_some(),
                "the transcript read is in flight"
            );
            assert!(!reasoning_started(), "the step waits for the worker read");
            // A line that arrives meanwhile queues behind it, keeping the adapter's order.
            session.inner.on_line(
                session.inner.generation.get(),
                r#"{"event":"unknown_marker"}"#,
                false,
            );
            assert_eq!(session.inner.agy_hold.borrow().len(), 1);

            // The session emits a Reasoning ItemStarted + ContentDelta with the thinking text.
            assert!(
                pump_until(ctx, 5, reasoning_started),
                "expected ItemKind::Reasoning to be emitted"
            );
            assert!(session.inner.agy_reading.get().is_none());
            assert!(session.inner.agy_hold.borrow().is_empty());

            // Whole, as a snapshot: agy's thinking is never streamed for show.
            let reasoning_delta = seen.borrow().iter().find_map(|env| {
                if let Event::ContentSnapshot {
                    stream: StreamKind::Reasoning,
                    text,
                } = &env.event
                {
                    Some(text.clone())
                } else {
                    None
                }
            });
            // Its last word could still be part of a secret: it follows when the step is done.
            assert_eq!(
                reasoning_delta.as_deref(),
                Some("Observing the file contents to see existing ")
            );

            // Redundant DONE step update should not emit a second Reasoning ItemStarted
            let done_frame = serde_json::json!({
                "event": "step_update",
                "step_update": {
                    "conversation_id": conv_id,
                    "state": "DONE",
                    "step_index": 2,
                    "step_type": "tool",
                    "tool_name": "view_file",
                    "tool_info": {
                        "name": "view_file",
                        "output": "file content",
                        "parameters": {"AbsolutePath": "/work/file.rs"}
                    }
                }
            })
            .to_string();

            session
                .inner
                .on_line(session.inner.generation.get(), &done_frame, false);

            let reasoning_count = seen
                .borrow()
                .iter()
                .filter(|env| {
                    matches!(
                        &env.event,
                        Event::ItemStarted {
                            kind: ItemKind::Reasoning,
                            ..
                        }
                    )
                })
                .count();
            assert_eq!(reasoning_count, 1, "thinking item should not be duplicated");
            let shown: String = seen
                .borrow()
                .iter()
                .filter_map(|env| match &env.event {
                    Event::ContentSnapshot {
                        stream: StreamKind::Reasoning,
                        text,
                    }
                    | Event::ContentDelta {
                        stream: StreamKind::Reasoning,
                        text,
                    } => Some(text.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                shown,
                "Observing the file contents to see existing functions."
            );
        });
    }

    /// An image read (live, 2026-11-14): the ACTIVE frame's read comes before agy writes the
    /// result, so the DONE frame of a read with no output is read again, waiting for the
    /// result's `media`, which goes on the step and comes out of the adapter as the image. A text
    /// read's DONE frame (it has output) is not read again.
    #[test]
    fn an_agy_image_read_is_read_again_when_done_for_its_media() {
        let tmp = tempfile::tempdir().expect("tmp");
        let logs = tmp
            .path()
            .join(".gemini/antigravity-cli/brain/cv/.system_generated/logs");
        std::fs::create_dir_all(&logs).expect("mkdir");
        let image = logs.join("media/step_5_media_0.jpg");
        let call = r#"{"step_index":4,"tool_calls":[{"name":"read_file","args":{"Path":"\"/w/shot.png\""}}]}"#;
        let result = serde_json::json!({"step_index": 5, "type": "GENERIC",
            "media": [{"mime_type": "image/jpeg", "uri": format!("file://{}", image.display())}]});
        let frame = |state: &str, output: Option<&str>| {
            serde_json::json!({"event": "step_update", "step_update": {
                "conversation_id": "cv", "state": state, "step_index": 5, "step_type": "tool",
                "tool_name": "read_file",
                "tool_info": {"name": "read_file", "output": output,
                              "parameters": {"Path": "/w/shot.png"}}}})
            .to_string()
        };
        in_loop(|_| {
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (session, _seen) = harness(
                Box::new(agent_core::agy::AgyAdapter::new("agy")),
                open_session("unused", Vec::new(), "/w"),
                &store,
                &thread,
            );
            let inner = &session.inner;
            // ACTIVE: only the call is written yet.
            std::fs::write(logs.join("transcript.jsonl"), format!("{call}\n")).expect("write");
            let job = inner
                .agy_enrich_job(&frame("ACTIVE", None))
                .expect("a read");
            assert!(!job.media);
            let record = agy_transcript::read_step(tmp.path(), "cv", 5);
            assert!(record.media.is_empty());
            inner.apply_agy_record(job, record);

            // A finished text read is not read again.
            assert!(inner
                .agy_enrich_job(&frame("DONE", Some("42 lines, 6631 bytes")))
                .is_none());

            // A finished read with no output is, and its result's media goes on the step.
            std::fs::write(logs.join("transcript.jsonl"), format!("{call}\n{result}\n"))
                .expect("write");
            let job = inner
                .agy_enrich_job(&frame("DONE", None))
                .expect("read again");
            assert!(job.media);
            let record = agy_transcript::read_step(tmp.path(), "cv", 5);
            assert_eq!(record.media, std::slice::from_ref(&image));
            let line = inner.apply_agy_record(job, record);
            // Once is enough: the same DONE frame again reads nothing.
            assert!(inner.agy_enrich_job(&frame("DONE", None)).is_none());

            let mut adapter = agent_core::agy::AgyAdapter::new("agy");
            adapter.feed(r#"{"event":"init","conversation_id":"cv","init":{}}"#);
            let out = adapter.feed(&line);
            assert!(
                out.iter().any(|e| e.event
                    == Event::ToolImage {
                        image: agent_core::attachment::ToolImageSource::File {
                            path: image.display().to_string()
                        }
                    }),
                "{out:?}"
            );
        });
    }

    /// An agy session on a transcript with thinking for step 2, and a first `step_update` for
    /// that step already sent (so a read is in flight).
    fn agy_mid_read(tmp: &Path) -> (Rc<ChatSession>, Seen) {
        let logs = tmp.join(".gemini/antigravity-cli/brain/cv/.system_generated/logs");
        std::fs::create_dir_all(&logs).expect("mkdir");
        std::fs::write(
            logs.join("transcript.jsonl"),
            "{\"step_index\":2,\"thinking\":\"pondering\"}\n",
        )
        .expect("write");
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, "/w");
        let (session, seen) = harness(
            Box::new(agent_core::agy::AgyAdapter::new("agy")),
            OpenSession {
                mode: Mode::Plan,
                ..open_session("unused", Vec::new(), "/")
            },
            &store,
            &thread,
        );
        let frame = r#"{"event":"step_update","step_update":{"conversation_id":"cv","state":"ACTIVE","step_index":2,"step_type":"tool","tool_name":"view_file"}}"#;
        session
            .inner
            .on_line(session.inner.generation.get(), frame, false);
        assert!(
            session.inner.agy_reading.get().is_some(),
            "a read is in flight"
        );
        (session, seen)
    }

    fn reasoning_started(seen: &Seen) -> bool {
        has(seen, |e| {
            matches!(
                e,
                Event::ItemStarted {
                    kind: ItemKind::Reasoning,
                    ..
                }
            )
        })
    }

    static HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Points `HOME` at a test directory for as long as it lives, one test at a time, and puts
    /// it back on drop (removing it when it was unset), even if the test panics.
    struct HomeGuard {
        previous: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl HomeGuard {
        fn set(home: &Path) -> Self {
            let lock = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let previous = std::env::var_os("HOME");
            std::env::set_var("HOME", home);
            Self {
                previous,
                _lock: lock,
            }
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(home) => std::env::set_var("HOME", home),
                None => std::env::remove_var("HOME"),
            }
        }
    }

    #[test]
    fn an_exit_during_a_transcript_read_fires_once_after_the_held_lines() {
        let tmp = tempfile::tempdir().expect("tmp");
        let _home = HomeGuard::set(tmp.path());
        in_loop(|ctx| {
            let (session, seen) = agy_mid_read(tmp.path());
            let generation = session.inner.generation.get();
            session
                .inner
                .on_line(generation, r#"{"event":"held_marker"}"#, false);
            session.inner.on_exit(generation, Some(0));
            // Deferred: nothing exited yet, the line and the exit wait behind the read.
            assert_eq!(exited_count(&seen), 0);
            assert!(session.inner.agy_deferred_exit.get().is_some());

            assert!(pump_until(ctx, 5, || exited_count(&seen) == 1), "no exit");
            for _ in 0..50 {
                ctx.iteration(false);
            }
            assert_eq!(exited_count(&seen), 1, "the exit fires exactly once");
            let events = seen.borrow();
            let unknown = events
                .iter()
                .position(|e| matches!(e.event, Event::Unknown))
                .expect("the held line reached the adapter");
            let exit = events
                .iter()
                .position(|e| matches!(e.event, Event::SessionExited { .. }))
                .expect("exit");
            assert!(unknown < exit, "the held line comes before the exit");
            assert!(session.inner.agy_deferred_exit.get().is_none());
        });
    }

    /// Replaces the transcript read with one that answers only once the returned sender says
    /// so (or is dropped), for reads that come late or never.
    fn blocked_reads(inner: &Inner, deadline: Duration) -> std::sync::mpsc::Sender<()> {
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let gate = std::sync::Mutex::new(gate);
        *inner.agy_reader.borrow_mut() = std::sync::Arc::new(move |home, conv, step| {
            let _ = gate.lock().unwrap_or_else(|e| e.into_inner()).recv();
            agy_transcript::read_step(home, conv, step)
        });
        inner.agy_deadline.set(deadline);
        release
    }

    fn agy_session() -> (Rc<ChatSession>, Seen) {
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, "/w");
        harness(
            Box::new(agent_core::agy::AgyAdapter::new("agy")),
            OpenSession {
                mode: Mode::Plan,
                ..open_session("unused", Vec::new(), "/")
            },
            &store,
            &thread,
        )
    }

    const AGY_STEP: &str = r#"{"event":"step_update","step_update":{"conversation_id":"cv","state":"ACTIVE","step_index":2,"step_type":"tool","tool_name":"view_file"}}"#;

    fn tool_shown(seen: &Seen) -> bool {
        has(seen, |e| matches!(e, Event::ItemStarted { .. }))
    }

    fn unknowns(seen: &Seen) -> usize {
        seen.borrow()
            .iter()
            .filter(|e| matches!(e.event, Event::Unknown))
            .count()
    }

    fn agy_transcript_with_thinking(home: &Path) {
        let logs = home.join(".gemini/antigravity-cli/brain/cv/.system_generated/logs");
        std::fs::create_dir_all(&logs).expect("mkdir");
        std::fs::write(
            logs.join("transcript.jsonl"),
            "{\"step_index\":2,\"thinking\":\"pondering\"}\n",
        )
        .expect("write");
    }

    #[test]
    fn a_late_transcript_read_releases_the_step_and_its_answer_is_ignored() {
        let tmp = tempfile::tempdir().expect("tmp");
        let _home = HomeGuard::set(tmp.path());
        agy_transcript_with_thinking(tmp.path());
        in_loop(|ctx| {
            let (session, seen) = agy_session();
            let inner = &session.inner;
            let release = blocked_reads(inner, Duration::from_millis(20));
            let generation = inner.generation.get();
            inner.on_line(generation, AGY_STEP, false);
            inner.on_line(generation, r#"{"event":"held_marker"}"#, false);
            assert!(!tool_shown(&seen), "held behind the read");

            assert!(pump_until(ctx, 5, || unknowns(&seen) == 1), "not released");
            assert!(tool_shown(&seen), "the step is shown without the thinking");
            assert!(!reasoning_started(&seen));
            assert!(inner.agy_reading.get().is_none());
            assert_eq!(inner.agy_hold_bytes.get(), 0);

            let shown = seen.borrow().len();
            release.send(()).expect("the read is waiting");
            assert!(pump_until(ctx, 5, || inner.agy_reads.get() == 0));
            assert_eq!(seen.borrow().len(), shown, "a late answer changes nothing");
        });
    }

    #[test]
    fn an_exit_settles_when_the_transcript_read_never_answers() {
        let tmp = tempfile::tempdir().expect("tmp");
        let _home = HomeGuard::set(tmp.path());
        in_loop(|ctx| {
            let (session, seen) = agy_session();
            let inner = &session.inner;
            let release = blocked_reads(inner, Duration::from_millis(20));
            let generation = inner.generation.get();
            // Three steps: the third finds both reads still out and is not held at all.
            for step in [2, 4, 6] {
                let frame = AGY_STEP.replace("\"step_index\":2", &format!("\"step_index\":{step}"));
                inner.on_line(generation, &frame, false);
            }
            inner.on_exit(generation, Some(0));
            assert_eq!(exited_count(&seen), 0);

            assert!(pump_until(ctx, 5, || exited_count(&seen) == 1), "no exit");
            assert_eq!(inner.agy_reads.get(), AGY_MAX_READS);
            assert!(inner.agy_hold.borrow().is_empty());
            assert!(inner.agy_deferred_exit.get().is_none());
            drop(release);
            assert!(pump_until(ctx, 5, || inner.agy_reads.get() == 0));
            assert_eq!(exited_count(&seen), 1);
        });
    }

    #[test]
    fn a_full_hold_releases_every_line_without_the_transcript() {
        let tmp = tempfile::tempdir().expect("tmp");
        let _home = HomeGuard::set(tmp.path());
        in_loop(|_| {
            for (lines, bytes) in [(AGY_HOLD_LINES, 0), (2, AGY_HOLD_BYTES)] {
                let (session, seen) = agy_session();
                let inner = &session.inner;
                let release = blocked_reads(inner, Duration::from_secs(600));
                let generation = inner.generation.get();
                inner.on_line(generation, AGY_STEP, false);
                let marker = format!(
                    r#"{{"event":"held_marker","pad":"{}"}}"#,
                    "x".repeat(bytes / 2)
                );
                for _ in 0..lines - 1 {
                    inner.on_line(generation, &marker, false);
                }
                assert!(!tool_shown(&seen), "still under the bound");
                inner.on_line(generation, &marker, false);
                assert!(tool_shown(&seen), "released at the bound");
                assert_eq!(unknowns(&seen), lines, "no line is dropped");
                assert!(inner.agy_reading.get().is_none());
                assert!(inner.agy_hold.borrow().is_empty());
                assert_eq!(inner.agy_hold_bytes.get(), 0);
                drop(release);
            }
        });
    }

    #[test]
    fn an_orphaned_transcript_read_leaves_the_next_process_alone() {
        let tmp = tempfile::tempdir().expect("tmp");
        let _home = HomeGuard::set(tmp.path());
        agy_transcript_with_thinking(tmp.path());
        in_loop(|ctx| {
            let (session, seen) = agy_session();
            let inner = &session.inner;
            let release = blocked_reads(inner, Duration::from_secs(600));
            inner.on_line(inner.generation.get(), AGY_STEP, false);
            inner.stop_current();
            let shown = seen.borrow().len();
            release.send(()).expect("the read is waiting");
            assert!(pump_until(ctx, 5, || inner.agy_reads.get() == 0));
            assert_eq!(seen.borrow().len(), shown, "nobody is left to show it to");
            assert!(inner.agy_job.borrow().is_none());
        });
    }

    #[test]
    fn the_reply_kept_for_its_images_stops_at_its_bound() {
        let mut head = String::new();
        keep_reply_head(&mut head, "![a](a.png)\n");
        keep_reply_head(&mut head, &"é".repeat(REPLY_IMAGE_SCAN_BYTES));
        keep_reply_head(&mut head, "![b](b.png)");
        assert!(head.len() <= REPLY_IMAGE_SCAN_BYTES);
        assert!(head.starts_with("![a](a.png)"));
        assert!(!head.contains("b.png"));
    }

    /// agy writes its transcript under the HOME it was started with: the profile's own when its
    /// environment sets one, not the app's.
    #[test]
    fn the_agy_transcript_is_read_from_the_profiles_home() {
        let profile_home = tempfile::tempdir().expect("profile home");
        let app_home = tempfile::tempdir().expect("app home");
        let _home = HomeGuard::set(app_home.path());
        let logs = profile_home
            .path()
            .join(".gemini/antigravity-cli/brain/cv/.system_generated/logs");
        std::fs::create_dir_all(&logs).expect("mkdir");
        std::fs::write(
            logs.join("transcript.jsonl"),
            "{\"step_index\":2,\"thinking\":\"pondering\"}\n",
        )
        .expect("write");
        in_loop(|ctx| {
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, "/w");
            let (session, seen) = harness(
                Box::new(agent_core::agy::AgyAdapter::new("agy")),
                OpenSession {
                    mode: Mode::Plan,
                    ..open_session("unused", Vec::new(), "/")
                },
                &store,
                &thread,
            );
            *session.inner.launch_env.borrow_mut() = LaunchEnv {
                env: vec![(
                    "HOME".into(),
                    profile_home.path().to_string_lossy().into_owned(),
                )],
                unset: vec![],
            };
            let frame = r#"{"event":"step_update","step_update":{"conversation_id":"cv","state":"ACTIVE","step_index":2,"step_type":"tool","tool_name":"view_file"}}"#;
            session
                .inner
                .on_line(session.inner.generation.get(), frame, false);
            assert!(
                pump_until(ctx, 5, || reasoning_started(&seen)),
                "the step's thinking was not read from the profile's HOME"
            );
        });
    }

    /// The HOME a process launched with an environment sees: its own setting, else the app's
    /// unless the launch unsets it.
    #[test]
    fn the_launch_home_is_the_profiles_then_the_apps_unless_unset() {
        let env = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect()
        };
        let app = Some(std::ffi::OsString::from("/home/app"));
        assert_eq!(
            launch_home(&env(&[("HOME", "/p1"), ("HOME", "/p2")]), &[], app.clone()),
            Some(PathBuf::from("/p2")),
            "the last setting wins, as the launcher applies them"
        );
        assert_eq!(
            launch_home(&env(&[("HOME", "/p")]), &["HOME".into()], app.clone()),
            Some(PathBuf::from("/p")),
            "set after the unset"
        );
        assert_eq!(
            launch_home(&env(&[("PATH", "/bin")]), &[], app.clone()),
            Some(PathBuf::from("/home/app"))
        );
        assert_eq!(launch_home(&[], &["HOME".into()], app), None);
        assert_eq!(launch_home(&[], &[], None), None);
    }

    #[test]
    fn a_restart_during_a_transcript_read_drops_the_stale_read() {
        let tmp = tempfile::tempdir().expect("tmp");
        let _home = HomeGuard::set(tmp.path());
        in_loop(|ctx| {
            let (session, seen) = agy_mid_read(tmp.path());
            let generation = session.inner.generation.get();
            session
                .inner
                .on_line(generation, r#"{"event":"held_marker"}"#, false);
            session.inner.on_exit(generation, Some(0));
            session.inner.stop_current();
            assert!(session.inner.agy_reading.get().is_none());
            assert!(session.inner.agy_hold.borrow().is_empty());
            assert!(session.inner.agy_deferred_exit.get().is_none());
            let before = seen.borrow().len();
            for _ in 0..200 {
                ctx.iteration(false);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            // The old read's result was dropped: no thinking, no held line, no second exit.
            assert!(!reasoning_started(&seen));
            assert!(!has(&seen, |e| matches!(e, Event::Unknown)));
            assert_eq!(exited_count(&seen), 1, "only the stop's own exit");
            assert_eq!(seen.borrow().len(), before);
        });
    }
}
