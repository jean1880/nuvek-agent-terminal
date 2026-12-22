use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::delegation::identity::ValueProvenance;
use crate::delegation::ids::{MessageId, OperationId, ProfileId, RunId, WorkerId};
use crate::delegation::mailbox::{DeliveryState, Direction, MessageKind};
use crate::delegation::wire::{Controls, DelegationStatus};

/// One canonical event plus the ids it belongs to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<String>,
    pub event: Event,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<MessagePhase>,
    #[serde(skip)]
    pub at: Option<i64>,
}

/// What an agent says one of its messages is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessagePhase {
    Commentary,
    FinalAnswer,
    #[serde(other)]
    Unknown,
}

impl Envelope {
    pub fn new(event: Event) -> Self {
        Self {
            item: None,
            request: None,
            event,
            raw: None,
            phase: None,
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

    /// Builds an `ItemStarted` envelope for item `id`.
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

    /// Builds an `ItemCompleted` envelope for item `id`.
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

    /// Builds a `ContentDelta` envelope for item `id`.
    pub fn delta(id: impl Into<String>, stream: StreamKind, text: impl Into<String>) -> Self {
        Self::new(Event::ContentDelta {
            stream,
            text: text.into(),
        })
        .item(id)
    }

    /// Builds a `ContentSnapshot` envelope for item `id`.
    pub fn snapshot(id: impl Into<String>, stream: StreamKind, text: impl Into<String>) -> Self {
        Self::new(Event::ContentSnapshot {
            stream,
            text: text.into(),
        })
        .item(id)
    }

    /// Builds a `TurnCompleted` envelope with no usage or cost.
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

pub const TURN_CHANGES_PATHS: usize = 8;
pub const CHANGE_RECORD_PATHS: usize = 500;
pub const FOLDER_STATE_PATHS: usize = 200;

/// How a worktree stood against the commit out in it, `head` read before `at` and the files after it; `dirty` is unknown when there were too many.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderState {
    pub at: i64,
    pub head: String,
    #[serde(default)]
    pub dirty: Option<Vec<String>>,
}

/// The files two snapshots around a turn found changed in the working tree at `toplevel`, in milliseconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeRecord {
    pub toplevel: String,
    pub since: i64,
    pub until: i64,
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub states: Vec<FolderState>,
}

/// Returns the text of a `TurnChanges` event.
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
    SessionStarted {
        native_id: String,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        cwd: Option<String>,
    },
    SessionExited {
        code: Option<i32>,
        expected: bool,
    },
    CommandsChanged {
        commands: Vec<AgentCommand>,
    },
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        billing: Option<crate::spend::Billing>,
    },
    ItemStarted {
        kind: ItemKind,
        title: String,
        #[serde(default)]
        input: Option<Value>,
        #[serde(default)]
        parent: Option<String>,
    },
    ContentDelta {
        stream: StreamKind,
        text: String,
    },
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
    ShellLine {
        sent: bool,
    },
    Attachments {
        refs: Vec<crate::attachment::AttachmentRef>,
    },
    ToolImage {
        image: crate::attachment::ToolImageSource,
    },
    Reasoning {
        state: ReasoningState,
        #[serde(default)]
        label: ReasoningLabel,
    },
    PlanUpdated {
        steps: Vec<PlanStep>,
    },
    ApprovalRequested {
        tool: String,
        #[serde(default)]
        title: Option<String>,
        input: Value,
        #[serde(default)]
        reason: Option<String>,
        options: Vec<Decision>,
        response: ResponseCapability,
        #[serde(default)]
        remembers: Option<String>,
    },
    ApprovalResolved {
        decision: Decision,
    },
    ApprovalExpired,
    QuestionResolved {
        answered: bool,
    },
    ModeChanged {
        mode: crate::adapter::Mode,
    },
    ModeChangeDeferred {
        requested: crate::adapter::Mode,
        effective: crate::adapter::Mode,
    },
    PermissionsForced {
        #[serde(default)]
        reason: Option<String>,
    },
    QuestionRequested {
        questions: Vec<Question>,
        #[serde(default)]
        source: QuestionSource,
    },
    FormRequested {
        server: String,
        message: String,
        form: crate::form::Form,
    },
    FormResolved {
        action: crate::form::FormAction,
    },
    UsageUpdated {
        used: u64,
        #[serde(default)]
        max: Option<u64>,
        #[serde(default)]
        auto_compact_at: Option<u64>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        estimated: bool,
    },
    Compacted {
        manual: bool,
        before: u64,
        #[serde(default)]
        after: Option<u64>,
    },
    QuotaUpdated {
        #[serde(default)]
        account: Option<Account>,
        windows: Vec<QuotaWindow>,
    },
    ExtraUsageUpdated {
        extra: ExtraUsage,
    },
    RateLimited {
        #[serde(default)]
        resets_at: Option<String>,
        #[serde(default)]
        detail: Option<Value>,
    },
    ModelChanged {
        model: String,
    },
    ModelChangeRequested {
        model: String,
    },
    ModelChangeFailed {
        model: String,
        message: String,
    },
    SubagentModel {
        model: String,
    },
    BackgroundTasks {
        tasks: Vec<BackgroundTask>,
    },
    WorkersUpdated {
        #[serde(default)]
        workers: Vec<WorkerSnapshot>,
        #[serde(default)]
        waiting_for: Vec<String>,
    },
    Notice {
        text: String,
    },
    TurnChanges {
        files: u32,
        added: u64,
        deleted: u64,
        #[serde(default)]
        paths: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        record: Option<ChangeRecord>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unsure: bool,
    },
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
    WorkerLinked {
        worker_id: WorkerId,
        operation_id: OperationId,
    },
    ModeChosen {
        mode: crate::adapter::Mode,
    },
    HandoffSeeded {
        summary: String,
        fence: String,
        carried: usize,
        total: usize,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        acknowledged: bool,
    },
    ControlResult {
        #[serde(default)]
        ok: Option<Value>,
        #[serde(default)]
        error: Option<String>,
    },
    Error {
        message: String,
    },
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

/// The state of a reasoning block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningState {
    Streaming,
    Complete,
    Replayed,
    Unavailable,
    #[serde(other)]
    Unknown,
}

/// The kind of content a reasoning block holds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningLabel {
    Summary,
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
    AllowAlways,
    Deny,
    Cancel,
}

/// Whether an approval can still be answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseCapability {
    Live,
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
    Reply,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

/// Normalised token usage for one turn.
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
    /// Adds the counts `other` reports.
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

/// Who an agent is signed in as.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub label: String,
    #[serde(default)]
    pub plan: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
}

/// One plan-quota window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaWindow {
    #[serde(default)]
    pub group: Option<String>,
    pub label: String,
    pub used: f64,
    #[serde(default)]
    pub resets_at: Option<String>,
}

/// A plan's extra usage this month.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtraUsage {
    pub enabled: bool,
    pub used: f64,
    #[serde(default)]
    pub limit: Option<f64>,
    #[serde(default)]
    pub currency: Option<String>,
}

/// One running background task ([`Event::BackgroundTasks`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundTask {
    pub id: String,
    #[serde(default)]
    pub kind: BackgroundTaskKind,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub tool_use_id: Option<String>,
}

/// A worker's provider-reported identity and last known state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerSnapshot {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(default)]
    pub state: WorkerState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation: Option<WorkerDelegation>,
}

/// What delegation knows about a worker.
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
    Closed,
    Stopping,
    #[default]
    #[serde(other)]
    Unknown,
}

impl WorkerState {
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

    /// Returns whether the worker may still be doing work.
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
    Root,
    Native,
    Supervised,
}

impl WorkerOrigin {
    pub const ALL: [WorkerOrigin; 3] = [
        WorkerOrigin::Root,
        WorkerOrigin::Native,
        WorkerOrigin::Supervised,
    ];
}

/// What a background task runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundTaskKind {
    Agent,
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
    Command,
    Skill,
    TerminalOnly,
    SideCommand,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checks that a stored option without a preview loads with none.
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

    /// Checks that a stored `Answer` command without annotations loads with none.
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

    /// Checks that `WorkerState::ALL` and `WorkerOrigin::ALL` are exhaustive.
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

    /// Checks that a turn stored before its billing stamp still reads.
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

    /// The `Event` shape of an older build without delegation variants.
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
        let shell = Envelope::new(Event::ShellLine { sent: true }).item("shell-1");
        for env in [message, linked, model, shell] {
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
