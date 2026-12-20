//! Shared interfaces between the delegation supervisor, sessions and app services.

use std::cell::RefCell;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;

use agent_core::adapter::{Driver, Mode};
use agent_core::delegation::authority::{InheritedAuthority, TaskMode};
use agent_core::delegation::ipc::{Call, CallOutcome, Hello, Welcome};
use agent_core::delegation::launch::ChildMcpGrants;
use agent_core::delegation::mailbox::{DeliveryPlan, Direction, MessageKind};
use agent_core::delegation::sandbox::SandboxedCommands;
use agent_core::delegation::scope::{Scope, ScopedEnvelope};
use agent_core::delegation::wire::WorkerSummary;
use agent_core::delegation::{
    AuthorityEpoch, CapabilityToken, DelegationBinding, ErrorCode, InstanceNonce, MessageId,
    OperationId, ProcessGeneration, ToolError, WorkerId,
};
use agent_core::event::{Envelope, TurnState};
use serde_json::Value;

use crate::agent_proc::{AgentEnv, ExitWatch};

/// A future on the GTK main context (never `Send`).
pub(crate) type LocalFuture<T> = Pin<Box<dyn Future<Output = T>>>;

// ---- identities -------------------------------------------------------------------------------

/// One IPC connection, unique for the app's life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct ConnId(pub u64);

/// Whether a principal is a user's root session or a supervised child.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Role {
    Root,
    Child,
}

// ---- runtime directory (D builds, A and C use) -------------------------------------------------

/// `$XDG_RUNTIME_DIR/agent-terminal`, proven a real 0700 directory owned by this uid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeDir(PathBuf);

impl RuntimeDir {
    /// Only `rundir::verified()` and tests call this: it asserts the checks were made.
    pub(crate) fn from_verified(path: PathBuf) -> Self {
        Self(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

// ---- launch bindings (D prepares off-thread, A stages, B consumes) ------------------------------

/// What one process start of a session receives. Debug never prints values (agy's env holds the
/// token).
#[derive(Clone, Default)]
pub(crate) struct LaunchBinding {
    /// `OpenSession.delegation` (the Codex adapter's thread config overlay).
    pub open: Option<DelegationBinding>,
    /// agy only: `DelegationBinding::env(app_pid)`.
    pub env: Vec<(String, String)>,
    /// Claude only: `--mcp-config <overlay>`, plus the child arguments for a child.
    pub argv_tail: Vec<String>,
}

impl std::fmt::Debug for LaunchBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchBinding")
            .field("open", &self.open.is_some())
            .field(
                "env",
                &self.env.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            )
            .field("argv_tail_len", &self.argv_tail.len())
            .finish()
    }
}

/// Where a Claude child's inherited MCP servers are read from (off the main thread, inside
/// `prepare_binding`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InheritMcpSource {
    /// `~/.claude.json` or `$CLAUDE_CONFIG_DIR/.claude.json`.
    pub claude_json: Option<PathBuf>,
    /// The worker's working directory.
    pub worker_dir: PathBuf,
    /// The root thread's folder, where an inherited server that names none starts.
    pub root_dir: String,
    /// The repository root (for a lease worktree, its `source_repo`; for a shared folder,
    /// discovered by walking ancestors for `.git` if unset).
    pub repo_root: Option<PathBuf>,
}

/// Input of `launch::prepare_binding` (blocking; run in `gio::spawn_blocking`).
#[derive(Debug, Clone)]
pub(crate) struct BindingRequest {
    pub driver: Driver,
    pub role: Role,
    pub worker: WorkerId,
    /// The generation this binding is for: the session's next one.
    pub generation: ProcessGeneration,
    pub task_mode: Option<TaskMode>,
    pub app_pid: u32,
    pub bridge_command: PathBuf,
    pub endpoint: PathBuf,
    pub instance: InstanceNonce,
    pub rundir: RuntimeDir,
    /// Snapshot of validated explicit child MCP grants for this generation (Claude children only).
    /// The root thread's folder, where an explicit `child_mcp` server starts.
    pub mcp_folder: Option<String>,
    pub child_mcp: ChildMcpGrants,
    /// When `Some`, inherit the root's MCP servers from these locations (Claude children only,
    /// read off the main thread during `prepare_binding`).
    pub inherit_mcp: Option<InheritMcpSource>,
    /// A Claude child that runs its commands sandboxed gets its sandbox in its arguments.
    pub sandboxed: Option<SandboxedCommands>,
}

/// A fully prepared, immutable binding: token minted, Claude overlay already written.
#[derive(Debug, Clone)]
pub(crate) struct PreparedBinding {
    pub worker: WorkerId,
    pub generation: ProcessGeneration,
    pub token: CapabilityToken,
    pub launch: LaunchBinding,
    /// The Claude overlay file, unlinked only after this generation's observed exit.
    pub overlay: Option<PathBuf>,
    /// The exact child MCP grants (explicit + inherited) written into this generation's overlay
    /// (Claude children only).
    pub child_mcp: ChildMcpGrants,
    /// Redacted notices produced while loading inherited MCP configuration (never fails launch).
    pub notices: Vec<String>,
}

/// A child profile resolved for launch (from the window's cached detection). `env.unset` already
/// holds the profile's `clear_env`; the child factory adds `STRIP_ON_SPAWN` to it.
#[derive(Clone)]
pub(crate) struct ResolvedChild {
    pub program: String,
    pub extra_args: Vec<String>,
    pub env: AgentEnv,
    pub default_model: Option<String>,
    pub default_effort: Option<String>,
    /// The model server the profile runs the agent on (`None`: the vendor): the model list a
    /// requested effort is checked against.
    pub source: Option<crate::model_catalog::ServerSource>,
    /// The profile is free to run (`config::profile_is_free`): the worker's turns are stamped
    /// free.
    pub free: bool,
    /// A Local profile's instructions and budget (its MCP servers are dropped for a child).
    pub local_context: Option<agent_core::local_context::LocalLaunchContext>,
}

// ---- IPC (C serves, A dispatches) --------------------------------------------------------------

/// The peer of a Unix connection (`SO_PEERCRED` through `gio::Credentials`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct PeerFacts {
    pub pid: Option<u32>,
}

/// What the IPC server asks of the supervisor. Every method runs on the main context.
pub(crate) trait CallDispatcher {
    fn authenticate(
        &self,
        conn: ConnId,
        hello: Hello,
        peer: PeerFacts,
    ) -> LocalFuture<Result<Welcome, ToolError>>;
    fn call(&self, conn: ConnId, call: Call) -> LocalFuture<CallOutcome>;
    /// The result of call `id` was written to the connection.
    fn delivered(&self, conn: ConnId, id: u64);
    fn cancel(&self, conn: ConnId, id: u64);
    /// The connection is gone: release its waits. Accepted mutations carry on.
    fn closed(&self, conn: ConnId);
}

/// `/proc` facts for L3 and the census. `ipc::peer::RealProc` reads `/proc`; tests inject a fake.
pub(crate) trait ProcFacts {
    fn stat(&self, pid: u32) -> Option<String>;
    fn exe_id(&self, pid: u32) -> Option<(u64, u64)>;
    fn cmdline(&self, pid: u32) -> Option<Vec<u8>>;
    fn children_of(&self, ppid: u32) -> Vec<u32>;
}

// ---- authority --------------------------------------------

/// What a provider tool call does, provider by provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Effect {
    Read,
    Edit,
    Exec,
    Network,
    Delegate,
    /// `own`: the call is to server `agent_terminal`.
    Mcp {
        own: bool,
    },
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GateVerdict {
    /// Nothing inherited forbids it: the existing policy (and the rule filter) decides.
    Defer,
    /// A human card, with no session or Always option, never auto-allowed.
    AskOnly {
        reason: String,
    },
    Deny {
        reason: String,
    },
    /// Answered allow at once, with no card, offering and keeping no rule: a sandboxed worker's
    /// command that stays in its agent's sandbox (`delegation::sandbox`).
    Allow {
        reason: String,
    },
}

/// The supervisor's live view of a child's authority, read on every judgement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LiveAuthority {
    /// Epoch current, tree not revoking, read-back passed.
    pub valid: bool,
    /// Claude's inert bootstrap turn is running: every request is denied.
    pub bootstrap: bool,
    /// The parent principal's live effective mode (`session_safe` applied).
    pub parent_mode: Mode,
    /// The root thread is in dangerous permissive mode right now: the child's approvals that
    /// offer Allow are answered Allow (once, no rule) by its own session before they are shown,
    /// its inherited authority re-checked at the answer.
    pub root_bypass: bool,
}

/// Inherited authority, applied before every auto-allow path (Bypass, Accept edits, session and
/// Always rules).
pub(crate) trait ApprovalGate {
    fn judge(&self, tool: &str, input: &Value, cwd: Option<&str>) -> GateVerdict;
    /// Whether a session or Always rule may match `action` in this child, and whether a card may
    /// offer to keep one.
    fn rule_may_apply(&self, action: &crate::always_allow::Action, cwd: Option<&str>) -> bool;
    /// Whether the root thread is in dangerous permissive mode now ([`LiveAuthority::root_bypass`]).
    fn root_bypass(&self) -> bool {
        false
    }
}

/// Constructor input of `authority::ChildAuthority::new`.
#[derive(Clone)]
pub(crate) struct AuthorityParams {
    pub inherited: InheritedAuthority,
    pub driver: Driver,
    pub task_mode: TaskMode,
    /// What the parent declared the child may do beyond reading; `None`: nothing declared.
    pub capabilities: Option<Vec<agent_core::delegation::authority::Capability>>,
    pub home: Option<PathBuf>,
    pub live: Rc<dyn Fn() -> LiveAuthority>,
    /// Active generation's validated child MCP grants (updated on generation bind; Claude only).
    pub child_mcp: Rc<RefCell<ChildMcpGrants>>,
    /// The worker runs its commands in its agent's sandbox without asking (decided at spawn,
    /// the same value its first launch was given).
    pub sandboxed: Option<SandboxedCommands>,
    /// Whether that still holds, read at every judgement: false once the setting is turned off
    /// (and for good, even if it is turned on again) or the worker was narrowed to ask for every
    /// command (`ChildSpec::sandboxed` cleared).
    pub sandbox_live: Rc<dyn Fn() -> bool>,
    /// Whether Claude's command sandbox is known not to run on this system (then every Claude
    /// command asks again).
    pub claude_sandbox_broken: Rc<dyn Fn() -> bool>,
}

// ---- session seam (A implements, B calls) ------------------------------------------------------

pub(crate) enum TurnBoundary<'a> {
    Started { native_turn: Option<&'a str> },
    Ended { state: TurnState },
}

/// Installed in a root or child `ChatSession`. Called on the main thread with no `RefCell` borrow
/// held.
#[derive(Clone)]
pub(crate) struct DelegationLaunchFacts {
    pub generation: ProcessGeneration,
    pub argv: Vec<String>,
    pub physical_cwd: PathBuf,
    pub effective_home: Option<PathBuf>,
    /// Presence only: configuration redirect values may themselves contain secrets.
    pub config_redirect_vars: Vec<String>,
}

pub(crate) trait DelegationHooks {
    fn before_spawn(&self, _facts: DelegationLaunchFacts) -> LocalFuture<Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    /// Immediately before a root prompt can reach its adapter. False holds it unsent while
    /// the supervisor rebinds; children use their separate typed dispatch boundary.
    fn before_root_prompt(&self) -> bool {
        true
    }
    /// Takes the binding staged for exactly this generation. Never blocks, never does I/O.
    /// `None`: no token.
    fn binding(&self, driver: Driver, generation: ProcessGeneration) -> Option<LaunchBinding>;
    /// After a successful spawn: the supervisor keeps `watch` until it reports
    /// `StopPhase::Exited`.
    fn process_started(&self, generation: ProcessGeneration, pid: Option<i32>, watch: ExitWatch);
    /// The binding taken for `generation` will never reach a process: its launch was refused,
    /// failed to spawn, or was stopped first. No exit will ever be observed for it, so what
    /// [`Self::binding`] issued (its token, its overlay file) is released now. Never blocks.
    fn launch_abandoned(&self, _generation: ProcessGeneration) {}
    /// The session closed this generation out (`finish_process`, which also runs for a deliberate
    /// stop). This is NOT an observed exit: kill the token and end runs, but free no process slot
    /// and unlink nothing.
    fn process_stopping(&self, generation: ProcessGeneration);
    /// The session wants to restart this idle generation (new Local settings). True: the stop is
    /// a planned rotation (the token ends, nothing is revoked) and the next start rebinds. False
    /// (the default, and with any delegated work live): the session keeps its process and the
    /// change waits.
    fn suspending(&self, _generation: ProcessGeneration) -> bool {
        false
    }
    /// A root has sub-agents alive or work under way that a restart of its process would cut
    /// (its Local settings then wait). A child never holds one (the default).
    fn holds_restart(&self) -> bool {
        false
    }
    /// The user stopped the turn from inside the session (an approval card's "Stop turn"), not
    /// through the window's Stop, which tells the supervisor itself. A root then hears no more
    /// of its sub-agents' news until the user speaks to it again; a child ignores it (the
    /// default does nothing). Called with no session borrow held.
    fn root_stopped(&self) {}
    /// Every raw provider line, before the adapter. Memory only: never logged, never stored.
    fn line(&self, generation: ProcessGeneration, line: &str, stderr: bool);
    /// Every adapter envelope before masking and persistence.
    fn observed(&self, generation: ProcessGeneration, env: &Envelope);
    fn turn(&self, generation: ProcessGeneration, boundary: TurnBoundary<'_>);
    fn mode_changed(&self, effective: Mode);
}

/// A child's publication boundary; replaces `store.append_event` in `Inner::emit` for that
/// session.
pub(crate) trait ChildPublish {
    fn publish(&self, generation: ProcessGeneration, env: Envelope) -> Option<Envelope>;
    fn persist(&self, thread: &str, provider: Option<&str>, env: &Envelope);
    /// The run the worker is in now, for what is persisted only once it has been prepared.
    fn scope(&self) -> Option<Scope> {
        None
    }
    /// [`Self::persist`] for an event that belongs to `scope`, the run it came in, though
    /// another may have begun since (an image stored off the main thread).
    fn persist_in(&self, _scope: &Scope, thread: &str, provider: Option<&str>, env: &Envelope) {
        self.persist(thread, provider, env);
    }
    fn cancel_generation(&self, generation: ProcessGeneration);
}

pub(crate) struct ChildPolicy {
    pub gate: Rc<dyn ApprovalGate>,
    pub publish: Rc<dyn ChildPublish>,
    /// The fixed task mode; `set_mode` never widens past it and never enters Bypass.
    pub mode: Mode,
    /// The worker runs its commands in its agent's sandbox without asking (Codex: the adapter
    /// requests `on-request`).
    pub sandboxed: Option<ChildSandbox>,
}

/// A child's sandboxed commands, and whether they still hold.
#[derive(Clone)]
pub(crate) struct ChildSandbox {
    pub commands: SandboxedCommands,
    /// Read before every start and every command the session sends its agent: once false, the
    /// adapter's sandbox is withdrawn for good (Codex then requests the ordinary policy, which
    /// asks for every command, from its next turn).
    pub live: Rc<dyn Fn() -> bool>,
    /// Called once, as the session withdraws the adapter's sandbox (before the start or command
    /// that follows): the worker's read-back then expects its later turns to ask.
    pub withdrawn: Rc<dyn Fn()>,
}

#[derive(Default)]
pub(crate) struct SessionOptions {
    pub hooks: Option<Rc<dyn DelegationHooks>>,
    pub child: Option<ChildPolicy>,
    /// The last persisted generation. A reopened session must not reuse generation one.
    pub generation_base: ProcessGeneration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InputSource {
    /// Claude's inert read-back turn.
    Bootstrap,
    /// The spawn's task.
    Task,
    Message {
        id: MessageId,
        kind: MessageKind,
        direction: Direction,
    },
}

/// One execution-driving delivery, already reserved durably and checked against the current authority by the caller.
#[derive(Debug, Clone)]
pub(crate) struct DelegatedInput {
    pub operation: OperationId,
    pub epoch: AuthorityEpoch,
    pub source: InputSource,
    pub from: WorkerId,
    pub from_label: String,
    /// The scrubbed canonical text. Labelled by the session as delegated data.
    pub text: String,
    /// `StartTurn`, `WriteLive` or `SteerNow` only. `QueueNextTurn` is the supervisor's.
    pub plan: DeliveryPlan,
    /// Correlates the adapter's `ControlResult` for a Codex steer.
    pub tag: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DelegatedOutcome {
    /// Claude live user line queued to stdin.
    Written,
    /// Codex strict steer sent; its outcome arrives as `ControlResult { request = tag }`.
    SteerSent {
        tag: String,
    },
    TurnStarted,
    Refused(ErrorCode),
}

// ---- UI and closing --------------------------------------------

/// A worker event subscriber, held weakly by the supervisor.
pub(crate) trait WorkerSubscriber {
    fn scoped(&self, env: &ScopedEnvelope);
    /// A live event whose store transaction committed at this sequence.
    fn committed(&self, env: &ScopedEnvelope, _seq: i64) {
        self.scoped(env);
    }
    /// Persisted history must not trigger live effects such as taking a new diff baseline.
    fn replayed(&self, env: &ScopedEnvelope) {
        self.scoped(env);
    }
    /// All of the history has been replayed: what it left open and nothing alive will finish
    /// can now be settled.
    fn replay_finished(&self) {}
    fn registry(&self, root_thread: &str, workers: &[WorkerSummary]);
    /// `from` just sent `to` a task or a message: one of them started the other. Said once, as it
    /// is accepted, and never for history.
    fn spoke(&self, _from: &WorkerId, _to: &WorkerId) {}
}

/// One supervised process the closing window must see exit.
pub(crate) struct ChildStop {
    pub agent: String,
    pub title: String,
    pub watch: ExitWatch,
}
