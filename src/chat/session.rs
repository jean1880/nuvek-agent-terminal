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
use agent_core::shell_line::{message_with_results, ShellResult};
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
mod lock;
mod reply_questions;
mod scheduled;
mod shell_line;
mod surroundings;

pub(crate) use limit::OwnTurnOutcome;
pub(crate) use lock::set_agent_lock_enabled;
pub(crate) use scheduled::ScheduledOutcome;
pub(crate) use shell_line::{without_items, ShellWatch, REMOTE as SHELL_LINE_REMOTE};
use surroundings::{AgentLink, Surroundings};

use super::{ChatBackend, EnvelopeSink, PromptImage, PromptInput, SessionStatus};
use crate::agent_proc::{run_side, AgentEnv, ExitWatch, Lock, SpawnSpec, StopPhase, AGY_TIMEOUT};
use crate::delegation::seam::{
    ChildPolicy, DelegationHooks, DelegationLaunchFacts, GateVerdict, SessionOptions, TurnBoundary,
};
use agent_core::delegation::ProcessGeneration;

/// The process environment the agent's profile adds and the app removes.
pub type LaunchEnv = AgentEnv;

/// Everything a switch to another agent starts with.
pub struct AgentLaunch {
    pub adapter: Box<dyn Adapter>,
    pub program: String,
    pub extra_args: Vec<String>,
    pub default_model: Option<String>,
    pub default_effort: Option<String>,
    pub env: LaunchEnv,
    pub profile: Option<String>,
    pub server: Option<agent_core::provider::ModelProvider>,
    pub free: bool,
}

/// Builds the notice that a thread continued on a replacement model.
pub fn retired_notice(retired: &RetiredModel) -> String {
    format!(
        "Continued on {} ({} was retired)",
        retired.replacement.display, retired.model
    )
}

/// A model its agent no longer offers, and its replacement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetiredModel {
    pub model: String,
    pub replacement: Replacement,
}

/// Builds what another driver starts with, or why it cannot be started.
pub type AdapterFactory = Rc<dyn Fn(Driver, Option<&str>) -> Result<AgentLaunch, String>>;

/// Another profile that a switch moves a thread to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchTarget {
    pub profile: String,
    pub label: String,
}

/// A process start waiting for its key or launch check, with the writes held for it.
struct PendingStart {
    generation: u64,
    writes: Vec<String>,
    prompts: Vec<QueuedPrompt>,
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

/// Returns the HOME a launched process sees.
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

const HANDOFF_PROMPT_ALLOWANCE: usize = 2_048;

const SHOW_IMAGE_CALLS_KEPT: usize = 16;

struct State {
    model: Option<String>,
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

/// An open approval a rule can describe, with its directory and offered folder.
type PendingRule = (crate::always_allow::Action, Option<String>, Option<PathBuf>);

const DEFAULT_DEADLINE: Duration = Duration::from_secs(570);

const REPLY_WAITS: Duration = Duration::from_secs(30);

struct Inner {
    pending_local_context:
        RefCell<Option<Result<agent_core::local_context::LocalLaunchContext, String>>>,
    local_context_held: Cell<bool>,
    adapter: RefCell<Box<dyn Adapter>>,
    open: RefCell<OpenSession>,
    store: StoreHandle,
    thread: ThreadId,
    provider_thread: RefCell<ProviderThreadId>,
    sink: EnvelopeSink,
    starting: RefCell<Option<PendingStart>>,
    unwritten: RefCell<Vec<QueuedPrompt>>,
    factory: RefCell<Option<AdapterFactory>>,
    switch_target: RefCell<Option<SwitchTarget>>,
    launched_profile: RefCell<Option<String>>,
    launched_server: RefCell<Option<agent_core::provider::ModelProvider>>,
    launched_free: Cell<bool>,
    launch_env: RefCell<LaunchEnv>,
    surroundings: Surroundings,
    proc: RefCell<Option<Box<dyn AgentLink>>>,
    claude_settings: RefCell<std::sync::Arc<crate::always_allow::ClaudeSettings>>,
    live: RefCell<LiveGate>,
    state: RefCell<State>,
    pending_handoff: RefCell<Option<Handoff>>,
    answer_adopting: Cell<bool>,
    handoff_in_flight: Cell<bool>,
    handoff_turn: Cell<HandoffTurn>,
    turn_from_task: Cell<bool>,
    rollback: RefCell<Option<Previous>>,
    retired: RefCell<Option<RetiredModel>>,
    selected: RefCell<Option<String>>,
    pending_model: RefCell<Option<PendingModel>>,
    ctl_seq: Cell<u64>,
    control_replies: RefCell<HashMap<String, Option<crate::chat::ControlReply>>>,
    generation: Cell<u64>,
    stopping: Cell<bool>,
    dispatching_queue: Cell<bool>,
    delivering: Cell<bool>,
    queued_dispatch_pending: Cell<bool>,
    adapter_epoch: Cell<u64>,
    wanted_mode: Cell<Mode>,
    safe_mode: Cell<Mode>,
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
    session_rules: crate::tool_policy::SessionRules,
    saved_rules: RefCell<Option<crate::always_allow::StoreCache>>,
    rules_blocked_noticed: Cell<bool>,
    queued_prompts: RefCell<std::collections::VecDeque<QueuedPrompt>>,
    held_retries: RefCell<std::collections::VecDeque<Sent>>,
    launch_facts: RefCell<Option<DelegationLaunchFacts>>,
    weak_self: RefCell<Option<std::rc::Weak<Inner>>>,
    prompt_in_flight: Cell<bool>,
    active_schedule: RefCell<Option<String>>,
    stopped_schedules: RefCell<Vec<String>>,
    last_enriched_step: Cell<Option<(u64, bool)>>,
    provisional_native: RefCell<Option<(ProviderThreadId, String)>>,
    agy_reading: Cell<Option<u64>>,
    agy_hold: RefCell<std::collections::VecDeque<(String, bool)>>,
    agy_hold_bytes: Cell<usize>,
    agy_job: RefCell<Option<(u64, AgyEnrichJob)>>,
    agy_ticket: Cell<u64>,
    agy_reads: Cell<u32>,
    agy_reader: RefCell<AgyReader>,
    agy_deadline: Cell<Duration>,
    agy_deferred_exit: Cell<Option<(u64, Option<i32>)>>,
    approval_deadline: Cell<Duration>,
    thinking: ThinkingFlag,
    pre_init_prompts: RefCell<Vec<Sent>>,
    turn_images: RefCell<Rc<Cell<usize>>>,
    show_image_calls: RefCell<std::collections::VecDeque<String>>,
    reply_texts: RefCell<std::collections::HashMap<String, String>>,
    image_waits_told: RefCell<std::collections::HashSet<String>>,
    command_waits_told: RefCell<std::collections::HashSet<(Driver, String)>>,
    codex_permissions: RefCell<HashMap<String, PermissionCard>>,
    codex_grants: RefCell<Vec<String>>,
    held_permissions: RefCell<HashMap<String, (serde_json::Value, u64)>>,
    held_checks: RefCell<HashMap<String, u64>>,
    last_check: Cell<u64>,
    unseen: RefCell<HashMap<String, Vec<Envelope>>>,
    #[cfg(test)]
    answered_unseen: RefCell<Vec<Envelope>>,
    codex_shown: RefCell<HashMap<String, String>>,
    codex_grant_paths: RefCell<Vec<PathBuf>>,
    codex_turn_grant_paths: RefCell<Vec<PathBuf>>,
    reply_turn: RefCell<reply_questions::ReplyTurn>,
    hooks: Option<Rc<dyn DelegationHooks>>,
    child: Option<ChildPolicy>,
    sandbox_withdrawn: Cell<bool>,
    process_generation: Cell<u64>,
    stopped_generation: Cell<u64>,
    watches: RefCell<Vec<(u64, ExitWatch)>>,
    rebinding: Cell<bool>,
    forced: RefCell<Option<String>>,
    forced_told: Cell<bool>,
    crash_restarts: Cell<u32>,
    interrupted: Cell<bool>,
    native_turn: RefCell<Option<String>>,
    open_approvals: RefCell<Vec<String>>,
    cards_shown: RefCell<HashSet<String>>,
    approval_inputs: RefCell<HashMap<String, (String, serde_json::Value)>>,
    ask_only: RefCell<HashSet<String>>,
    worker: RefCell<Option<agent_core::delegation::WorkerId>>,
    bound_generation: Cell<bool>,
    unspawned_binding: Cell<Option<u64>>,
    carrying_task: Cell<bool>,
    carried_unsent: RefCell<Vec<QueuedPrompt>>,
    shell: shell_line::ShellLines,
    switch_reading: Cell<bool>,
    switch_serial: Cell<u64>,
    switch_to: Cell<Option<Driver>>,
    switch_held: Cell<bool>,
    closing: Cell<bool>,
    rollbacks: Cell<u64>,
    switch_confirming: Cell<Option<Driver>>,
    switch_failed: Cell<Option<Driver>>,
    reported: Cell<bool>,
    lifecycle_told: Cell<crate::chat::Lifecycle>,
    lifecycle_listener: RefCell<Option<crate::chat::LifecycleListener>>,
    prompted: Cell<bool>,
    stopped_by_user: Cell<bool>,
    stop_asked: RefCell<Option<StopAsked>>,
    provider_session_up: Cell<Option<u64>>,
    limit_waiting: Cell<bool>,
    limit_hit: RefCell<Option<limit::LimitHit>>,
    limit_reset_seen: Cell<Option<i64>>,
    switch_continuation: RefCell<Option<SwitchContinuation>>,
    switch_revision: Cell<u64>,
    switch_interrupted: Cell<bool>,
    continue_on_switch_to: Cell<Option<(Driver, u64)>>,
    continue_armed: Cell<u64>,
    work_epoch: Cell<u64>,
    remote: Option<RemoteLaunch>,
    host_check: Option<HostCheck>,
    remote_stderr: RefCell<std::collections::VecDeque<String>>,
    remote_needs_terminal: Cell<bool>,
    remote_deny_only: RefCell<HashSet<String>>,
    remote_bypass_told: Cell<bool>,
    lock: lock::LockState,
}

/// A Stop the agent has not answered: when it was first asked for, and each request's id.
struct StopAsked {
    since: std::time::Instant,
    requests: Vec<String>,
}

/// What a thread on another machine starts its agent with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteLaunch {
    pub folder: agent_core::remote::RemoteFolder,
    pub probe: agent_core::remote::RemoteProbe,
}

/// Checks whether a machine may be reached now.
pub type HostCheck = Rc<dyn Fn(&str) -> Result<(), String>>;

const REMOTE_STDERR_LINES: usize = 20;
const REMOTE_STDERR_LINE_BYTES: usize = 512;

#[cfg(test)]
thread_local! {
    static TEST_SSH: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Returns the program a remote session's `ssh` runs.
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

/// Builds the process spec of a remote session's `ssh`.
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
        .chain(["AGENT_TERMINAL_APPROVAL_SOCKET"])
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
        lock: Lock::Off,
    }
}

/// Returns which reported value could not go on a command line again.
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

pub(crate) const REMOTE_SWITCH_REFUSED: &str = "A thread on another machine keeps its agent: \
    start a new thread there for another agent.";

pub(crate) const REMOTE_NO_BYPASS: &str = "Dangerous permissive mode is not available for a \
    thread on another machine: its approval cards are the only check on what it does there.";

pub(crate) const REMOTE_BYPASS_REPORTED: &str = "The agent on the other machine reported \
    dangerous permissive mode; this thread keeps a safe mode there and asked the agent to return \
    to it.";

const REMOTE_PERMISSIONS: &str = "Codex asks for these permissions on another machine, where \
    this app cannot check what they reach, so they can only be denied.";

const REMOTE_TOOL_IMAGE: &str = "The agent viewed an image file on the other machine; it is not \
    shown here, since the file is there.";

/// Installs the fake `ssh` every remote session this test thread starts from now on runs.
#[cfg(test)]
pub(crate) fn set_test_ssh(program: &str) {
    TEST_SSH.with(|ssh| *ssh.borrow_mut() = Some(program.to_owned()));
}

/// The continuation a busy switch sends its new process once it is ready.
struct SwitchContinuation {
    revision: u64,
    driver: Driver,
    prepared: bool,
    ready: bool,
}

/// What the session decided about one Codex permission request.
#[derive(Debug, Clone)]
struct PermissionCard {
    wire: String,
    original: Envelope,
    verdict: codex_policy::Verdict,
    ticket: u64,
    checking: bool,
    round: u32,
    allow: bool,
    session_allowed: bool,
    warning: Option<String>,
    summary: String,
}

/// Whether the Claude process got `--thinking-display summarized`.
#[derive(Default)]
struct ThinkingFlag {
    passed: Cell<bool>,
    refused: Cell<bool>,
    retried: Cell<bool>,
    init_seen: Cell<bool>,
}

struct QueuedPrompt {
    item_id: String,
    text: String,
    images: Vec<PromptImage>,
    stored: bool,
    for_switch: bool,
    typed: bool,
    may_run: bool,
    shell: Vec<ShellResult>,
    steer: Option<String>,
}

struct Sent {
    text: String,
    handoff: Option<Handoff>,
    images: Vec<PromptImage>,
}

/// The session's machinery at work.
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

    fn blocker_reason(self) -> &'static str {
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

/// Returns whether `mode` is no wider than a child's task mode `ceiling`.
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

const AGY_PERMISSIVE_NOTICE: &str =
    "It runs in dangerous permissive mode: it runs commands and edits \
                              files without asking you first, whatever mode you choose, and the \
                              mode picker stays locked on it.";

pub(crate) const AGY_PERMISSIVE_ONLY: &str = "Antigravity runs only in dangerous permissive mode";

/// Returns the notice that agy acts without asking.
fn agy_permissive_text() -> String {
    format!("Antigravity cannot ask you before acting. {AGY_PERMISSIVE_NOTICE}")
}

const REPLY_IMAGE_SCAN_BYTES: usize = 512 * 1024;

/// Appends as much of `more` as fits within the image scan limit.
fn keep_reply_head(head: &mut String, more: &str) {
    let room = REPLY_IMAGE_SCAN_BYTES.saturating_sub(head.len());
    head.push_str(agent_core::text::truncate_bytes(more, room));
}

/// A transcript read for one agy `step_update` line: the parsed line and what to look up.
struct AgyEnrichJob {
    val: serde_json::Value,
    conv_id: String,
    step_index: u64,
    media: bool,
}

/// Returns whether an agy `step_update` is a finished file read with no output.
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

const AGY_MEDIA_WAITS: u32 = 5;
const AGY_MEDIA_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

const AGY_READ_DEADLINE: Duration = Duration::from_secs(3);
const AGY_HOLD_LINES: usize = 1024;
const AGY_HOLD_BYTES: usize = 8 * 1024 * 1024;
const AGY_MAX_READS: u32 = 2;

/// The reader of an agy transcript step.
type AgyReader =
    std::sync::Arc<dyn Fn(&std::path::Path, &str, u64) -> agy_transcript::StepRecord + Send + Sync>;

/// One thread's chat backend. See the module docs.
pub struct ChatSession {
    inner: Rc<Inner>,
}

/// The store a session writes through.
pub struct SessionStore {
    pub handle: StoreHandle,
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

/// Where an agent's `show_image` call came in.
pub struct ShownFrom {
    exact: Option<String>,
    item: Option<String>,
    scope: Option<agent_core::delegation::scope::Scope>,
    used: Rc<Cell<usize>>,
}

impl ChatSession {
    /// Returns where a `show_image` call arriving now belongs.
    pub fn shown_from(&self, exact: Option<String>) -> ShownFrom {
        ShownFrom {
            item: self.inner.show_image_item(exact.clone()),
            exact,
            scope: self.inner.child_scope(),
            used: self.inner.turn_images.borrow().clone(),
        }
    }

    /// Shows the images an agent's `show_image` call read on its tool item.
    pub fn show_agent_images(
        &self,
        from: ShownFrom,
        refs: Vec<agent_core::attachment::AttachmentRef>,
    ) -> Result<usize, String> {
        use agent_core::attachment::{MAX_PER_ITEM, MAX_PER_TURN};
        let inner = &self.inner;
        let same_turn = Rc::ptr_eq(&from.used, &inner.turn_images.borrow())
            && inner.child_scope() == from.scope;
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
    #[cfg(test)]
    pub fn new(
        adapter: Box<dyn Adapter>,
        open: OpenSession,
        store: impl Into<SessionStore>,
        thread: ThreadId,
        sink: EnvelopeSink,
    ) -> Rc<Self> {
        Self::with_env(adapter, open, store, thread, sink, LaunchEnv::default())
    }

    /// Builds a session with the profile's environment applied.
    #[cfg(test)]
    pub fn with_env(
        adapter: Box<dyn Adapter>,
        open: OpenSession,
        store: impl Into<SessionStore>,
        thread: ThreadId,
        sink: EnvelopeSink,
        env: LaunchEnv,
    ) -> Rc<Self> {
        Self::build(
            adapter,
            open,
            store.into(),
            thread,
            sink,
            env,
            SessionOptions::default(),
        )
    }

    /// Starts a session whose agent runs on another machine through `ssh`.
    #[allow(clippy::too_many_arguments)]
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
            env,
            SessionOptions::default(),
            Some((remote, listed)),
            Surroundings::default(),
        )
    }

    /// Takes whether the last remote `ssh` stopped at a prompt only a terminal can answer.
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

    /// Builds a session with delegation options installed.
    #[allow(clippy::too_many_arguments)]
    fn build(
        adapter: Box<dyn Adapter>,
        open: OpenSession,
        store: SessionStore,
        thread: ThreadId,
        sink: EnvelopeSink,
        env: LaunchEnv,
        opts: SessionOptions,
    ) -> Rc<Self> {
        let surroundings = Surroundings::default();
        Self::build_with(
            adapter,
            open,
            store,
            thread,
            sink,
            env,
            opts,
            None,
            surroundings,
        )
    }

    /// Builds a session, on another machine when `remote` is given.
    #[allow(clippy::too_many_arguments)]
    fn build_with(
        mut adapter: Box<dyn Adapter>,
        mut open: OpenSession,
        store: SessionStore,
        thread: ThreadId,
        sink: EnvelopeSink,
        env: LaunchEnv,
        mut opts: SessionOptions,
        remote: Option<(RemoteLaunch, HostCheck)>,
        surroundings: Surroundings,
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
        let remote_refused = remote
            .as_ref()
            .and_then(|_| agent_core::remote::chat_cli(driver).err());
        if remote.is_some() {
            opts.hooks = None;
            opts.child = None;
            open.cwd = String::new();
        }
        if let Some(child) = &opts.child {
            adapter.supervise_as_child();
            if let Some(sandbox) = &child.sandboxed {
                adapter.sandbox_child_commands(sandbox.commands);
            }
            if !mode_within(open.mode, child.mode) {
                open.mode = child.mode;
            }
        }
        let wanted_mode = open.mode.session_safe();
        let hookless_agy = driver == Driver::Agy;
        open.mode = wanted_mode;
        let active = match known_provider {
            Some(known) => Ok(known),
            None => store
                .read(|s| s.active_provider_thread(&thread))
                .and_then(|r| r),
        };
        let provider_thread = match active {
            Ok(Some(p)) => p,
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
            starting: RefCell::new(None),
            unwritten: RefCell::new(Vec::new()),
            factory: RefCell::new(None),
            switch_target: RefCell::new(None),
            launched_profile: RefCell::new(None),
            launched_server: RefCell::new(None),
            launched_free: Cell::new(false),
            launch_env: RefCell::new(env),
            surroundings,
            proc: RefCell::new(None),
            claude_settings: RefCell::default(),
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
            session_rules: crate::tool_policy::SessionRules::default(),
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
            approval_deadline: Cell::new(DEFAULT_DEADLINE),
            thinking: ThinkingFlag::default(),
            pre_init_prompts: RefCell::new(Vec::new()),
            turn_images: RefCell::default(),
            show_image_calls: RefCell::new(std::collections::VecDeque::new()),
            reply_texts: RefCell::default(),
            image_waits_told: RefCell::default(),
            command_waits_told: RefCell::default(),
            codex_permissions: RefCell::new(HashMap::new()),
            codex_grants: RefCell::new(Vec::new()),
            held_permissions: RefCell::new(HashMap::new()),
            held_checks: RefCell::default(),
            last_check: Cell::new(0),
            unseen: RefCell::default(),
            #[cfg(test)]
            answered_unseen: RefCell::default(),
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
            crash_restarts: Cell::new(0),
            interrupted: Cell::new(false),
            native_turn: RefCell::new(None),
            open_approvals: RefCell::new(Vec::new()),
            cards_shown: RefCell::new(HashSet::new()),
            approval_inputs: RefCell::new(HashMap::new()),
            ask_only: RefCell::new(HashSet::new()),
            worker: RefCell::new(None),
            bound_generation: Cell::new(false),
            unspawned_binding: Cell::new(None),
            carrying_task: Cell::new(false),
            carried_unsent: RefCell::new(Vec::new()),
            shell: Default::default(),
            switch_reading: Cell::new(false),
            switch_serial: Cell::new(0),
            switch_to: Cell::new(None),
            switch_held: Cell::new(false),
            closing: Cell::new(false),
            rollbacks: Cell::new(0),
            switch_confirming: Cell::new(None),
            switch_failed: Cell::new(None),
            reported: Cell::new(false),
            lifecycle_told: Cell::new(crate::chat::Lifecycle::default()),
            lifecycle_listener: RefCell::new(None),
            prompted: Cell::new(false),
            stopped_by_user: Cell::new(false),
            stop_asked: RefCell::new(None),
            provider_session_up: Cell::new(None),
            limit_waiting: Cell::new(false),
            limit_hit: RefCell::new(None),
            limit_reset_seen: Cell::new(None),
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
            lock: lock::LockState::default(),
        });
        *inner.weak_self.borrow_mut() = Some(Rc::downgrade(&inner));
        if remote_refused.is_some() {
            warn!("a thread on another machine refused its agent");
        }
        if hookless_agy {
            inner.agy_permissive_notice();
        }
        inner.start_process();
        Rc::new(Self { inner })
    }

    /// Sets the factory that builds an adapter for another driver.
    pub fn set_adapter_factory(&self, factory: AdapterFactory) {
        *self.inner.factory.borrow_mut() = Some(factory);
    }

    /// Switches to a driver on a target's profile through a new process.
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

    /// Returns the profile the running agent was launched on by a switch.
    pub fn launched_profile(&self) -> Option<String> {
        self.inner.launched_profile.borrow().clone()
    }

    /// Returns the model server the installed agent was launched on.
    pub fn launched_server(&self) -> Option<agent_core::provider::ModelProvider> {
        self.inner.launched_server.borrow().clone()
    }

    /// Sets the model server the first process was launched on.
    pub fn set_launched_server(&self, server: Option<agent_core::provider::ModelProvider>) {
        *self.inner.launched_server.borrow_mut() = server;
    }

    /// Sets whether the profile the first process was launched on is free to run.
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

    /// Returns the mode the user chose, never dangerous permissive mode.
    pub fn wanted_mode(&self) -> Mode {
        self.inner.safe_mode.get()
    }

    /// Notes that a switch is about to interrupt a running turn.
    pub(crate) fn note_switch_interrupts_turn(&self) {
        let inner = &self.inner;
        inner.end_pending_switch();
        let owed = inner.switch_continuation.borrow_mut().take().is_some();
        if owed || inner.state.borrow().running_turn {
            inner.switch_interrupted.set(true);
        }
    }

    /// Arms a "Continue in" for the next switch to `driver`.
    pub(crate) fn continue_after_switch_to(&self, driver: Driver, since: u64) -> bool {
        if self.inner.work_epoch.get() != since {
            return false;
        }
        let armed = self.inner.continue_armed.get().wrapping_add(1);
        self.inner.continue_armed.set(armed);
        self.inner.continue_on_switch_to.set(Some((driver, armed)));
        true
    }

    /// Stops the running turn for a switch the user confirmed.
    pub(crate) fn interrupt_for_switch(&self) {
        self.inner.end_pending_switch();
        self.inner.command(Command::Interrupt);
    }

    /// Returns the count that rises whenever the agent works again on its own.
    pub(crate) fn work_epoch(&self) -> u64 {
        self.inner.work_epoch.get()
    }

    /// Returns which "Continue in" waits for the next switch, if any.
    pub(crate) fn continue_after_switch_armed(&self) -> Option<u64> {
        self.inner
            .continue_on_switch_to
            .get()
            .map(|(_, armed)| armed)
    }

    /// Drops a "Continue in" whose switch will not happen.
    pub(crate) fn forget_continue_after_switch(&self, armed: Option<u64>) {
        let current = self.inner.continue_on_switch_to.get();
        if armed.is_none() || current.map(|(_, a)| a) == armed {
            self.inner.continue_on_switch_to.set(None);
        }
    }

    /// Sets whether the window waits for the thread's usage limit to reset.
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

    /// Reserves an idle, unsent answer so it can be withdrawn.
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

    /// Re-arms a stored undelivered handoff on opening.
    pub fn restore_handoff(&self, handoff: Handoff) {
        if !agent_core::handoff_budget::is_valid_fence(&handoff.fence) {
            warn!("ignoring a stored handoff with an invalid fence");
            return;
        }
        self.inner.handoff_in_flight.set(false);
        *self.inner.pending_handoff.borrow_mut() = Some(handoff);
    }

    /// Marks the thread's model as retired, or clears it.
    pub fn set_retired(&self, retired: Option<RetiredModel>) {
        let retired = retired.filter(|_| self.inner.remote.is_none());
        *self.inner.retired.borrow_mut() = retired;
    }

    /// Returns the model the thread was last set to.
    pub fn selected_model(&self) -> Option<String> {
        self.inner.selected.borrow().clone()
    }

    /// Returns the reasoning effort the session runs at.
    pub fn selected_effort(&self) -> Option<String> {
        self.inner.state.borrow().effort.clone()
    }

    /// Adds a notice to the thread (stored and shown like any event).
    pub fn note(&self, text: impl Into<String>) {
        self.inner.notice(text);
    }

    /// Records the files a finished turn of the thread changed, whether others may be its own too, and what changed in the whole repository.
    pub fn record_turn_changes(
        &self,
        own: &[agent_kit::diff::FileStat],
        unsure: bool,
        after: Option<String>,
        record: agent_core::event::ChangeRecord,
    ) {
        let (files, added, deleted) = agent_kit::diff::totals(own);
        let paths = own
            .iter()
            .take(agent_core::event::TURN_CHANGES_PATHS)
            .map(|s| agent_core::redact::redact(&s.path))
            .collect();
        self.inner.emit(Envelope::new(Event::TurnChanges {
            files: u32::try_from(files).unwrap_or(u32::MAX),
            added,
            deleted,
            paths,
            after,
            record: Some(record),
            unsure,
        }));
    }

    /// Returns whether messages that only this session holds are still unsent.
    pub(crate) fn has_unsent_held(&self) -> bool {
        let starting = self
            .inner
            .starting
            .borrow()
            .as_ref()
            .is_some_and(|p| !p.prompts.is_empty());
        starting
            || !self.inner.unwritten.borrow().is_empty()
            || !self.inner.queued_prompts.borrow().is_empty()
    }

    pub fn shutdown(&self, keep_read: bool) {
        let closed_before = self.inner.closing.replace(true);
        let ended_line = self.inner.close_shell_lines();
        let runs = self.inner.state.borrow().alive
            || self.inner.proc.borrow().is_some()
            || self.inner.starting.borrow().is_some();
        if runs {
            self.inner.stop_current();
        }
        let told = !closed_before && self.inner.tell_unsent_at_close();
        if !runs && !told && !ended_line {
            return;
        }
        if keep_read {
            if let Err(e) = self.inner.store.mark_read(&self.inner.thread) {
                warn!(error = %e, "could not keep the closed thread read");
            }
        }
        self.inner.store.forget_thread(&self.inner.thread);
    }

    /// Returns where the agent process is in its life.
    pub fn lifecycle(&self) -> crate::chat::Lifecycle {
        self.inner.lifecycle()
    }

    /// Sets the listener called whenever the lifecycle changes.
    pub fn set_lifecycle_listener(&self, listener: crate::chat::LifecycleListener) {
        self.inner.lifecycle_told.set(self.inner.lifecycle());
        *self.inner.lifecycle_listener.borrow_mut() = Some(listener);
    }

    /// Returns a watch on the running agent process, if one is alive.
    pub fn exit_watch(&self) -> Option<crate::agent_proc::ExitWatch> {
        self.inner
            .proc
            .borrow()
            .as_ref()
            .filter(|p| p.is_alive())
            .and_then(|p| p.exit_watch())
    }

    /// Returns the safe facts of the last spawned generation.
    pub(crate) fn delegation_launch_facts(&self) -> Option<DelegationLaunchFacts> {
        self.inner.launch_facts.borrow().clone()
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
    fn agy_permissive_notice(&self) {
        let text = agy_permissive_text();
        self.notice(text);
    }

    /// Records whether the agent runs forced into dangerous permissive mode.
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

    /// Emits a [`Event::Notice`] reading `text`.
    fn notice(&self, text: impl Into<String>) {
        self.emit(Envelope::new(Event::Notice { text: text.into() }));
    }

    /// Refuses a mode change and puts the picker back on the running mode.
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

    /// Answers the agent's request Deny with a message.
    fn deny_request(self: &Rc<Self>, wire: impl Into<String>, message: impl Into<String>) -> bool {
        self.command(Command::Approve {
            request: wire.into(),
            decision: Decision::Deny,
            updated_input: None,
            message: Some(message.into()),
        })
    }

    /// Persists an event, updates the status, then delivers it.
    fn emit(&self, env: Envelope) {
        self.emit_in(None, env);
    }

    /// Returns the delegated worker's current run, if this is a worker's thread.
    fn child_scope(&self) -> Option<agent_core::delegation::scope::Scope> {
        self.child.as_ref()?.publish.scope()
    }

    /// Emits an event for the run it came in.
    fn emit_in(&self, origin: Option<agent_core::delegation::scope::Scope>, mut env: Envelope) {
        if let Some(request) = env.request.clone() {
            if self.unseen.borrow().contains_key(&request) {
                self.apply(&env);
                if let Some(held) = self.unseen.borrow_mut().get_mut(&request) {
                    held.push(env);
                }
                return;
            }
        }
        if let (Event::ControlResult { error, .. }, Some(id)) = (&env.event, env.request.as_deref())
        {
            if self.settle_steered_shell(id, error.is_none()) {
                return;
            }
            let asked = self.control_replies.borrow_mut().remove(id);
            if let Some(reply) = asked {
                let Some(reply) = reply else { return };
                reply(match crate::tool_policy::masked_for_view(env).event {
                    Event::ControlResult { error: Some(e), .. } => Err(e),
                    Event::ControlResult { ok, .. } => Ok(ok.unwrap_or_default()),
                    _ => Err("it could not be masked".to_owned()),
                });
                return;
            }
        }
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
        let env = self.route_codex_permission(env);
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
        let turn_ended = matches!(env.event, Event::TurnCompleted { .. }).then(|| env.clone());
        let shown = self.live.borrow_mut().pass(env);
        for env in shown {
            (self.sink)(&crate::tool_policy::masked_for_view(env));
        }
        if let Some(ended) = turn_ended {
            self.offer_reply_question(&ended);
        }
        drop(delivery);
        self.notify_lifecycle();
        self.flush_queued_dispatch();
    }

    /// Stamps a completed turn with its model and billing.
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

    /// Delivers an event without persisting it.
    fn deliver(&self, env: &Envelope) {
        let delivery = ScopedFlag::set(&self.delivering);
        self.apply(env);
        (self.sink)(&crate::tool_policy::masked_for_view(env.clone()));
        drop(delivery);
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
        if agent_core::limit_wait::limit_over(&env.event) {
            self.limit_waiting.set(false);
        }
        self.observe_limit(&env.event);
        self.note_stop_answer(env);
        match &env.event {
            Event::SessionStarted {
                native_id, model, ..
            } => {
                *self.rollback.borrow_mut() = None;
                self.provider_session_up.set(Some(self.generation.get()));
                self.confirm_carried();
                self.confirm_switch();
                self.mark_up();
                if !native_id.is_empty() {
                    let pt = self.provider_thread.borrow().clone();
                    let previous = self.state.borrow().native_id.clone();
                    let resumed = previous.as_deref() == Some(native_id.as_str());
                    if let Some(old) = previous.filter(|old| old != native_id) {
                        let driver = self.adapter.borrow().driver().info().key;
                        if let Err(e) = self.store.dismiss_native(driver, &old) {
                            warn!(error = %e, "could not record the replaced native session");
                        }
                    }
                    if self.adapter.borrow().driver() == Driver::Codex && !resumed {
                        *self.provisional_native.borrow_mut() = Some((pt, native_id.clone()));
                    } else if pt.is_empty() {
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
                *self.rollback.borrow_mut() = None;
                self.confirm_carried();
                self.confirm_switch();
                self.mark_up();
                if let Some(m) = model {
                    self.set_model(m);
                }
                self.state.borrow_mut().running_turn = true;
                self.shell_turn_started();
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
                self.shell_turn_ended(*state);
                if let Some(hooks) = &self.hooks {
                    hooks.turn(
                        ProcessGeneration(self.process_generation.get()),
                        TurnBoundary::Ended { state: *state },
                    );
                }
                self.codex_turn_grant_paths.borrow_mut().clear();
                if !self.stopping.get() {
                    self.turn_ended_on_its_own(*state);
                }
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
            Event::ItemStarted { kind, parent, .. } if *kind != ItemKind::UserMessage => {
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
                if let Some(hooks) = &self.hooks {
                    hooks.mode_changed(*mode);
                }
            }
            Event::CommandsChanged { commands } => {
                self.state.borrow_mut().commands = commands.as_slice().into();
            }
            Event::QuestionRequested { .. } => {
                let mut shown = self.cards_shown.borrow_mut();
                shown.extend(env.request.clone());
            }
            Event::ApprovalRequested { tool, input, .. } => {
                if let Some(req) = &env.request {
                    self.cards_shown.borrow_mut().insert(req.clone());
                    self.approval_inputs
                        .borrow_mut()
                        .insert(req.clone(), (tool.clone(), input.clone()));
                    let mut open = self.open_approvals.borrow_mut();
                    if !open.contains(req) {
                        open.push(req.clone());
                    }
                }
            }
            Event::QuestionResolved { .. } => {
                if let Some(req) = &env.request {
                    self.cards_shown.borrow_mut().remove(req);
                }
            }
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
                    self.held_checks.borrow_mut().remove(req);
                    self.open_approvals.borrow_mut().retain(|r| r != req);
                    self.cards_shown.borrow_mut().remove(req);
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

    /// Stores a provisional Codex thread id once a turn on it produced something.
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

    /// Returns whether an event starts a Codex thread other than the one asked for.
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

    /// Arranges for the history to ride on the next prompt of a new Codex thread.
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

    /// Reads the thread's history from the store as a handoff.
    fn thread_handoff(&self, from: Driver) -> agent_kit::store::Result<Handoff> {
        let messages = self
            .store
            .read(|s| s.transcript_messages(&self.thread))
            .and_then(|r| r)?;
        let messages = without_items(messages, &self.unsent_shell_items());
        Ok(build_handoff(&messages, &self.handoff_source(from)))
    }

    fn handoff_source(&self, from: Driver) -> String {
        format!("{} thread {}", from.info().long_label, self.thread)
    }

    /// Builds a switch's handoff off the main thread and passes it to `then`.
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
        let unsent = self.unsent_shell_items();
        let read = writer.call("read the thread to hand it on", move |s| {
            s.transcript_messages(&thread)
                .map(|messages| build_handoff(&without_items(messages, &unsent), &source))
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
                return;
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

    /// Drops a switch still waiting to read the thread.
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

    /// Returns the messages queued for a switch's new agent.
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

    /// Notes that a switch installed and started its new agent.
    fn switch_installed(&self, to: Driver) {
        self.switch_to.set(None);
        self.switch_held.set(false);
        self.switch_failed.set(None);
        self.switch_confirming.set(Some(to));
    }

    /// Notes that a switch's new agent reported that it started.
    fn confirm_switch(&self) {
        if self.switch_confirming.take().is_some() {
            self.release_switch_hold();
        }
    }

    /// Announces that a switch's new agent rolled back before it started.
    fn announce_failed_switch(&self) {
        let Some(to) = self.switch_failed.get() else {
            return;
        };
        if self.switch_marked() == 0 {
            return;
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

    /// Holds the messages written for a switch that did not go ahead.
    fn hold_for_switch(&self, to: Option<Driver>, what: &str) {
        self.switch_to.set(None);
        self.switch_confirming.set(None);
        let queued = self.switch_marked();
        if queued == 0 {
            return;
        }
        self.switch_held.set(true);
        let to = to.map_or("the new agent", |d| d.info().long_label);
        let current = match self.adapter.borrow().driver().info().long_label {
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

    fn launch_spec(&self) -> SpawnSpec {
        if self.remote.is_some() && self.open.borrow().mode == Mode::Bypass {
            let safe = self.safe_mode.get().session_safe();
            self.open.borrow_mut().mode = safe;
            self.state.borrow_mut().mode = safe;
            self.wanted_mode.set(safe);
        }
        let driver = self.adapter.borrow().driver();
        let forced = (driver == Driver::Agy).then(|| AGY_PERMISSIVE_ONLY.to_owned());
        self.open.borrow_mut().forced_permissive = forced.is_some();
        self.set_forced(forced);
        let next = ProcessGeneration(self.process_generation.get() + 1);
        self.abandon_unspawned_binding();
        let hold = self.plan_hold();
        let mut binding = self.hooks.as_ref().and_then(|h| h.binding(driver, next));
        if hold != lock::Hold::Free && binding.take().is_some() {
            if let Some(hooks) = &self.hooks {
                hooks.launch_abandoned(next);
            }
        }
        self.bound_generation.set(binding.is_some());
        if binding.is_some() {
            self.unspawned_binding.set(Some(next.0));
        }
        self.open.borrow_mut().delegation = binding.as_ref().and_then(|b| b.open.clone());
        self.refresh_child_sandbox();
        let open = self.open.borrow();
        let mut argv = self.adapter.borrow().argv(&open);
        self.adapter.borrow_mut().bind_launch(&open);
        agent_core::provider::bind_thread_model_args(&mut argv, open.model.as_deref());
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
            if driver == Driver::Claude && binding.argv_tail.iter().any(|a| a == "--settings") {
                match agent_core::provider::collapse_settings(argv.clone()) {
                    Ok(merged) => argv = merged,
                    Err(why) => {
                        warn!(%why, "a worker's sandbox settings could not be merged");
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
        let mut env = launch.env.clone();
        agent_core::provider::bind_thread_model(&mut env, open.model.as_deref());
        if let Some(binding) = binding {
            env.extend(binding.env);
        }
        let mut unset = launch.unset.clone();
        for name in agent_core::delegation::env::STRIP_ON_SPAWN {
            if !unset.iter().any(|u| u == name) {
                unset.push(name.to_owned());
            }
        }
        SpawnSpec {
            argv,
            cwd: (!open.cwd.is_empty()).then(|| open.cwd.clone()),
            env,
            unset,
            key_file: Default::default(),
            lock: if hold == lock::Hold::Locked {
                Lock::Wanted
            } else {
                Lock::Off
            },
        }
    }

    /// Starts the next process generation.
    fn start_process(self: &Rc<Self>) {
        if let Err(why) = self.remote_start_allowed() {
            self.error(why);
            return;
        }
        self.remote_stderr.borrow_mut().clear();
        self.remote_needs_terminal.set(false);
        self.end_pending_switch();
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        self.reported.set(false);
        self.provider_session_up.set(None);
        self.prompted.set(false);
        self.clear_agy_read();
        self.interrupted.set(false);
        *self.starting.borrow_mut() = None;
        self.spawn_generation(generation);
        self.notify_lifecycle();
    }

    fn spawn_generation(self: &Rc<Self>, generation: u64) {
        let spec = self.launch_spec();
        if self.generation.get() != generation {
            return;
        }
        self.spawn_spec(generation, spec);
    }

    fn spawn_spec(self: &Rc<Self>, generation: u64, spec: SpawnSpec) {
        self.spawn_spec_with_writes(generation, spec, Vec::new(), Vec::new());
    }

    fn spawn_spec_with_writes(
        self: &Rc<Self>,
        generation: u64,
        mut spec: SpawnSpec,
        writes: Vec<String>,
        prompts: Vec<QueuedPrompt>,
    ) {
        if matches!(spec.lock, Lock::Wanted) {
            self.spawn_in_lock(generation, spec, writes, prompts);
            return;
        }
        if let Some(key) = crate::agent_proc::take_provider_key(&mut spec) {
            self.spawn_with_key_file(generation, spec, key, writes, prompts);
            return;
        }
        if self.adapter.borrow().driver() != Driver::Agy || self.hooks.is_none() {
            self.spawn_spec_now(generation, spec, None);
            self.flush_or_keep(generation, writes, prompts);
            return;
        }
        let Some(hooks) = self.hooks.clone() else {
            return;
        };
        use agent_core::delegation::agy_guard::CONFIG_REDIRECT_VARS;
        let home = launch_home(&spec.env, &spec.unset, std::env::var_os("HOME"));
        let redirects = delegation_redirect_names(&spec);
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
        };
        *self.starting.borrow_mut() = Some(PendingStart {
            generation,
            writes,
            prompts,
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
            inner.flush_or_keep(generation, pending.writes, pending.prompts);
        });
    }

    /// Spawns a process once its key is in a key file of its own.
    fn spawn_with_key_file(
        self: &Rc<Self>,
        generation: u64,
        mut spec: SpawnSpec,
        key: String,
        writes: Vec<String>,
        prompts: Vec<QueuedPrompt>,
    ) {
        *self.starting.borrow_mut() = Some(PendingStart {
            generation,
            writes,
            prompts,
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
                    inner.flush_or_keep(generation, pending.writes, pending.prompts);
                }
                Err(reason) => {
                    let message = format!("The agent was not started: {reason}.");
                    if inner.rollback.borrow().is_some() {
                        inner.not_spawned(message);
                        inner.flush_or_keep(generation, pending.writes, pending.prompts);
                        return;
                    }
                    inner.error(message);
                    inner.finish_process(Some(1), false, None);
                    inner.keep_unsent_prompts(pending.prompts);
                }
            }
        });
    }

    /// Sends a held start's writes to its process or queues their messages again.
    fn flush_or_keep(
        self: &Rc<Self>,
        generation: u64,
        writes: Vec<String>,
        prompts: Vec<QueuedPrompt>,
    ) {
        let spawned = self.generation.get() == generation
            && self.proc.borrow().as_ref().is_some_and(|p| p.is_alive());
        if !spawned {
            self.keep_unsent_prompts(prompts);
        } else if self.awaits_asking() {
            *self.starting.borrow_mut() = Some(PendingStart {
                generation,
                writes,
                prompts,
            });
            self.limit_asking(generation);
        } else {
            self.flush_start_writes(generation, writes, prompts);
        }
    }

    /// Queues again the user messages that never reached an agent.
    fn keep_unsent_prompts(&self, prompts: Vec<QueuedPrompt>) {
        if prompts.is_empty() {
            return;
        }
        let kept = prompts.len();
        self.state.borrow_mut().running_turn = false;
        if !self.state.borrow().alive {
            self.adapter.borrow_mut().discard_queued_prompts();
        }
        for queued in prompts.into_iter().rev() {
            self.hold_queued_prompt(queued);
        }
        if self.closing.get() {
            return;
        }
        if self.switch_marked() > 0 && self.switch_confirming.get().is_none() {
            if self.switch_failed.get().is_some() {
                self.announce_failed_switch();
            } else if !self.switch_held.get() {
                self.hold_for_switch(None, "did not go ahead");
            }
            return;
        }
        self.notice(if kept == 1 {
            "Your message did not reach the agent. It is kept, and goes first when the agent next \
             starts."
                .to_owned()
        } else {
            format!(
                "Your {kept} messages did not reach the agent. They are kept, and go first when \
                 the agent next starts."
            )
        });
        self.announce_failed_switch();
    }

    /// Says in the saved thread which of its messages are lost with this session, if any.
    fn tell_unsent_at_close(&self) -> bool {
        let lost = {
            let queue = self.queued_prompts.borrow();
            queue.iter().filter(|queued| queued.stored).count()
        };
        match lost {
            0 => return false,
            1 => self.notice(
                "Your message did not reach the agent, and was not kept when the thread closed. \
                 Send it again.",
            ),
            _ => self.notice(format!(
                "Your {lost} messages did not reach the agent, and were not kept when the thread \
                 closed. Send them again."
            )),
        }
        true
    }

    /// Releases a binding taken for a start that ended without a process.
    fn abandon_unspawned_binding(&self) {
        if let Some(generation) = self.unspawned_binding.take() {
            if let Some(hooks) = &self.hooks {
                hooks.launch_abandoned(ProcessGeneration(generation));
            }
        }
    }

    /// Writes what a start held to its process, and keeps the messages the adapter still holds.
    fn flush_start_writes(&self, generation: u64, writes: Vec<String>, prompts: Vec<QueuedPrompt>) {
        if self.generation.get() != generation {
            self.give_back_prompts_shell(prompts);
            return;
        }
        if self.adapter.borrow().queued_prompts() > 0 {
            self.unwritten.borrow_mut().extend(prompts);
        } else {
            self.prompts_delivered(prompts);
        }
        if let Some(proc) = self.proc.borrow().as_ref().filter(|p| p.is_alive()) {
            for line in &writes {
                proc.write_line(line);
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
        let spawned = self.surroundings.launcher.launch(
            &spec,
            Box::new(move |line| {
                if let Some(s) = w_out.upgrade() {
                    s.on_line(generation, line, false);
                }
            }),
            Box::new(move |line| {
                if let Some(s) = w_err.upgrade() {
                    s.on_line(generation, line, true);
                }
            }),
            Box::new(move |code| {
                if let Some(s) = w_exit.upgrade() {
                    s.on_exit(generation, code);
                }
            }),
        );
        match spawned {
            Ok(proc) => {
                let process_generation = self.process_generation.get() + 1;
                self.process_generation.set(process_generation);
                self.unspawned_binding.set(None);
                *self.launch_facts.borrow_mut() = facts;
                let (pid, watch) = (proc.pid(), proc.exit_watch());
                let w_long = Rc::downgrade(self);
                proc.connect_long_line(Box::new(move || {
                    if let Some(s) = w_long.upgrade() {
                        s.on_frame_lost(generation);
                    }
                }));
                let w_write = Rc::downgrade(self);
                proc.connect_write_failure(Box::new(move |why| {
                    if let Some(s) = w_write.upgrade() {
                        s.on_write_failed(generation, &why);
                    }
                }));
                {
                    let mut watches = self.watches.borrow_mut();
                    watches.retain(|(_, w)| w.phase() != StopPhase::Exited);
                    watches.extend(watch.clone().map(|w| (process_generation, w)));
                }
                let handshake = self.adapter.borrow_mut().handshake();
                for line in &handshake {
                    proc.write_line(line);
                }
                self.look_at_settings(&*proc);
                *self.proc.borrow_mut() = Some(proc);
                self.state.borrow_mut().alive = true;
                if let (Some(hooks), Some(watch)) = (&self.hooks, watch) {
                    hooks.process_started(ProcessGeneration(process_generation), pid, watch);
                }
            }
            Err(e) => self.not_spawned(e),
        }
    }

    /// Starts a new record of the settings a Claude process has seen, and reads them once.
    fn look_at_settings(&self, proc: &dyn AgentLink) {
        let given = proc.settings_given();
        let settings = std::sync::Arc::new(crate::always_allow::ClaudeSettings::new(given));
        self.claude_settings.replace(settings.clone());
        if self.remote.is_some() || self.adapter.borrow().driver() != Driver::Claude {
            return;
        }
        let workspace = PathBuf::from(&self.open.borrow().cwd);
        let [env, _] = proc.environs();
        glib::spawn_future_local(async move {
            let look = move || settings.look_at_start(&workspace, &env);
            if gtk4::gio::spawn_blocking(look).await.is_err() {
                warn!("the agent's settings could not be read at its start");
            }
        });
    }

    /// Handles a start that got no process.
    fn not_spawned(self: &Rc<Self>, e: String) {
        {
            let mut state = self.state.borrow_mut();
            state.alive = false;
            state.running_turn = false;
        }
        *self.active_schedule.borrow_mut() = None;
        self.abandon_unspawned_binding();
        self.handoff_in_flight.set(false);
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

    /// Takes a switch's unstarted new agent back to the old one.
    fn roll_back_unstarted(self: &Rc<Self>, reason: &str) -> bool {
        let previous = self.rollback.borrow_mut().take();
        let Some(previous) = previous else {
            return false;
        };
        self.roll_back(previous, reason);
        true
    }

    /// Returns the job that reads an agy step's thinking from its transcript, if needed.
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
        if stderr && self.remote.is_some() {
            let mut tail = self.remote_stderr.borrow_mut();
            if tail.len() == REMOTE_STDERR_LINES {
                tail.pop_front();
            }
            tail.push_back(
                agent_core::text::truncate_bytes(line, REMOTE_STDERR_LINE_BYTES).to_owned(),
            );
        }
        if let Some(hooks) = &self.hooks {
            hooks.line(
                ProcessGeneration(self.process_generation.get()),
                line,
                stderr,
            );
            if generation != self.generation.get() {
                return;
            }
        }
        self.on_line_in_order(generation, line, stderr);
    }

    /// Handles a line after the hooks have seen it.
    fn on_line_in_order(self: &Rc<Self>, generation: u64, line: &str, stderr: bool) {
        if generation != self.generation.get() {
            return;
        }
        match self.agy_reading.get() {
            Some(reading) if reading == generation => {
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
            Some(_) => self.clear_agy_read(),
            None => {}
        }
        if !stderr && self.agy_reads.get() < AGY_MAX_READS {
            if let Some(job) = self.agy_enrich_job(line) {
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

    /// Starts reading the agy transcript for a job on a worker.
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
        let late = self.surroundings.clock.wait(self.agy_deadline.get());
        glib::spawn_future_local(async move {
            late.await;
            let Some(me) = weak.upgrade() else { return };
            if me.agy_job.borrow().as_ref().map(|(t, _)| *t) == Some(ticket) {
                warn!("the agy transcript read is late; showing the step without it");
                me.finish_agy_read(ticket, agy_transcript::StepRecord::default());
            }
        });
    }

    /// Ends an agy transcript read with what it found.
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
                return;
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

    /// Merges a transcript record into an agy step.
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
            warn!("claude refused --thinking-display; retrying without it");
            self.thinking.refused.set(true);
            return;
        }
        if !stderr && line.contains("\"init\"") {
            if let Ok(frame) = serde_json::from_str::<serde_json::Value>(line) {
                if frame["type"] == "system" && frame["subtype"] == "init" {
                    self.thinking.init_seen.set(true);
                    self.pre_init_prompts.borrow_mut().clear();
                }
                if let Some(version) =
                    agent_core::claude::session_version(&frame).filter(|_| self.remote.is_none())
                {
                    crate::claude_probe::note_version(&self.open.borrow().program, version);
                }
            }
        }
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
        if !self.reported.get() && self.adapter.borrow().handshake_answered() {
            self.mark_up();
        }
        if !self.settle_asking(generation) {
            return;
        }
        self.dispatch_envelopes(generation, envelopes);
    }

    fn dispatch_envelopes(self: &Rc<Self>, generation: u64, envelopes: Vec<Envelope>) {
        for env in envelopes {
            self.expire_replaced(&env);
            self.observe(&env);
            if generation != self.generation.get() {
                return;
            }
            if matches!(env.event, Event::TurnCompleted { .. }) {
                self.deny_held("The turn ended.");
            }
            let Some(env) = self.gate_form(env) else {
                continue;
            };
            let Some(env) = self.hold_codex_permissions(generation, env) else {
                continue;
            };
            let Some(env) = self.gate_child_approval(env) else {
                continue;
            };
            let Some(env) = self.hold_for_check(generation, env) else {
                continue;
            };
            self.pass_on(env, None);
            if generation != self.generation.get() {
                return;
            }
        }
        self.drain_outbox();
        self.settle_unwritten();
    }

    /// Forgets the messages the adapter has now written, and keeps those its agent refused.
    fn settle_unwritten(&self) {
        if self.unwritten.borrow().is_empty() || self.adapter.borrow().queued_prompts() > 0 {
            return;
        }
        if self.provider_session_up.get() != Some(self.generation.get()) {
            let refused = self.unwritten.take();
            self.keep_unsent_prompts(refused);
        } else if self.proc.borrow().as_ref().is_some_and(|p| p.is_alive()) {
            let written = self.unwritten.take();
            self.prompts_delivered(written);
        }
    }

    /// Takes the messages the adapter never wrote, unless it holds other prompts for its next start.
    fn take_unwritten(&self) -> Vec<QueuedPrompt> {
        if self.adapter.borrow().queued_prompts() > self.unwritten.borrow().len() {
            return Vec::new();
        }
        self.unwritten.take()
    }

    /// Ends whatever was shown or held under a request id that a new request takes over.
    fn expire_replaced(&self, env: &Envelope) {
        if !matches!(
            env.event,
            Event::ApprovalRequested { .. }
                | Event::QuestionRequested { .. }
                | Event::FormRequested { .. }
        ) {
            return;
        }
        let Some(wire) = env.request.as_deref() else {
            return;
        };
        self.held_checks.borrow_mut().remove(wire);
        let asked = match &env.event {
            Event::ApprovalRequested { tool, input, .. }
                if tool == agent_core::codex::PERMISSIONS_TOOL =>
            {
                Some(input)
            }
            _ => None,
        };
        let mut held = self.held_permissions.borrow_mut();
        held.retain(|id, (input, _)| id != wire || Some(&*input) == asked);
        drop(held);
        let shown = self.codex_shown.borrow().get(wire).cloned();
        let shown = shown.unwrap_or_else(|| wire.to_owned());
        let repeated = self
            .codex_permissions
            .borrow()
            .get(&shown)
            .is_some_and(|card| card.original.event == env.event);
        if repeated {
            return;
        }
        self.codex_shown.borrow_mut().remove(wire);
        let on_screen = self.cards_shown.borrow().contains(&shown);
        if on_screen {
            self.emit(Envelope::new(Event::ApprovalExpired).request(shown.as_str()));
        }
    }

    /// Shows an envelope, or answers its request when the app's own gate allows it.
    fn pass_on(self: &Rc<Self>, env: Envelope, checked: Option<&crate::always_allow::Checked>) {
        let (env, auto) = self.gate_approval(env, checked);
        if auto {
            let answered = self.answer_before_shown(env.clone(), |inner, request| {
                inner.respond_approval(request, Decision::Allow);
            });
            if !answered {
                self.arm_approval_deadline(&env);
            }
        } else {
            let lost_resume = self.is_lost_codex_resume(&env);
            self.emit(env.clone());
            if lost_resume {
                self.hand_off_to_fresh_codex_thread();
            }
            self.arm_approval_deadline(&env);
        }
    }

    /// Returns the check an approval request needs before the gate can judge it.
    fn check_needed(&self, env: &Envelope) -> Option<crate::always_allow::HiddenCheck> {
        if self.remote.is_some() || self.adapter.borrow().driver() == Driver::Agy {
            return None;
        }
        let Event::ApprovalRequested { tool, input, .. } = &env.event else {
            return None;
        };
        let action = crate::always_allow::Action::of(tool, input)?;
        let (workspace, cwd, said) = self.rule_dirs(env.request.as_deref(), input, Some(&action));
        let check =
            crate::always_allow::HiddenCheck::needed(&action, &workspace, cwd.as_deref(), || {
                let proc = self.proc.borrow();
                proc.as_ref().map(|p| p.environs()).unwrap_or_default()
            })?;
        Some(check.said(said))
    }

    /// Holds a git or ripgrep request, unanswered, while a worker thread checks it.
    fn hold_for_check(self: &Rc<Self>, generation: u64, env: Envelope) -> Option<Envelope> {
        let (Some(request), Some(check)) = (env.request.clone(), self.check_needed(&env)) else {
            return Some(env);
        };
        let ticket = self.next_ticket();
        self.held_checks
            .borrow_mut()
            .insert(request.clone(), ticket);
        let weak = Rc::downgrade(self);
        let check = self.surroundings.checker.check(check);
        glib::spawn_future_local(async move {
            let checked = check.await;
            if let Some(inner) = weak.upgrade() {
                inner.finish_check(generation, (&request, ticket), env, &checked);
            }
        });
        None
    }

    /// Returns a number no other check or card of this session has.
    fn next_ticket(&self) -> u64 {
        let ticket = self.last_check.get() + 1;
        self.last_check.set(ticket);
        ticket
    }

    /// Denies every request still held for a check, and every one whose answer is being checked.
    fn deny_held(self: &Rc<Self>, message: &str) {
        let permissions = std::mem::take(&mut *self.held_permissions.borrow_mut());
        let checks = std::mem::take(&mut *self.held_checks.borrow_mut());
        let held = permissions.into_keys().chain(checks.into_keys());
        for request in held {
            self.deny_request(request, message);
        }
        let mut answered = Vec::new();
        self.codex_permissions.borrow_mut().retain(|shown, card| {
            if card.checking {
                answered.push((shown.clone(), card.wire.clone()));
            }
            !card.checking
        });
        for (shown, wire) in answered {
            self.codex_shown.borrow_mut().remove(&wire);
            let ended = if self.deny_request(wire, message) {
                Event::ApprovalResolved {
                    decision: Decision::Deny,
                }
            } else {
                Event::ApprovalExpired
            };
            self.emit(Envelope::new(ended).request(shown.as_str()));
        }
    }

    /// Returns the folder the agent itself says a request is for, never one its model wrote.
    fn request_folder(
        &self,
        request: &str,
        tool: &str,
        input: &serde_json::Value,
    ) -> Option<String> {
        let adapter = self.adapter.borrow();
        match adapter.driver() {
            Driver::Claude => adapter.approval_folder(request),
            Driver::Codex => ["command_execution", agent_core::codex::PERMISSIONS_TOOL]
                .contains(&tool)
                .then(|| input.get("cwd")?.as_str().map(str::to_owned))
                .flatten(),
            Driver::Local => Some(self.open.borrow().cwd.clone()),
            Driver::Agy => None,
        }
    }

    /// Judges a held request with its check, unless the request ended or was replaced.
    fn finish_check(
        self: &Rc<Self>,
        generation: u64,
        (request, ticket): (&str, u64),
        env: Envelope,
        checked: &crate::always_allow::Checked,
    ) {
        if self.generation.get() != generation
            || self.held_checks.borrow().get(request) != Some(&ticket)
        {
            return;
        }
        self.held_checks.borrow_mut().remove(request);
        let gone = {
            let adapter = self.adapter.borrow();
            adapter.driver() != Driver::Codex
                && !adapter.pending_request_ids().iter().any(|r| r == request)
        };
        if gone {
            return;
        }
        if let Some(env) = self.gate_child_approval(env) {
            self.pass_on(env, Some(checked));
        }
        if self.generation.get() == generation {
            self.drain_outbox();
        }
    }

    /// Returns the user's home directory.
    fn home() -> Option<PathBuf> {
        if cfg!(test) {
            return None;
        }
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|h| h.is_absolute())
    }

    /// Returns the thread's directory, the one a call's rule is judged in, and how that is known.
    fn rule_dirs(
        &self,
        request: Option<&str>,
        input: &serde_json::Value,
        action: Option<&crate::always_allow::Action>,
    ) -> (PathBuf, Option<String>, crate::always_allow::Said) {
        use crate::always_allow::{ActionKind, Said};
        let open_cwd = self.open.borrow().cwd.clone();
        let workspace = PathBuf::from(&open_cwd);
        let kind = action.map(crate::always_allow::Action::kind);
        let whole = |folder: &str| {
            Path::new(folder).is_absolute() && !folder.contains(char::REPLACEMENT_CHARACTER)
        };
        let asked = input
            .get("cwd")
            .and_then(serde_json::Value::as_str)
            .filter(|c| !c.is_empty());
        let adapter = self.adapter.borrow();
        match adapter.driver() {
            Driver::Claude => match kind {
                Some(ActionKind::Edit | ActionKind::Read) => (workspace, None, Said::Nowhere),
                Some(ActionKind::Shell) => {
                    let reported = request.and_then(|id| adapter.approval_folder(id));
                    let Some(folder) = reported.filter(|folder| whole(folder)) else {
                        return (workspace, None, Said::Nowhere);
                    };
                    let settings = self.claude_settings.borrow().clone();
                    (workspace, Some(folder), Said::ByClaude(settings))
                }
                Some(ActionKind::Mcp) | None => (workspace, Some(open_cwd), Said::InRequest),
            },
            Driver::Codex => match (kind, asked) {
                (Some(ActionKind::Shell), Some(folder)) if whole(folder) => {
                    (workspace, Some(folder.to_owned()), Said::InRequest)
                }
                (Some(ActionKind::Shell), _) => (workspace, None, Said::Nowhere),
                _ => (workspace, Some(open_cwd), Said::InRequest),
            },
            Driver::Local => (workspace, Some(open_cwd), Said::InRequest),
            Driver::Agy => (workspace, None, Said::Nowhere),
        }
    }

    /// Returns whether an Always rule allows an action.
    fn saved_allow(
        &self,
        action: &crate::always_allow::Action,
        ctx: &crate::always_allow::Context,
    ) -> bool {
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

    /// Returns whether a Codex approval request is a plain call a rule may answer.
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

    /// Applies the app's approval gate to an approval envelope.
    fn gate_approval(
        &self,
        mut env: Envelope,
        checked: Option<&crate::always_allow::Checked>,
    ) -> (Envelope, bool) {
        let driver = self.adapter.borrow().driver();
        if driver == Driver::Agy {
            return (env, false);
        }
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
        if matches!(&env.event, Event::ApprovalRequested { tool, .. }
            if tool == agent_core::codex::PERMISSIONS_TOOL)
        {
            return (env, false);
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
        let (workspace, cwd, said) = self.rule_dirs(Some(&request), input, action.as_ref());
        let placeless = matches!(said, crate::always_allow::Said::Nowhere)
            && matches!(action, Some(crate::always_allow::Action::Shell { .. }));
        let home = Self::home();
        let ctx = crate::always_allow::Context {
            driver: driver.info().key,
            workspace: &workspace,
            cwd: cwd.as_deref(),
            home: home.as_deref(),
            hidden: checked.map_or(
                crate::always_allow::Hidden::Unchecked,
                crate::always_allow::Hidden::Checked,
            ),
        };
        let asks_all = self.lock.asks();
        if asks_all {
            self.ask_only.borrow_mut().insert(request.clone());
        }
        let forced = self.ask_only.borrow().contains(&request);
        let rule_ok = !forced
            && !placeless
            && action
                .as_ref()
                .is_some_and(|a| self.rule_may_apply(a, cwd.as_deref()));
        let offer = rule_ok
            && action
                .as_ref()
                .is_some_and(|a| crate::always_allow::offerable(a, &ctx));
        let asks = match action.as_ref() {
            Some(_) if placeless => Some(NO_FOLDER),
            action => action
                .filter(|_| offer)
                .and_then(|a| crate::always_allow::asks_each_time(a, &ctx)),
        };
        let offer = offer && asks.is_none();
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
        *remembers = asks.map(str::to_owned).or_else(|| {
            crate::tool_policy::card_note(
                action.as_ref()?,
                &ctx,
                options.contains(&Decision::AllowForSession),
                options.contains(&Decision::AllowAlways),
            )
        });
        let plain = driver != Driver::Codex || Self::codex_plain_request(tool, input);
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
        let claude_child_accept_edit = driver == Driver::Claude
            && self.child.is_some()
            && self.state.borrow().mode == Mode::AcceptEdits
            && !forced
            && matches!(action, Some(crate::always_allow::Action::Edit { .. }))
            && action
                .as_ref()
                .is_some_and(|a| self.rule_may_apply(a, cwd.as_deref()));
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
        let bypass = match &self.child {
            None => self.state.borrow().mode == Mode::Bypass && !asks_all,
            Some(child) => child.gate.root_bypass(),
        };
        let bridge = self.bound_generation.get()
            && !forced
            && self.adapter.borrow().is_own_bridge_approval(&request);
        let rule = || {
            action.as_ref().and_then(|a| {
                if self.session_rules.borrow().matches_session(a, &ctx) {
                    Some("a session rule")
                } else if saved_on && self.saved_allow(a, &ctx) {
                    Some("a saved rule")
                } else {
                    None
                }
            })
        };
        let why = if !options.contains(&Decision::Allow) {
            None
        } else if bridge {
            Some("the delegation bridge")
        } else if bypass {
            Some("dangerous permissive mode")
        } else if !plain {
            None
        } else if accept_edit {
            Some("Accept edits")
        } else if rule_ok {
            rule()
        } else {
            None
        };
        if let Some(why) = why {
            info!(tool = %tool, why, "the app answers this approval itself, unseen");
        }
        let auto = why.is_some();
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

    /// Arms the deadline after which an unanswered Claude request is denied.
    fn arm_approval_deadline(self: &Rc<Self>, env: &Envelope) {
        if self.adapter.borrow().driver() != Driver::Claude
            || !matches!(env.event, Event::ApprovalRequested { .. })
        {
            return;
        }
        let Some(request) = env.request.clone() else {
            return;
        };
        let weak = Rc::downgrade(self);
        let deadline = self.surroundings.clock.wait(self.approval_deadline.get());
        glib::spawn_future_local(async move {
            deadline.await;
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

    /// Runs the app's own answer to a card's request before the card is emitted.
    fn answer_before_shown(
        self: &Rc<Self>,
        card: Envelope,
        answer: impl FnOnce(&Rc<Self>, &str),
    ) -> bool {
        let Some(request) = card.request.clone() else {
            self.emit(card);
            return false;
        };
        self.unseen.borrow_mut().insert(request.clone(), Vec::new());
        self.apply(&card);
        let generation = self.generation.get();
        answer(self, &request);
        let held = self
            .unseen
            .borrow_mut()
            .remove(&request)
            .unwrap_or_default();
        if generation != self.generation.get() {
            return false;
        }
        if answered_allow(&held) {
            #[cfg(test)]
            self.answered_unseen.borrow_mut().push(card);
            return true;
        }
        self.emit(card);
        for env in held {
            self.emit(env);
        }
        false
    }

    /// Plans the rule an approval answer would keep.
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
            hidden: crate::always_allow::Hidden::Unchecked,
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

    /// Keeps a rule for the session and, for Always, in the rules file.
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

    /// Ends this thread's session approvals and returns how many.
    fn end_session_rules(&self) -> usize {
        self.local_mcp_proposals.borrow_mut().clear();
        self.pending_rules.borrow_mut().clear();
        let mut rules = self.session_rules.borrow_mut();
        let n = rules.rules.len();
        rules.rules.clear();
        n
    }

    fn on_exit(self: &Rc<Self>, generation: u64, code: Option<i32>) {
        if generation != self.generation.get() {
            return;
        }
        if self.agy_reading.get() == Some(generation) {
            self.agy_deferred_exit.set(Some((generation, code)));
            return;
        }
        info!(code = ?code, "agent exited");
        if self.retry_without_thinking(code) {
            return;
        }
        self.finish_process(code, false, None);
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

    /// Handles a failed write to a start.
    fn on_write_failed(self: &Rc<Self>, generation: u64, why: &str) {
        self.give_up_on(generation, &format!("Could not send to the agent: {why}."));
    }

    /// Handles a frame that was too long to read.
    fn on_frame_lost(self: &Rc<Self>, generation: u64) {
        if generation != self.generation.get() {
            return;
        }
        let why = format!(
            "The agent sent a line over {} MiB, which was skipped.",
            MAX_AGENT_LINE_BYTES >> 20
        );
        let starting = !self.reported.get()
            || (self.adapter.borrow().driver() == Driver::Codex
                && self.provider_session_up.get() != Some(generation));
        if starting || self.prompt_in_flight.get() || self.state.borrow().running_turn {
            self.give_up_on(generation, &why);
        } else {
            self.notice(why);
        }
    }

    /// Gives up on a start and fails its open turn.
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
            self.finish_process(None, false, Some((TurnState::Failed, &message)));
        }
        if !self.roll_back_unstarted(&message) {
            self.error(message);
        }
    }

    /// Restarts an agent that exited with a failure nobody asked for.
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
        let generation = self.generation.get();
        self.notice(match unreachable {
            Some(why) => format!("{why} Trying again in {delay} s."),
            None => format!(
                "The agent exited unexpectedly (code {}); starting it again in {delay} s.",
                code.unwrap_or_default()
            ),
        });
        let weak = Rc::downgrade(self);
        let pause = self.surroundings.clock.wait(Duration::from_secs(delay));
        glib::spawn_future_local(async move {
            pause.await;
            let Some(inner) = weak.upgrade() else { return };
            if inner.generation.get() == generation
                && inner.startable_now()
                && !inner.stopped_by_user.get()
                && !inner.limit_waiting.get()
            {
                if inner.start_unasked() {
                    inner.dispatch_queue_after_restart();
                } else {
                    inner.notice(
                        "The agent could not be started again yet; send a message to start it.",
                    );
                }
            }
        });
    }

    /// Restarts Claude once without `--thinking-display` when it refuses the flag.
    fn retry_without_thinking(self: &Rc<Self>, code: Option<i32>) -> bool {
        let flag = &self.thinking;
        let failed_at_start = code.is_some_and(|c| c != 0) && !flag.init_seen.get();
        if !(flag.passed.get() && flag.refused.get() && failed_at_start) || flag.retried.get() {
            return false;
        }
        flag.retried.set(true);
        let prompts = self.pre_init_prompts.take();
        let _stopping = ScopedFlag::set(&self.stopping);
        let program = self.open.borrow().program.clone();
        crate::claude_probe::note_thinking_refused(&program);
        let waiting = self.starting.borrow_mut().take().map(|held| held.prompts);
        let shell = self.shell.in_flight.take();
        self.finish_process(code, true, None);
        *self.shell.in_flight.borrow_mut() = shell;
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
        let mut all_sent = true;
        for sent in prompts {
            if !self.dispatch_in_flight(&sent.text, sent.handoff.clone(), &sent.images) {
                all_sent = false;
                self.held_retries.borrow_mut().push_back(sent);
                let shell = self.shell.in_flight.take();
                self.mark_shell_sent(shell);
            }
        }
        for queued in waiting.into_iter().flatten() {
            if all_sent {
                self.note_unspawned_prompt(queued);
            } else {
                self.mark_shell_sent(queued.shell);
            }
        }
        true
    }

    /// Closes out the current process, its open turn ending as `turn` says when it is given.
    fn finish_process(&self, code: Option<i32>, deliberate: bool, turn: Option<(TurnState, &str)>) {
        self.provider_session_up.set(None);
        let mut unsent = self.take_unwritten();
        let held = self.starting.borrow_mut().take();
        unsent.extend(held.into_iter().flat_map(|p| p.prompts));
        if self.carrying_task.get() {
            let (carried, rest): (Vec<_>, Vec<_>) = unsent.into_iter().partition(|q| q.stored);
            self.carried_unsent.borrow_mut().extend(carried);
            unsent = rest;
        }
        self.abandon_unspawned_binding();
        let proc = self.proc.borrow_mut().take();
        drop(proc);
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
        if let Some((state, why)) = turn {
            end_open_turn(&mut envelopes, self.state.borrow().running_turn, state, why);
        }
        *self.stop_asked.borrow_mut() = None;
        {
            let mut state = self.state.borrow_mut();
            state.alive = false;
            state.running_turn = false;
        }
        for reply in self.control_replies.take().into_values().flatten() {
            reply(Err("the agent stopped".to_owned()));
        }
        self.prompt_in_flight.set(false);
        *self.active_schedule.borrow_mut() = None;
        self.pre_init_prompts.borrow_mut().clear();
        self.handoff_in_flight.set(false);
        self.reject_model_change();
        self.pending_rules.borrow_mut().clear();
        self.local_mcp_proposals.borrow_mut().clear();
        self.codex_permissions.borrow_mut().clear();
        self.held_permissions.borrow_mut().clear();
        self.held_checks.borrow_mut().clear();
        self.codex_grants.borrow_mut().clear();
        self.codex_grant_paths.borrow_mut().clear();
        self.codex_turn_grant_paths.borrow_mut().clear();
        for env in envelopes {
            self.emit(env);
        }
        self.shell_process_ended();
        self.codex_shown.borrow_mut().clear();
        self.open_approvals.borrow_mut().clear();
        self.cards_shown.borrow_mut().clear();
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
        self.keep_unsent_prompts(unsent);
    }

    /// Forgets an in-flight agy transcript read.
    fn clear_agy_read(&self) {
        self.agy_reading.set(None);
        self.agy_job.borrow_mut().take();
        self.agy_hold.borrow_mut().clear();
        self.agy_hold_bytes.set(0);
        self.agy_deferred_exit.set(None);
    }

    /// Notes that the user asked the running turn to stop.
    fn note_stop(&self) {
        if self.child.is_some() || !self.state.borrow().running_turn {
            return;
        }
        let request = self.adapter.borrow().interrupt_request();
        {
            let mut asked = self.stop_asked.borrow_mut();
            let stop = asked.get_or_insert_with(|| StopAsked {
                since: std::time::Instant::now(),
                requests: Vec::new(),
            });
            stop.requests.extend(request);
        }
        self.notify_lifecycle();
    }

    /// Forgets the Stop once the agent answers it or its turn ends.
    fn note_stop_answer(&self, env: &Envelope) {
        let answered = match &env.event {
            Event::TurnCompleted { .. } => true,
            Event::ControlResult { .. } => {
                let asked = self.stop_asked.borrow();
                asked
                    .as_ref()
                    .zip(env.request.as_ref())
                    .is_some_and(|(stop, id)| stop.requests.contains(id))
            }
            _ => false,
        };
        if answered {
            *self.stop_asked.borrow_mut() = None;
        }
    }

    /// Ends the agent that did not answer a Stop, and its turn as stopped.
    fn end_unanswered(&self) {
        if self.stop_asked.borrow().is_none() {
            return;
        }
        let agent = self.adapter.borrow().driver().info().label;
        let why = format!("You ended {agent} because it had not answered Stop.");
        info!(agent, "the user ended an agent that had not answered Stop");
        self.stop_with(Some((TurnState::Interrupted, &why)));
    }

    /// Stops the process on purpose.
    fn stop_current(&self) {
        self.stop_with(None);
    }

    /// Stops the process on purpose, its open turn ending as `turn` says when it is given.
    fn stop_with(&self, turn: Option<(TurnState, &str)>) {
        self.end_pending_switch();
        let _stopping = ScopedFlag::set(&self.stopping);
        self.queued_dispatch_pending.set(false);
        self.generation.set(self.generation.get() + 1);
        self.clear_agy_read();
        self.adapter.borrow_mut().discard_queued_prompts();
        self.finish_process(None, true, turn);
    }

    /// Returns the session machinery at work, if any.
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

    /// Where the agent process is in its life.
    fn lifecycle(&self) -> crate::chat::Lifecycle {
        let alive = self.state.borrow().alive;
        let starting = alive && !self.reported.get();
        crate::chat::Lifecycle {
            alive,
            starting,
            stop_asked: self.stop_asked.borrow().as_ref().map(|stop| stop.since),
        }
    }

    /// The current process is up (see `reported`).
    fn mark_up(&self) {
        self.reported.set(true);
        self.notify_lifecycle();
    }

    /// Tells the lifecycle listener of a change.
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

    /// Returns whether the app may start the agent itself now.
    fn startable_now(&self) -> bool {
        !self.state.borrow().alive
            && self.proc.borrow().is_none()
            && self.starting.borrow().is_none()
            && !self.rebinding.get()
            && !self.switch_reading.get()
            && !self.closing.get()
            && !self.stopping.get()
            && self.child.is_none()
    }

    /// Starts the stopped agent for something nobody typed a message for.
    fn start_unasked(self: &Rc<Self>) -> bool {
        if self.root_prompt_allowed() {
            self.ensure_alive();
        }
        self.state.borrow().alive || self.starting.borrow().is_some()
    }

    /// Restarts a dead process, resuming its native session.
    fn ensure_alive(self: &Rc<Self>) {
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

    /// Starts a fresh agent process without creating a new provider conversation.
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

    /// Withdraws a child's sandboxed commands from its adapter when they no longer hold.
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

    /// Encodes and carries out one command.
    fn command(self: &Rc<Self>, command: Command) -> bool {
        if self.answer_adopting.get() {
            self.error("Wait for the chosen answer to be saved before changing this session");
            return false;
        }
        let model_change = matches!(command, Command::SetModel { .. });
        if matches!(command, Command::SetModel { .. } | Command::SetMode { .. })
            && self.startable_now()
            && !self.start_unasked()
        {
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
        if matches!(command, Command::Interrupt) {
            self.deny_held("The turn was stopped.");
        }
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

    /// Carries out what the adapter produced on its own initiative.
    fn drain_outbox(self: &Rc<Self>) {
        for _ in 0..8 {
            let outbox = self.adapter.borrow_mut().drain_outbox();
            if outbox.is_empty() {
                return;
            }
            for env in outbox.events {
                self.observe(&env);
                self.emit(env.clone());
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
                            (_, Some(pending)) => {
                                pending.writes.extend(lines);
                                true
                            }
                            (Some(p), None) => {
                                for line in &lines {
                                    p.write_line(line);
                                }
                                true
                            }
                            (None, None) => false,
                        }
                    };
                    if !written {
                        if let Some(id) = control {
                            self.emit(
                                Envelope::new(Event::ControlResult {
                                    ok: None,
                                    error: Some(
                                        "The agent is not running; send a message to start it \
                                         again."
                                            .to_owned(),
                                    ),
                                })
                                .request(id),
                            );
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
                    if !interrupted && self.starting.borrow().is_some() {
                        let dropped = self
                            .starting
                            .borrow_mut()
                            .as_mut()
                            .map(|pending| std::mem::take(&mut pending.prompts));
                        self.give_back_prompts_shell(dropped.unwrap_or_default());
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
                    let wake = self.surroundings.clock.wait(after);
                    glib::spawn_future_local(async move {
                        wake.await;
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

    /// Finishes a side process's result for the adapter that started it.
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

    /// Stops the process and starts a new one with `delta` applied.
    fn respawn(self: &Rc<Self>, delta: &OpenSessionDelta) {
        self.stop_current();
        if let Some(model) = &delta.model {
            let effort = delta
                .effort
                .clone()
                .or_else(|| self.state.borrow().effort.clone());
            self.prepare_model_change(model.clone(), effort, true);
        }
        let mode = delta.mode;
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

    /// Returns whether the launch binds the thread's model into its environment.
    fn binds_thread_model(&self) -> bool {
        self.launch_env
            .borrow()
            .env
            .iter()
            .any(|(_, v)| v == agent_core::provider::THREAD_MODEL)
    }

    /// Returns whether agy has no approval handle to ask with.
    fn ask_unavailable(&self) -> bool {
        self.adapter.borrow().driver() == Driver::Agy
    }

    /// Returns whether a message starts with a slash command.
    fn is_slash_command(text: &str) -> bool {
        agent_core::commands::slash_name(text).is_some()
    }

    /// Moves a thread off a retired model before a prompt starts a turn.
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
            typed: input.typed,
            may_run: input.may_run,
            shell: Vec::new(),
            steer: None,
        });
    }

    /// Sends a message written during a turn to the running turn, or queues it.
    fn steer_prompt(self: &Rc<Self>, text: &str) {
        self.steer_input(&PromptInput::text(text));
    }

    fn steer_input(self: &Rc<Self>, input: &PromptInput) {
        if self.answer_adopting.get() {
            return self.queue_input(input);
        }
        let text = input.text.as_str();
        if !input.images.is_empty() {
            let driver = self.adapter.borrow().driver();
            if let Some(why) = self.remote_images_refused(driver) {
                self.error(why);
                return;
            }
        }
        self.continue_on_switch_to.set(None);
        if self.switch_reading.get() {
            return self.queue_input(input);
        }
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
        let mut queued = QueuedPrompt {
            item_id: item,
            text: text.to_owned(),
            images: input.images.clone(),
            stored,
            for_switch: false,
            typed: input.typed,
            may_run: input.may_run,
            shell: Vec::new(),
            steer: None,
        };
        if self.root_prompt_allowed() {
            queued.shell = self.take_shell(input.typed, text);
            let sent = message_with_results(&queued.shell, text);
            queued.steer = (!queued.shell.is_empty() && self.adapter.borrow().confirms_steer())
                .then(|| format!("{}{}", shell_line::STEER_TAG, queued.item_id));
            let accepted = self.command(Command::Steer {
                attachments: input.wire(),
                text: sent.clone(),
                tag: queued.steer.clone(),
            });
            if accepted {
                self.remember_pre_init_prompt(&sent, None, &input.images);
                self.note_unspawned_prompt(queued);
                return;
            }
        }
        queued.steer = None;
        queued.for_switch = self.switch_reading.get();
        self.deliver(&user_message_started(&queued.item_id, true, &input.images));
        self.queued_prompts.borrow_mut().push_back(queued);
    }

    fn send_prompt(self: &Rc<Self>, text: &str) {
        self.send_input(&PromptInput::text(text));
    }

    fn send_input(self: &Rc<Self>, input: &PromptInput) {
        if self.answer_adopting.get() {
            return self.queue_input(input);
        }
        self.continue_on_switch_to.set(None);
        if self.rebinding.get() || self.switch_reading.get() {
            self.queue_input(input);
            return;
        }
        self.release_switch_hold();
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

        let shell = self.take_shell(input.typed, text);
        let sent = message_with_results(&shell, text);
        let sent = match &handoff {
            Some(h) => provider_message_with_handoff(&h.summary, &h.fence, &sent),
            None => sent,
        };
        let queued = QueuedPrompt {
            item_id: item,
            text: text.to_owned(),
            images: input.images.clone(),
            stored,
            for_switch: false,
            typed: input.typed,
            may_run: input.may_run,
            shell,
            steer: None,
        };
        let accepted = self.dispatch_in_flight(&sent, handoff, &input.images);
        if accepted {
            self.note_unspawned_prompt(queued);
        } else {
            self.hold_queued_prompt(queued);
        }
    }

    /// Keeps an accepted message that no process was sent yet, and notes the results of a sent one.
    fn note_unspawned_prompt(&self, queued: QueuedPrompt) {
        if let Some(pending) = self.starting.borrow_mut().as_mut() {
            pending.prompts.push(queued);
            return;
        }
        if self.adapter.borrow().queued_prompts() > 0 {
            self.unwritten.borrow_mut().push(queued);
            return;
        }
        if self.proc.borrow().as_ref().is_some_and(|p| p.is_alive()) {
            self.prompts_delivered(vec![queued]);
        } else {
            self.give_back_shell(queued.shell);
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
        let started = user_message_waits(&queued);
        self.queued_prompts.borrow_mut().push_front(queued);
        self.prompt_in_flight.set(false);
        self.deliver(&started);
    }

    /// Dispatches a prompt and counts it in flight until the adapter refuses it.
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
                let alive = self.state.borrow().alive || self.proc.borrow().is_some();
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

    /// Sends `sent` as a prompt.
    fn dispatch_sent_prompt(
        self: &Rc<Self>,
        sent: &str,
        handoff: Option<Handoff>,
        images: &[PromptImage],
    ) -> bool {
        if !images.is_empty() {
            let driver = self.adapter.borrow().driver();
            if let Some(why) = self.remote_images_refused(driver) {
                self.error(why);
                return false;
            }
        }
        self.interrupted.set(false);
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
        let starts_turn =
            self.state.borrow().alive && self.adapter.borrow().prompt_starts_turn(sent);
        let was_running = self.state.borrow().running_turn;
        if starts_turn {
            self.state.borrow_mut().running_turn = true;
        }
        let accepted = self.command(Command::Prompt {
            attachments: PromptInput {
                images: images.to_vec(),
                ..PromptInput::default()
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
            if generation != self.generation.get() || self.state.borrow().running_turn {
                let started = user_message_waits(&queued);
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
            let mut queued = QueuedPrompt {
                stored: true,
                steer: None,
                ..queued
            };
            queued
                .shell
                .extend(self.take_shell(queued.typed, &queued.text));
            let sent = message_with_results(&queued.shell, &queued.text);
            let sent = match &handoff {
                Some(h) => provider_message_with_handoff(&h.summary, &h.fence, &sent),
                None => sent,
            };
            let accepted = self.dispatch_in_flight(&sent, handoff, &queued.images);
            if !accepted {
                self.hold_queued_prompt(queued);
                return;
            }
            self.note_unspawned_prompt(queued);
            if self.state.borrow().running_turn || !self.queued_dispatch_pending.replace(false) {
                return;
            }
        }
    }

    /// Returns whether a message is a command the thread's agent does not have.
    fn lacks_command(&self, text: &str) -> bool {
        let adapter = self.adapter.borrow();
        let commands = self.state.borrow().commands.clone();
        self.child.is_none()
            && agent_core::commands::missing_command(
                text,
                adapter.driver(),
                adapter.capabilities(),
                &commands,
            )
            .is_some()
    }

    /// Says once for each agent that a queued command it does not have waits.
    fn tell_waiting_commands(&self) {
        let driver = self.adapter.borrow().driver();
        let waiting: Vec<(String, String)> = self
            .queued_prompts
            .borrow()
            .iter()
            .filter(|q| self.lacks_command(&q.text))
            .filter_map(|q| {
                let name = agent_core::commands::slash_name(&q.text)?;
                Some((q.item_id.clone(), name.to_owned()))
            })
            .collect();
        for (id, name) in waiting {
            if self.command_waits_told.borrow_mut().insert((driver, id)) {
                self.emit(Envelope::new(Event::Notice {
                    text: format!(
                        "{} has no command /{name}, so it was not sent and waits in the queue. \
                         Press Up in the composer to edit it, or switch to an agent that has it.",
                        driver.info().label
                    ),
                }));
            }
        }
    }

    /// Takes the first queued message the agent can take out of the queue.
    fn next_sendable_queued(&self) -> Option<QueuedPrompt> {
        self.tell_waiting_commands();
        let takes_images = self.takes_images();
        let at = {
            let queue = self.queued_prompts.borrow();
            let at = queue.iter().position(|q| {
                (takes_images || q.images.is_empty()) && !self.lacks_command(&q.text)
            });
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
        self.queued_prompts.borrow_mut().remove(at)
    }

    fn pop_queued_prompt(&self) -> Option<(String, String)> {
        self.pop_queued_input()
            .map(|(item, input)| (item, input.text))
    }

    fn pop_queued_input(&self) -> Option<(String, PromptInput)> {
        let queued = self.queued_prompts.borrow_mut().pop_back()?;
        if self.switch_marked() == 0 {
            self.switch_held.set(false);
        }
        self.give_back_shell(queued.shell);
        Some((
            queued.item_id,
            PromptInput {
                text: queued.text,
                images: queued.images,
                typed: false,
                may_run: queued.may_run,
            },
        ))
    }

    /// Stores the mode the user chose.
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

    /// Arms a handoff for the next prompt and stores it.
    fn arm_handoff(&self, handoff: Handoff) {
        self.emit(handoff_seeded(&handoff));
        self.handoff_in_flight.set(false);
        *self.pending_handoff.borrow_mut() = Some(handoff);
    }

    fn respond_approval(self: &Rc<Self>, request: &str, decision: Decision) {
        self.respond_approval_with_rule(request, decision, None);
    }

    /// Returns the answer and custom rule to act on under the saved-rules setting.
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
        if self.held_checks.borrow().contains_key(request)
            || self.held_permissions.borrow().contains_key(request)
        {
            return;
        }
        let decision = self.child_answer(request, decision);
        let decision =
            if self.remote_deny_only.borrow_mut().remove(request) && decision != Decision::Cancel {
                Decision::Deny
            } else {
                decision
            };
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
        let permission = self.codex_permissions.borrow().get(request).cloned();
        if let Some(card) = permission {
            self.respond_codex_permissions(request, decision, &card);
            return;
        }
        let (decision, custom_rule, saved_rules_off) = Self::answer_under_policy(
            decision,
            custom_rule,
            crate::always_allow::saved_rules_enabled(),
        );
        let pending = self.pending_rules.borrow_mut().remove(request);
        let plan =
            matches!(decision, Decision::AllowAlways | Decision::AllowForSession).then(|| {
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
    }

    /// Handles the user choosing "Stop turn" on a card.
    fn stopped_from_card(self: &Rc<Self>) {
        self.end_pending_switch();
        self.deny_held("The turn was stopped.");
        if let Some(hooks) = &self.hooks {
            hooks.root_stopped();
        }
        self.note_stop();
    }

    fn set_mode(self: &Rc<Self>, mode: Mode) {
        if self.remote.is_some() && mode == Mode::Bypass {
            self.refuse_mode(REMOTE_NO_BYPASS, true);
            return;
        }
        let asks_all = self.lock.asks() && self.state.borrow().alive;
        if asks_all && !matches!(mode, Mode::Ask | Mode::Plan) {
            self.refuse_mode(lock::ASKS_REFUSES_MODE, true);
            return;
        }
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
        if self.ask_unavailable() {
            if mode == Mode::Bypass {
                self.refuse_mode(
                    "Antigravity already runs in dangerous permissive mode here, because its \
                     process cannot ask before acting; your own mode is kept for this thread.",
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
                 because it runs only in dangerous permissive mode.",
                mode.label()
            ));
            return;
        }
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
        let handoff = if restarts && running && mode != self.state.borrow().mode {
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
        self.choose_mode(mode);
        if restarts && mode == self.state.borrow().mode {
            return;
        }
        let accepted = {
            let _carrying = handoff
                .is_some()
                .then(|| ScopedFlag::set(&self.carrying_task));
            self.command(Command::SetMode { mode })
        };
        if accepted {
            if let Some(handoff) = handoff {
                if handoff.carried > 0 {
                    self.arm_handoff(handoff);
                }
                self.continue_after_switch(Driver::Agy);
            }
        } else {
            self.settle_carried(false);
        }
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

    /// Sends the agent a control request and passes the reply to a callback.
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
            let give_up = move || {
                if let Some(inner) = weak.upgrade() {
                    inner.give_up_control(&id);
                }
            };
            self.surroundings
                .clock
                .call_after(REPLY_WAITS, Box::new(give_up));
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
        if to == Driver::Agy {
            out.push(format!(
                "Antigravity cannot ask you before acting here: it runs only in dangerous permissive mode. \
                 {AGY_PERMISSIVE_NOTICE}"
            ));
        }
        out
    }

    fn switch(self: &Rc<Self>, driver: Driver, model: Option<String>, effort: Option<String>) {
        if self.answer_adopting.get() {
            self.error("Wait for the chosen answer to be saved before switching agents");
            return;
        }
        let target = self.switch_target.borrow_mut().take();
        if self.remote.is_some() && (target.is_some() || driver != self.adapter.borrow().driver()) {
            self.continue_on_switch_to.set(None);
            self.notice(REMOTE_SWITCH_REFUSED);
            return;
        }
        self.end_pending_switch();
        self.switch_confirming.set(None);
        let revision = self.switch_revision.get().wrapping_add(1);
        self.switch_revision.set(revision);
        let owed = self.switch_continuation.borrow_mut().take().is_some();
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
        let same_driver = driver == current_driver && target.is_none();
        let target_model = match (&model, same_driver) {
            (Some(m), _) => m.clone(),
            (None, true) => status_model.unwrap_or_default(),
            (None, false) => String::new(),
        };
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
        *self.retired.borrow_mut() = None;
        if same_driver
            && busy
            && (matches!(
                transition,
                Transition::SwitchModelInSession | Transition::RestartAndResume
            ) || (interrupted && matches!(transition, Transition::Reuse)))
        {
            self.arm_switch_continuation(revision, driver);
            let asked_model = model;
            self.with_thread_handoff(driver, driver, move |inner, handoff| {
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
        match transition {
            Transition::Reuse => {}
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
                let native = self.state.borrow().native_id.clone();
                match result {
                    Ok(actions) => {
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

    /// Continues the task once on the replacement process of a busy switch.
    fn continue_after_switch(self: &Rc<Self>, driver: Driver) {
        let sent = self.adapter.borrow().driver() == driver && self.state.borrow().alive;
        if sent {
            self.stopped_by_user.set(false);
            self.send_prompt_now(super::SWITCH_CONTINUATION);
        }
        self.settle_carried(sent);
    }

    /// Arms the continuation a busy switch owes its task.
    fn arm_switch_continuation(&self, revision: u64, driver: Driver) {
        *self.switch_continuation.borrow_mut() = Some(SwitchContinuation {
            revision,
            driver,
            prepared: false,
            ready: !self.rebinding.get(),
        });
    }

    /// Returns whether a switch still owes a continuation.
    fn continuation_owed(&self, revision: u64) -> bool {
        self.switch_continuation
            .borrow()
            .as_ref()
            .is_some_and(|c| c.revision == revision)
    }

    /// Sends a prepared switch's continuation once nothing holds the process.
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

    /// Continues a busy switch once a delegation rebind has ended.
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

    /// Handles a turn that ended on its own.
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
            self.crash_restarts.set(0);
        }
        if state == TurnState::Completed && self.prompted.get() {
            self.continue_on_switch_to.set(None);
            self.work_epoch.set(self.work_epoch.get().wrapping_add(1));
        }
    }

    /// Applies a session delta to what the next start launches.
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

    /// Ends the switch's hold on the messages it carried.
    fn settle_carried(&self, continued: bool) {
        if continued && self.rollback.borrow().is_some() {
            return;
        }
        let carried = self.carried_unsent.take();
        if continued {
            self.give_back_prompts_shell(carried);
        } else {
            self.keep_unsent_prompts(carried);
        }
    }

    /// Queues again and holds what a stopped switch's continuation carried.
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
        let carried = self.carried_unsent.take();
        self.give_back_prompts_shell(carried);
    }

    /// Moves the thread to a new agent process carrying its history as a handoff.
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
        let from = self.adapter.borrow().driver();
        self.with_thread_handoff(from, driver, move |inner, handoff| {
            let busy = busy && inner.continuation_owed(revision);
            let switched = {
                let _carrying = busy.then(|| ScopedFlag::set(&inner.carrying_task));
                inner.hand_off_to(driver, model, effort, from, target, &factory, handoff)
            };
            if switched {
                inner.switch_installed(driver);
                inner.end_switch(busy, revision);
                return;
            }
            inner.hold_for_switch(Some(driver), "failed");
            inner.ensure_alive();
            if busy {
                inner.settle_carried(false);
            }
            inner.end_switch(false, revision);
        });
    }

    /// Ends a switch.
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
        let place = target
            .as_ref()
            .map_or(driver.info().long_label, |t| t.label.as_str());
        let mut text = if carried == 0 {
            format!("Switched to {place}")
        } else {
            handoff_notice(&format!("in {place}"), &handoff)
        };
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
            self.agy_permissive_notice();
        }
        let rollbacks = self.rollbacks.get();
        self.start_process();
        self.rollbacks.get() == rollbacks
    }

    /// Installs a driver as the thread's agent on a provider thread.
    fn install_agent(
        self: &Rc<Self>,
        driver: Driver,
        pt: String,
        launch: AgentLaunch,
        installed: Installed,
    ) -> (Mode, bool, bool) {
        *self.provider_thread.borrow_mut() = pt;
        *self.launched_profile.borrow_mut() = launch.profile.clone();
        *self.launched_server.borrow_mut() = launch.server.clone();
        self.launched_free.set(launch.free);
        self.pending_local_context.borrow_mut().take();
        *self.adapter.borrow_mut() = launch.adapter;
        self.adapter_epoch.set(self.adapter_epoch.get() + 1);
        *self.launch_env.borrow_mut() = launch.env;
        if self.wanted_mode.get() == Mode::Bypass {
            self.wanted_mode.set(self.safe_mode.get());
            self.notice(format!(
                "Dangerous permissive mode has ended: it lasts for one agent session, so {} \
                     starts in your previous mode.",
                driver.info().long_label
            ));
        }
        let hookless_agy = driver == Driver::Agy;
        let new_mode = self.wanted_mode.get();
        let mode_changed = self.state.borrow().mode != new_mode;
        {
            let mut open = self.open.borrow_mut();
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
        self.record_chosen_mode();
        (new_mode, mode_changed, hookless_agy)
    }

    /// Takes the thread back to the agent a switch left.
    fn roll_back(self: &Rc<Self>, previous: Previous, reason: &str) {
        self.rollbacks.set(self.rollbacks.get().wrapping_add(1));
        if let Some(to) = self.switch_confirming.take() {
            self.switch_failed.set(Some(to));
        }
        let failed = self.adapter.borrow().driver().info().long_label;
        let back = previous.driver.info().long_label;
        let factory = self.factory.borrow().clone();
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
            self.agy_permissive_notice();
        }
        self.start_process();
        let carried = self.carried_unsent.take();
        self.keep_unsent_prompts(carried);
        self.announce_failed_switch();
    }

    /// Checks whether a process may start now for a remote session.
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

/// What a cross-agent switch replaced, kept until the new agent reports a session.
struct Previous {
    driver: Driver,
    launched: Option<String>,
    provider_thread: String,
    native_id: Option<String>,
    model: Option<String>,
    selected: Option<String>,
    effort: Option<String>,
}

/// The model, effort and native session an agent is installed with.
struct Installed {
    model: Option<String>,
    selected: Option<String>,
    effort: Option<String>,
    native_id: Option<String>,
}

/// A reservation that holds prompt delivery during a group and handoff write.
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
    pub summary: String,
    pub fence: String,
    pub carried: usize,
    pub total: usize,
}

const PERMISSION_CHECK_DEADLINE: Duration = Duration::from_secs(3);
const CHECK_FAILED: &str =
    "Could not check these places on disk in time, so it can only be denied.";
const CHECK_CHANGED: &str = "This request changed while it was waiting; check it again.";

/// Runs a disk check off the main thread with a deadline.
async fn run_permission_check<F>(job: F, deadline: Duration) -> Option<codex_policy::Verdict>
where
    F: FnOnce() -> codex_policy::Verdict + Send + 'static,
{
    match glib::future_with_timeout(deadline, gtk4::gio::spawn_blocking(job)).await {
        Ok(Ok(verdict)) => Some(verdict),
        _ => None,
    }
}

/// Runs the Codex permission check with the standard deadline.
async fn check_permissions(check: codex_policy::Check) -> Option<codex_policy::Verdict> {
    run_permission_check(
        move || codex_policy::judge_check(&check),
        PERMISSION_CHECK_DEADLINE,
    )
    .await
}

impl Inner {
    /// Builds what a permission card is judged against now.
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

    /// Holds a Codex permission card while its targets are checked on disk.
    fn hold_codex_permissions(self: &Rc<Self>, generation: u64, env: Envelope) -> Option<Envelope> {
        let Event::ApprovalRequested { tool, input, .. } = &env.event else {
            return Some(env);
        };
        if tool != agent_core::codex::PERMISSIONS_TOOL {
            return Some(env);
        }
        if self.remote.is_some() {
            if let Some(request) = &env.request {
                self.remote_deny_only.borrow_mut().insert(request.clone());
            }
            return Some(Self::deny_only(env, Some(REMOTE_PERMISSIONS.to_owned())));
        }
        let Some(request) = env.request.clone() else {
            return Some(Self::deny_only(env, None));
        };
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
            Some(GateVerdict::Defer | GateVerdict::Allow { .. }) | None => {}
        }
        let shown = self
            .codex_permissions
            .borrow()
            .values()
            .any(|c| c.wire == request);
        let asked = input.clone();
        let mut held = self.held_permissions.borrow_mut();
        if shown || held.get(&request).is_some_and(|(input, _)| *input == asked) {
            return None;
        }
        let ticket = self.next_ticket();
        held.insert(request.clone(), (asked, ticket));
        drop(held);
        let check = self.permission_check(input);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let verdict = check_permissions(check).await;
            let Some(inner) = weak.upgrade() else { return };
            let mut held = inner.held_permissions.borrow_mut();
            let current = held.get(&request).is_some_and(|(_, t)| *t == ticket);
            if inner.generation.get() != generation || !current {
                return;
            }
            held.remove(&request);
            drop(held);
            let shown = inner.show_codex_permissions(&env, &request, verdict, None);
            inner.show_or_allow_codex_permissions(shown, &request);
        });
        None
    }

    /// Shows a checked Codex permission card, or allows it in dangerous permissive mode.
    fn show_or_allow_codex_permissions(self: &Rc<Self>, env: Envelope, shown: &str) {
        let card = self
            .codex_permissions
            .borrow()
            .get(shown)
            .cloned()
            .filter(|c| c.allow && self.codex_permission_bypass());
        let Some(card) = card else {
            self.emit(env);
            return;
        };
        if card.round >= 3 {
            self.emit(env);
            self.notice(
                "This permission request changed repeatedly; review its latest card and answer \
                 it explicitly.",
            );
            return;
        }
        self.answer_before_shown(env, |inner, shown| {
            info!("dangerous permissive mode: allowing a checked Codex permission request");
            inner.send_codex_permissions(shown, Decision::Allow, &card);
        });
    }

    fn codex_permission_bypass(&self) -> bool {
        self.child.is_none()
            && self.wanted_mode.get() == Mode::Bypass
            && self.state.borrow().mode == Mode::Bypass
    }

    /// Builds an envelope that offers only Deny and Stop turn.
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

    /// Builds the narrowed card to show for a Codex permission request.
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
        let masked = crate::tool_policy::masked_for_view(original.clone());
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
                    ticket: self.next_ticket(),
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
                    ticket: self.next_ticket(),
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

    /// Answers a Codex permission card.
    fn respond_codex_permissions(
        self: &Rc<Self>,
        shown: &str,
        decision: Decision,
        card: &PermissionCard,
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
            return;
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
        let ticket = card.ticket;
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let verdict = check_permissions(check).await;
            let Some(inner) = weak.upgrade() else { return };
            let card = inner.codex_permissions.borrow().get(&shown).cloned();
            let same = |card: &PermissionCard| {
                card.ticket == ticket && inner.generation.get() == generation
            };
            let Some(card) = card.filter(same) else {
                return;
            };
            if verdict.as_ref() == Some(&card.verdict) {
                inner.send_codex_permissions(&shown, decision, &card);
                return;
            }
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
            inner.show_or_allow_codex_permissions(env, &again);
        });
    }

    /// Sends a checked answer to a Codex permission request.
    fn send_codex_permissions(
        self: &Rc<Self>,
        shown: &str,
        decision: Decision,
        card: &PermissionCard,
    ) {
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

    /// Returns the envelope with the id the view knows a Codex permission card by.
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

    /// Says that a mode change leaves Codex's session grants in place.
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

    /// Declines a Codex form whose fields masking would change.
    fn gate_form(self: &Rc<Self>, env: Envelope) -> Option<Envelope> {
        let Event::FormRequested { server, form, .. } = &env.event else {
            return Some(env);
        };
        let Some(request) = env.request.clone() else {
            return Some(env);
        };
        let masked = crate::tool_policy::masked_for_view(env.clone());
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

const CHILD_RULE_REFUSED: &str = "a delegated agent keeps rules only for files in its own worktree";

const NO_FOLDER: &str = "The agent did not say which folder this command runs in, so it asks.";

impl Inner {
    /// Returns the decision a child gives to a request.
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
        let cwd = self.request_folder(request, &tool, &input);
        match self.gate_verdict(&tool, &input, cwd.as_deref()) {
            Some(GateVerdict::Deny { .. }) => Decision::Deny,
            Some(GateVerdict::AskOnly { .. }) => {
                self.ask_only.borrow_mut().insert(request.to_owned());
                Decision::Allow
            }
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

    /// Returns a supervised child's gate verdict on a tool call.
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

    /// Returns whether a session or Always rule may match an action.
    fn rule_may_apply(&self, action: &crate::always_allow::Action, cwd: Option<&str>) -> bool {
        self.child
            .as_ref()
            .is_none_or(|child| child.gate.rule_may_apply(action, cwd))
    }

    /// Returns whether a child may keep a rule for a request.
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

    /// Applies a child's inherited authority to an approval.
    fn gate_child_approval(self: &Rc<Self>, env: Envelope) -> Option<Envelope> {
        if self.child.is_none() || self.adapter.borrow().driver() == Driver::Agy {
            return Some(env);
        }
        let Event::ApprovalRequested { tool, input, .. } = &env.event else {
            return Some(env);
        };
        if tool == agent_core::codex::PERMISSIONS_TOOL {
            return Some(env);
        }
        let Some(request) = env.request.clone() else {
            return Some(env);
        };
        let cwd = self.request_folder(&request, tool, input);
        match self.gate_verdict(tool, input, cwd.as_deref()) {
            Some(GateVerdict::Deny { reason }) => {
                self.deny_by_gate(env, &request, &reason);
                None
            }
            Some(GateVerdict::AskOnly { .. }) => {
                self.ask_only.borrow_mut().insert(request);
                Some(env)
            }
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

    /// Shows a card and answers its request Deny at once.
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

/// Returns the handoff a thread still owes its current agent.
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

/// Where the prompt carrying the handoff is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HandoffTurn {
    Waiting,
    Open { answered: bool },
}

/// What a turn ending means for the handoff a prompt carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HandoffTurnEnd {
    NotCarried,
    StillInFlight,
    Undelivered,
    Delivered,
}

/// Works out how a turn's end affects a handoff in flight.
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

impl Inner {
    /// The item of the `show_image` call `exact` names, else of the newest open one.
    fn show_image_item(&self, exact: Option<String>) -> Option<String> {
        let open: Vec<String> = self.show_image_calls.borrow().iter().cloned().collect();
        agent_core::delegation::correlation::show_image_item(exact, &open)
    }

    /// Tracks the open `show_image` calls' items.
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

    /// Tracks each top-level reply's text while it streams.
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

    /// Shows the local images a reply's markdown names.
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

    /// Stores an image a tool handed the agent and shows it on its item.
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

/// Reads and stores the images a reply names, on a worker.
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

/// Builds a user message's `ItemStarted` with the refs of its images.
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

/// Builds the `ItemStarted` of a message that waits again, in its place if the thread has it.
fn user_message_waits(queued: &QueuedPrompt) -> Envelope {
    let mut started = user_message_started(&queued.item_id, true, &queued.images);
    if let Event::ItemStarted {
        input: Some(input), ..
    } = &mut started.event
    {
        input["kept"] = queued.stored.into();
    }
    started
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

/// Builds a `HandoffSeeded` that carries nothing.
fn handoff_spent() -> Envelope {
    Envelope::new(Event::HandoffSeeded {
        summary: String::new(),
        fence: String::new(),
        carried: 0,
        total: 0,
        acknowledged: true,
    })
}

/// Returns the mode the user last chose in a thread.
pub(crate) fn chosen_mode<'a>(events: impl IntoIterator<Item = &'a Envelope>) -> Option<Mode> {
    events
        .into_iter()
        .filter_map(|env| match env.event {
            Event::ModeChosen { mode } => Some(mode),
            _ => None,
        })
        .last()
}

/// Returns whether a Codex patch approval only touches files Accept edits may write.
fn codex_edits_contained(input: &serde_json::Value, workspace: &Path, home: Option<&Path>) -> bool {
    crate::always_allow::codex_change_targets(input).is_some_and(|targets| {
        targets
            .iter()
            .all(|p| crate::tool_policy::path_auto_matchable(Path::new(p), workspace, home))
    })
}

/// Whether what was emitted about a request answered before it was shown is exactly its Allow.
fn answered_allow(held: &[Envelope]) -> bool {
    matches!(
        held,
        [only] if matches!(
            only.event,
            Event::ApprovalResolved {
                decision: Decision::Allow | Decision::AllowForSession | Decision::AllowAlways
            }
        )
    )
}

/// Returns what the switch notice adds when session approvals end.
fn session_rules_ended(n: usize) -> String {
    format!("Session approvals ({n}) ended.")
}

/// Returns the notice for session approvals that ended.
fn session_rules_end(n: usize) -> String {
    match n {
        1 => "Your session approval ends.".to_owned(),
        n => format!("Your {n} session approvals end."),
    }
}

/// Builds the events a new thread carrying a handoff is stored with.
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

/// Builds the events a thread switched in place to `driver` is stored with.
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

/// Describes what a handoff carried.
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

/// Returns a fresh random handoff fence.
fn new_fence() -> String {
    glib::uuid_string_random().replace('-', "")
}

/// Returns what a handoff carries of one item.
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

/// Builds the budgeted, fenced and redacted handoff of a thread's history.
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
    /// Returns the profile and model server the process was launched on.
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

    fn run_shell_line(&self, command: &str) -> Result<(), String> {
        self.inner.run_shell_line(command)
    }

    fn stop_shell_line(&self, item: &str) {
        self.inner.stop_shell_line(item);
    }

    fn pop_queued_input(&self) -> Option<(String, PromptInput)> {
        self.inner.pop_queued_input()
    }

    fn interrupt(&self) {
        if self.inner.child.is_none() {
            self.inner.stopped_by_user.set(true);
        }
        if let Some(schedule_id) = self.inner.active_schedule.borrow_mut().take() {
            let mut stopped = self.inner.stopped_schedules.borrow_mut();
            if !stopped.iter().any(|s| s == &schedule_id) {
                stopped.push(schedule_id);
            }
        }
        let owed = self
            .inner
            .switch_continuation
            .borrow_mut()
            .take()
            .map(|c| c.driver);
        self.inner.switch_interrupted.set(false);
        self.interrupt_for_switch();
        self.inner.note_stop();
        if let Some(to) = owed {
            self.inner.hold_carried_after_stop(to);
        }
    }

    fn end_unanswered(&self) {
        self.inner.end_unanswered();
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

    fn answer_questions(
        &self,
        request: &str,
        answers: serde_json::Value,
        annotations: Option<serde_json::Value>,
    ) {
        if self.inner.command(Command::Answer {
            request: request.to_owned(),
            answers,
            annotations,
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

/// Makes the exit envelopes end the open turn in `end`, because of `why`.
fn end_open_turn(envelopes: &mut Vec<Envelope>, running: bool, end: TurnState, why: &str) {
    let mut ended = false;
    for env in envelopes.iter_mut() {
        if let Event::TurnCompleted { state, error, .. } = &mut env.event {
            *state = end;
            *error = Some(why.to_owned());
            ended = true;
        }
    }
    if running && !ended {
        envelopes.insert(0, Envelope::turn_completed(end, Some(why)));
    }
}

/// Rewrites an exit event for a stop the app asked for.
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

    mod auto_answers_tests;
    mod capacity_tests;
    mod continuation_tests;
    mod delegated_tests;
    mod fault_tests;
    mod faults;
    mod handoff_tests;
    mod kept_message_tests;
    #[cfg(target_os = "linux")]
    mod lock_tests;
    mod remote_tests;
    mod replay_tests;
    mod scheduled_tests;
    mod shell_line_tests;
    mod simulator;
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
                        hidden: crate::always_allow::Hidden::Unchecked,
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
                    session.inner.gate_approval(frame, None).1,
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
                    next.inner.gate_approval(frame, None).1,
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
                    assert!(!next.inner.gate_approval(frame, None).1);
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
                        hidden: crate::always_allow::Hidden::Unchecked,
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
            let (rejected, auto) = session.inner.gate_approval(frame.clone(), None);
            assert!(!auto);
            assert!(
                matches!(rejected.event, Event::ApprovalRequested {options,..} if options == [Decision::Deny])
            );
            session
                .inner
                .adapter
                .borrow_mut()
                .feed(&serde_json::to_string(&frame).unwrap());
            let (accepted, auto) = session.inner.gate_approval(frame.clone(), None);
            assert!(!auto);
            assert!(
                matches!(accepted.event, Event::ApprovalRequested {options,..} if options.contains(&Decision::AllowForSession))
            );
            session.inner.adapter.borrow_mut().on_exit(Some(1));
            assert!(
                matches!(session.inner.gate_approval(frame, None).0.event, Event::ApprovalRequested {options,..} if options == [Decision::Deny])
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

    pub(super) type Seen = Rc<RefCell<Vec<Envelope>>>;

    pub(super) fn make_sink() -> (EnvelopeSink, Seen) {
        let seen: Seen = Rc::default();
        let s = seen.clone();
        (
            Rc::new(move |e: &Envelope| s.borrow_mut().push(e.clone())),
            seen,
        )
    }

    /// Builds a session on an adapter for a thread, with no approval socket.
    pub(super) fn harness<S: Clone + Into<SessionStore>>(
        adapter: Box<dyn Adapter>,
        open: OpenSession,
        store: &S,
        thread: &ThreadId,
    ) -> (Rc<ChatSession>, Seen) {
        let (sink, seen) = make_sink();
        let session = ChatSession::new(adapter, open, store.clone(), thread.clone(), sink);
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

    /// Builds a shell agent that replays the recorded agy frames.
    fn fake_agy(dir: &Path) -> OpenSession {
        let frames: Vec<String> = FIXTURE
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["dir"] == "out")
            .map(|v| v["frame"].to_string())
            .collect();
        std::fs::write(dir.join("frames.ndjson"), frames.join("\n") + "\n").expect("frames");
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

    /// Builds a Claude agent that logs every line it is sent and completes a turn for each.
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

    /// Builds an idle Claude agent that answers each prompt like a real one.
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

    /// Checks that a completed turn is stored with its model and billing.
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

    /// Checks that an agent is up only once its adapter accepts the handshake answer.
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

    /// Checks that a new thread's stored handoff rides on the first prompt once.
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

    /// Builds a Claude that exits before answering a prompt that carries the handoff.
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

    /// Checks that a background child's item is no answer to the handoff.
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

    /// Checks that a task notification turn does not spend the handoff.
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

    /// Checks that a turn open when the prompt went out does not spend the handoff.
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
        assert_eq!(end(true, answered, Completed, false), E::Delivered);
        assert_eq!(end(true, silent, Completed, false), E::StillInFlight);
        assert_eq!(end(true, Waiting, Completed, false), E::StillInFlight);
        assert_eq!(end(true, Waiting, Failed, false), E::Undelivered);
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

    /// Checks that a model change on a model server restarts on the new model.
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
            session.inner.emit(Envelope::new(Event::ModelChanged {
                model: "sonnet".into(),
            }));
            let pt = store.provider_threads(&thread).expect("pts");
            assert_eq!(pt[0].model, "sonnet");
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
            let session =
                ChatSession::new(Box::new(AgyAdapter::new("agy")), open, store, thread, sink);
            session.set_retired(Some(retired("gemini-2-pro-high", "gemini-4-pro-high")));
            session.send_prompt("hello");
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
            drop(session);
            let _ = ctx;
        });
    }

    #[test]
    fn a_stop_the_app_asked_for_is_never_reported_as_a_crash() {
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

    type Log = Rc<RefCell<Vec<Command>>>;

    /// An adapter whose process is `cat` that records every command it encodes.
    struct FakeAdapter {
        driver: Driver,
        caps: Capabilities,
        log: Log,
        refuse_set_model: bool,
        open_turn: bool,
        unspawnable: bool,
        write_commands: bool,
        refuse_steer: bool,
        confirm_steer: bool,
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
                confirm_steer: false,
            })
        }

        /// Boxes an adapter as a plain `fn` pointer.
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
        fn confirms_steer(&self) -> bool {
            self.confirm_steer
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

    /// Checks that a failed write ends the turn and a late one changes nothing.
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

    /// Checks that a secret split across deltas never reaches the view.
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

    /// Checks that a reply over the line cap fails the turn and the next message starts afresh.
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
            assert!(pump_until(ctx, 120, || !session.status().alive));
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

    /// Checks that a lost line stops an agent only while something waits for it.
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
        assert!(unread_after_shutdown(false, true));
        assert!(!unread_after_shutdown(true, true));
        assert!(unread_after_shutdown(false, false));
    }

    /// An adapter over `cat` whose outbox writes lines on every prompt.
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
        })
    }

    /// Checks that a switch to a model server with no model is refused.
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
                            (
                                "ANTHROPIC_DEFAULT_HAIKU_MODEL".into(),
                                agent_core::provider::THREAD_MODEL.into(),
                            ),
                        ],
                        unset: vec!["CLAUDECODE".into()],
                    },
                })
            }));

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

            session.switch(Driver::Agy, Some("gemini-3.1-pro-high".into()), None);
            session.switch(Driver::Claude, Some("claude-opus-5-5".into()), None);
            let spec = session.launch_spec();
            assert!(spec
                .argv
                .windows(2)
                .any(|w| w == ["--model", "claude-opus-5-5"]));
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
            assert_eq!(
                session.inner.launch_env.borrow().clone(),
                LaunchEnv::default()
            );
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
            assert_eq!(session.inner.launch_env.borrow().clone(), expected);
        });
    }

    #[test]
    fn hookless_agy_keeps_the_chosen_mode_and_is_forced_until_you_leave_it() {
        in_loop(|_| {
            let log: Log = Rc::default();
            let (session, _) = claude_on(Mode::AcceptEdits, &log);
            session.switch(Driver::Agy, Some("gemini-flash".into()), None);
            assert_eq!(session.status().driver, Driver::Agy);
            assert_eq!(session.status().mode, Mode::AcceptEdits);

            let log: Log = Rc::default();
            let (session, seen) = claude_on(Mode::Ask, &log);
            session.switch(Driver::Agy, Some("gemini-flash".into()), None);
            assert_eq!(session.status().mode, Mode::Ask);
            assert!(has(
                &seen,
                |e| matches!(e, Event::Notice { text } if text.contains("cannot ask you before acting"))
            ));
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
            let secret = "ghp_abcdefghijklmnopqrstuvwxyz0123";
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
            assert!(sent[0].ends_with("):\nnow summarize"), "{}", sent[0]);
            assert_eq!(sent[0].matches("\nUser message (HANDOFF-").count(), 1);
            assert!(!sent[0].contains(secret), "secret leaked into the handoff");
            assert_eq!(sent[1], "and again");
            assert!(prompts(&log_agy).is_empty());
            let msgs = store.transcript_messages(&thread).expect("msgs");
            assert!(msgs.iter().any(|m| m.text == "now summarize"));
            assert!(!msgs.iter().any(|m| m.text.contains("Context handoff")));
            let all = store.events(&thread, None, 1000).expect("events");
            assert!(all.len() > 5);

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

            session.inner.finish_process(Some(1), false, None);
            session.send_prompt("after the crash");
            let sent = prompts(&log_claude);
            assert!(
                sent[4].starts_with("Context handoff (HANDOFF-"),
                "{}",
                sent[4]
            );

            turn_ends(TurnState::Completed);
            assert!(
                stored(&store).is_some(),
                "an unanswered turn spends nothing"
            );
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

    /// Checks that the chosen mode is stored through switches and choices.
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

    /// Checks that dangerous permissive mode is never stored and ends with its agent.
    #[test]
    fn dangerous_permissive_mode_is_never_stored_and_ends_with_its_agent() {
        in_loop(|_| {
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

    /// Checks that hookless agy refuses dangerous permissive mode.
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

    /// Checks that a side result from before a switch is answered, not fed to the new agent.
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

            let now = session.inner.adapter_epoch.get();
            session.inner.finish_side(now, "ctl-new", "{}", true);
            assert_eq!(errors("ctl-new"), 0);
        });
    }

    /// Checks that the notice says how much of the thread a handoff carried.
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

    /// Builds an agy thread that switches to another agent, with logs of what each was sent.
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

    /// Checks that a switch whose new agent cannot spawn goes back to the old one.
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

    /// Checks that a rollback whose old agent fails too reports it and stops.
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
        let new = handoff_seeded(&handoff("n"));
        assert_eq!(
            pending(&[new.clone(), turn(TurnState::Completed)]).as_deref(),
            Some("n")
        );
        assert_eq!(
            pending(&[new.clone(), turn(TurnState::Completed), handoff_spent()]),
            None
        );
        assert_eq!(
            pending(&[seeded("a"), new, turn(TurnState::Completed)]).as_deref(),
            Some("n")
        );
        assert_eq!(
            pending(&[
                seeded("a"),
                turn(TurnState::Failed),
                turn(TurnState::Interrupted)
            ])
            .as_deref(),
            Some("a")
        );
        assert_eq!(pending(&[seeded("a"), seeded("b")]).as_deref(), Some("b"));
        assert_eq!(
            pending(&[turn(TurnState::Completed), seeded("c")]).as_deref(),
            Some("c")
        );
        let h = undelivered_handoff(&[seeded("d")]).expect("pending");
        assert_eq!(
            (h.summary.as_str(), h.carried, h.total),
            ("summary d", 2, 3)
        );
    }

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

    /// Checks that Claude refusing the thinking flag restarts once without it.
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
            crate::claude_probe::note_version(&open.program, "2.1.293 (Claude Code)");
            let session = ChatSession::new(
                Box::new(agent_core::claude::ClaudeAdapter::new()),
                open,
                store,
                thread,
                sink,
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
            assert!(!session
                .launch_spec()
                .argv
                .iter()
                .any(|a| a == "--thinking-display"));
            assert!(!crate::claude_probe::thinking_display_allowed("/bin/sh"));
        });
    }

    /// Checks that the thinking retry needs a failed exit before init.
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
                );
                assert!(
                    pump_until(ctx, 10, || seen
                        .borrow()
                        .iter()
                        .any(|e| matches!(e.event, Event::SessionExited { .. }))),
                    "{case}: exit seen"
                );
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

    #[test]
    fn hookless_agy_reselecting_its_mode_keeps_the_turn() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (session, _) = recording(ctx, tmp.path(), Box::new(AgyAdapter::new("agy")));
            session.send_prompt("first");
            let generation = session.inner.generation.get();
            assert_eq!(session.status().mode, Mode::Ask);
            assert!(!session.status().capabilities.live_approvals);
            session.set_mode(Mode::Plan);
            assert_eq!(session.inner.generation.get(), generation);
            session.set_mode(Mode::AcceptEdits);
            assert_eq!(session.inner.generation.get(), generation);
            assert!(session.status().running_turn);
        });
    }

    /// Checks that a queued image message never holds up an agent without images.
    #[test]
    fn a_queued_image_message_never_holds_up_the_queue_of_an_agent_without_images() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (session, seen) = recording(ctx, tmp.path(), Box::new(AgyAdapter::new("agy")));
            session.send_prompt("first");
            session.queue_input(&PromptInput {
                text: "with an image".into(),
                images: vec![staged('a')],
                typed: false,
                may_run: false,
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

    /// A Claude script that exits on its first launch and stays up afterwards.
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

    /// Checks that a mode picked on a stopped agent starts it in that mode.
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

    /// Checks that an agent that crashes is started again.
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

    /// Checks that hookless agy runs forced and keeps every mode the user picks.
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

    /// Checks that a reply shows only the local images it may read unasked.
    #[test]
    fn a_reply_shows_only_the_local_images_it_may_read_unasked() {
        use std::os::unix::fs::symlink;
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

    /// Checks that images travel with their message and never enter the store as bytes.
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
                typed: false,
                may_run: false,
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
            assert!(has(
                &seen,
                |e| matches!(e, Event::ItemStarted { kind: ItemKind::UserMessage, input, .. }
                if agent_core::attachment::refs_in(input.as_ref()).len() == 1)
            ));
            let stored =
                serde_json::to_string(&store.events(&thread, None, 50).expect("ev")).expect("json");
            assert!(stored.contains(&"a".repeat(64)));
            assert!(!stored.contains("AAAA"), "image bytes reached the store");

            session.queue_input(&PromptInput {
                text: "and this".into(),
                images: vec![staged('b'), staged('c')],
                typed: false,
                may_run: false,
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

    /// Checks that a handoff switch waits for the store writer off the main thread.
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
        let secret = "ghp_abcdefghijklmnopqrstuvwxyz0123";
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
        assert!(agent_core::handoff_budget::is_valid_fence(&handoff.fence));
        assert!(summary.contains(&format!(
            "<<<HANDOFF-{} BEGIN role=tool kind=command",
            handoff.fence
        )));
        assert_eq!(build_handoff(&[], "x").carried, 0);
        assert_ne!(build_handoff(&history, "t").fence, handoff.fence);
    }

    /// Builds a session on a real adapter that records what it is sent.
    fn recording(
        ctx: &glib::MainContext,
        dir: &Path,
        adapter: Box<dyn Adapter>,
    ) -> (Rc<ChatSession>, Seen) {
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &dir.to_string_lossy());
        let (sink, seen) = make_sink();
        let open = scripted(dir, "cat > \"$D/stdin.log\"");
        let session = ChatSession::new(adapter, open, store, thread, sink);
        (with_rules_in(ctx, dir, session), seen)
    }

    /// Returns `session` with its Always rules in `dir`, once its process is up.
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
        let cwd = session.inner.open.borrow().cwd.clone();
        if let Some(report) = folder_report(line, &cwd) {
            feed_alone(session, &report);
        }
        feed_alone(session, line);
    }

    /// Returns what Claude says before it asks for a command that would run in `cwd`.
    fn folder_report(line: &str, cwd: &str) -> Option<String> {
        let asked: serde_json::Value = serde_json::from_str(line).ok()?;
        let request = &asked["request"];
        (request["subtype"] == "can_use_tool" && request["tool_name"] == "Bash").then(|| {
            serde_json::json!({"type": "control_request", "request_id": "folder", "request": {
                "subtype": "hook_callback", "callback_id": "agent-terminal-folder",
                "input": {"hook_event_name": "PreToolUse", "cwd": cwd, "tool_name": "Bash",
                    "tool_use_id": request["tool_use_id"], "tool_input": request["input"]}}})
            .to_string()
        })
    }

    /// Feeds one line as it is, with no word on the folder before it.
    fn feed_alone(session: &ChatSession, line: &str) {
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

    /// The request of `item`'s card that was answered Allow before it was shown.
    fn unseen_request(session: &ChatSession, item: &str) -> Option<String> {
        session
            .inner
            .answered_unseen
            .borrow()
            .iter()
            .find(|e| e.item.as_deref() == Some(item))
            .and_then(|e| e.request.clone())
    }

    /// Returns whether a request was answered Allow before its card was shown.
    fn allowed_unseen(session: &ChatSession, seen: &Seen, request: &str) -> bool {
        let id = Some(request);
        session
            .inner
            .answered_unseen
            .borrow()
            .iter()
            .any(|e| e.request.as_deref() == id)
            && !seen.borrow().iter().any(|e| e.request.as_deref() == id)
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

    /// Checks that Claude's Allow for session is app-owned and exact.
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

            feed(&session, &can_use_tool("r3", "mkdir dd"));
            feed(&session, &can_use_tool("r4", "touch b.tmp; rm x"));
            feed(&session, &can_use_tool("r2", "touch b.tmp"));
            assert!(allowed_unseen(&session, &seen, "r2"));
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

    /// Checks that a card offers no approval that could not take effect, and says why.
    #[test]
    fn a_card_offers_no_approval_that_cannot_take_effect() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let git = |args: &[&str]| {
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(tmp.path())
                    .args(args)
                    .status()
                    .is_ok_and(|s| s.success())
            };
            if !git(&["init", "-q"]) {
                return;
            }
            let _policy = crate::always_allow::PolicyGuard::saved_rules(true);
            let (session, seen) = recording(
                ctx,
                tmp.path(),
                Box::new(agent_core::claude::ClaudeAdapter::new()),
            );
            let note = |id: &str| {
                seen.borrow().iter().find_map(|e| match &e.event {
                    Event::ApprovalRequested { remembers, .. }
                        if e.request.as_deref() == Some(id) =>
                    {
                        remembers.clone()
                    }
                    _ => None,
                })
            };
            let kept = [Decision::AllowForSession, Decision::AllowAlways];
            feed(&session, &can_use_tool("g1", "git status"));
            assert!(shown_once(ctx, &seen, "g1"));
            let options = offered(&seen, "g1");
            assert!(kept.iter().all(|d| options.contains(d)), "{options:?}");
            assert!(note("g1").is_some_and(|n| n.contains("Always allow")));

            assert!(git(&["config", "core.fsmonitor", "/bin/false"]));
            feed(&session, &can_use_tool("g2", "git status"));
            assert!(shown_once(ctx, &seen, "g2"));
            let options = offered(&seen, "g2");
            assert!(!kept.iter().any(|d| options.contains(d)), "{options:?}");
            assert!(options.contains(&Decision::Allow) && options.contains(&Decision::Deny));
            assert_eq!(
                note("g2").as_deref(),
                Some(
                    "This repository's settings or hooks may run a program, so git asks each time."
                )
            );
            feed(&session, &can_use_tool("g3", "touch b.tmp"));
            assert!(offered(&seen, "g3").contains(&Decision::AllowForSession));
        });
    }

    fn cards(seen: &Seen, id: &str) -> usize {
        seen.borrow()
            .iter()
            .filter(|e| matches!(e.event, Event::ApprovalRequested { .. }))
            .filter(|e| e.request.as_deref() == Some(id))
            .count()
    }

    /// Runs the loop until a request's card is shown, and returns whether it was shown once.
    fn shown_once(ctx: &glib::MainContext, seen: &Seen, id: &str) -> bool {
        pump_until(ctx, 10, || cards(seen, id) > 0) && cards(seen, id) == 1
    }

    /// Returns a session in a new repository where `git status` is allowed for the session.
    fn with_kept_git_status(
        ctx: &glib::MainContext,
        dir: &Path,
    ) -> Option<(Rc<ChatSession>, Seen)> {
        let made = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["init", "-q"])
            .status()
            .is_ok_and(|s| s.success());
        if !made {
            return None;
        }
        let adapter = Box::new(agent_core::claude::ClaudeAdapter::new());
        let (session, seen) = recording(ctx, dir, adapter);
        feed(&session, &can_use_tool("first", "git status"));
        assert!(shown_once(ctx, &seen, "first"));
        session.respond_approval("first", Decision::AllowForSession);
        Some((session, seen))
    }

    /// Checks that a request is neither shown nor answered while its check runs.
    #[test]
    fn a_request_waits_unanswered_for_its_check() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let Some((session, seen)) = with_kept_git_status(ctx, tmp.path()) else {
                return;
            };
            feed(&session, &can_use_tool("kept", "git status"));
            assert!(
                !allowed_unseen(&session, &seen, "kept"),
                "answered too soon"
            );
            assert_eq!(cards(&seen, "kept"), 0);
            assert!(session.has_open_approval());
            feed(&session, &can_use_tool("other", "touch b.tmp"));
            assert_eq!(cards(&seen, "other"), 1, "other requests do not wait");
            assert!(pump_until(ctx, 10, || allowed_unseen(
                &session, &seen, "kept"
            )));

            feed(&session, &can_use_tool("changed", "git status"));
            session.inner.session_rules.borrow_mut().rules.clear();
            assert!(
                shown_once(ctx, &seen, "changed"),
                "judged as things are now"
            );
        });
    }

    /// Runs the loop until a request that must ask is shown, never answered by a rule.
    fn left_to_the_user(ctx: &glib::MainContext, seen: &Seen, id: &str) {
        assert!(shown_once(ctx, seen, id), "{id}");
        assert_eq!(resolution(seen, id), None, "{id}");
        assert!(
            !offered(seen, id).contains(&Decision::AllowForSession),
            "{id}"
        );
    }

    /// Checks that git is judged in the folder Claude reports, and asks when there is none.
    #[test]
    fn a_kept_git_rule_is_judged_where_claude_runs_it() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let Some((session, seen)) = with_kept_git_status(ctx, tmp.path()) else {
                return;
            };
            feed_alone(&session, &can_use_tool("unsaid", "git status"));
            left_to_the_user(ctx, &seen, "unsaid");

            let inner = tmp.path().join("tools/x");
            for folder in ["objects", "refs"] {
                std::fs::create_dir_all(inner.join(folder)).expect("dirs");
            }
            std::fs::write(inner.join("HEAD"), "ref: refs/heads/main\n").expect("head");
            for (id, folder) in [
                ("moved", inner.to_string_lossy().as_ref()),
                ("relative", "tools/x"),
                ("unclear", &format!("{}/\u{FFFD}", tmp.path().display())),
            ] {
                let asked = can_use_tool(id, "git status");
                feed_alone(&session, &folder_report(&asked, folder).expect("report"));
                feed_alone(&session, &asked);
                left_to_the_user(ctx, &seen, id);
            }

            let settings = tmp.path().join(".claude");
            std::fs::create_dir(&settings).expect("dir");
            let text = r#"{"env":{"CLAUDE_BASH_MAINTAIN_PROJECT_WORKING_DIR":"0"}}"#;
            std::fs::write(settings.join("settings.json"), text).expect("settings");
            feed(&session, &can_use_tool("set", "git status"));
            left_to_the_user(ctx, &seen, "set");
            std::fs::remove_dir_all(&settings).expect("clean");
            feed(&session, &can_use_tool("after", "git status"));
            left_to_the_user(ctx, &seen, "after");
            session.inner.start_process();
            feed(&session, &can_use_tool("fresh", "git status"));
            assert!(pump_until(ctx, 10, || allowed_unseen(
                &session, &seen, "fresh"
            )));
        });
    }

    /// Checks that a block of variables there when Claude starts counts until Claude ends.
    #[test]
    fn variables_a_project_sets_at_the_start_outlive_their_file() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let Some((session, seen)) = with_kept_git_status(ctx, tmp.path()) else {
                return;
            };
            let settings = tmp.path().join(".claude");
            std::fs::create_dir(&settings).expect("dir");
            let text = r#"{"env":{"OTHER":"x"}}"#;
            std::fs::write(settings.join("settings.local.json"), text).expect("settings");
            session.inner.start_process();
            pump_until(ctx, 1, || false);
            std::fs::remove_dir_all(&settings).expect("clean");
            feed(&session, &can_use_tool("after", "git status"));
            left_to_the_user(ctx, &seen, "after");
        });
    }

    /// Checks that settings above the thread, or in the main checkout of a worktree, count.
    #[test]
    fn variables_set_above_the_folder_or_in_the_main_checkout_ask() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let root = std::fs::canonicalize(tmp.path()).expect("canon");
            let (main, linked) = (root.join("main/repo"), root.join("linked"));
            let below = main.join("a/b");
            std::fs::create_dir_all(&below).expect("dirs");
            let git = |args: &[&str]| {
                let mut git = std::process::Command::new("git");
                git.arg("-C").arg(&main).args(args);
                git.status().is_ok_and(|s| s.success())
            };
            let who = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
            let commit = ["commit", "-q", "--allow-empty", "-m", "x"];
            let linked_text = linked.to_string_lossy().into_owned();
            if !git(&["init", "-q"])
                || !git(&[&who[..], &["-c", "core.hooksPath=/dev/null"], &commit].concat())
                || !git(&["worktree", "add", "-q", &linked_text])
            {
                return;
            }
            let mut turn = 0;
            for (thread, folder) in [
                (&below, &main),
                (&below, &main.join("a")),
                (&linked, &main),
                (&linked, &root.join("main")),
            ] {
                let kept = with_kept_git_status(ctx, thread);
                let (session, seen) = kept.expect("git is here");
                for name in ["settings.json", "settings.local.json"] {
                    session.inner.start_process();
                    turn += 1;
                    let (calm, set) = (format!("calm{turn}"), format!("set{turn}"));
                    feed(&session, &can_use_tool(&calm, "git status"));
                    assert!(
                        pump_until(ctx, 10, || allowed_unseen(&session, &seen, &calm)),
                        "{calm}: {}",
                        thread.display()
                    );
                    let settings = folder.join(".claude");
                    std::fs::create_dir(&settings).expect("dir");
                    let text = r#"{"env":{"OTHER":"x"}}"#;
                    std::fs::write(settings.join(name), text).expect("settings");
                    feed(&session, &can_use_tool(&set, "git status"));
                    left_to_the_user(ctx, &seen, &set);
                    std::fs::remove_dir_all(&settings).expect("clean");
                }
            }
        });
    }

    /// Checks that a kept rule for any command needs the folder the agent runs it in.
    #[test]
    fn a_kept_shell_rule_asks_without_the_agents_folder() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let adapter = Box::new(agent_core::claude::ClaudeAdapter::new());
            let (session, seen) = recording(ctx, tmp.path(), adapter);
            let command = "touch b.tmp";
            feed(&session, &can_use_tool("first", command));
            session.respond_approval("first", Decision::AllowForSession);
            feed_alone(&session, &can_use_tool("unsaid", command));
            left_to_the_user(ctx, &seen, "unsaid");
            let elsewhere = can_use_tool("elsewhere", command);
            feed_alone(&session, &folder_report(&elsewhere, "/").expect("report"));
            feed_alone(&session, &elsewhere);
            assert!(!allowed_unseen(&session, &seen, "elsewhere"));
            let settings = tmp.path().join(".claude");
            std::fs::create_dir(&settings).expect("dir");
            let text = r#"{"env":{"OTHER":"x"}}"#;
            std::fs::write(settings.join("settings.json"), text).expect("settings");
            feed(&session, &can_use_tool("said", command));
            assert!(allowed_unseen(&session, &seen, "said"));

            let dir = tempfile::tempdir().expect("tmp");
            let adapter = Box::new(agent_core::codex::CodexAdapter::new());
            let (session, seen) = recording(ctx, dir.path(), adapter);
            let ask = |id: u64, cwd: serde_json::Value| {
                let line = codex_command(id, dir.path(), command);
                let mut line: serde_json::Value = serde_json::from_str(&line).expect("json");
                line["params"]["cwd"] = cwd;
                feed(&session, &line.to_string());
                let seen = seen.borrow();
                let asked = |e: &&Envelope| matches!(e.event, Event::ApprovalRequested { .. });
                let last = seen.iter().rev().find(asked);
                last.and_then(|e| e.request.clone()).expect("card")
            };
            let here = serde_json::json!(dir.path());
            let first = ask(1, here.clone());
            session.respond_approval(&first, Decision::AllowForSession);
            for (id, cwd) in [
                (2, serde_json::Value::Null),
                (3, serde_json::json!("")),
                (4, serde_json::json!(".")),
            ] {
                let asked = ask(id, cwd);
                assert_ne!(asked, first, "{id}");
                left_to_the_user(ctx, &seen, &asked);
            }
            let shown = seen.borrow().len();
            ask(5, here);
            assert_eq!(seen.borrow().len(), shown, "the rule still applies");
        });
    }

    /// Checks that a local agent's call is judged in the thread's folder, whatever it says.
    #[test]
    fn a_local_call_is_judged_in_the_threads_folder() {
        in_loop(|ctx| {
            let (tmp, other) = (tempfile::tempdir(), tempfile::tempdir());
            let (tmp, other) = (tmp.expect("tmp"), other.expect("tmp"));
            for dir in [&tmp, &other] {
                if with_kept_git_status(ctx, dir.path()).is_none() {
                    return;
                }
            }
            let runner = tmp.path().join("runner.sh");
            std::fs::write(&runner, "#!/bin/sh\nexec cat > /dev/null\n").expect("runner");
            use std::os::unix::fs::PermissionsExt;
            let runs = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(&runner, runs).expect("mode");
            let folder = tmp.path().to_string_lossy().into_owned();
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, &folder);
            let (sink, seen) = make_sink();
            let session = ChatSession::new(
                Box::new(agent_core::local_agent::LocalAdapter::new()),
                open_session(runner.to_string_lossy(), Vec::new(), folder),
                store,
                thread,
                sink,
            );
            let session = with_rules_in(ctx, tmp.path(), session);
            let ask = |id: &str, input: serde_json::Value| {
                let asked = Envelope::new(Event::ApprovalRequested {
                    tool: "run_command".into(),
                    title: None,
                    input,
                    reason: None,
                    options: agent_core::local_agent::APPROVAL_OPTIONS.to_vec(),
                    response: agent_core::event::ResponseCapability::Live,
                    remembers: None,
                });
                let line = serde_json::to_string(&asked.request(id)).expect("json");
                feed_alone(&session, &line);
            };
            ask("first", serde_json::json!({"command": "git status"}));
            assert!(shown_once(ctx, &seen, "first"));
            session.respond_approval("first", Decision::AllowForSession);
            let config = tmp.path().join(".git/config");
            let text = std::fs::read_to_string(&config).expect("config");
            let text = format!("{text}[core]\n\tfsmonitor = /bin/false\n");
            std::fs::write(&config, text).expect("config");
            let elsewhere = serde_json::json!({"command": "git status", "cwd": other.path()});
            ask("elsewhere", elsewhere.clone());
            left_to_the_user(ctx, &seen, "elsewhere");
            for tool in ["run_command", "write_file", "read_file", "mcp__a__b"] {
                let mut input = elsewhere.clone();
                input["file_path"] = "a".into();
                let action = crate::always_allow::Action::of(tool, &input);
                assert!(action.is_some(), "{tool}");
                let (_, cwd, _) = session.inner.rule_dirs(None, &input, action.as_ref());
                assert_eq!(cwd.as_deref(), tmp.path().to_str(), "{tool}");
            }
        });
    }

    /// Checks that a question that takes over a held request's id is not answered by its check.
    #[test]
    fn a_question_that_takes_over_an_id_ends_the_held_check() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let Some((session, seen)) = with_kept_git_status(ctx, tmp.path()) else {
                return;
            };
            feed(&session, &can_use_tool("same", "git status"));
            let question = serde_json::json!({"type": "control_request", "request_id": "same",
                "request": {"subtype": "can_use_tool", "tool_name": "AskUserQuestion",
                    "tool_use_id": "tu-question", "input": {"questions": [{
                        "question": "Go on?", "header": "Go", "multiSelect": false,
                        "options": [{"label": "Yes", "description": ""},
                            {"label": "No", "description": ""}]}]}}});
            feed(&session, &question.to_string());
            assert!(has(&seen, |e| matches!(e, Event::QuestionRequested { .. })));
            assert!(session.inner.held_checks.borrow().is_empty());
            pump_until(ctx, 1, || false);
            assert!(!stdin_log(tmp.path()).contains("\"same\""));
        });
    }

    /// Checks that a Codex request without a whole folder asks before git runs.
    #[test]
    fn a_codex_request_without_a_whole_folder_asks() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            if with_kept_git_status(ctx, tmp.path()).is_none() {
                return;
            }
            let adapter = Box::new(agent_core::codex::CodexAdapter::new());
            let (session, seen) = recording(ctx, tmp.path(), adapter);
            let ask = |id: u64, cwd: serde_json::Value| {
                let line = codex_command(id, tmp.path(), "git status");
                let mut line: serde_json::Value = serde_json::from_str(&line).expect("json");
                line["params"]["cwd"] = cwd;
                feed(&session, &line.to_string());
                let held = session.inner.held_checks.borrow();
                held.keys().next().cloned().expect("held")
            };
            let first = ask(1, serde_json::json!(tmp.path()));
            assert!(shown_once(ctx, &seen, &first));
            session.respond_approval(&first, Decision::AllowForSession);
            for (id, cwd) in [
                (2, serde_json::Value::Null),
                (3, serde_json::json!(".")),
                (4, serde_json::json!("")),
            ] {
                let request = ask(id, cwd);
                left_to_the_user(ctx, &seen, &request);
            }
            let kept = ask(5, serde_json::json!(tmp.path()));
            assert!(pump_until(ctx, 10, || allowed_unseen(
                &session, &seen, &kept
            )));
        });
    }

    /// Checks that a folder in the arguments of a Codex MCP call counts for nothing.
    #[test]
    fn a_folder_in_a_codex_mcp_calls_arguments_counts_for_nothing() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let adapter = Box::new(agent_core::codex::CodexAdapter::new());
            let (session, _seen) = recording(ctx, tmp.path(), adapter);
            let input = serde_json::json!({"command": "ls", "cwd": "/elsewhere"});
            let own = tmp.path().to_str();
            for (tool, asked, judged) in [
                ("command_execution", Some("/elsewhere"), Some("/elsewhere")),
                ("mcp__a__b", None, own),
                ("mcp_tool", None, own),
            ] {
                let folder = session.inner.request_folder("r", tool, &input);
                assert_eq!(folder.as_deref(), asked, "{tool}");
                let action = crate::always_allow::Action::of(tool, &input);
                let (_, cwd, _) = session.inner.rule_dirs(None, &input, action.as_ref());
                assert_eq!(cwd.as_deref(), judged, "{tool}");
            }
        });
    }

    /// Checks that the card of a request whose id is taken over answers nothing any more.
    #[test]
    fn a_replaced_requests_card_stops_working() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let Some((session, seen)) = with_kept_git_status(ctx, tmp.path()) else {
                return;
            };
            let expired = |id: &str| {
                let seen = seen.borrow();
                let ended = |e: &&Envelope| matches!(e.event, Event::ApprovalExpired);
                let ended = seen.iter().filter(ended);
                ended.filter(|e| e.request.as_deref() == Some(id)).count()
            };
            feed(&session, &can_use_tool("same", "touch a.tmp"));
            assert_eq!(cards(&seen, "same"), 1);
            feed(&session, &can_use_tool("same", "git log"));
            assert_eq!(expired("same"), 1, "at once, before the check ends");
            session.respond_approval("same", Decision::Allow);
            assert_eq!(resolution(&seen, "same"), None);
            assert!(pump_until(ctx, 10, || cards(&seen, "same") == 2));
            assert!(!stdin_log(tmp.path()).contains("\"same\""));

            feed(&session, &can_use_tool("same", "touch b.tmp"));
            assert_eq!((expired("same"), cards(&seen, "same")), (2, 3));
            session.respond_approval("same", Decision::Allow);
            assert_eq!(resolution(&seen, "same"), Some(Decision::Allow));
        });
    }

    /// Checks that a stop on a card, or the end of any turn, denies the requests still held.
    #[test]
    fn a_stop_on_a_card_and_every_turn_end_deny_held_checks() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let Some((session, seen)) = with_kept_git_status(ctx, tmp.path()) else {
                return;
            };
            feed(&session, &can_use_tool("card", "touch a.tmp"));
            feed(&session, &can_use_tool("held", "git status"));
            session.respond_approval("card", Decision::Cancel);
            assert!(session.inner.held_checks.borrow().is_empty());
            feed(&session, &can_use_tool("late", "git status"));
            let ended = Envelope::new(Event::TurnCompleted {
                state: TurnState::Completed,
                usage: None,
                cost_usd: None,
                error: None,
                model: None,
                billing: None,
            });
            let generation = session.inner.generation.get();
            session.inner.dispatch_envelopes(generation, vec![ended]);
            assert!(session.inner.held_checks.borrow().is_empty());
            pump_until(ctx, 1, || false);
            let log = stdin_log(tmp.path());
            for id in ["\"held\"", "\"late\""] {
                let answer = log.lines().find(|line| line.contains(id));
                assert!(
                    answer.is_some_and(|l| l.contains("\"deny\"")),
                    "{id}: {log}"
                );
            }
            assert_eq!(cards(&seen, "held") + cards(&seen, "late"), 0);
        });
    }

    /// Checks that a new request ends the check of an older one with the same id.
    #[test]
    fn a_reused_request_id_never_takes_an_older_result() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let Some((session, seen)) = with_kept_git_status(ctx, tmp.path()) else {
                return;
            };
            feed(&session, &can_use_tool("same", "git status"));
            feed(&session, &can_use_tool("same", "touch b.tmp"));
            assert_eq!(cards(&seen, "same"), 1);
            assert!(!session.inner.held_checks.borrow().contains_key("same"));
            pump_until(ctx, 1, || false);
            assert_eq!(cards(&seen, "same"), 1);
            assert_eq!(resolution(&seen, "same"), None);
            assert!(!stdin_log(tmp.path()).contains("\"same\""));
        });
    }

    /// Checks that Stop denies a request that still waits for its check.
    #[test]
    fn stop_ends_a_held_check_at_once() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let Some((session, seen)) = with_kept_git_status(ctx, tmp.path()) else {
                return;
            };
            feed(&session, &can_use_tool("held", "git status"));
            session.inner.command(Command::Interrupt);
            assert!(!session.has_open_approval());
            pump_until(ctx, 1, || false);
            assert!(!allowed_unseen(&session, &seen, "held"));
            assert_eq!(cards(&seen, "held"), 0);
            let log = stdin_log(tmp.path());
            let answer = log.lines().find(|line| line.contains("\"held\""));
            assert!(
                answer.is_some_and(|line| line.contains("\"deny\"")),
                "{log}"
            );
        });
    }

    /// Checks that the check sees the variables the agent's process was really started with.
    #[test]
    fn a_check_uses_the_running_agents_own_variables() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let Some((session, seen)) = with_kept_git_status(ctx, tmp.path()) else {
                return;
            };
            let bin = tmp.path().join("bin");
            std::fs::create_dir(&bin).expect("bin");
            let path = std::env::var("PATH").expect("path");
            let planted = LaunchEnv {
                env: vec![("PATH".into(), format!("{}:{path}", bin.display()))],
                unset: Vec::new(),
            };
            let store = Rc::new(Store::open_in_memory().expect("store"));
            let thread = fresh(&store, &tmp.path().to_string_lossy());
            let (sink, shown) = make_sink();
            let other = ChatSession::with_env(
                Box::new(agent_core::claude::ClaudeAdapter::new()),
                scripted(tmp.path(), "cat > /dev/null"),
                store,
                thread,
                sink,
                planted,
            );
            assert!(pump_until(ctx, 10, || other.inner.state.borrow().alive));
            *other.inner.launch_env.borrow_mut() = LaunchEnv::default();
            feed(&other, &can_use_tool("planted", "git status"));
            assert!(shown_once(ctx, &shown, "planted"));
            assert!(!offered(&shown, "planted").contains(&Decision::AllowForSession));

            session.inner.launch_env.borrow_mut().env =
                vec![("PATH".into(), "not/started/with".into())];
            feed(&session, &can_use_tool("same", "git status"));
            assert!(pump_until(ctx, 10, || allowed_unseen(
                &session, &seen, "same"
            )));
        });
    }

    fn codex_command(id: u64, dir: &Path, command: &str) -> String {
        serde_json::json!({"id": id, "method": "item/commandExecution/requestApproval",
            "params": {"itemId": format!("i{id}"), "command": command, "cwd": dir,
                "availableDecisions": ["accept", "acceptForSession", "decline", "cancel"]}})
        .to_string()
    }

    /// Checks that Codex requests wait, end and are judged like any other agent's.
    #[test]
    fn a_codex_request_waits_for_its_check_too() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            if with_kept_git_status(ctx, tmp.path()).is_none() {
                return;
            }
            let adapter = Box::new(agent_core::codex::CodexAdapter::new());
            let (session, seen) = recording(ctx, tmp.path(), adapter);
            let ask =
                |id: u64, command: &str| feed(&session, &codex_command(id, tmp.path(), command));
            let held = || {
                let held = session.inner.held_checks.borrow();
                held.keys().next().cloned().expect("held")
            };
            ask(1, "git status");
            let first = held();
            assert!(shown_once(ctx, &seen, &first));
            session.respond_approval(&first, Decision::AllowForSession);
            assert_eq!(resolution(&seen, &first), Some(Decision::AllowForSession));

            ask(2, "git status");
            let kept = held();
            assert!(!allowed_unseen(&session, &seen, &kept));
            assert!(pump_until(ctx, 10, || allowed_unseen(
                &session, &seen, &kept
            )));

            ask(3, "git status");
            let ended = held();
            feed(
                &session,
                r#"{"method":"turn/completed","params":{"turn":{"id":"t","status":"interrupted"}}}"#,
            );
            assert!(!session.has_open_approval());
            ask(4, "git status");
            let stopped = held();
            session.inner.command(Command::Interrupt);
            assert!(!session.has_open_approval());
            pump_until(ctx, 1, || false);
            for request in [&ended, &stopped] {
                assert!(!allowed_unseen(&session, &seen, request), "{request}");
                assert_eq!(cards(&seen, request), 0, "{request}");
            }

            ask(5, "git status");
            let revoked = held();
            session.inner.session_rules.borrow_mut().rules.clear();
            assert!(shown_once(ctx, &seen, &revoked), "the rule is gone");
            assert_eq!(resolution(&seen, &revoked), None);
        });
    }

    /// Checks that a check that ends after its request answers and shows nothing.
    #[test]
    fn a_check_never_outlives_its_request() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let Some((session, seen)) = with_kept_git_status(ctx, tmp.path()) else {
                return;
            };
            let cancel = |id: &str| {
                let line = serde_json::json!({"type": "control_cancel_request", "request_id": id});
                feed(&session, &line.to_string());
            };
            let answered = |id: &str| allowed_unseen(&session, &seen, id);
            feed(&session, &can_use_tool("ended", "git status"));
            cancel("ended");
            feed(&session, &can_use_tool("reused", "git status"));
            cancel("reused");
            feed(&session, &can_use_tool("reused", "git log"));
            assert!(shown_once(ctx, &seen, "reused"));
            assert!(!answered("ended") && !answered("reused"));
            assert_eq!(cards(&seen, "ended"), 0);

            feed(&session, &can_use_tool("stopped", "git status"));
            session.shutdown(false);
            pump_until(ctx, 1, || false);
            assert!(!answered("stopped"));
            assert_eq!(cards(&seen, "stopped"), 0);
            assert!(!session.has_open_approval());
            assert!(!stdin_log(tmp.path()).contains("\"stopped\""));
        });
    }

    /// Checks that a secret in an approval or prompt reaches the view masked.
    #[test]
    fn a_secret_in_an_approval_or_prompt_reaches_the_view_masked() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let (session, seen) = recording(
                ctx,
                tmp.path(),
                Box::new(agent_core::claude::ClaudeAdapter::new()),
            );
            let secret = "sk-abcdefghijklmnopqrstuvwxyz0123456789";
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
                            preview: Some(leak.clone()),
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

    /// Checks that `show_image` attaches to its own tool item.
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
            assert!(show(None, vec![image(9)]).is_err());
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

            session.inner.turn_images.borrow().set(MAX_PER_TURN - 1);
            let late = session.shown_from(Some("toolu_a".into()));
            let late_too = session.shown_from(None);
            assert_eq!(show(Some("toolu_a"), vec![image(4), image(5)]), Ok(1));
            assert_eq!(show(Some("toolu_a"), vec![image(6)]), Ok(0));

            session.inner.emit(turn_ended());
            assert!(show(None, vec![image(7)]).is_err());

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

    /// Checks that an unanswered Claude request is denied at the deadline.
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

    /// Checks that Codex's Allow for session replays the recorded frame.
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
            let compound = request_of("item-b");
            let same = unseen_request(&session, "item-c").expect("answered by the rule");
            assert!(allowed_unseen(&session, &seen, &same));
            assert_eq!(resolution(&seen, &compound), None, "ls -la; id asks");
        });
    }

    /// Checks that Allow for session on a read covers the next read of that program.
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
            let (outside, other) = (request_of("c"), request_of("d"));
            let next = unseen_request(&session, "b").expect("answered by the rule");
            assert!(allowed_unseen(&session, &seen, &next));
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

    /// Returns the recorded frames of a fixture whose method is among `methods`.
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

    /// The request of a `method_tool` card answered Allow before it was shown.
    fn unseen_for(session: &ChatSession, method_tool: &str) -> Option<String> {
        session
            .inner
            .answered_unseen
            .borrow()
            .iter()
            .find_map(|e| match &e.event {
                Event::ApprovalRequested { tool, .. } if tool == method_tool => e.request.clone(),
                _ => None,
            })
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
                if outside {
                    let request =
                        request_for(&seen, "file_change").expect("metadata releases card");
                    assert_eq!(resolution(&seen, &request), None, "outside edit asks");
                } else {
                    let request =
                        unseen_for(&session, "file_change").expect("metadata releases the edit");
                    assert!(allowed_unseen(&session, &seen, &request));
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

    /// Checks that Always rules cover contained edits and MCP tools across agents.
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

            let (session, seen) = recording(ctx, tmp.path(), codex());
            for f in w0_frames(W0_CODEX_EDIT, tmp.path(), &methods) {
                feed(&session, &f);
            }
            let again = unseen_for(&session, "file_change").expect("the edit, answered");
            assert!(allowed_unseen(&session, &seen, &again));
            drop(session);

            let (session, seen) = recording(ctx, tmp.path(), claude());
            let input =
                serde_json::json!({"file_path": target, "old_string": "a", "new_string": "b"});
            feed(&session, &claude_tool("e1", "Edit", input));
            assert!(allowed_unseen(&session, &seen, "e1"));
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
            assert!(allowed_unseen(&session, &seen, "m2"));
            feed(
                &session,
                &claude_tool("m3", "mcp__fs__delete", serde_json::json!({})),
            );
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

    /// Checks that Accept edits chosen mid-turn does not auto-accept that turn.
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
            feed(&session, &frames[0]);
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

    /// Checks that Accept edits auto-accepts workspace edits while shell commands still ask.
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
            let edit = unseen_for(&session, "file_change").expect("the edit, answered");
            let shell = request_for(&seen, "command_execution").expect("shell card");
            assert!(allowed_unseen(&session, &seen, &edit));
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

    /// Checks that Accept edits never accepts a request with an escalation.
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

    /// Checks that Accept edits checks every target of a patch.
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

    /// Checks that an Always rule from the prefill matches the recorded request.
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

            let (session, seen) = recording(
                ctx,
                tmp.path(),
                Box::new(agent_core::codex::CodexAdapter::new()),
            );
            feed(&session, &frame(0, "item-b").to_string());
            let again = unseen_request(&session, "item-b").expect("answered by the saved rule");
            assert!(allowed_unseen(&session, &seen, &again));
        });
    }

    /// Checks that a Codex MCP session rule answers the next call of that tool.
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
            let second = unseen_for(&session, "mcp__ollama__ollama_ps").expect("answered");
            assert!(allowed_unseen(&session, &seen, &second));

            feed(&session, &ask(2));
            let (third, tool) = card(&seen, 1);
            assert_eq!(tool, agent_core::codex::MCP_UNRESOLVED_TOOL);
            assert!(!pump_until(ctx, 1, || resolution(&seen, &third).is_some()));
            assert!(!offered(&seen, &third).contains(&Decision::AllowForSession));
        });
    }

    /// Checks that a corrupt rules file is never overwritten and is named.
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
            assert!(allowed_unseen(&session, &seen, "r2"));
            assert_eq!(std::fs::read(&rules).expect("read"), b"{ not json");
        });
    }

    /// Checks that session rules end on a cross-agent switch and Always rules carry.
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
                hidden: crate::always_allow::Hidden::Unchecked,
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

    /// Checks that a late answer after the deadline keeps no rule.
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
            for _ in 0..50 {
                ctx.iteration(false);
            }
            assert!(!tmp.path().join(crate::always_allow::FILE_NAME).exists());
        });
    }

    /// Checks that saved rules off neither approve, nor are offered, nor are written.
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
            session.inner.end_session_rules();
            feed(&session, &can_use_tool("r2", "ls -la"));
            assert!(allowed_unseen(&session, &seen, "r2"), "on: it applies");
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
            session.respond_approval("r4", Decision::AllowForSession);
            assert_eq!(resolution(&seen, "r4"), Some(Decision::AllowForSession));
            feed(&session, &can_use_tool("r5", "touch b.tmp"));
            assert!(allowed_unseen(&session, &seen, "r5"), "the session grant");

            drop(off);
            feed(&session, &can_use_tool("r6", "ls -la"));
            assert!(allowed_unseen(&session, &seen, "r6"), "on again");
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

    /// Checks that Claude's relative paths are never offered a rule.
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

    /// Checks that dangerous permissive mode approves whatever still asks.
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
            let card = unseen_for(&session, "command_execution").expect("answered");
            assert!(
                allowed_unseen(&session, &seen, &card),
                "approved before it was shown"
            );
            assert!(pump_until(ctx, 10, || {
                stdin_log(tmp.path()).contains(r#"{"id":0,"result":{"decision":"accept"}}"#)
            }));
        });
    }

    /// Checks that Codex requests with extra fields are never auto-accepted.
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
            let (extra, kind) = (request_of("i1"), request_of("i2"));
            let plain = unseen_request(&session, "i3").expect("the plain call, answered");
            assert!(allowed_unseen(&session, &seen, &plain));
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
            session.inner.on_line(
                session.inner.generation.get(),
                r#"{"event":"unknown_marker"}"#,
                false,
            );
            assert_eq!(session.inner.agy_hold.borrow().len(), 1);

            assert!(
                pump_until(ctx, 5, reasoning_started),
                "expected ItemKind::Reasoning to be emitted"
            );
            assert!(session.inner.agy_reading.get().is_none());
            assert!(session.inner.agy_hold.borrow().is_empty());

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
            assert_eq!(
                reasoning_delta.as_deref(),
                Some("Observing the file contents to see existing ")
            );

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

    /// Checks that an agy image read is read again when done for its media.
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
            std::fs::write(logs.join("transcript.jsonl"), format!("{call}\n")).expect("write");
            let job = inner
                .agy_enrich_job(&frame("ACTIVE", None))
                .expect("a read");
            assert!(!job.media);
            let record = agy_transcript::read_step(tmp.path(), "cv", 5);
            assert!(record.media.is_empty());
            inner.apply_agy_record(job, record);

            assert!(inner
                .agy_enrich_job(&frame("DONE", Some("42 lines, 6631 bytes")))
                .is_none());

            std::fs::write(logs.join("transcript.jsonl"), format!("{call}\n{result}\n"))
                .expect("write");
            let job = inner
                .agy_enrich_job(&frame("DONE", None))
                .expect("read again");
            assert!(job.media);
            let record = agy_transcript::read_step(tmp.path(), "cv", 5);
            assert_eq!(record.media, std::slice::from_ref(&image));
            let line = inner.apply_agy_record(job, record);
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

    /// Builds an agy session with a transcript read in flight.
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

    /// Points `HOME` at a test directory and puts it back on drop.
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

    /// Replaces the transcript read with one that answers only when told.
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

    /// Checks that the agy transcript is read from the profile's home.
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

    /// Checks that the launch home is the profile's, then the app's, unless unset.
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
            assert!(!reasoning_started(&seen));
            assert!(!has(&seen, |e| matches!(e, Event::Unknown)));
            assert_eq!(exited_count(&seen), 1, "only the stop's own exit");
            assert_eq!(seen.borrow().len(), before);
        });
    }
}
