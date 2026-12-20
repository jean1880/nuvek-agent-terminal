//! Canonical, provider-neutral event stream.
//!
//! Every adapter turns its agent's native frames into [`Envelope`]s. The UI, the store and the
//! handoff logic only ever see these types, never a native frame (which is kept in `raw` for the
//! debug view and for re-mapping after an adapter fix).
//!
//! Shape follows T3 Code's `providerRuntime.ts` (MIT, Copyright (c) 2026 T3 Tools Inc.), cut down
//! to the events agent-terminal renders.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::delegation::identity::ValueProvenance;
use crate::delegation::ids::{MessageId, OperationId, ProfileId, RunId, WorkerId};
use crate::delegation::mailbox::{DeliveryState, Direction, MessageKind};
use crate::delegation::wire::{Controls, DelegationStatus};

/// One canonical event plus the ids it belongs to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    /// Transcript item this event belongs to (assistant message, tool call, …), when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    /// Approval / question / control request this event belongs to, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<String>,
    pub event: Event,
    /// The native frame, verbatim. Must be scrubbed (`redact`) before it is persisted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<Value>,
    /// When the event happened (epoch milliseconds) by its source's own clock: only an imported
    /// history sets it, for the store to date its row by. Never serialized.
    #[serde(skip)]
    pub at: Option<i64>,
}

impl Envelope {
    pub fn new(event: Event) -> Self {
        Self {
            item: None,
            request: None,
            event,
            raw: None,
            at: None,
        }
    }
    pub fn item(mut self, id: impl Into<String>) -> Self {
        self.item = Some(id.into());
        self
    }
    pub fn request(mut self, id: impl Into<String>) -> Self {
        self.request = Some(id.into());
        self
    }
    pub fn raw(mut self, raw: Value) -> Self {
        self.raw = Some(raw);
        self
    }

    /// [`Event::ItemStarted`] for item `id`.
    pub fn item_started(
        id: impl Into<String>,
        kind: ItemKind,
        title: impl Into<String>,
        input: Option<Value>,
        parent: Option<&str>,
    ) -> Self {
        Self::new(Event::ItemStarted {
            kind,
            title: title.into(),
            input,
            parent: parent.map(str::to_owned),
        })
        .item(id)
    }

    /// [`Event::ItemCompleted`] for item `id`.
    pub fn item_completed(
        id: impl Into<String>,
        status: ItemStatus,
        output: Option<&str>,
        error: Option<&str>,
    ) -> Self {
        Self::new(Event::ItemCompleted {
            status,
            output: output.map(str::to_owned),
            error: error.map(str::to_owned),
        })
        .item(id)
    }

    /// [`Event::ContentDelta`] for item `id`.
    pub fn delta(id: impl Into<String>, stream: StreamKind, text: impl Into<String>) -> Self {
        Self::new(Event::ContentDelta {
            stream,
            text: text.into(),
        })
        .item(id)
    }

    /// [`Event::ContentSnapshot`] for item `id`.
    pub fn snapshot(id: impl Into<String>, stream: StreamKind, text: impl Into<String>) -> Self {
        Self::new(Event::ContentSnapshot {
            stream,
            text: text.into(),
        })
        .item(id)
    }

    /// [`Event::TurnCompleted`] with no usage or cost.
    pub fn turn_completed(state: TurnState, error: Option<&str>) -> Self {
        Self::new(Event::TurnCompleted {
            state,
            usage: None,
            cost_usd: None,
            error: error.map(str::to_owned),
            model: None,
            billing: None,
        })
    }
}

/// The most paths an [`Event::TurnChanges`] names.
pub const TURN_CHANGES_PATHS: usize = 8;

/// What an [`Event::TurnChanges`] says: `Changed 3 files (+40 −12)`, or that nothing changed.
pub fn turn_changes_text(files: u32, added: u64, deleted: u64) -> String {
    match files {
        0 => "No file changes in this turn".to_owned(),
        1 => format!("Changed 1 file (+{added} −{deleted})"),
        n => format!("Changed {n} files (+{added} −{deleted})"),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// The agent process is up and has a native session/conversation id.
    SessionStarted {
        native_id: String,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        cwd: Option<String>,
    },
    /// The agent process exited. `expected` is true after a requested interrupt/close.
    SessionExited {
        code: Option<i32>,
        expected: bool,
    },
    /// Full replacement of the agent's slash commands / skills (typeahead source).
    CommandsChanged {
        commands: Vec<AgentCommand>,
    },
    /// A turn began (Claude re-emits init per turn: `model` is authoritative).
    TurnStarted {
        #[serde(default)]
        model: Option<String>,
    },
    TurnCompleted {
        state: TurnState,
        #[serde(default)]
        usage: Option<Usage>,
        #[serde(default)]
        cost_usd: Option<f64>,
        #[serde(default)]
        error: Option<String>,
        /// The model the turn ran on, stamped by the session when the turn ends; `None` in a
        /// turn stored before turns carried it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// How the turn was paid for, stamped by the session from the profile and account it ran
        /// on, so a profile changed later does not relabel it; `None` when it is not known (and
        /// in a turn stored before turns carried it).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        billing: Option<crate::spend::Billing>,
    },
    /// A transcript item opened (`Envelope::item` is its id).
    ItemStarted {
        kind: ItemKind,
        title: String,
        #[serde(default)]
        input: Option<Value>,
        /// Parent tool-use id for subagent nesting.
        #[serde(default)]
        parent: Option<String>,
    },
    /// Streaming text appended to an item.
    ContentDelta {
        stream: StreamKind,
        text: String,
    },
    /// Authoritative full text of an item (replaces accumulated deltas; dedup by item id).
    ContentSnapshot {
        stream: StreamKind,
        text: String,
    },
    ItemCompleted {
        status: ItemStatus,
        #[serde(default)]
        output: Option<String>,
        #[serde(default)]
        error: Option<String>,
    },
    /// Images an item shows (`Envelope::item` is its id): a tool's result, a `show_image` call or
    /// a reply's local images, by content address. Persisted; the bytes are in the app's blob
    /// store, never in the event.
    Attachments {
        refs: Vec<crate::attachment::AttachmentRef>,
    },
    /// One image an adapter found in a tool's result, as the agent gave it. Transient: the app
    /// stores it and replaces it with [`Event::Attachments`] before the event reaches the view or
    /// the store, which refuses it. Never redacted (base64 is not text, and would be mangled).
    ToolImage {
        image: crate::attachment::ToolImageSource,
    },
    /// The state of a reasoning item (`Envelope::item` is its id; its text still arrives as
    /// [`StreamKind::Reasoning`] content). Every agent's reasoning is one block in one of
    /// [`ReasoningState`]'s states; `label` says what the model shares (Claude and agy: its
    /// thinking; Codex: a summary of it).
    Reasoning {
        state: ReasoningState,
        #[serde(default)]
        label: ReasoningLabel,
    },
    PlanUpdated {
        steps: Vec<PlanStep>,
    },
    /// The agent wants permission to run a tool (`Envelope::request` is the id to answer).
    ApprovalRequested {
        tool: String,
        #[serde(default)]
        title: Option<String>,
        input: Value,
        #[serde(default)]
        reason: Option<String>,
        options: Vec<Decision>,
        response: ResponseCapability,
        /// The card's note on its remembering buttons, shown as written: what "Allow for
        /// session" keeps when it is wider than this call, and what "Always allow" would save
        /// (the command line and its folder, a path, an MCP tool), so the user can judge how
        /// broad each is before choosing it. Set by the app's gate; `None` from the adapters.
        #[serde(default)]
        remembers: Option<String>,
    },
    ApprovalResolved {
        decision: Decision,
    },
    /// The approval can no longer be answered (the process that asked has exited).
    ApprovalExpired,
    /// The questions were answered or withdrawn; the UI closes the card.
    QuestionResolved {
        answered: bool,
    },
    /// The session's permission mode changed (reply to a mode switch, or agent-initiated).
    ModeChanged {
        mode: crate::adapter::Mode,
    },
    /// The next turn's mode was selected, while the active turn retains its original policy.
    ModeChangeDeferred {
        requested: crate::adapter::Mode,
        effective: crate::adapter::Mode,
    },
    /// The agent runs in dangerous permissive mode because it cannot ask before acting (agy), whatever mode the user chose (`reason`: why); `None` when that
    /// ended. Never the user's choice: the chosen mode is kept and shown again once it lifts.
    PermissionsForced {
        #[serde(default)]
        reason: Option<String>,
    },
    /// Structured questions (Claude AskUserQuestion, Codex `requestUserInput`), or questions the
    /// app found in a finished reply ([`QuestionSource::Reply`]).
    QuestionRequested {
        questions: Vec<Question>,
        /// Who asked. A reply question is answered with a new prompt, not over the protocol.
        #[serde(default)]
        source: QuestionSource,
    },
    /// A tool server asks the user to fill in a form or open a link (Codex
    /// `mcpServer/elicitation/request`). `Envelope::request` is the id to answer with
    /// [`crate::adapter::Command::SubmitForm`].
    FormRequested {
        /// The MCP server asking, as the agent names it.
        server: String,
        message: String,
        form: crate::form::Form,
    },
    /// The form was answered or withdrawn; the UI closes the card.
    FormResolved {
        action: crate::form::FormAction,
    },
    /// Context-window occupancy for the gauge.
    UsageUpdated {
        used: u64,
        #[serde(default)]
        max: Option<u64>,
        #[serde(default)]
        auto_compact_at: Option<u64>,
        /// The app worked the figures out rather than the agent reporting them (the Local
        /// agent: `max` is the profile's configured budget, and `used` the server's prompt
        /// tokens or the planner's estimate). An older stored event reads as reported.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        estimated: bool,
    },
    Compacted {
        manual: bool,
        before: u64,
        #[serde(default)]
        after: Option<u64>,
    },
    /// Account and plan-quota snapshot for the usage indicator. Claude sends one every turn
    /// (`rate_limit_event.unifiedWindows`); agy and Codex are refreshed after each turn.
    /// `account: None` means "unchanged", not "signed out".
    QuotaUpdated {
        #[serde(default)]
        account: Option<Account>,
        windows: Vec<QuotaWindow>,
    },
    /// What a plan's extra usage (credits bought past the plan's windows: real money) stands at
    /// this month, as Claude reports it (`rate_limits.extra_usage`).
    ExtraUsageUpdated {
        extra: ExtraUsage,
    },
    /// Provider quota refusal. `resets_at` is epoch seconds (Claude) or RFC 3339 (agy).
    RateLimited {
        #[serde(default)]
        resets_at: Option<String>,
        #[serde(default)]
        detail: Option<Value>,
    },
    ModelChanged {
        model: String,
    },
    /// A selection is waiting for backend acceptance; it is not yet the running model.
    ModelChangeRequested {
        model: String,
    },
    /// The backend refused a requested selection. Keep the last accepted model.
    ModelChangeFailed {
        model: String,
        message: String,
    },
    /// The model a sub-agent actually runs on, as its provider reports it (`Envelope::item` is the
    /// sub-agent's item). Sent once it is known and again only when it changes. Claude only (the
    /// sub-agent's own messages, or its result's `resolvedModel`). An older build reads it as
    /// [`Event::Unknown`].
    SubagentModel {
        model: String,
    },
    /// Full replacement of the agent's running background tasks (sub-agents, shell commands);
    /// empty once the last one ends. A thread with any is still working after its turn ended.
    /// Claude only (`background_tasks_changed`).
    BackgroundTasks {
        tasks: Vec<BackgroundTask>,
    },
    /// Full registry of known provider workers, including finished and explicitly closed ones.
    /// `waiting_for` names workers an open, explicit wait operation currently targets; it is
    /// independent of whether the main turn remains open. Call completion is not worker closure.
    WorkersUpdated {
        #[serde(default)]
        workers: Vec<WorkerSnapshot>,
        #[serde(default)]
        waiting_for: Vec<String>,
    },
    /// Text the CLI produced itself (local slash command output, synthetic messages).
    Notice {
        text: String,
    },
    /// What a finished turn changed in the thread's repository, read by the app from the
    /// working tree before and after it (so edits made through a shell count too). Zero `files`:
    /// the turn changed nothing. `paths` holds at most [`TURN_CHANGES_PATHS`] of them. Read
    /// after the turn ends, it may arrive after the next turn's items: `after` is the turn's last
    /// top-level item, so it is shown at the end of its own turn.
    TurnChanges {
        files: u32,
        added: u64,
        deleted: u64,
        #[serde(default)]
        paths: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
    },
    /// A message between delegated workers. Delegated data: never a `UserMessage` item.
    DelegatedMessage {
        message_id: MessageId,
        direction: Direction,
        kind: MessageKind,
        from: WorkerId,
        to: WorkerId,
        #[serde(default)]
        reply_to: Option<MessageId>,
        text: String,
        delivery: DeliveryState,
    },
    /// An attested native call card (`Envelope::item`) started this worker.
    WorkerLinked {
        worker_id: WorkerId,
        operation_id: OperationId,
    },
    /// The mode the user chose for the thread, which the running mode can differ from (agy without
    /// its hook cannot ask). Stored so a reopened thread, on whichever agent, starts from the
    /// user's choice rather than that agent's profile default. Never shown.
    ModeChosen {
        mode: crate::adapter::Mode,
    },
    /// The app handed this thread's history to a new agent session (a switch, a fork). Stored so
    /// the handoff survives a restart: it is pending until a turn completes after it. Never shown.
    HandoffSeeded {
        /// The fenced, redacted history (`handoff_budget::render_history`).
        summary: String,
        /// The fence the summary uses; the prompt's user marker must use it too.
        fence: String,
        carried: usize,
        total: usize,
        /// Delivery is stored explicitly: only a later `HandoffSeeded` carrying nothing (written
        /// once the turn that carried it completed, or when a switch is rolled back) spends it, never
        /// a completed turn alone (Claude's prompt-less init turn carries nothing). `false` for a
        /// history written before this existed, where a completed turn still counts. Older builds
        /// ignore the field.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        acknowledged: bool,
    },
    /// Reply to a control request (`Envelope::request` is the request id). Exactly one of
    /// `ok` / `error` is set; a successful reply with no payload is `ok: Some(Value::Null)`.
    ControlResult {
        #[serde(default)]
        ok: Option<Value>,
        #[serde(default)]
        error: Option<String>,
    },
    Error {
        message: String,
    },
    /// A native frame this adapter does not map (kept in `raw`; never aborts the stream).
    /// Also what an older build reads for an event type a newer build stored.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnState {
    Completed,
    Interrupted,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    UserMessage,
    AssistantMessage,
    Reasoning,
    Command,
    FileChange,
    FileRead,
    McpTool,
    WebSearch,
    Subagent,
    Tool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamKind {
    Assistant,
    Reasoning,
    ToolInput,
    ToolOutput,
}

/// Where a reasoning block is in its life ([`Event::Reasoning`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningState {
    /// Text is arriving as the model thinks (Claude `thinking_delta`, Codex summary deltas).
    Streaming,
    /// The whole block is in: streamed and closed, or delivered in one piece (agy reads it from
    /// its transcript; it is never streamed for show).
    Complete,
    /// Shown from stored history, not from the live agent. Set by the view on replay; an
    /// adapter never emits it.
    Replayed,
    /// The model reasoned but did not share it (a signature-only or redacted block, or a CLI
    /// that refused the option that shares it).
    Unavailable,
    /// A state from a newer build.
    #[serde(other)]
    Unknown,
}

/// What a reasoning block holds, which sets its wording.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningLabel {
    /// A summary of its reasoning (Codex reasoning summaries).
    Summary,
    /// The model's own thinking (Claude, agy); also what a label from a newer build reads as.
    #[default]
    #[serde(other)]
    Thinking,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    Completed,
    Failed,
    Declined,
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    AllowForSession,
    /// Allow, and remember it beyond this session: Claude writes its own suggested rules to the
    /// project's `.claude/settings.local.json`; agy's exact-match rule is kept by the app per
    /// workspace. Offered only where such a rule exists; Codex never offers it.
    AllowAlways,
    Deny,
    Cancel,
}

/// Whether an approval can still be answered (approval callbacks die with the process).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseCapability {
    /// Answer over the live session (Claude `control_response`, Codex or the Local runner).
    Live,
    /// The process that asked is gone; the request is shown as expired.
    Expired,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanStep {
    pub text: String,
    pub status: StepStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    InProgress,
    Completed,
}

/// Where a question card came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionSource {
    /// The app found a question with choices at the end of the agent's finished reply; the
    /// chosen answer is sent as the next prompt.
    Reply,
    /// The agent asked through its question tool; the answer goes back over the protocol. Also
    /// what a source from a newer build reads as.
    #[default]
    #[serde(other)]
    Agent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Question {
    pub id: String,
    pub header: String,
    pub question: String,
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub multi_select: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    #[serde(default)]
    pub description: Option<String>,
    /// What choosing this option would show: a mockup, a code sample or an outline, as plain
    /// monospace text. Stored events from builds that did not read it load as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

/// Normalised turn usage: input includes cache reads and writes, output includes reasoning.
/// A count the agent gave no number for is `None`, never zero.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

impl Usage {
    /// Adds what `other` reports. A count neither side reports stays `None`.
    pub fn add(&mut self, other: &Usage) {
        let sum = |a: &mut Option<u64>, b: Option<u64>| {
            *a = match (*a, b) {
                (Some(x), Some(y)) => Some(x.saturating_add(y)),
                (x, y) => x.or(y),
            };
        };
        sum(&mut self.input_tokens, other.input_tokens);
        sum(&mut self.output_tokens, other.output_tokens);
        sum(&mut self.cached_input_tokens, other.cached_input_tokens);
        sum(&mut self.reasoning_tokens, other.reasoning_tokens);
    }

    /// Whether any count is above zero.
    pub fn counts_any(&self) -> bool {
        [
            self.input_tokens,
            self.output_tokens,
            self.cached_input_tokens,
            self.reasoning_tokens,
        ]
        .iter()
        .any(|n| n.is_some_and(|n| n > 0))
    }
}

/// Who an agent is signed in as. Shown in the UI only; never logged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    /// Email or account name.
    pub label: String,
    /// Plan or tier, e.g. "Claude Pro".
    #[serde(default)]
    pub plan: Option<String>,
    /// Who serves the quota, e.g. "firstParty", "Google".
    #[serde(default)]
    pub provider: Option<String>,
}

/// One plan-quota window, e.g. "5-hour" at 7 % or Antigravity's "Gemini Models / Weekly".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaWindow {
    /// Model group sharing the window (agy: "Gemini Models"); `None` when the plan has one.
    #[serde(default)]
    pub group: Option<String>,
    /// Short window name: "5-hour", "Weekly", "Weekly (Fable)".
    pub label: String,
    /// Used share, 0.0–1.0 (agy reports remaining; adapters convert).
    pub used: f64,
    /// RFC 3339 reset time, when known.
    #[serde(default)]
    pub resets_at: Option<String>,
}

/// A plan's extra usage this month ([`Event::ExtraUsageUpdated`]), in the account's currency's
/// major units (dollars, not cents).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtraUsage {
    /// Extra usage is switched on for the account: turns past the plan's windows are billed.
    pub enabled: bool,
    /// What was spent on it this month.
    pub used: f64,
    /// The monthly cap the account set, when it has one.
    #[serde(default)]
    pub limit: Option<f64>,
    /// ISO 4217 code ("USD", "CAD"); `None` when not reported.
    #[serde(default)]
    pub currency: Option<String>,
}

/// One running background task ([`Event::BackgroundTasks`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundTask {
    /// The agent's task id (Claude `task_id`).
    pub id: String,
    #[serde(default)]
    pub kind: BackgroundTaskKind,
    #[serde(default)]
    pub description: Option<String>,
    /// The tool call that started it, once known (Claude names it in `task_started`, which may
    /// arrive after the list first shows the task).
    #[serde(default)]
    pub tool_use_id: Option<String>,
}

/// Provider-reported identity and last known state of a worker (not a collaboration tool call).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerSnapshot {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(default)]
    pub state: WorkerState,
    /// Latest reported activity or result; absence is unknown, never inferred from silence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,
    /// A worker agent-terminal supervises or links (cross-agent delegation). `None` for a
    /// provider's own worker, and for every snapshot a v3 build stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation: Option<WorkerDelegation>,
}

/// What delegation knows about a worker (`WorkerSummary`, cut to what the thread
/// view shows).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerDelegation {
    pub worker_id: WorkerId,
    pub origin: WorkerOrigin,
    pub driver: crate::adapter::Driver,
    #[serde(default)]
    pub profile_id: Option<ProfileId>,
    #[serde(default)]
    pub parent: Option<WorkerId>,
    #[serde(default)]
    pub run: Option<RunId>,
    pub depth: u8,
    pub model: ValueProvenance,
    pub effort: ValueProvenance,
    pub controls: Controls,
    pub status: DelegationStatus,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerState {
    Starting,
    Running,
    Waiting,
    Completed,
    Failed,
    Stopped,
    /// Explicit shutdown/closed signal; a completed task leaves its worker open.
    Closed,
    /// A stop was requested and its outcome is not in yet (delegation: a cancel or revocation
    /// interrupted the run). Older builds read it as `Unknown`.
    Stopping,
    #[default]
    #[serde(other)]
    Unknown,
}

impl WorkerState {
    /// Every state, in declaration order (the store's CHECK list is compared with it).
    pub const ALL: [WorkerState; 9] = [
        WorkerState::Starting,
        WorkerState::Running,
        WorkerState::Waiting,
        WorkerState::Completed,
        WorkerState::Failed,
        WorkerState::Stopped,
        WorkerState::Closed,
        WorkerState::Stopping,
        WorkerState::Unknown,
    ];

    /// Whether the worker may still be doing work: only an observed exit ends one, so a stop
    /// in progress still counts.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Running | Self::Waiting | Self::Stopping
        )
    }
}

/// Where a worker came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerOrigin {
    /// The user's own session.
    Root,
    /// A provider's own sub-agent, shown but not limited by agent-terminal.
    Native,
    /// Started through `cross_agent_spawn`.
    Supervised,
}

impl WorkerOrigin {
    /// Every origin, in declaration order (the store's CHECK list is compared with it).
    pub const ALL: [WorkerOrigin; 3] = [
        WorkerOrigin::Root,
        WorkerOrigin::Native,
        WorkerOrigin::Supervised,
    ];
}

/// What a background task runs. A kind this build does not know decodes as `Other`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundTaskKind {
    /// A sub-agent (Claude `local_agent`).
    Agent,
    /// A shell command (Claude `local_bash`, `bash`).
    Shell,
    #[default]
    #[serde(other)]
    Other,
}

/// A command or skill the agent itself offers (typeahead "agent" and "skill" providers).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCommand {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub argument_hint: Option<String>,
    pub kind: AgentCommandKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentCommandKind {
    /// Expanded by the agent only at the start of a message.
    Command,
    /// A skill, mentionable anywhere.
    Skill,
    /// Bound to the agent's own terminal UI: never offered (Claude `terminal_slash_commands`).
    TerminalOnly,
    /// Answered by the CLI outside a session (agy `-p /model`); the adapter must not forward it.
    SideCommand,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stored question from a build that did not read previews loads with none, and an option
    /// with none writes no `preview` key, so such a build can still read what a newer one stored.
    #[test]
    fn a_stored_option_without_a_preview_loads_with_none() {
        let old = r#"{"label":"A","description":"first"}"#;
        let opt: QuestionOption = serde_json::from_str(old).expect("old option");
        assert_eq!(opt.preview, None);
        assert_eq!(opt.description.as_deref(), Some("first"));
        let bare: QuestionOption = serde_json::from_str(r#"{"label":"B"}"#).expect("bare");
        assert_eq!((bare.description, bare.preview), (None, None));

        let json = serde_json::to_string(&QuestionOption {
            label: "A".into(),
            description: None,
            preview: None,
        })
        .expect("json");
        assert!(!json.contains("preview"), "{json}");
        let shown = QuestionOption {
            label: "A".into(),
            description: None,
            preview: Some("┌──┐\n└──┘".into()),
        };
        let round: QuestionOption =
            serde_json::from_str(&serde_json::to_string(&shown).expect("json")).expect("back");
        assert_eq!(round, shown);
    }

    /// A stored `Answer` command from before annotations reads as having none.
    #[test]
    fn an_answer_command_without_annotations_loads_with_none() {
        let old = r#"{"type":"answer","request":"r1","answers":{"Q?":"A"}}"#;
        let command: crate::adapter::Command = serde_json::from_str(old).expect("old command");
        assert!(matches!(
            command,
            crate::adapter::Command::Answer {
                annotations: None,
                ..
            }
        ));
    }

    /// `WorkerState::ALL` and `WorkerOrigin::ALL` are hand-maintained: `next` has no wildcard, so
    /// a new variant does not compile until it is walked, and the walk must equal `ALL`.
    #[test]
    fn worker_state_and_origin_all_are_exhaustive() {
        fn next_state(s: WorkerState) -> Option<WorkerState> {
            use WorkerState::*;
            match s {
                Starting => Some(Running),
                Running => Some(Waiting),
                Waiting => Some(Completed),
                Completed => Some(Failed),
                Failed => Some(Stopped),
                Stopped => Some(Closed),
                Closed => Some(Stopping),
                Stopping => Some(Unknown),
                Unknown => None,
            }
        }
        fn next_origin(o: WorkerOrigin) -> Option<WorkerOrigin> {
            use WorkerOrigin::*;
            match o {
                Root => Some(Native),
                Native => Some(Supervised),
                Supervised => None,
            }
        }
        let mut states = vec![WorkerState::Starting];
        while let Some(s) = next_state(*states.last().expect("non-empty")) {
            states.push(s);
        }
        assert_eq!(states, WorkerState::ALL);
        let mut origins = vec![WorkerOrigin::Root];
        while let Some(o) = next_origin(*origins.last().expect("non-empty")) {
            origins.push(o);
        }
        assert_eq!(origins, WorkerOrigin::ALL);
    }

    #[test]
    fn envelope_round_trips_through_json() {
        let env = Envelope::delta("m1", StreamKind::Assistant, "hi");
        let json = serde_json::to_string(&env).expect("serialize");
        let back: Envelope = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(env, back);
    }

    #[test]
    fn builders_fill_the_event_and_item() {
        assert_eq!(
            Envelope::item_started("t1", ItemKind::Command, "ls", None, Some("p")),
            Envelope::new(Event::ItemStarted {
                kind: ItemKind::Command,
                title: "ls".into(),
                input: None,
                parent: Some("p".into()),
            })
            .item("t1")
        );
        assert_eq!(
            Envelope::item_completed("t1", ItemStatus::Failed, Some("out"), Some("e")),
            Envelope::new(Event::ItemCompleted {
                status: ItemStatus::Failed,
                output: Some("out".into()),
                error: Some("e".into()),
            })
            .item("t1")
        );
        assert_eq!(
            Envelope::snapshot("m", StreamKind::Reasoning, "x"),
            Envelope::new(Event::ContentSnapshot {
                stream: StreamKind::Reasoning,
                text: "x".into(),
            })
            .item("m")
        );
        assert_eq!(
            Envelope::turn_completed(TurnState::Interrupted, None),
            Envelope::new(Event::TurnCompleted {
                state: TurnState::Interrupted,
                usage: None,
                cost_usd: None,
                error: None,
                model: None,
                billing: None,
            })
        );
    }

    /// A turn stored before turns carried their model and billing still reads (as not known),
    /// and a turn without them is written as it always was.
    #[test]
    fn a_turn_stored_before_its_billing_stamp_still_reads() {
        let old = r#"{"type":"turn_completed","state":"completed","cost_usd":0.25}"#;
        let event: Event = serde_json::from_str(old).expect("decode");
        let Event::TurnCompleted {
            cost_usd,
            model,
            billing,
            ..
        } = &event
        else {
            panic!("not a turn: {event:?}");
        };
        assert_eq!((*cost_usd, model, billing), (Some(0.25), &None, &None));
        assert!(!serde_json::to_string(&event)
            .expect("encode")
            .contains("billing"));

        let stamped = Event::TurnCompleted {
            state: TurnState::Completed,
            usage: None,
            cost_usd: Some(0.5),
            error: None,
            model: Some("opus".into()),
            billing: Some(crate::spend::Billing::Plan),
        };
        let json = serde_json::to_string(&stamped).expect("encode");
        assert!(json.contains(r#""model":"opus""#) && json.contains(r#""billing":"plan""#));
        assert_eq!(
            serde_json::from_str::<Event>(&json).expect("decode"),
            stamped
        );
    }

    #[test]
    fn unknown_event_types_from_newer_builds_decode_as_unknown() {
        let event: Event = serde_json::from_str(r#"{"type":"from_the_future"}"#).expect("decode");
        assert_eq!(event, Event::Unknown);
    }

    #[test]
    fn background_tasks_keep_their_stored_shape() {
        let env = Envelope::new(Event::BackgroundTasks {
            tasks: vec![BackgroundTask {
                id: "t1".into(),
                kind: BackgroundTaskKind::Agent,
                description: Some("Test agent".into()),
                tool_use_id: Some("toolu_1".into()),
            }],
        });
        let json = serde_json::to_value(&env).expect("serialize");
        assert_eq!(
            json["event"],
            serde_json::json!({"type": "background_tasks", "tasks": [{
                "id": "t1", "kind": "agent", "description": "Test agent", "tool_use_id": "toolu_1"
            }]})
        );
        let back: Envelope = serde_json::from_value(json).expect("deserialize");
        assert_eq!(env, back);
        // A minimal stored task and a kind from a newer build still decode.
        let event: Event = serde_json::from_str(
            r#"{"type":"background_tasks","tasks":[{"id":"t2"},{"id":"t3","kind":"remote_thing"}]}"#,
        )
        .expect("decode");
        let Event::BackgroundTasks { tasks } = event else {
            panic!("not background tasks: {event:?}");
        };
        assert_eq!(tasks[0].kind, BackgroundTaskKind::Other);
        assert_eq!(tasks[0].tool_use_id, None);
        assert_eq!(tasks[1].kind, BackgroundTaskKind::Other);
    }

    #[test]
    fn reasoning_events_keep_their_stored_shape_and_tolerate_newer_values() {
        let env = Envelope::new(Event::Reasoning {
            state: ReasoningState::Streaming,
            label: ReasoningLabel::Summary,
        })
        .item("r1");
        let json = serde_json::to_value(&env).expect("serialize");
        assert_eq!(
            json["event"],
            serde_json::json!({"type": "reasoning", "state": "streaming", "label": "summary"})
        );
        let back: Envelope = serde_json::from_value(json).expect("deserialize");
        assert_eq!(env, back);
        let event: Event =
            serde_json::from_str(r#"{"type":"reasoning","state":"pondering","label":"musings"}"#)
                .expect("decode");
        assert_eq!(
            event,
            Event::Reasoning {
                state: ReasoningState::Unknown,
                label: ReasoningLabel::Thinking
            }
        );
        let event: Event = serde_json::from_str(r#"{"type":"reasoning","state":"unavailable"}"#)
            .expect("label defaults");
        assert_eq!(
            event,
            Event::Reasoning {
                state: ReasoningState::Unavailable,
                label: ReasoningLabel::Thinking
            }
        );
    }

    #[test]
    fn event_tag_is_snake_case() {
        let json = serde_json::to_value(Event::Unknown).expect("serialize");
        assert_eq!(json["type"], "unknown");
    }

    #[test]
    fn stopping_and_worker_origin_round_trip() {
        let json = serde_json::to_value(WorkerState::Stopping).expect("ser");
        assert_eq!(json, serde_json::json!("stopping"));
        assert_eq!(
            serde_json::from_value::<WorkerState>(json).expect("de"),
            WorkerState::Stopping
        );
        for (origin, name) in [
            (WorkerOrigin::Root, "root"),
            (WorkerOrigin::Native, "native"),
            (WorkerOrigin::Supervised, "supervised"),
        ] {
            let json = serde_json::to_value(origin).expect("ser");
            assert_eq!(json, serde_json::json!(name));
            assert_eq!(
                serde_json::from_value::<WorkerOrigin>(json).expect("de"),
                origin
            );
        }
    }

    #[test]
    fn a_v3_worker_snapshot_without_delegation_still_decodes() {
        let snap: WorkerSnapshot =
            serde_json::from_str(r#"{"id":"a","name":"n","state":"running"}"#).expect("decode");
        assert_eq!(snap.delegation, None);
        assert_eq!(snap.state, WorkerState::Running);
        let json = serde_json::to_value(&snap).expect("ser");
        assert!(json.get("delegation").is_none(), "absent, as v3 wrote it");
    }

    #[test]
    fn worker_delegation_round_trips() {
        use crate::delegation::identity::{Provenance, ValueProvenance};
        use crate::delegation::wire::{DelegationStatusCode, ThisRunSupport};
        let w = |s: &str| WorkerId::parse(s).expect("valid");
        let snap = WorkerSnapshot {
            id: "w_childaaa".into(),
            name: Some("reviewer".into()),
            task: None,
            state: WorkerState::Stopping,
            activity: None,
            delegation: Some(WorkerDelegation {
                worker_id: w("w_childaaa"),
                origin: WorkerOrigin::Supervised,
                driver: crate::adapter::Driver::Codex,
                profile_id: Some(ProfileId::parse("codex").expect("valid")),
                parent: Some(w("w_rootroot")),
                run: Some(RunId::parse("r_runrunru").expect("valid")),
                depth: 1,
                model: ValueProvenance {
                    requested: Some("gpt-5".into()),
                    effective: None,
                    source: Provenance::ProviderAccepted,
                },
                effort: ValueProvenance::unknown(),
                controls: Controls {
                    send: true,
                    this_run: ThisRunSupport::Strict,
                    cancel: true,
                    close: true,
                },
                status: DelegationStatus::new(DelegationStatusCode::Available),
            }),
        };
        let json = serde_json::to_string(&snap).expect("ser");
        let back: WorkerSnapshot = serde_json::from_str(&json).expect("de");
        assert_eq!(back, snap);
    }

    /// The `Event` shape of a build that predates delegation: same tag, no delegation
    /// variants, `#[serde(other)]` catch-all.
    #[derive(Debug, PartialEq, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum OlderEvent {
        Notice {
            text: String,
        },
        #[serde(other)]
        Unknown,
    }

    #[test]
    fn delegation_events_round_trip_and_older_builds_read_them_as_unknown() {
        let w = |s: &str| WorkerId::parse(s).expect("valid");
        let message = Envelope::new(Event::DelegatedMessage {
            message_id: MessageId::parse("m_msgmsgms").expect("valid"),
            direction: Direction::ChildToParent,
            kind: MessageKind::Report,
            from: w("w_childaaa"),
            to: w("w_rootroot"),
            reply_to: None,
            text: "done".into(),
            delivery: DeliveryState::ProviderConfirmed,
        });
        let linked = Envelope::new(Event::WorkerLinked {
            worker_id: w("w_childaaa"),
            operation_id: OperationId::parse("op_opopopop").expect("valid"),
        })
        .item("call-card-1");
        let model = Envelope::new(Event::SubagentModel {
            model: "claude-sonnet-5-5".into(),
        })
        .item("toolu_agent");
        for env in [message, linked, model] {
            let json = serde_json::to_string(&env).expect("ser");
            let back: Envelope = serde_json::from_str(&json).expect("de");
            assert_eq!(back, env);
            let event_json = serde_json::to_string(&env.event).expect("ser");
            let older: OlderEvent = serde_json::from_str(&event_json).expect("older build");
            assert_eq!(older, OlderEvent::Unknown);
        }
        let older: OlderEvent =
            serde_json::from_str(r#"{"type":"notice","text":"t"}"#).expect("older notice");
        assert_eq!(older, OlderEvent::Notice { text: "t".into() });
        let json = serde_json::to_value(Event::WorkerLinked {
            worker_id: w("w_childaaa"),
            operation_id: OperationId::parse("op_opopopop").expect("valid"),
        })
        .expect("ser");
        assert_eq!(json["type"], "worker_linked");
    }

    #[test]
    fn worker_snapshot_defaults_missing_or_future_state_to_unknown() {
        let event: Event = serde_json::from_str(
            r#"{"type":"workers_updated","workers":[{"id":"a"},{"id":"b","state":"future"}]}"#,
        )
        .expect("decode");
        let Event::WorkersUpdated {
            workers,
            waiting_for,
        } = event
        else {
            panic!("workers");
        };
        assert!(waiting_for.is_empty());
        assert!(workers.iter().all(|w| w.state == WorkerState::Unknown
            && w.name.is_none()
            && w.task.is_none()
            && w.activity.is_none()));
    }
}
