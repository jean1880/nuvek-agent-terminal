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

/// A future on the GTK main context.
pub(crate) type LocalFuture<T> = Pin<Box<dyn Future<Output = T>>>;

/// One IPC connection, unique for the app's life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct ConnId(pub u64);

/// Whether a principal is a user's root session or a supervised child.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Role {
    Root,
    Child,
}

/// A `$XDG_RUNTIME_DIR/agent-terminal` directory proven real, 0700 and owned by this uid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeDir(PathBuf);

impl RuntimeDir {
    /// Only `rundir::verified()` and tests call this.
    pub(crate) fn from_verified(path: PathBuf) -> Self {
        Self(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

/// What one process start of a session receives.
#[derive(Clone, Default)]
pub(crate) struct LaunchBinding {
    pub open: Option<DelegationBinding>,
    pub env: Vec<(String, String)>,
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

/// Where a Claude child's inherited MCP servers are read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InheritMcpSource {
    pub claude_json: Option<PathBuf>,
    pub worker_dir: PathBuf,
    pub root_dir: String,
    pub repo_root: Option<PathBuf>,
}

/// The input of `launch::prepare_binding`.
#[derive(Debug, Clone)]
pub(crate) struct BindingRequest {
    pub driver: Driver,
    pub role: Role,
    pub worker: WorkerId,
    pub generation: ProcessGeneration,
    pub task_mode: Option<TaskMode>,
    pub app_pid: u32,
    pub bridge_command: PathBuf,
    pub endpoint: PathBuf,
    pub instance: InstanceNonce,
    pub rundir: RuntimeDir,
    pub mcp_folder: Option<String>,
    pub child_mcp: ChildMcpGrants,
    pub inherit_mcp: Option<InheritMcpSource>,
    pub sandboxed: Option<SandboxedCommands>,
    pub files_only: bool,
}

/// A fully prepared, immutable binding.
#[derive(Debug, Clone)]
pub(crate) struct PreparedBinding {
    pub worker: WorkerId,
    pub generation: ProcessGeneration,
    pub token: CapabilityToken,
    pub launch: LaunchBinding,
    pub overlay: Option<PathBuf>,
    pub child_mcp: ChildMcpGrants,
    pub notices: Vec<String>,
}

/// A child profile resolved for launch.
#[derive(Clone)]
pub(crate) struct ResolvedChild {
    pub program: String,
    pub extra_args: Vec<String>,
    pub env: AgentEnv,
    pub default_model: Option<String>,
    pub default_effort: Option<String>,
    pub source: Option<crate::model_catalog::ServerSource>,
    pub free: bool,
    pub local_context: Option<agent_core::local_context::LocalLaunchContext>,
}

/// The peer of a Unix connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct PeerFacts {
    pub pid: Option<u32>,
}

/// What the IPC server asks of the supervisor.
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
    /// Handles the loss of a connection.
    fn closed(&self, conn: ConnId);
}

/// A source of `/proc` facts for L3 and the census.
pub(crate) trait ProcFacts {
    fn stat(&self, pid: u32) -> Option<String>;
    fn exe_id(&self, pid: u32) -> Option<(u64, u64)>;
    fn cmdline(&self, pid: u32) -> Option<Vec<u8>>;
    fn children_of(&self, ppid: u32) -> Vec<u32>;
}

/// What a provider tool call does, provider by provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Effect {
    Read,
    Edit,
    Exec,
    Network,
    Delegate,
    Mcp { own: bool },
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GateVerdict {
    Defer,
    AskOnly { reason: String },
    Deny { reason: String },
    Allow { reason: String },
}

/// The supervisor's live view of a child's authority, read on every judgement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LiveAuthority {
    pub valid: bool,
    pub bootstrap: bool,
    pub parent_mode: Mode,
    pub root_bypass: bool,
}

/// Inherited authority, applied before every auto-allow path.
pub(crate) trait ApprovalGate {
    fn judge(&self, tool: &str, input: &Value, cwd: Option<&str>) -> GateVerdict;
    /// Whether a session or Always rule may match `action` in this child.
    fn rule_may_apply(&self, action: &crate::always_allow::Action, cwd: Option<&str>) -> bool;
    /// Whether the root thread is in dangerous permissive mode now.
    fn root_bypass(&self) -> bool {
        false
    }
}

/// The constructor input of `authority::ChildAuthority::new`.
#[derive(Clone)]
pub(crate) struct AuthorityParams {
    pub inherited: InheritedAuthority,
    pub driver: Driver,
    pub task_mode: TaskMode,
    pub capabilities: Option<Vec<agent_core::delegation::authority::Capability>>,
    pub home: Option<PathBuf>,
    pub live: Rc<dyn Fn() -> LiveAuthority>,
    pub child_mcp: Rc<RefCell<ChildMcpGrants>>,
    pub sandboxed: Option<SandboxedCommands>,
    pub files_only: bool,
    pub sandbox_live: Rc<dyn Fn() -> bool>,
    pub claude_sandbox_broken: Rc<dyn Fn() -> bool>,
}

pub(crate) enum TurnBoundary<'a> {
    Started { native_turn: Option<&'a str> },
    Ended { state: TurnState },
}

/// Installed in a root or child `ChatSession`.
#[derive(Clone)]
pub(crate) struct DelegationLaunchFacts {
    pub generation: ProcessGeneration,
    pub argv: Vec<String>,
    pub physical_cwd: PathBuf,
    pub effective_home: Option<PathBuf>,
    pub config_redirect_vars: Vec<String>,
}

pub(crate) trait DelegationHooks {
    fn before_spawn(&self, _facts: DelegationLaunchFacts) -> LocalFuture<Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    /// Immediately before a root prompt can reach its adapter.
    fn before_root_prompt(&self) -> bool {
        true
    }
    /// Takes the binding staged for exactly this generation.
    fn binding(&self, driver: Driver, generation: ProcessGeneration) -> Option<LaunchBinding>;
    /// Handles a successful spawn.
    fn process_started(&self, generation: ProcessGeneration, pid: Option<i32>, watch: ExitWatch);
    /// The binding taken for `generation` will.
    fn launch_abandoned(&self, _generation: ProcessGeneration) {}
    /// The session closed this generation out.
    fn process_stopping(&self, generation: ProcessGeneration);
    /// The session wants to restart this idle generation.
    fn suspending(&self, _generation: ProcessGeneration) -> bool {
        false
    }
    /// A root has sub-agents alive or work under way that a restart of its process would cut.
    fn holds_restart(&self) -> bool {
        false
    }
    /// The user stopped the turn from inside the session.
    fn root_stopped(&self) {}
    /// Every raw provider line, before the adapter.
    fn line(&self, generation: ProcessGeneration, line: &str, stderr: bool);
    /// Every adapter envelope before masking and persistence.
    fn observed(&self, generation: ProcessGeneration, env: &Envelope);
    fn turn(&self, generation: ProcessGeneration, boundary: TurnBoundary<'_>);
    fn mode_changed(&self, effective: Mode);
}

/// A child's publication boundary.
pub(crate) trait ChildPublish {
    fn publish(&self, generation: ProcessGeneration, env: Envelope) -> Option<Envelope>;
    fn persist(&self, thread: &str, provider: Option<&str>, env: &Envelope);
    /// The run the worker is in now, for what is persisted only once it has been prepared.
    fn scope(&self) -> Option<Scope> {
        None
    }
    /// Persists an event that belongs to `scope`.
    fn persist_in(&self, _scope: &Scope, thread: &str, provider: Option<&str>, env: &Envelope) {
        self.persist(thread, provider, env);
    }
    fn cancel_generation(&self, generation: ProcessGeneration);
}

pub(crate) struct ChildPolicy {
    pub gate: Rc<dyn ApprovalGate>,
    pub publish: Rc<dyn ChildPublish>,
    pub mode: Mode,
    pub sandboxed: Option<ChildSandbox>,
}

/// A child's sandboxed commands, and whether they still hold.
#[derive(Clone)]
pub(crate) struct ChildSandbox {
    pub commands: SandboxedCommands,
    pub live: Rc<dyn Fn() -> bool>,
    pub withdrawn: Rc<dyn Fn()>,
}

#[derive(Default)]
pub(crate) struct SessionOptions {
    pub hooks: Option<Rc<dyn DelegationHooks>>,
    pub child: Option<ChildPolicy>,
    pub generation_base: ProcessGeneration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InputSource {
    Bootstrap,
    Task,
    Message {
        id: MessageId,
        kind: MessageKind,
        direction: Direction,
    },
    Wake {
        notice: String,
        seq: u64,
        moves: u64,
    },
}

/// One execution-driving delivery, already reserved and checked.
#[derive(Debug, Clone)]
pub(crate) struct DelegatedInput {
    pub operation: OperationId,
    pub epoch: AuthorityEpoch,
    pub source: InputSource,
    pub from: WorkerId,
    pub from_label: String,
    pub text: String,
    pub plan: DeliveryPlan,
    pub tag: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DelegatedOutcome {
    Written,
    SteerSent { tag: String },
    TurnStarted,
    Refused(ErrorCode),
}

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
    /// All of the history has been replayed.
    fn replay_finished(&self) {}
    fn registry(&self, root_thread: &str, workers: &[WorkerSummary]);
    /// Records that `from` just sent `to` a task or a message.
    fn spoke(&self, _from: &WorkerId, _to: &WorkerId) {}
}

/// One supervised process the closing window must see exit.
pub(crate) struct ChildStop {
    pub agent: String,
    pub title: String,
    pub watch: ExitWatch,
}
