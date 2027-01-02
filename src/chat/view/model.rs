use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

use agent_core::adapter::{Driver, Mode};
use agent_core::attachment::AttachmentRef;
use agent_core::event::{
    BackgroundTask, BackgroundTaskKind, Decision, Envelope, Event, ItemKind, ItemStatus, PlanStep,
    Question, QuestionSource, ReasoningLabel, ReasoningState, ResponseCapability, StepStatus,
    StreamKind, TurnState, WorkerSnapshot, WorkerState,
};
use agent_core::form::{self, Form, FormAction};
use serde_json::Value;

pub type ItemId = String;

/// One transcript row (or a row nested inside a subagent card).
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub id: ItemId,
    pub body: Body,
    pub expanded: bool,
    pub parent: Option<ItemId>,
    pub children: Vec<ItemId>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Body {
    User {
        text: String,
        queued: bool,
        scheduled: bool,
        attachments: Vec<AttachmentRef>,
    },
    Assistant {
        text: String,
        driver: Driver,
        streaming: bool,
        images: Vec<AttachmentRef>,
    },
    Reasoning {
        text: String,
        streaming: bool,
        state: Option<ReasoningState>,
        label: ReasoningLabel,
    },
    Tool(Tool),
    Notice {
        text: String,
        tone: Tone,
    },
    TurnChanges {
        files: u32,
        added: u64,
        deleted: u64,
        paths: Vec<String>,
    },
    Compaction {
        manual: bool,
        before: u64,
        after: Option<u64>,
    },
    TurnError {
        message: String,
    },
    Switch {
        driver: Driver,
        model: Option<String>,
        agent_changed: bool,
        returned: bool,
    },
    Approval(Approval),
    Question(QuestionCard),
    Form(FormCard),
    QuickReplies(QuickReplies),
    Plan {
        steps: Vec<PlanStep>,
        outcome: Option<TurnState>,
    },
}

impl Body {
    /// A reasoning block before anything is known of it.
    pub(super) fn new_reasoning() -> Self {
        Self::Reasoning {
            text: String::new(),
            streaming: true,
            state: None,
            label: ReasoningLabel::Thinking,
        }
    }
}

/// How the reasoning widget shows a block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasoningView {
    pub state: ReasoningState,
    pub title: &'static str,
    pub hint: Option<&'static str>,
    pub visible: bool,
    pub expandable: bool,
}

/// The view of a reasoning block.
pub fn reasoning_view(
    text: &str,
    streaming: bool,
    state: Option<ReasoningState>,
    label: ReasoningLabel,
) -> ReasoningView {
    let has_text = !text.trim().is_empty();
    let state = match state {
        Some(ReasoningState::Streaming) if !streaming => ReasoningState::Complete,
        Some(ReasoningState::Unknown) | None if streaming => ReasoningState::Streaming,
        Some(ReasoningState::Unknown) | None => ReasoningState::Complete,
        Some(s) => s,
    };
    let state = if state == ReasoningState::Unavailable && has_text {
        ReasoningState::Complete
    } else {
        state
    };
    let summary = label == ReasoningLabel::Summary;
    let (title, hint) = match state {
        ReasoningState::Streaming if summary => ("Summarizing reasoning…", None),
        ReasoningState::Streaming => ("Thinking…", None),
        ReasoningState::Complete | ReasoningState::Unknown if summary => {
            ("Reasoning summary", None)
        }
        ReasoningState::Complete | ReasoningState::Unknown => ("Thought process", None),
        ReasoningState::Replayed if summary => (
            "Reasoning summary",
            Some("Replayed from this thread's history"),
        ),
        ReasoningState::Replayed => (
            "Thought process",
            Some("Replayed from this thread's history"),
        ),
        ReasoningState::Unavailable => (
            "Thinking not shared by this model",
            Some("The model reasoned before answering but did not share its reasoning"),
        ),
    };
    ReasoningView {
        state,
        title,
        hint,
        visible: has_text || state == ReasoningState::Unavailable,
        expandable: has_text,
    }
}

/// Returns the agent a command card launches, read from its input.
pub(super) fn shell_launch(tool: &Tool) -> Option<agent_core::agent_command::AgentCommand> {
    if tool.kind != ItemKind::Command || tool.user_run {
        return None;
    }
    let parsed;
    let input = match tool
        .input
        .as_ref()
        .filter(|i| i.as_object().is_some_and(|o| !o.is_empty()))
    {
        Some(input) => input,
        None if tool.input_text.trim().is_empty() => return None,
        None => {
            parsed = serde_json::from_str::<Value>(&tool.input_text).ok()?;
            &parsed
        }
    };
    agent_core::agent_command::from_command_input(input)
}

/// Returns whether a plan occupies the active-work shelf.
pub(super) fn plan_is_active(steps: &[PlanStep]) -> bool {
    steps
        .iter()
        .any(|step| step.status != StepStatus::Completed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Info,
    Warning,
}

const LIVE_HEAD_CHARS: usize = 5_000;
const LIVE_TAIL_CHARS: usize = agent_core::import::MAX_TOOL_OUTPUT_CHARS - LIVE_HEAD_CHARS;

/// Where a tool's kept output was cut.
#[derive(Debug, Clone, Copy)]
struct Cut {
    at: usize,
    chars: usize,
}

fn cut_note(chars: usize) -> String {
    format!("\n[… {chars} characters of output cut here …]\n")
}

/// Keeps an output to its start and newest end with a note between them.
fn cut_output(output: &mut String, cut: &mut Option<Cut>) {
    let found = cut.take().and_then(|c| {
        let note = cut_note(c.chars);
        let tail = c.at.checked_add(note.len())?;
        (output.get(c.at..tail) == Some(note.as_str())).then_some((c, tail))
    });
    let (at, tail, before) = match found {
        Some((c, tail)) => {
            *cut = Some(c);
            (c.at, tail, c.chars)
        }
        None => {
            let cap = LIVE_HEAD_CHARS + LIVE_TAIL_CHARS;
            if output.len() <= cap || output.chars().nth(cap).is_none() {
                return;
            }
            let Some((at, _)) = output.char_indices().nth(LIVE_HEAD_CHARS) else {
                return;
            };
            (at, at, 0)
        }
    };
    let kept = &output[tail..];
    let over = kept.chars().count().saturating_sub(LIVE_TAIL_CHARS);
    if over == 0 {
        return;
    }
    let dropped = kept.char_indices().nth(over).map_or(kept.len(), |(i, _)| i);
    let chars = before + over;
    output.replace_range(at..tail + dropped, &cut_note(chars));
    *cut = Some(Cut { at, chars });
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tool {
    pub kind: ItemKind,
    pub native: String,
    pub driver: Option<Driver>,
    pub title: String,
    pub input: Option<Value>,
    pub input_text: String,
    pub output: String,
    pub error: Option<String>,
    pub status: ToolStatus,
    pub reported_model: Option<String>,
    pub images: Vec<AttachmentRef>,
    pub user_run: bool,
}

impl Tool {
    /// Returns whether the agent is running this tool.
    fn agent_running(&self) -> bool {
        self.status == ToolStatus::Running && !self.user_run
    }
}

impl Tool {
    /// Returns the name the agent itself has for a tool, from how its adapter starts an item.
    fn native_name(
        recorded: Option<Driver>,
        kind: ItemKind,
        title: &str,
        input: Option<&Value>,
    ) -> String {
        let named = input.and_then(|input| input.get("tool_name")?.as_str());
        let patch = input.is_some_and(Value::is_array) && !crate::tool_policy::is_listed(title);
        match (recorded, kind) {
            (Some(Driver::Agy), _) => named.unwrap_or(title),
            (Some(Driver::Local), _) => title.split(' ').next().unwrap_or(title),
            (Some(Driver::Codex), ItemKind::FileChange) => "file_change",
            (None, ItemKind::FileChange) if patch => "file_change",
            _ => title,
        }
        .to_owned()
    }

    /// Returns the fields of a file call its tool takes, as far as they have arrived.
    pub fn own_input(&self) -> Value {
        let own = |input: &Value| crate::tool_policy::file_fields(&self.native, input);
        match &self.input {
            Some(input) if !input.is_null() => own(input),
            _ => serde_json::from_str(&self.input_text).map_or(Value::Null, |input| own(&input)),
        }
    }
}

/// One sub-agent, as the explorer lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentSummary {
    pub id: ItemId,
    pub parent: Option<ItemId>,
    pub name: String,
    pub task: String,
    pub status: ToolStatus,
    pub steps: usize,
    pub lifecycle: Option<WorkerState>,
    pub activity: Option<String>,
    pub driver: Option<Driver>,
    pub delegation: Option<agent_core::event::WorkerDelegation>,
    pub requested_model: Option<String>,
    pub requested_effort: Option<String>,
    pub reported_model: Option<String>,
    pub waiting_on_user: bool,
}

impl SubagentSummary {
    /// Returns what the sub-agent was asked to do.
    pub fn task_text(&self) -> &str {
        if self.task.is_empty() {
            "No task reported"
        } else {
            &self.task
        }
    }

    pub fn active(&self) -> bool {
        if self.waiting_on_user {
            return true;
        }
        match self.lifecycle {
            Some(state) => matches!(
                state,
                WorkerState::Starting
                    | WorkerState::Running
                    | WorkerState::Waiting
                    | WorkerState::Stopping
            ),
            None => self.status == ToolStatus::Running,
        }
    }

    /// Returns whether the worker is running right now.
    pub fn running(&self) -> bool {
        if self.waiting_on_user {
            return true;
        }
        match &self.delegation {
            Some(delegation) if self.lifecycle.is_some() => {
                delegation.run.is_some() && self.active()
            }
            _ => self.active(),
        }
    }

    /// Returns whether the worker is between runs.
    pub fn idle(&self) -> bool {
        self.active() && !self.running()
    }

    pub fn finished(&self) -> bool {
        match self.lifecycle {
            Some(WorkerState::Unknown) => false,
            Some(_) => !self.active(),
            None => self.status != ToolStatus::Running,
        }
    }

    pub fn state_label(&self) -> &'static str {
        match self.lifecycle {
            Some(WorkerState::Starting) => "starting",
            Some(WorkerState::Running) => "running",
            Some(WorkerState::Waiting) => match &self.delegation {
                Some(d) if d.run.is_none() && !self.waiting_on_user => "idle",
                _ => "waiting",
            },
            Some(WorkerState::Completed) => "completed",
            Some(WorkerState::Failed) => "failed",
            Some(WorkerState::Stopped) => "stopped",
            Some(WorkerState::Closed) => "closed",
            Some(WorkerState::Stopping) => "stopping",
            Some(WorkerState::Unknown) => "status unknown",
            None => match self.status {
                ToolStatus::Running => "running",
                ToolStatus::Completed => "completed",
                ToolStatus::Failed => "failed",
                ToolStatus::Declined => "declined",
                ToolStatus::Interrupted => "stopped",
            },
        }
    }

    /// Returns the sub-agent summary of a shell command that launches an agent.
    fn of_shell(item: &Item, tool: &Tool) -> Option<Self> {
        let launch = shell_launch(tool)?;
        let label = launch.driver.info().label;
        let name = match &launch.model {
            Some(model) => format!("{label} · {model} (shell)"),
            None => format!("{label} (shell)"),
        };
        Some(Self {
            id: item.id.clone(),
            parent: None,
            name,
            task: launch
                .task
                .as_deref()
                .and_then(|task| task.lines().map(str::trim).find(|l| !l.is_empty()))
                .map_or_else(|| tool.title.clone(), str::to_owned),
            status: tool.status,
            steps: 0,
            lifecycle: None,
            activity: None,
            driver: Some(launch.driver),
            delegation: None,
            requested_model: launch.model,
            requested_effort: None,
            reported_model: tool.reported_model.clone(),
            waiting_on_user: false,
        })
    }

    fn of(item: &Item, tool: &Tool) -> Self {
        let streamed: Option<Value> = tool
            .input
            .as_ref()
            .filter(|i| i.as_object().is_some_and(|o| !o.is_empty()))
            .cloned()
            .or_else(|| serde_json::from_str(&tool.input_text).ok());
        let field = |key: &str| {
            streamed
                .as_ref()
                .and_then(|i| i.get(key))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| partial_string_field(&tool.input_text, key))
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        };
        let name = field("subagent_type")
            .or_else(|| field("agent"))
            .unwrap_or_else(|| tool.title.clone());
        let task = field("description")
            .or_else(|| field("prompt").and_then(|p| p.lines().next().map(str::to_owned)))
            .or_else(|| field("message").and_then(|m| m.lines().next().map(str::to_owned)))
            .unwrap_or_default();
        Self {
            id: item.id.clone(),
            parent: None,
            name,
            task,
            status: tool.status,
            steps: item.children.len(),
            lifecycle: streamed
                .as_ref()
                .and_then(|i| i.get("worker_state"))
                .and_then(|v| serde_json::from_value(v.clone()).ok()),
            activity: field("activity"),
            driver: None,
            delegation: streamed
                .as_ref()
                .and_then(|input| input.get("delegation"))
                .and_then(|value| serde_json::from_value(value.clone()).ok()),
            requested_model: field("model"),
            requested_effort: field("effort"),
            reported_model: tool.reported_model.clone(),
            waiting_on_user: false,
        }
    }
}

/// What a sub-agent summary reads from a tool item besides its id.
#[derive(Debug)]
struct SummarySource {
    shell: bool,
    kind: ItemKind,
    title: String,
    status: ToolStatus,
    steps: usize,
    input: Option<Value>,
    input_text: String,
    reported_model: Option<String>,
}

impl SummarySource {
    fn of(shell: bool, item: &Item, tool: &Tool) -> Self {
        Self {
            shell,
            kind: tool.kind,
            title: tool.title.clone(),
            status: tool.status,
            steps: item.children.len(),
            input: tool.input.clone(),
            input_text: tool.input_text.clone(),
            reported_model: tool.reported_model.clone(),
        }
    }

    fn matches(&self, shell: bool, item: &Item, tool: &Tool) -> bool {
        self.shell == shell
            && self.kind == tool.kind
            && self.status == tool.status
            && self.steps == item.children.len()
            && self.input_text == tool.input_text
            && self.title == tool.title
            && self.reported_model == tool.reported_model
            && self.input == tool.input
    }
}

/// A tool item's summary as last read.
#[derive(Debug)]
struct SummaryMemo {
    source: SummarySource,
    summary: Option<SubagentSummary>,
    pass: u64,
}

/// Returns the string value of a key in JSON that may still be arriving.
fn partial_string_field(text: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let after = &text[text.find(&needle)? + needle.len()..];
    let after = after.trim_start().strip_prefix(':')?.trim_start();
    let body = after.strip_prefix('"')?;
    let mut escaped = false;
    for (i, c) in body.char_indices() {
        match c {
            '\\' if !escaped => escaped = true,
            '"' if !escaped => {
                return serde_json::from_str::<String>(&format!("\"{}\"", &body[..i])).ok();
            }
            _ => escaped = false,
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Running,
    Completed,
    Failed,
    Declined,
    Interrupted,
}

impl From<ItemStatus> for ToolStatus {
    fn from(s: ItemStatus) -> Self {
        match s {
            ItemStatus::Completed => Self::Completed,
            ItemStatus::Failed => Self::Failed,
            ItemStatus::Declined => Self::Declined,
            ItemStatus::Interrupted => Self::Interrupted,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Approval {
    pub request: String,
    pub tool: String,
    pub title: Option<String>,
    pub input: Value,
    pub reason: Option<String>,
    pub options: Vec<Decision>,
    pub state: ApprovalState,
    pub remembers: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalState {
    Pending,
    Sent(Decision),
    Resolved(Decision),
    Expired,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuestionCard {
    pub request: String,
    pub questions: Vec<Question>,
    pub state: QuestionState,
}

/// The choices a reply ended with ([`agent_core::event::QuestionSource::Reply`]).
#[derive(Debug, Clone, PartialEq)]
pub struct QuickReplies {
    pub request: String,
    pub options: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuestionState {
    Pending,
    Sent,
    Answered,
    Withdrawn,
    Expired,
}

/// A form or link a tool server asked for.
#[derive(Debug, Clone, PartialEq)]
pub struct FormCard {
    pub request: String,
    pub server: String,
    pub message: String,
    pub form: Form,
    pub state: FormState,
    pub refused: bool,
}

/// Returns whether a form can be shown and answered.
pub fn form_answerable(form: &Form) -> bool {
    match form {
        Form::Fields { fields } => form::check_form(fields).is_ok(),
        Form::Link { url } => form::openable_link(url),
        Form::Unknown => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormState {
    Pending,
    Sent,
    Resolved(FormAction),
    Expired,
    Unanswerable,
}

/// An unhandled approval or question requiring operator attention.
#[derive(Debug, Clone, PartialEq)]
pub enum PendingInterruption {
    Approval {
        request: String,
        item_id: ItemId,
        tool: String,
        title: Option<String>,
        input: Value,
        options: Vec<Decision>,
    },
    Question {
        request: String,
        item_id: ItemId,
        questions: Vec<Question>,
    },
    Form {
        request: String,
        item_id: ItemId,
        server: String,
        message: String,
        link: bool,
    },
}

/// Context-window occupancy for the header gauge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gauge {
    pub used: u64,
    pub max: Option<u64>,
    pub auto_compact_at: Option<u64>,
    pub estimated: bool,
}

impl Gauge {
    /// The pure reading the header, the popover and the `/context` panel share.
    pub fn meter(&self) -> agent_core::context_meter::ContextMeter {
        agent_core::context_meter::ContextMeter::new(self.used, self.max, self.auto_compact_at)
            .estimated(self.estimated)
    }
}

/// What the thread is doing, counting background work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Activity {
    Idle,
    Working { background: usize },
    Thinking,
    Tool { title: String, background: usize },
    WaitingForWorkers { names: Vec<String> },
    NeedsApproval,
    NeedsAnswer,
    Failed,
    Stopped,
    Waiting { tasks: Vec<String> },
    Finished,
    Starting,
}

impl Activity {
    /// Returns the activity given where the agent process is in its life.
    pub fn with_lifecycle(self, lifecycle: crate::chat::Lifecycle) -> Self {
        if lifecycle.starting {
            return Self::Starting;
        }
        self
    }

    /// Returns the thread's status from the main turn and the background tasks.
    pub fn of(main_running: bool, background: &[BackgroundTask], ran: bool) -> Self {
        if main_running {
            Self::Working {
                background: background.len(),
            }
        } else if !background.is_empty() {
            Self::Waiting {
                tasks: background.iter().map(task_name).collect(),
            }
        } else if ran {
            Self::Finished
        } else {
            Self::Idle
        }
    }

    /// Returns what the header says.
    pub fn text(&self) -> Option<String> {
        match self {
            Self::Idle => None,
            Self::Working { background: 0 } => Some("Working…".to_owned()),
            Self::Working { background: n } => {
                Some(format!("Working…, plus {n} in the background"))
            }
            Self::Thinking => Some("Thinking…".to_owned()),
            Self::Tool { title, background } => Some(if *background == 0 {
                format!("Running {title}…")
            } else {
                format!("Running {title} · {background} background tasks active")
            }),
            Self::WaitingForWorkers { names } => Some(format!(
                "Waiting for {}…",
                names
                    .iter()
                    .take(STATUS_TASKS)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            Self::NeedsApproval => Some("Needs approval".to_owned()),
            Self::NeedsAnswer => Some("Needs your answer".to_owned()),
            Self::Failed => Some("Failed".to_owned()),
            Self::Stopped => Some("Stopped".to_owned()),
            Self::Waiting { tasks } => {
                let count = match tasks.len() {
                    1 => "1 background task".to_owned(),
                    n => format!("{n} background tasks"),
                };
                let mut names = tasks
                    .iter()
                    .take(STATUS_TASKS)
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                if tasks.len() > STATUS_TASKS {
                    names.push_str(&format!(" and {} more", tasks.len() - STATUS_TASKS));
                }
                Some(format!("Main agent done, waiting on {count}: {names}"))
            }
            Self::Finished => Some("Completed".to_owned()),
            Self::Starting => Some("Starting…".to_owned()),
        }
    }

    /// Returns whether a spinner turns.
    pub fn busy(&self) -> bool {
        matches!(
            self,
            Self::Working { .. }
                | Self::Thinking
                | Self::Tool { .. }
                | Self::WaitingForWorkers { .. }
                | Self::Waiting { .. }
                | Self::Starting
        )
    }
}

const STATUS_TASKS: usize = 3;

/// Returns the item ids of the sub-agents an envelope says started or are at work.
pub fn begun(env: &Envelope, driver: Driver) -> Vec<ItemId> {
    match &env.event {
        Event::ItemStarted {
            kind: ItemKind::Subagent,
            ..
        } => env.item.iter().cloned().collect(),
        Event::WorkersUpdated { workers, .. } => workers
            .iter()
            .filter(|w| matches!(w.state, WorkerState::Starting | WorkerState::Running))
            .map(|w| Transcript::worker_item_id(driver, &w.id))
            .collect(),
        _ => Vec::new(),
    }
}

/// Returns a background task's name.
pub fn task_name(task: &BackgroundTask) -> String {
    let first_line = |d: &str| {
        d.lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or_default()
            .to_owned()
    };
    match task.description.as_deref().map(first_line).as_deref() {
        Some(d) if !d.is_empty() => d.to_owned(),
        _ => match task.kind {
            BackgroundTaskKind::Agent => "a sub-agent",
            BackgroundTaskKind::Shell => "a shell command",
            BackgroundTaskKind::Other => "a task",
        }
        .to_owned(),
    }
}

/// What an [`Transcript::apply`] call changed, for the widget layer.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Added(ItemId),
    Updated(ItemId),
    Plan,
    Gauge,
    Mode,
    Running,
    Workers,
    Commands,
    Removed(ItemId),
    Control {
        request: String,
        result: Result<Value, String>,
    },
}

/// One image in a thread and the transcript item that holds it ([`Transcript::images`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadImage {
    pub worker: Option<String>,
    pub run: Option<agent_kit::store::ImageRun>,
    pub item: Option<ItemId>,
    pub place: Option<agent_kit::store::ImagePlace>,
    pub image: AttachmentRef,
    pub agent: Option<String>,
    pub within: Option<String>,
}

/// Where the top-level items are, read up to `known`.
#[derive(Debug, Default)]
struct Places {
    at: HashMap<ItemId, usize>,
    known: usize,
    #[cfg(test)]
    read: usize,
}

#[derive(Debug, Default)]
pub struct Transcript {
    cuts: HashMap<ItemId, Cut>,
    shell_lines: HashSet<ItemId>,
    items: HashMap<ItemId, Item>,
    order: Vec<ItemId>,
    places: RefCell<Places>,
    queued_count: usize,
    requests: HashMap<String, ItemId>,
    pub plan: Vec<PlanStep>,
    plan_item: Option<ItemId>,
    pub gauge: Option<Gauge>,
    pub mode: Option<Mode>,
    pub pending_mode: Option<Mode>,
    pub forced: Option<String>,
    pub running: bool,
    pub background: Vec<BackgroundTask>,
    worker_ids: Vec<ItemId>,
    waiting_for: Vec<ItemId>,
    last_outcome: Option<TurnState>,
    ran: bool,
    last_driver: Option<Driver>,
    seen_drivers: Vec<Driver>,
    last_model: Option<String>,
    unnamed_switch: Option<ItemId>,
    open_text: Option<ItemId>,
    extra_access: Vec<String>,
    seq: u64,
    summaries: RefCell<HashMap<ItemId, SummaryMemo>>,
    summary_pass: Cell<u64>,
}

impl Transcript {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, id: &str) -> Option<&Item> {
        self.items.get(id)
    }

    #[cfg(test)]
    pub fn get_mut(&mut self, id: &str) -> Option<&mut Item> {
        self.items.get_mut(id)
    }

    /// Top-level items in display order.
    pub fn order(&self) -> &[ItemId] {
        &self.order
    }

    /// Returns where a top-level item is in the display order.
    pub fn position(&self, id: &str) -> Option<usize> {
        let mut places = self.places.borrow_mut();
        let known = places.known.min(self.order.len());
        for (at, id) in self.order.iter().enumerate().skip(known) {
            places.at.insert(id.clone(), at);
        }
        #[cfg(test)]
        {
            places.read += self.order.len() - known;
        }
        places.known = self.order.len();
        let at = *places.at.get(id)?;
        self.order.get(at).is_some_and(|o| o == id).then_some(at)
    }

    /// Returns how many items `position` has read, for tests.
    #[cfg(test)]
    pub fn positions_read(&self) -> usize {
        self.places.borrow().read
    }

    /// Forgets the positions from `at` on.
    fn moved_from(&self, at: usize) {
        let mut places = self.places.borrow_mut();
        places.known = places.known.min(at);
    }

    /// Takes an item out of the display order.
    fn take_from_order(&mut self, id: &str) {
        if let Some(at) = self.position(id) {
            self.moved_from(at);
            self.places.borrow_mut().at.remove(id);
            self.order.retain(|i| i != id);
        }
    }

    pub(super) fn all_item_ids(&self) -> Vec<String> {
        self.items.keys().cloned().collect()
    }

    /// Returns the user prompts in display order.
    pub fn user_messages(&self) -> Vec<String> {
        self.order
            .iter()
            .filter_map(|id| self.items.get(id))
            .filter_map(|item| match &item.body {
                Body::User { text, .. } if !text.is_empty() && !is_switch_continuation(text) => {
                    Some(text.clone())
                }
                _ => None,
            })
            .collect()
    }

    /// Returns every image in the thread in display order.
    pub fn images(&self) -> Vec<ThreadImage> {
        fn walk(
            t: &Transcript,
            ids: &[ItemId],
            agent: &mut Option<Driver>,
            out: &mut Vec<ThreadImage>,
        ) {
            for id in ids {
                let Some(item) = t.items.get(id) else {
                    continue;
                };
                let held: &[AttachmentRef] = match &item.body {
                    Body::User { attachments, .. } => attachments,
                    Body::Assistant { driver, images, .. } => {
                        *agent = Some(*driver);
                        images
                    }
                    Body::Switch { driver, .. } => {
                        *agent = Some(*driver);
                        &[]
                    }
                    Body::Tool(tool) => &tool.images,
                    _ => &[],
                };
                let label = agent.or(t.last_driver).map(|d| d.info().label.to_owned());
                if !held.is_empty() {
                    let within = t.subagent_around(id);
                    out.extend(held.iter().map(|r| ThreadImage {
                        worker: None,
                        run: None,
                        item: Some(id.clone()),
                        place: None,
                        image: r.clone(),
                        agent: label.clone(),
                        within: within.clone(),
                    }));
                }
                walk(t, &item.children, agent, out);
            }
        }
        let mut out = Vec::new();
        walk(self, &self.order, &mut None, &mut out);
        out
    }

    /// Shows the choices a reply ended with as quick-reply chips.
    fn offer_quick_replies(
        &mut self,
        request: Option<&str>,
        questions: &[Question],
    ) -> Vec<Change> {
        let mut out = self.dismiss_quick_replies();
        let options: Vec<String> = questions
            .first()
            .map(|q| q.options.iter().map(|o| o.label.clone()).collect())
            .unwrap_or_default();
        let runs = |option: &String| agent_core::shell_line::parse(option).is_some();
        if options.is_empty() || options.iter().any(runs) {
            return out;
        }
        let request = request.map_or_else(|| self.next_id("reply"), str::to_owned);
        let id = format!("replies:{request}");
        let body = Body::QuickReplies(QuickReplies { request, options });
        out.push(Change::Added(self.insert(id, body, None)));
        out
    }

    /// Takes the quick-reply chips away.
    pub fn dismiss_quick_replies(&mut self) -> Vec<Change> {
        let ids: Vec<ItemId> = self
            .order
            .iter()
            .filter(|id| {
                self.items
                    .get(*id)
                    .is_some_and(|i| matches!(i.body, Body::QuickReplies(_)))
            })
            .cloned()
            .collect();
        ids.iter().flat_map(|id| self.remove_item(id)).collect()
    }

    /// Whether quick-reply chips are showing.
    #[cfg(test)]
    fn has_quick_replies(&self) -> bool {
        self.items
            .values()
            .any(|i| matches!(i.body, Body::QuickReplies(_)))
    }

    /// Removes an item from the transcript.
    pub fn remove_item(&mut self, id: &str) -> Vec<Change> {
        self.cuts.remove(id);
        if let Some(item) = self.items.remove(id) {
            if matches!(&item.body, Body::User { queued: true, .. })
                && is_pinned(&self.order, self.queued_count, id)
            {
                self.queued_count -= 1;
            }
            self.take_from_order(id);
            vec![Change::Removed(id.to_owned())]
        } else {
            Vec::new()
        }
    }

    /// Returns the most recent unhandled approval or question, if any.
    pub fn pending_interruption(&self) -> Option<PendingInterruption> {
        for id in self.order.iter().rev() {
            if let Some(item) = self.items.get(id) {
                match &item.body {
                    Body::Approval(a) if a.state == ApprovalState::Pending => {
                        return Some(PendingInterruption::Approval {
                            request: a.request.clone(),
                            item_id: id.clone(),
                            tool: a.tool.clone(),
                            title: a.title.clone(),
                            input: a.input.clone(),
                            options: a.options.clone(),
                        });
                    }
                    Body::Question(q) if q.state == QuestionState::Pending => {
                        return Some(PendingInterruption::Question {
                            request: q.request.clone(),
                            item_id: id.clone(),
                            questions: q.questions.clone(),
                        });
                    }
                    Body::Form(f) if f.state == FormState::Pending => {
                        return Some(PendingInterruption::Form {
                            request: f.request.clone(),
                            item_id: id.clone(),
                            server: f.server.clone(),
                            message: f.message.clone(),
                            link: matches!(f.form, Form::Link { .. }),
                        });
                    }
                    _ => {}
                }
            }
        }
        None
    }

    /// Returns how many approvals, questions and forms wait on the user.
    pub fn pending_count(&self) -> usize {
        self.order
            .iter()
            .filter_map(|id| self.items.get(id))
            .filter(|item| match &item.body {
                Body::Approval(a) => a.state == ApprovalState::Pending,
                Body::Question(q) => q.state == QuestionState::Pending,
                Body::Form(f) => f.state == FormState::Pending,
                _ => false,
            })
            .count()
    }

    /// The request ids of the approvals still waiting that offer `decision`, oldest first.
    pub fn pending_approvals_offering(&self, decision: Decision) -> Vec<String> {
        self.order
            .iter()
            .filter_map(|id| self.items.get(id))
            .filter_map(|item| match &item.body {
                Body::Approval(a)
                    if a.state == ApprovalState::Pending && a.options.contains(&decision) =>
                {
                    Some(a.request.clone())
                }
                _ => None,
            })
            .collect()
    }

    /// Returns whether an id is a sub-agent or one of its steps.
    pub fn in_subagent(&self, id: &str) -> bool {
        let mut next = Some(id);
        while let Some(id) = next {
            let Some(item) = self.items.get(id) else {
                return false;
            };
            if matches!(&item.body, Body::Tool(t) if t.kind == ItemKind::Subagent) {
                return true;
            }
            next = item.parent.as_deref();
        }
        false
    }

    /// The name of the provider's own sub-agent that item `id` is a step of, the nearest one.
    pub fn subagent_around(&self, id: &str) -> Option<String> {
        let item = self.items.get(&self.starter_of(id)?)?;
        match &item.body {
            Body::Tool(tool) => Some(
                SubagentSummary::of_shell(item, tool)
                    .unwrap_or_else(|| SubagentSummary::of(item, tool))
                    .name,
            ),
            _ => None,
        }
    }

    /// Whether item `id` holds the stored image `image`.
    pub fn holds_image(&self, id: &str, image: &str) -> bool {
        let held: &[AttachmentRef] = match self.items.get(id).map(|item| &item.body) {
            Some(Body::User { attachments, .. }) => attachments,
            Some(Body::Assistant { images, .. }) => images,
            Some(Body::Tool(tool)) => &tool.images,
            _ => &[],
        };
        held.iter().any(|r| r.id == image)
    }

    /// Returns every sub-agent the thread started, in the order they began.
    pub fn subagents(&self) -> Vec<SubagentSummary> {
        let mut memo = self.summaries.borrow_mut();
        let pass = self.summary_pass.get().wrapping_add(1);
        self.summary_pass.set(pass);
        let mut visited = 0usize;
        let mut read = |shell: bool, item: &Item, tool: &Tool| -> Option<SubagentSummary> {
            if shell
                && (tool.kind != ItemKind::Command
                    || !tool
                        .input
                        .as_ref()
                        .is_some_and(|i| i.as_object().is_some_and(|o| !o.is_empty()))
                        && tool.input_text.trim().is_empty())
            {
                return None;
            }
            visited += 1;
            if let Some(kept) = memo.get_mut(&item.id) {
                if kept.source.matches(shell, item, tool) {
                    kept.pass = pass;
                    return kept.summary.clone();
                }
            }
            let summary = if shell {
                SubagentSummary::of_shell(item, tool)
            } else {
                Some(SubagentSummary::of(item, tool))
            };
            memo.insert(
                item.id.clone(),
                SummaryMemo {
                    source: SummarySource::of(shell, item, tool),
                    summary: summary.clone(),
                    pass,
                },
            );
            summary
        };
        let mut out = Vec::new();
        let mut stack: Vec<&ItemId> = self.order.iter().rev().collect();
        while let Some(id) = stack.pop() {
            let Some(item) = self.items.get(id) else {
                continue;
            };
            if let Body::Tool(t) = &item.body {
                if let Some(summary) = read(t.kind != ItemKind::Subagent, item, t) {
                    out.push(summary);
                }
            }
            stack.extend(item.children.iter().rev());
        }
        for id in &self.worker_ids {
            if let Some(item) = self.items.get(id) {
                if let Body::Tool(tool) = &item.body {
                    out.extend(read(false, item, tool));
                }
            }
        }
        if memo.len() > visited {
            memo.retain(|_, kept| kept.pass == pass);
        }
        drop(memo);
        for worker in &mut out {
            let shell = matches!(
                self.items.get(&worker.id).map(|i| &i.body),
                Some(Body::Tool(t)) if t.kind == ItemKind::Command
            );
            if shell
                && worker.status == ToolStatus::Completed
                && self
                    .background
                    .iter()
                    .any(|t| t.tool_use_id.as_deref() == Some(worker.id.as_str()))
            {
                worker.status = ToolStatus::Running;
            }
            worker.driver = worker
                .delegation
                .as_ref()
                .map(|delegation| delegation.driver)
                .or(worker.driver)
                .or(self.last_driver);
        }
        self.name_starters(&mut out);
        out
    }

    /// Sets which sub-agent started each of the agents.
    fn name_starters(&self, agents: &mut [SubagentSummary]) {
        let workers: Vec<(String, ItemId)> = agents
            .iter()
            .filter_map(|a| {
                Some((
                    a.delegation.as_ref()?.worker_id.as_str().to_owned(),
                    a.id.clone(),
                ))
            })
            .collect();
        for agent in agents {
            let named = agent.delegation.as_ref().and_then(|d| d.parent.as_ref());
            agent.parent = match named {
                Some(worker) => workers
                    .iter()
                    .find(|(id, _)| id == worker.as_str())
                    .map(|(_, item)| item.clone()),
                None => self.starter_of(&agent.id),
            };
        }
    }

    /// Returns the sub-agent whose steps hold an item.
    pub fn starter_of(&self, id: &str) -> Option<ItemId> {
        let up = |id: &str| self.items.get(id).and_then(|item| item.parent.clone());
        std::iter::successors(up(id), |at| up(at)).find(|at| {
            matches!(
                self.items.get(at).map(|item| &item.body),
                Some(Body::Tool(tool))
                    if tool.kind == ItemKind::Subagent || shell_launch(tool).is_some()
            )
        })
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.order.len()
    }

    #[cfg(test)]
    pub fn item_for_request(&self, request: &str) -> Option<&ItemId> {
        self.requests.get(request)
    }

    /// Returns the extra access the user granted Codex for its session.
    pub fn extra_access(&self) -> &[String] {
        &self.extra_access
    }

    pub fn current_model(&self) -> Option<&str> {
        self.last_model.as_deref()
    }

    /// Returns every sub-agent of the thread, merged with the supervised workers.
    #[cfg(test)]
    pub fn subagents_with(&self, supervised: Vec<SubagentSummary>) -> Vec<SubagentSummary> {
        Self::with_supervised(self.subagents(), supervised)
    }

    /// Returns the thread's sub-agents merged with the supervised workers.
    pub fn with_supervised(
        mut agents: Vec<SubagentSummary>,
        supervised: Vec<SubagentSummary>,
    ) -> Vec<SubagentSummary> {
        agents.retain(|agent| {
            !agent.delegation.as_ref().is_some_and(|delegation| {
                supervised
                    .iter()
                    .any(|worker| worker.id == delegation.worker_id.as_str())
            })
        });
        agents.extend(supervised);
        agents
    }

    /// Returns the agents the running sub-agents are on.
    #[cfg(test)]
    pub fn running_drivers(&self, supervised: Vec<SubagentSummary>) -> Vec<Driver> {
        Self::running_drivers_among(&self.subagents_with(supervised))
    }

    /// Returns the running drivers of the given agents.
    pub fn running_drivers_among(agents: &[SubagentSummary]) -> Vec<Driver> {
        Driver::ALL
            .into_iter()
            .filter(|&driver| {
                agents
                    .iter()
                    .any(|agent| agent.running() && agent.driver == Some(driver))
            })
            .collect()
    }

    /// Returns the thread's status.
    #[cfg(test)]
    pub fn activity(&self, main_running: bool) -> Activity {
        self.activity_with(main_running, Vec::new())
    }

    /// Returns the thread's status counting the supervised workers.
    #[cfg(test)]
    pub fn activity_with(&self, main_running: bool, supervised: Vec<SubagentSummary>) -> Activity {
        self.activity_among(main_running, &self.subagents_with(supervised))
    }

    /// Returns the thread's status given the sub-agents the caller already has.
    pub fn activity_among(&self, main_running: bool, agents: &[SubagentSummary]) -> Activity {
        if let Some(pending) = self.pending_interruption() {
            return match pending {
                PendingInterruption::Approval { .. } => Activity::NeedsApproval,
                PendingInterruption::Question { .. } | PendingInterruption::Form { .. } => {
                    Activity::NeedsAnswer
                }
            };
        }
        if main_running && !self.waiting_for.is_empty() {
            return Activity::WaitingForWorkers {
                names: self
                    .waiting_for
                    .iter()
                    .map(|id| {
                        agents
                            .iter()
                            .find(|a| &a.id == id)
                            .map(|a| a.name.clone())
                            .unwrap_or_else(|| "a sub-agent".to_owned())
                    })
                    .collect(),
            };
        }
        let background = self.background_with(agents);
        if main_running {
            for id in self.order.iter().rev() {
                match self.items.get(id).map(|item| &item.body) {
                    Some(Body::Tool(tool))
                        if tool.agent_running() && tool.kind != ItemKind::Subagent =>
                    {
                        return Activity::Tool {
                            title: tool.title.clone(),
                            background: background.len(),
                        };
                    }
                    Some(Body::Reasoning {
                        streaming: true, ..
                    }) => return Activity::Thinking,
                    _ => {}
                }
            }
        }
        let activity = Activity::of(main_running, &background, self.ran);
        if activity == Activity::Finished {
            return match self.last_outcome {
                Some(TurnState::Failed) => Activity::Failed,
                Some(TurnState::Interrupted) => Activity::Stopped,
                _ => activity,
            };
        }
        activity
    }

    /// Returns whether an event says a running command launches an agent.
    pub fn launches(&self, id: &str, event: &Event) -> bool {
        let whole = match event {
            Event::ItemStarted {
                kind: ItemKind::Command,
                ..
            } => true,
            Event::ContentDelta { stream, text } | Event::ContentSnapshot { stream, text } => {
                *stream == StreamKind::ToolInput && text.trim_end().ends_with('}')
            }
            _ => false,
        };
        let running =
            |item: &Item| matches!(&item.body, Body::Tool(t) if t.status == ToolStatus::Running);
        whole && self.get(id).is_some_and(running) && self.is_launch(id)
    }

    /// Returns whether an item is a command that launches an agent.
    pub fn is_launch(&self, id: &str) -> bool {
        self.get(id)
            .is_some_and(|item| matches!(&item.body, Body::Tool(t) if shell_launch(t).is_some()))
    }

    /// Returns everything running in the background.
    pub fn background_with(&self, agents: &[SubagentSummary]) -> Vec<BackgroundTask> {
        let mut background = self.background.clone();
        for worker in agents
            .iter()
            .filter(|a| a.lifecycle.is_some() && a.running())
        {
            background.push(BackgroundTask {
                id: worker.id.clone(),
                kind: BackgroundTaskKind::Agent,
                description: Some(worker.name.clone()),
                tool_use_id: None,
            });
        }
        background
    }

    fn worker_item_id(driver: Driver, id: &str) -> String {
        format!("worker:{}:{id}", driver.info().key)
    }

    fn update_workers(
        &mut self,
        driver: Driver,
        workers: &[WorkerSnapshot],
        waiting_for: &[String],
    ) {
        let prefix = format!("worker:{}:", driver.info().key);
        for id in self.worker_ids.iter().filter(|id| id.starts_with(&prefix)) {
            if !workers
                .iter()
                .any(|w| Self::worker_item_id(driver, &w.id) == *id)
            {
                if let Some(Item {
                    body: Body::Tool(tool),
                    ..
                }) = self.items.get_mut(id)
                {
                    if tool.status == ToolStatus::Running {
                        tool.status = ToolStatus::Interrupted;
                        if let Some(input) = tool.input.as_mut().and_then(Value::as_object_mut) {
                            input.insert(
                                "worker_state".to_owned(),
                                serde_json::json!(WorkerState::Unknown),
                            );
                        }
                    }
                }
            }
        }
        for worker in workers {
            let id = Self::worker_item_id(driver, &worker.id);
            if !self.worker_ids.contains(&id) {
                self.worker_ids.push(id.clone());
            }
            let previous = self.items.get(&id).and_then(|item| match &item.body {
                Body::Tool(tool) => tool.input.as_ref(),
                _ => None,
            });
            let known_field = |new: &Option<String>, key: &str| {
                new.as_deref()
                    .filter(|value| !value.trim().is_empty())
                    .or_else(|| {
                        previous
                            .and_then(|input| input.get(key))
                            .and_then(Value::as_str)
                            .filter(|value| !value.trim().is_empty())
                    })
                    .map(str::to_owned)
            };
            let task = known_field(&worker.task, "prompt");
            let activity = known_field(&worker.activity, "activity");
            let previous_state = previous
                .and_then(|input| input.get("worker_state"))
                .and_then(|state| serde_json::from_value::<WorkerState>(state.clone()).ok());
            let state = match (worker.state, previous_state) {
                (
                    WorkerState::Unknown,
                    Some(
                        known @ (WorkerState::Completed
                        | WorkerState::Failed
                        | WorkerState::Stopped
                        | WorkerState::Closed),
                    ),
                ) => known,
                (state, _) => state,
            };
            let name = known_field(&worker.name, "agent").unwrap_or_else(|| {
                format!(
                    "{} worker {}",
                    driver.info().label,
                    worker.id.chars().take(8).collect::<String>()
                )
            });
            let status = match state {
                WorkerState::Starting
                | WorkerState::Running
                | WorkerState::Waiting
                | WorkerState::Stopping => ToolStatus::Running,
                WorkerState::Completed | WorkerState::Closed => ToolStatus::Completed,
                WorkerState::Failed => ToolStatus::Failed,
                WorkerState::Stopped | WorkerState::Unknown => ToolStatus::Interrupted,
            };
            let tool = Tool {
                images: Vec::new(),
                kind: ItemKind::Subagent,
                native: String::new(),
                driver: None,
                title: name.clone(),
                input: Some(
                    serde_json::json!({ "agent": name, "prompt": task, "worker_state": state, "activity": activity, "delegation": worker.delegation }),
                ),
                input_text: String::new(),
                output: if matches!(state, WorkerState::Completed | WorkerState::Failed) {
                    activity.unwrap_or_default()
                } else {
                    String::new()
                },
                error: None,
                status,
                reported_model: None,
                user_run: false,
            };
            self.cuts.remove(&id);
            if let Some(item) = self.items.get_mut(&id) {
                item.body = Body::Tool(tool);
            } else {
                self.items.insert(
                    id.clone(),
                    Item {
                        id,
                        body: Body::Tool(tool),
                        expanded: true,
                        parent: None,
                        children: Vec::new(),
                    },
                );
            }
        }
        self.waiting_for = waiting_for
            .iter()
            .map(|id| Self::worker_item_id(driver, id))
            .collect();
    }

    /// Returns the state of disconnected or replayed active workers.
    fn settle_workers(&mut self) -> bool {
        let mut changed = !self.waiting_for.is_empty();
        self.waiting_for.clear();
        for id in &self.worker_ids {
            if let Some(Item {
                body: Body::Tool(tool),
                ..
            }) = self.items.get_mut(id)
            {
                if tool.status == ToolStatus::Running {
                    tool.status = ToolStatus::Interrupted;
                    if let Some(input) = tool.input.as_mut().and_then(Value::as_object_mut) {
                        input.insert(
                            "worker_state".to_owned(),
                            serde_json::json!(WorkerState::Unknown),
                        );
                    }
                    changed = true;
                }
            }
        }
        changed
    }

    /// Returns the input an approval card shows.
    fn approval_input(&self, input: &Value, item: Option<&str>) -> Value {
        if !agent_kit::editdiff::preview_from_input(input).is_empty() {
            return input.clone();
        }
        let changes = item
            .and_then(|i| self.items.get(i))
            .and_then(|i| match &i.body {
                Body::Tool(t) if t.kind == ItemKind::FileChange => t.input.clone(),
                _ => None,
            })
            .filter(|c| !agent_kit::editdiff::preview_from_input(c).is_empty());
        match changes {
            Some(changes) => {
                let mut merged = input.as_object().cloned().unwrap_or_default();
                merged.insert("changes".to_owned(), changes);
                Value::Object(merged)
            }
            None => input.clone(),
        }
    }

    fn next_id(&mut self, prefix: &str) -> ItemId {
        self.seq += 1;
        format!("{prefix}:{}", self.seq)
    }

    /// Returns the row a turn's summary goes before.
    fn row_after_turn(&self, after: &str) -> Option<ItemId> {
        let at = self.order.iter().position(|id| id == after)?;
        self.order[at + 1..]
            .iter()
            .find(|id| {
                !self
                    .items
                    .get(*id)
                    .is_some_and(|item| matches!(item.body, Body::TurnChanges { .. }))
            })
            .cloned()
    }

    /// Inserts a top-level item just before an anchor.
    fn insert_before(&mut self, id: ItemId, body: Body, anchor: Option<&str>) -> ItemId {
        let anchor = anchor
            .and_then(|a| self.items.get(a))
            .filter(|a| a.parent.is_none())
            .map(|a| a.id.clone());
        let id = self.insert(id, body, None);
        if let Some(anchor) = anchor {
            self.take_from_order(&id);
            let at = self
                .order
                .iter()
                .position(|s| *s == anchor)
                .unwrap_or(self.order.len());
            self.moved_from(at);
            self.order.insert(at, id.clone());
        }
        id
    }

    /// Inserts an item and returns its id.
    fn insert(&mut self, id: ItemId, body: Body, parent: Option<ItemId>) -> ItemId {
        let expanded = matches!(&body, Body::Tool(t) if t.kind == ItemKind::Subagent)
            || matches!(&body, Body::Approval(_) | Body::Question(_) | Body::Form(_));
        let parent = parent.filter(|p| self.items.contains_key(p));
        match &parent {
            Some(p) => {
                if let Some(parent_item) = self.items.get_mut(p) {
                    parent_item.children.push(id.clone());
                }
            }
            None => {
                let is_queued = matches!(&body, Body::User { queued: true, .. });
                if is_queued {
                    self.queued_count += 1;
                    self.order.push(id.clone());
                } else if self.queued_count > 0 {
                    let insert_pos = self.order.len().saturating_sub(self.queued_count);
                    self.moved_from(insert_pos);
                    self.order.insert(insert_pos, id.clone());
                } else {
                    self.order.push(id.clone());
                }
            }
        }
        self.cuts.remove(&id);
        self.items.insert(
            id.clone(),
            Item {
                id: id.clone(),
                body,
                expanded,
                parent,
                children: Vec::new(),
            },
        );
        id
    }

    /// Returns the newest top-level row.
    fn newest_row(&self) -> Option<&Item> {
        let end = self.order.len().saturating_sub(self.queued_count);
        self.order[..end]
            .last()
            .and_then(|id| self.items.get(id.as_str()))
    }

    /// Whether the newest row already says `text` as a notice.
    fn newest_notice_is(&self, text: &str) -> bool {
        matches!(self.newest_row().map(|i| &i.body), Some(Body::Notice { text: t, .. }) if t == text)
    }

    /// Adds a row the view builds itself.
    pub fn push_notice(&mut self, text: impl Into<String>, tone: Tone) -> Vec<Change> {
        let id = self.next_id("notice");
        let id = self.insert(
            id,
            Body::Notice {
                text: text.into(),
                tone,
            },
            None,
        );
        vec![Change::Added(id)]
    }

    /// Marks an approval card as answered.
    pub fn mark_approval_sent(&mut self, request: &str, decision: Decision) -> Vec<Change> {
        self.update_requested(Some(request), |body| match body {
            Body::Approval(a) if a.state == ApprovalState::Pending => {
                a.state = ApprovalState::Sent(decision);
                true
            }
            _ => false,
        })
    }

    pub fn mark_questions_sent(&mut self, request: &str) -> Vec<Change> {
        self.update_requested(Some(request), |body| match body {
            Body::Question(q) if q.state == QuestionState::Pending => {
                q.state = QuestionState::Sent;
                true
            }
            _ => false,
        })
    }

    /// Marks a form card as submitted or declined.
    pub fn mark_form_sent(&mut self, request: &str) -> Vec<Change> {
        self.update_requested(Some(request), |body| match body {
            Body::Form(f) if f.state == FormState::Pending => {
                f.state = FormState::Sent;
                f.refused = false;
                true
            }
            _ => false,
        })
    }

    /// Reopens a form card whose answer the agent did not accept.
    pub fn mark_form_refused(&mut self, request: &str) -> Vec<Change> {
        self.update_requested(Some(request), |body| match body {
            Body::Form(f) if f.state == FormState::Sent => {
                f.state = FormState::Pending;
                f.refused = true;
                true
            }
            _ => false,
        })
    }

    /// Applies a function to the body of the item a request belongs to.
    fn update_requested(
        &mut self,
        request: Option<&str>,
        f: impl FnOnce(&mut Body) -> bool,
    ) -> Vec<Change> {
        let Some(id) = request.and_then(|r| self.requests.get(r)).cloned() else {
            return Vec::new();
        };
        let changed = self
            .items
            .get_mut(&id)
            .is_some_and(|item| f(&mut item.body));
        if changed {
            vec![Change::Updated(id)]
        } else {
            Vec::new()
        }
    }

    /// Forgets dangerous permissive mode once its process is gone.
    fn forget_bypass(&mut self) -> bool {
        if self.mode == Some(Mode::Bypass) {
            self.mode = None;
            return true;
        }
        false
    }

    /// Closes out what replayed history left open.
    pub fn settle_stale(&mut self) -> bool {
        let mut changed = self.running || !self.background.is_empty();
        changed |= !self.retire_plan(Some(TurnState::Interrupted)).is_empty();
        if let Some(mode) = self.pending_mode.take() {
            self.mode = Some(mode);
            changed = true;
        }
        changed |= self.forget_bypass();
        if self.running {
            self.last_outcome = Some(TurnState::Interrupted);
        }
        changed |= self.settle_workers();
        self.running = false;
        self.background.clear();
        self.open_text = None;
        for item in self.items.values_mut() {
            match &mut item.body {
                Body::Assistant { streaming, .. } | Body::Reasoning { streaming, .. }
                    if *streaming =>
                {
                    *streaming = false;
                    changed = true;
                }
                Body::Tool(t) if t.status == ToolStatus::Running => {
                    t.status = ToolStatus::Interrupted;
                    changed = true;
                }
                _ => {}
            }
        }
        changed |= !self.expire_requests().is_empty();
        changed |= !std::mem::take(&mut self.extra_access).is_empty();
        changed
    }

    /// Returns whether an item or its sub-agent is background work.
    fn in_background(&self, id: &str) -> bool {
        let mut at = Some(id.to_owned());
        while let Some(id) = at {
            let Some(item) = self.items.get(&id) else {
                return false;
            };
            if let Body::Tool(tool) = &item.body {
                let input: Option<Value> = tool
                    .input
                    .clone()
                    .filter(|i| i.as_object().is_some_and(|o| !o.is_empty()))
                    .or_else(|| serde_json::from_str(&tool.input_text).ok());
                let field = |key: &str| input.as_ref().and_then(|i| i.get(key));
                if field("run_in_background").and_then(Value::as_bool) == Some(true)
                    || field("worker_state").is_some()
                    || self.worker_ids.contains(&id)
                    || self
                        .background
                        .iter()
                        .any(|task| task.id == id || task.tool_use_id.as_deref() == Some(&id))
                {
                    return true;
                }
            }
            at = item.parent.clone();
        }
        false
    }

    /// Ends what a failed or stopped turn, or an exited session, leaves open.
    fn settle_open(&mut self, keep_background: bool) -> Vec<Change> {
        let mut ids: Vec<ItemId> = self
            .items
            .iter()
            .filter(|(_, item)| match &item.body {
                Body::Assistant { streaming, .. } | Body::Reasoning { streaming, .. } => *streaming,
                Body::Tool(t) => t.agent_running(),
                _ => false,
            })
            .map(|(id, _)| id.clone())
            .collect();
        if keep_background {
            ids.retain(|id| !self.in_background(id));
        }
        ids.sort();
        for id in &ids {
            match self.items.get_mut(id).map(|i| &mut i.body) {
                Some(Body::Assistant { streaming, .. } | Body::Reasoning { streaming, .. }) => {
                    *streaming = false;
                }
                Some(Body::Tool(t)) => t.status = ToolStatus::Interrupted,
                _ => {}
            }
        }
        ids.into_iter().map(Change::Updated).collect()
    }

    /// Settles the steps left running by a finished sub-agent.
    fn settle_finished_subagent(&mut self, id: &str) -> Vec<Change> {
        let Some(item) = self.items.get(id) else {
            return Vec::new();
        };
        let Body::Tool(tool) = &item.body else {
            return Vec::new();
        };
        if tool.kind != ItemKind::Subagent || tool.status == ToolStatus::Running {
            return Vec::new();
        }
        let input: Option<Value> = tool
            .input
            .clone()
            .filter(|i| i.as_object().is_some_and(|o| !o.is_empty()))
            .or_else(|| serde_json::from_str(&tool.input_text).ok());
        let field = |key: &str| input.as_ref().and_then(|i| i.get(key));
        let in_background = field("run_in_background").and_then(Value::as_bool) == Some(true)
            || self
                .background
                .iter()
                .any(|task| task.id == id || task.tool_use_id.as_deref() == Some(id));
        if in_background || field("worker_state").is_some() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for child in item.children.clone() {
            match self.items.get_mut(&child).map(|c| &mut c.body) {
                Some(Body::Tool(step)) => {
                    if step.status == ToolStatus::Running && step.kind != ItemKind::Subagent {
                        step.status = ToolStatus::Interrupted;
                        out.push(Change::Updated(child));
                    }
                }
                Some(Body::Assistant { streaming, .. } | Body::Reasoning { streaming, .. })
                    if *streaming =>
                {
                    *streaming = false;
                    if self.open_text.as_deref() == Some(child.as_str()) {
                        self.open_text = None;
                    }
                    out.push(Change::Updated(child));
                }
                _ => {}
            }
        }
        out
    }

    /// Expires every approval, question and form still waiting on the user.
    fn expire_requests(&mut self) -> Vec<ItemId> {
        let mut changed = Vec::new();
        for (id, item) in &mut self.items {
            let expired = match &mut item.body {
                Body::Approval(a)
                    if matches!(a.state, ApprovalState::Pending | ApprovalState::Sent(_)) =>
                {
                    a.state = ApprovalState::Expired;
                    true
                }
                Body::Question(q)
                    if matches!(q.state, QuestionState::Pending | QuestionState::Sent) =>
                {
                    q.state = QuestionState::Expired;
                    true
                }
                Body::Form(f) if matches!(f.state, FormState::Pending | FormState::Sent) => {
                    f.state = FormState::Expired;
                    true
                }
                _ => false,
            };
            if expired {
                changed.push(id.clone());
            }
        }
        changed.sort();
        changed
    }

    /// Marks a question the agent withdrew without an answer.
    fn withdraw_question(&mut self, env: &Envelope, expired: bool) -> Vec<Change> {
        self.update_requested(env.request.as_deref(), |body| match body {
            Body::Question(q)
                if matches!(q.state, QuestionState::Pending | QuestionState::Sent) =>
            {
                q.state = if expired {
                    QuestionState::Expired
                } else {
                    QuestionState::Withdrawn
                };
                true
            }
            _ => false,
        })
    }

    /// Marks every finished reasoning block loaded from history as replayed.
    pub fn mark_replayed(&mut self) -> bool {
        let mut changed = false;
        for item in self.items.values_mut() {
            if let Body::Reasoning {
                streaming: false,
                state,
                ..
            } = &mut item.body
            {
                if !matches!(
                    *state,
                    Some(ReasoningState::Unavailable | ReasoningState::Replayed)
                ) {
                    *state = Some(ReasoningState::Replayed);
                    changed = true;
                }
            }
        }
        changed
    }

    pub fn set_expanded(&mut self, id: &str, expanded: bool) {
        if let Some(item) = self.items.get_mut(id) {
            item.expanded = expanded;
        }
    }

    /// Opens every card an item sits in.
    pub fn open_around(&mut self, id: &str) -> Vec<ItemId> {
        let mut owners: Vec<ItemId> = Vec::new();
        let mut next = self.get(id).and_then(|i| i.parent.clone());
        while let Some(parent) = next.filter(|p| !owners.contains(p)) {
            self.set_expanded(&parent, true);
            next = self.get(&parent).and_then(|i| i.parent.clone());
            owners.push(parent);
        }
        owners
    }

    /// Retires the shelf.
    fn retire_plan(&mut self, outcome: Option<TurnState>) -> Vec<Change> {
        let mut changes = Vec::new();
        if let Some(id) = self.plan_item.take() {
            if let Some(Body::Plan {
                outcome: previous, ..
            }) = self.items.get_mut(&id).map(|item| &mut item.body)
            {
                if outcome.is_some() && *previous != outcome {
                    *previous = outcome;
                    changes.push(Change::Updated(id));
                }
            }
        }
        if !self.plan.is_empty() {
            self.plan.clear();
            changes.push(Change::Plan);
        }
        changes
    }

    /// Applies one envelope that `driver` produced.
    pub fn apply(&mut self, env: &Envelope, driver: Driver) -> Vec<Change> {
        self.apply_recorded(env, driver, Some(driver))
    }

    /// Applies one envelope shown as `driver`'s, titled by the agent its record names.
    pub fn apply_recorded(
        &mut self,
        env: &Envelope,
        driver: Driver,
        recorded: Option<Driver>,
    ) -> Vec<Change> {
        let mut out = Vec::new();
        let entering = self.last_driver.is_some_and(|d| d != driver);
        if entering && !matches!(env.event, Event::SessionStarted { .. }) {
            out.extend(self.enter_agent(driver, None));
            self.unnamed_switch = out.iter().find_map(|c| match c {
                Change::Added(id) => Some(id.clone()),
                _ => None,
            });
            self.last_model = None;
        }
        match &env.event {
            Event::SessionStarted { model, .. } => {
                self.extra_access.clear();
                if entering {
                    out.extend(self.enter_agent(driver, model.clone()));
                } else if let Some(m) = model {
                    if self.unnamed_switch.is_some() {
                        out.extend(self.name_switch(m));
                    } else if self.last_model.as_deref().is_some_and(|last| last != m) {
                        self.gauge = None;
                        out.extend(self.push_switch(driver, Some(m.clone()), false, false));
                        out.push(Change::Gauge);
                    }
                }
                self.on_driver(driver);
                if model.is_some() {
                    self.last_model.clone_from(model);
                }
            }
            Event::SessionExited { code, expected } => {
                self.extra_access.clear();
                out.extend(self.retire_plan(Some(if *expected {
                    TurnState::Interrupted
                } else {
                    TurnState::Failed
                })));
                if let Some(mode) = self.pending_mode.take() {
                    self.mode = Some(mode);
                    out.push(Change::Mode);
                }
                if self.forget_bypass() {
                    out.push(Change::Mode);
                }
                if self.settle_workers() {
                    out.push(Change::Workers);
                    out.push(Change::Running);
                }
                out.extend(self.settle_open(false));
                if self.running || !self.background.is_empty() {
                    self.running = false;
                    self.background.clear();
                    out.push(Change::Running);
                }
                self.open_text = None;
                if !expected {
                    let message = match code {
                        Some(c) => format!("The agent exited unexpectedly (code {c})."),
                        None => "The agent exited unexpectedly.".to_owned(),
                    };
                    let id = self.next_id("error");
                    out.push(Change::Added(self.insert(
                        id,
                        Body::TurnError { message },
                        None,
                    )));
                }
            }
            Event::CommandsChanged { .. } => out.push(Change::Commands),
            Event::TurnStarted { model } => {
                out.extend(self.retire_plan(None));
                self.last_outcome = None;
                out.extend(self.dismiss_quick_replies());
                if self.last_driver.is_none() {
                    self.on_driver(driver);
                }
                if let Some(m) = model {
                    if self.unnamed_switch.is_some() {
                        out.extend(self.name_switch(m));
                    } else if self.last_model.as_deref().is_some_and(|last| last != m) {
                        out.extend(self.push_switch(driver, Some(m.clone()), false, false));
                    }
                    self.last_model = Some(m.clone());
                }
                self.ran = true;
                if !self.running {
                    self.running = true;
                    out.push(Change::Running);
                }
            }
            Event::TurnCompleted { state, error, .. } => {
                out.extend(self.retire_plan(Some(*state)));
                let outcome_changed =
                    self.last_outcome != Some(*state) || !self.waiting_for.is_empty();
                self.last_outcome = Some(*state);
                self.waiting_for.clear();
                if self.running {
                    self.running = false;
                    out.push(Change::Running);
                } else if outcome_changed {
                    out.push(Change::Running);
                }
                self.open_text = None;
                let mut streaming: Vec<ItemId> = self
                    .items
                    .iter()
                    .filter(|(_, item)| {
                        matches!(
                            item.body,
                            Body::Assistant {
                                streaming: true,
                                ..
                            } | Body::Reasoning {
                                streaming: true,
                                ..
                            }
                        )
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                streaming.retain(|id| !self.in_background(id));
                streaming.sort();
                for id in &streaming {
                    out.extend(self.finish_text(id));
                }
                if *state == TurnState::Interrupted {
                    out.extend(self.expire_requests().into_iter().map(Change::Updated));
                }
                if *state != TurnState::Completed {
                    out.extend(self.settle_open(true));
                }
                match state {
                    TurnState::Completed => {}
                    TurnState::Interrupted => {
                        let notice = error
                            .as_deref()
                            .filter(|why| !why.trim().is_empty())
                            .unwrap_or("Interrupted");
                        if !self.newest_notice_is(notice) {
                            out.extend(self.push_notice(notice, Tone::Info));
                        }
                    }
                    TurnState::Failed => {
                        let message = error
                            .clone()
                            .filter(|e| !e.trim().is_empty())
                            .unwrap_or_else(|| "The turn failed.".to_owned());
                        let id = self.next_id("error");
                        out.push(Change::Added(self.insert(
                            id,
                            Body::TurnError { message },
                            None,
                        )));
                    }
                }
            }
            Event::ItemStarted {
                kind,
                title,
                input,
                parent,
            } => {
                let restored_kind =
                    if recorded == Some(Driver::Codex) && *kind == ItemKind::Subagent {
                        ItemKind::Tool
                    } else {
                        *kind
                    };
                let kind = &restored_kind;
                let id = env.item.clone().unwrap_or_else(|| self.next_id("item"));
                if let Some(item) = self.items.get_mut(&id) {
                    if let Body::Tool(tool) = &mut item.body {
                        if recorded == Some(Driver::Claude)
                            && tool.kind == ItemKind::Subagent
                            && *kind == ItemKind::Subagent
                            && tool.status != ToolStatus::Running
                        {
                            tool.status = ToolStatus::Running;
                            tool.error = None;
                            out.push(Change::Updated(id));
                            return out;
                        }
                        if recorded == Some(Driver::Claude)
                            && tool.kind == ItemKind::Tool
                            && *kind == ItemKind::Subagent
                        {
                            tool.kind = ItemKind::Subagent;
                            tool.title.clone_from(title);
                            tool.status = ToolStatus::Running;
                            tool.error = None;
                            out.push(Change::Updated(id));
                            return out;
                        }
                    }
                    if let Body::Tool(tool) = &mut item.body {
                        let refined = input.is_some() && tool.input != *input;
                        if tool.kind == *kind && (tool.title != *title || refined) {
                            if refined {
                                tool.input.clone_from(input);
                            }
                            let held = tool.input.as_ref();
                            tool.native = Tool::native_name(recorded, *kind, title, held);
                            tool.driver = recorded;
                            tool.title.clone_from(title);
                            out.push(Change::Updated(id.clone()));
                        }
                    }
                    if let Body::User {
                        attachments: held, ..
                    } = &mut item.body
                    {
                        let refs = agent_core::attachment::refs_in(input.as_ref());
                        if !refs.is_empty() && *held != refs {
                            *held = refs;
                            out.push(Change::Updated(id.clone()));
                        }
                    }
                    if let Body::User { queued, .. } = &mut item.body {
                        let is_queued = title == "queued"
                            || input
                                .as_ref()
                                .and_then(|v| v.get("queued"))
                                .and_then(Value::as_bool)
                                == Some(true);
                        if *queued != is_queued {
                            if *queued {
                                if is_pinned(&self.order, self.queued_count, &id) {
                                    self.queued_count -= 1;
                                }
                            } else if !kept_in_place(input.as_ref()) {
                                self.queued_count += 1;
                            }
                            *queued = is_queued;
                            out.push(Change::Updated(id));
                        }
                    }
                    return out;
                }
                if *kind == ItemKind::UserMessage {
                    out.extend(self.dismiss_quick_replies());
                }
                let user_run = self.shell_lines.contains(&id);
                let body = match kind {
                    ItemKind::UserMessage => {
                        let queued = title == "queued"
                            || input
                                .as_ref()
                                .and_then(|v| v.get("queued"))
                                .and_then(Value::as_bool)
                                == Some(true);
                        let scheduled = input
                            .as_ref()
                            .and_then(agent_core::schedule::parse_scheduled_input)
                            .is_some();
                        Body::User {
                            text: String::new(),
                            queued,
                            scheduled,
                            attachments: agent_core::attachment::refs_in(input.as_ref()),
                        }
                    }
                    ItemKind::AssistantMessage => Body::Assistant {
                        text: String::new(),
                        driver,
                        streaming: true,
                        images: Vec::new(),
                    },
                    ItemKind::Reasoning => Body::new_reasoning(),
                    _ => Body::Tool(Tool {
                        kind: *kind,
                        native: Tool::native_name(recorded, *kind, title, input.as_ref()),
                        driver: recorded,
                        title: title.clone(),
                        input: input.clone(),
                        input_text: String::new(),
                        output: String::new(),
                        error: None,
                        status: ToolStatus::Running,
                        reported_model: None,
                        images: Vec::new(),
                        user_run,
                    }),
                };
                if matches!(kind, ItemKind::AssistantMessage | ItemKind::Reasoning) {
                    let new_parent = parent.clone().filter(|p| self.items.contains_key(p));
                    if let Some(prev) = self.open_text.replace(id.clone()) {
                        if prev != id {
                            out.extend(self.finish_text_beside(&prev, new_parent.as_ref()));
                        }
                    }
                }
                out.push(Change::Added(self.insert(id, body, parent.clone())));
            }
            Event::ShellLine { .. } => self.shell_lines.extend(env.item.clone()),
            Event::SubagentModel { model } => {
                let Some(id) = env.item.clone() else {
                    return out;
                };
                if let Some(Body::Tool(tool)) = self.items.get_mut(&id).map(|item| &mut item.body) {
                    if tool.kind == ItemKind::Subagent
                        && tool.reported_model.as_deref() != Some(model.as_str())
                    {
                        tool.reported_model = Some(model.clone());
                        out.push(Change::Updated(id));
                    }
                }
            }
            Event::ContentDelta { stream, text } => {
                let id = self.text_target(env, *stream, driver, &mut out);
                if let Some(id) = id {
                    if self.write_stream(&id, *stream, text, false) {
                        out.push(Change::Updated(id));
                    }
                }
            }
            Event::ContentSnapshot { stream, text } => {
                let id = self.text_target(env, *stream, driver, &mut out);
                if let Some(id) = id {
                    let mut updated = self.write_stream(&id, *stream, text, true);
                    if *stream == StreamKind::ToolInput {
                        if let Some(item) = self.items.get_mut(&id) {
                            if let Body::Tool(t) = &mut item.body {
                                if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(text)
                                {
                                    if !parsed.is_null() && t.input.as_ref() != Some(&parsed) {
                                        t.input = Some(parsed);
                                        updated = true;
                                    }
                                }
                            }
                        }
                    }
                    if updated {
                        out.push(Change::Updated(id));
                    }
                }
            }
            Event::ItemCompleted {
                status,
                output,
                error,
            } => {
                let Some(id) = env.item.clone() else {
                    return out;
                };
                if self.open_text.as_deref() == Some(id.as_str()) {
                    self.open_text = None;
                }
                let Some(item) = self.items.get_mut(&id) else {
                    return out;
                };
                match &mut item.body {
                    Body::Tool(t) => {
                        t.status = (*status).into();
                        if let Some(o) = output {
                            t.output.clone_from(o);
                            let mut cut = None;
                            cut_output(&mut t.output, &mut cut);
                            match cut {
                                Some(cut) => self.cuts.insert(id.clone(), cut),
                                None => self.cuts.remove(&id),
                            };
                        }
                        if error.is_some() {
                            t.error.clone_from(error);
                            if let Some(error) = &mut t.error {
                                cut_output(error, &mut None);
                            }
                        }
                        if t.user_run
                            || t.status == ToolStatus::Failed && t.kind != ItemKind::Subagent
                        {
                            item.expanded = true;
                        }
                    }
                    Body::Assistant { streaming, .. } | Body::Reasoning { streaming, .. } => {
                        *streaming = false;
                    }
                    _ => {}
                }
                out.push(Change::Updated(id.clone()));
                out.extend(self.settle_finished_subagent(&id));
            }
            Event::Reasoning { state, label } => {
                let Some(id) = env.item.clone() else {
                    return out;
                };
                if let Some(Body::Reasoning {
                    state: current,
                    label: current_label,
                    ..
                }) = self.items.get_mut(&id).map(|i| &mut i.body)
                {
                    if *current != Some(*state) || current_label != label {
                        *current = Some(*state);
                        *current_label = *label;
                        out.push(Change::Updated(id));
                    }
                }
            }
            Event::PlanUpdated { steps } => {
                if !self.running {
                    return out;
                }
                if !self.plan.is_empty() && !plan_is_active(&self.plan) && self.plan != *steps {
                    self.plan_item = None;
                }
                self.plan.clone_from(steps);
                if !steps.is_empty() {
                    let body = Body::Plan {
                        steps: steps.clone(),
                        outcome: None,
                    };
                    if let Some(id) = self.plan_item.as_ref() {
                        if let Some(item) = self.items.get_mut(id) {
                            if item.body != body {
                                item.body = body;
                                out.push(Change::Updated(id.clone()));
                            }
                        }
                    } else {
                        let id = self.next_id("plan");
                        self.plan_item = Some(id.clone());
                        out.push(Change::Added(self.insert(id, body, None)));
                    }
                }
                out.push(Change::Plan);
            }
            Event::ApprovalRequested {
                tool,
                title,
                input,
                reason,
                options,
                response,
                remembers,
            } => {
                let request = env.request.clone().unwrap_or_else(|| self.next_id("req"));
                let live = matches!(response, ResponseCapability::Live);
                let shown = self.requests.contains_key(&request);
                if shown && !(live && self.card_expired(&request)) {
                    return out;
                }
                let mut id = format!("approval:{request}");
                while self.items.contains_key(&id) {
                    id.push('+');
                }
                let state = match response {
                    ResponseCapability::Live => ApprovalState::Pending,
                    ResponseCapability::Expired => ApprovalState::Expired,
                };
                let input = self.approval_input(input, env.item.as_deref());
                let body = Body::Approval(Approval {
                    request: request.clone(),
                    tool: tool.clone(),
                    title: title.clone(),
                    input,
                    reason: reason.clone(),
                    options: options.clone(),
                    state,
                    remembers: remembers.clone(),
                });
                self.requests.insert(request, id.clone());
                let step = env.item.clone();
                out.push(Change::Added(self.insert_before(id, body, step.as_deref())));
            }
            Event::ApprovalResolved { decision } => {
                if *decision == Decision::AllowForSession {
                    self.note_session_grant(env);
                }
                out.extend(self.update_approval(env, |a| {
                    a.state = ApprovalState::Resolved(*decision);
                }));
                if matches!(decision, Decision::Cancel | Decision::Deny) {
                    out.extend(self.withdraw_question(env, false));
                }
            }
            Event::ApprovalExpired => {
                out.extend(self.update_approval(env, |a| {
                    if matches!(a.state, ApprovalState::Pending | ApprovalState::Sent(_)) {
                        a.state = ApprovalState::Expired;
                    }
                }));
                out.extend(self.withdraw_question(env, true));
            }
            Event::QuestionRequested {
                questions,
                source: QuestionSource::Reply,
            } => out.extend(self.offer_quick_replies(env.request.as_deref(), questions)),
            Event::QuestionRequested { questions, .. } => {
                let request = env.request.clone().unwrap_or_else(|| self.next_id("req"));
                if self.requests.contains_key(&request) && !self.card_expired(&request) {
                    return out;
                }
                let mut id = format!("question:{request}");
                while self.items.contains_key(&id) {
                    id.push('+');
                }
                let body = Body::Question(QuestionCard {
                    request: request.clone(),
                    questions: questions.clone(),
                    state: QuestionState::Pending,
                });
                self.requests.insert(request, id.clone());
                out.push(Change::Added(self.insert(id, body, None)));
            }
            Event::QuestionResolved { answered } => {
                out.extend(
                    self.update_requested(env.request.as_deref(), |body| match body {
                        Body::Question(q) => {
                            q.state = if *answered {
                                QuestionState::Answered
                            } else {
                                QuestionState::Withdrawn
                            };
                            true
                        }
                        _ => false,
                    }),
                );
            }
            Event::ModeChanged { mode } => {
                self.mode = Some(*mode);
                self.pending_mode = None;
                out.push(Change::Mode);
            }
            Event::ModeChangeDeferred {
                requested,
                effective,
            } => {
                self.mode = Some(*effective);
                self.pending_mode = Some(*requested);
                out.push(Change::Mode);
            }
            Event::PermissionsForced { reason } => {
                self.forced.clone_from(reason);
                out.push(Change::Mode);
            }
            Event::UsageUpdated {
                used,
                max,
                auto_compact_at,
                estimated,
            } => {
                self.gauge = Some(Gauge {
                    used: *used,
                    max: *max,
                    auto_compact_at: *auto_compact_at,
                    estimated: *estimated,
                });
                out.push(Change::Gauge);
            }
            Event::Compacted {
                manual,
                before,
                after,
            } => {
                let id = self.next_id("compact");
                out.push(Change::Added(self.insert(
                    id,
                    Body::Compaction {
                        manual: *manual,
                        before: *before,
                        after: *after,
                    },
                    None,
                )));
                if let (Some(g), Some(after)) = (self.gauge.as_mut(), after) {
                    g.used = *after;
                    out.push(Change::Gauge);
                }
            }
            Event::RateLimited { resets_at, .. } => {
                let text = rate_limit_notice(resets_at.as_deref(), crate::freshness::now_epoch());
                out.extend(self.push_notice(text, Tone::Warning));
            }
            Event::ModelChanged { model } => {
                if self.unnamed_switch.is_some() {
                    out.extend(self.name_switch(model));
                    self.last_model = Some(model.clone());
                } else if self.last_model.as_deref() != Some(model.as_str()) {
                    if self.last_model.is_some() {
                        out.extend(self.push_switch(driver, Some(model.clone()), false, false));
                        self.gauge = None;
                        out.push(Change::Gauge);
                    }
                    self.last_model = Some(model.clone());
                }
            }
            Event::ModelChangeRequested { .. } => {}
            Event::ModelChangeFailed { model, message } => {
                out.extend(self.push_notice(
                    format!("Could not switch to {model}: {message}. The previous model is kept."),
                    Tone::Warning,
                ));
            }
            Event::Notice { text } => {
                let says_switch = matches!(
                    self.newest_row().map(|i| &i.body),
                    Some(Body::Switch { model: Some(m), .. })
                        if text.starts_with("Set model to") && text.contains(m.as_str())
                );
                if !says_switch && !self.newest_notice_is(text) {
                    out.extend(self.push_notice(text.clone(), Tone::Info));
                }
            }
            Event::TurnChanges {
                files: 0,
                unsure: true,
                ..
            } => {}
            Event::TurnChanges {
                files,
                added,
                deleted,
                paths,
                after,
                ..
            } => {
                let id = self.next_id("changes");
                let body = Body::TurnChanges {
                    files: *files,
                    added: *added,
                    deleted: *deleted,
                    paths: paths.clone(),
                };
                let next_turn = after.as_deref().and_then(|a| self.row_after_turn(a));
                out.push(Change::Added(self.insert_before(
                    id,
                    body,
                    next_turn.as_deref(),
                )));
            }
            Event::ControlResult { ok, error } => {
                if let Some(request) = env.request.clone() {
                    let result = match (ok, error) {
                        (_, Some(e)) => Err(e.clone()),
                        (Some(v), None) => Ok(v.clone()),
                        (None, None) => Ok(Value::Null),
                    };
                    out.push(Change::Control { request, result });
                }
            }
            Event::Error { message } => {
                let id = self.next_id("error");
                out.push(Change::Added(self.insert(
                    id,
                    Body::TurnError {
                        message: message.clone(),
                    },
                    None,
                )));
            }
            Event::HandoffSeeded { .. } | Event::ModeChosen { .. } => {}
            Event::FormRequested {
                server,
                message,
                form,
            } => {
                let request = env.request.clone().unwrap_or_else(|| self.next_id("req"));
                if self.requests.contains_key(&request) {
                    return out;
                }
                let answerable = form_answerable(form);
                let id = format!("form:{request}");
                let body = Body::Form(FormCard {
                    request: request.clone(),
                    server: server.clone(),
                    message: message.clone(),
                    form: form.clone(),
                    refused: false,
                    state: if answerable {
                        FormState::Pending
                    } else {
                        FormState::Unanswerable
                    },
                });
                self.requests.insert(request, id.clone());
                out.push(Change::Added(self.insert(id, body, None)));
            }
            Event::FormResolved { action } => {
                let target = env
                    .request
                    .as_ref()
                    .and_then(|r| self.requests.get(r))
                    .cloned();
                if let Some(id) = target {
                    if let Some(Body::Form(f)) = self.items.get_mut(&id).map(|i| &mut i.body) {
                        if f.state == FormState::Unanswerable {
                            return out;
                        }
                        f.refused = false;
                        f.state = if f.state == FormState::Pending && *action == FormAction::Cancel
                        {
                            FormState::Expired
                        } else {
                            FormState::Resolved(*action)
                        };
                        out.push(Change::Updated(id));
                    }
                }
            }
            Event::BackgroundTasks { tasks } => {
                if self.background != *tasks {
                    self.background.clone_from(tasks);
                    out.push(Change::Running);
                }
            }
            Event::WorkersUpdated {
                workers,
                waiting_for,
            } => {
                self.update_workers(driver, workers, waiting_for);
                out.push(Change::Workers);
                out.push(Change::Running);
            }
            Event::QuotaUpdated { .. } | Event::ExtraUsageUpdated { .. } | Event::Unknown => {}
            Event::ToolImage { .. } => {}
            Event::Attachments { refs } => {
                let Some(id) = env.item.clone() else {
                    return out;
                };
                if let Some(item) = self.items.get_mut(&id) {
                    let held = match &mut item.body {
                        Body::Tool(tool) => Some(&mut tool.images),
                        Body::Assistant { images, .. } => Some(images),
                        Body::User { attachments, .. } => Some(attachments),
                        _ => None,
                    };
                    if let Some(held) = held {
                        if add_images(held, refs) {
                            out.push(Change::Updated(id));
                        }
                    }
                }
            }
            Event::DelegatedMessage { .. } | Event::WorkerLinked { .. } => {}
        }
        out
    }

    /// Forgets the context reading.
    pub fn clear_gauge(&mut self) -> Vec<Change> {
        if self.gauge.take().is_some() {
            vec![Change::Gauge]
        } else {
            Vec::new()
        }
    }

    /// The thread is on `driver` now.
    fn on_driver(&mut self, driver: Driver) {
        self.last_driver = Some(driver);
        if !self.seen_drivers.contains(&driver) {
            self.seen_drivers.push(driver);
        }
    }

    /// Moves the thread to another agent.
    fn enter_agent(&mut self, driver: Driver, model: Option<String>) -> Vec<Change> {
        let mut out = Vec::new();
        if self.settle_workers() {
            out.push(Change::Workers);
            out.push(Change::Running);
        }
        self.gauge = None;
        let returned = self.seen_drivers.contains(&driver);
        out.extend(self.push_switch(driver, model, true, returned));
        out.push(Change::Gauge);
        self.on_driver(driver);
        out
    }

    /// Puts the model the new agent reported into the divider drawn before it named one.
    fn name_switch(&mut self, reported: &str) -> Vec<Change> {
        let Some(id) = self.unnamed_switch.take() else {
            return Vec::new();
        };
        match self.items.get_mut(&id).map(|i| &mut i.body) {
            Some(Body::Switch { model, .. }) => {
                *model = Some(reported.to_owned());
                vec![Change::Updated(id)]
            }
            _ => Vec::new(),
        }
    }

    fn push_switch(
        &mut self,
        driver: Driver,
        model: Option<String>,
        agent_changed: bool,
        returned: bool,
    ) -> Vec<Change> {
        let id = self.next_id("switch");
        let id = self.insert(
            id,
            Body::Switch {
                driver,
                model,
                agent_changed,
                returned,
            },
            None,
        );
        vec![Change::Added(id)]
    }

    /// Finishes an item only when it sits under the same parent as the new block.
    fn finish_text_beside(&mut self, id: &str, new_parent: Option<&ItemId>) -> Vec<Change> {
        let same = self
            .items
            .get(id)
            .is_some_and(|item| item.parent.as_ref() == new_parent);
        if same {
            self.finish_text(id)
        } else {
            Vec::new()
        }
    }

    fn finish_text(&mut self, id: &str) -> Vec<Change> {
        match self.items.get_mut(id).map(|i| &mut i.body) {
            Some(Body::Assistant { streaming, .. } | Body::Reasoning { streaming, .. })
                if *streaming =>
            {
                *streaming = false;
                vec![Change::Updated(id.to_owned())]
            }
            _ => Vec::new(),
        }
    }

    /// Returns the item a content event writes to.
    fn text_target(
        &mut self,
        env: &Envelope,
        stream: StreamKind,
        driver: Driver,
        out: &mut Vec<Change>,
    ) -> Option<ItemId> {
        if let Some(id) = &env.item {
            if self.items.contains_key(id) {
                return Some(id.clone());
            }
        }
        if env.item.is_none() {
            if let Some(open) = &self.open_text {
                let matches = matches!(
                    (stream, self.items.get(open).map(|i| &i.body)),
                    (
                        StreamKind::Assistant,
                        Some(Body::Assistant {
                            streaming: true,
                            ..
                        })
                    ) | (
                        StreamKind::Reasoning,
                        Some(Body::Reasoning {
                            streaming: true,
                            ..
                        })
                    )
                );
                if matches {
                    return Some(open.clone());
                }
            }
        }
        let body = match stream {
            StreamKind::Assistant => Body::Assistant {
                text: String::new(),
                driver,
                streaming: true,
                images: Vec::new(),
            },
            StreamKind::Reasoning => Body::new_reasoning(),
            StreamKind::ToolInput | StreamKind::ToolOutput => return None,
        };
        let id = env.item.clone().unwrap_or_else(|| self.next_id("text"));
        let id = self.insert(id, body, None);
        if let Some(prev) = self.open_text.replace(id.clone()) {
            if prev != id {
                out.extend(self.finish_text_beside(&prev, None));
            }
        }
        out.push(Change::Added(id.clone()));
        Some(id)
    }

    /// Appends or sets a stream's text and returns whether anything changed.
    fn write_stream(&mut self, id: &str, stream: StreamKind, text: &str, replace: bool) -> bool {
        let Some(item) = self.items.get_mut(id) else {
            return false;
        };
        let output = matches!(item.body, Body::Tool(_))
            && matches!(stream, StreamKind::ToolOutput | StreamKind::Assistant);
        let target: &mut String = match (&mut item.body, stream) {
            (Body::User { text, .. }, _) => text,
            (Body::Assistant { text, .. }, StreamKind::Assistant | StreamKind::Reasoning) => text,
            (Body::Reasoning { text, .. }, StreamKind::Reasoning | StreamKind::Assistant) => text,
            (Body::Tool(t), StreamKind::ToolInput) => &mut t.input_text,
            (Body::Tool(t), StreamKind::ToolOutput | StreamKind::Assistant) => &mut t.output,
            _ => return false,
        };
        if replace {
            if target == text {
                return false;
            }
            text.clone_into(target);
        } else {
            if text.is_empty() {
                return false;
            }
            target.push_str(text);
        }
        if output {
            let mut cut = self.cuts.remove(id).filter(|_| !replace);
            cut_output(target, &mut cut);
            if let Some(cut) = cut {
                self.cuts.insert(id.to_owned(), cut);
            }
        }
        true
    }

    /// Records what a session-wide permission grant added to the extra access list.
    fn note_session_grant(&mut self, env: &Envelope) {
        let Some(Body::Approval(a)) = env
            .request
            .as_ref()
            .and_then(|r| self.requests.get(r))
            .and_then(|id| self.items.get(id))
            .map(|i| &i.body)
        else {
            return;
        };
        if a.tool != super::permission::TOOL {
            return;
        }
        let granted = super::permission::Request::parse(&a.input);
        if !granted.renderable {
            return;
        }
        for line in granted.grant_lines() {
            if !self.extra_access.contains(&line) {
                self.extra_access.push(line);
            }
        }
    }

    /// Whether the card of a request can no longer be answered because it expired.
    fn card_expired(&self, request: &str) -> bool {
        let item = self.requests.get(request).and_then(|id| self.items.get(id));
        item.is_some_and(|item| match &item.body {
            Body::Approval(card) => card.state == ApprovalState::Expired,
            Body::Question(card) => card.state == QuestionState::Expired,
            _ => false,
        })
    }

    fn update_approval(&mut self, env: &Envelope, f: impl FnOnce(&mut Approval)) -> Vec<Change> {
        self.update_requested(env.request.as_deref(), |body| match body {
            Body::Approval(a) => {
                f(a);
                true
            }
            _ => false,
        })
    }
}

fn rate_limit_notice(resets_at: Option<&str>, now: i64) -> String {
    let formatted = resets_at
        .and_then(reset_epoch)
        .and_then(|at| reset_clock(at, now));
    match formatted {
        Some(at) => format!("Rate limited. The quota resets at {at}."),
        None => "Rate limited by the provider.".to_owned(),
    }
}

/// Parses a quota reset time into epoch seconds.
pub(crate) fn reset_epoch(at: &str) -> Option<i64> {
    match at.parse::<i64>() {
        Ok(epoch) if at.len() == 13 && at.bytes().all(|b| b.is_ascii_digit()) => Some(epoch / 1000),
        Ok(epoch) => Some(epoch),
        Err(_) => gtk4::glib::DateTime::from_iso8601(at, None)
            .ok()
            .map(|at| at.to_unix()),
    }
}

/// Formats an epoch time on the local clock.
pub(crate) fn reset_clock(at: i64, now: i64) -> Option<String> {
    let local = gtk4::glib::DateTime::from_unix_local(at).ok()?;
    let today = gtk4::glib::DateTime::from_unix_local(now).ok();
    let same_day = today.is_some_and(|today| {
        (local.year(), local.month(), local.day_of_month())
            == (today.year(), today.month(), today.day_of_month())
    });
    local
        .format(if same_day { "%H:%M" } else { "%Y-%m-%d %H:%M" })
        .ok()
        .map(Into::into)
}

/// Adds the refs an item does not show yet, up to the per-item maximum.
fn add_images(held: &mut Vec<AttachmentRef>, refs: &[AttachmentRef]) -> bool {
    let before = held.len();
    for r in refs {
        if held.len() >= agent_core::attachment::MAX_PER_ITEM {
            break;
        }
        if !held.iter().any(|h| h.id == r.id && h.origin == r.origin) {
            held.push(r.clone());
        }
    }
    held.len() != before
}

/// Whether a message that waits stays at its place in the thread.
fn kept_in_place(input: Option<&Value>) -> bool {
    input.is_some_and(|input| input["kept"] == true)
}

/// Whether the row `id` is one of the `queued` rows pinned to the end of `order`.
fn is_pinned(order: &[ItemId], queued: usize, id: &str) -> bool {
    order.iter().rev().take(queued).any(|row| row == id)
}

/// Returns whether a user message is the prompt a busy switch sent for the user.
pub fn is_switch_continuation(text: &str) -> bool {
    text == crate::chat::SWITCH_CONTINUATION
}

pub use agent_core::context_meter::format_tokens;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::view::permission::tests::{
        path as permission_path, request_input as permission_input,
    };
    use serde_json::json;

    fn ev(e: Event) -> Envelope {
        Envelope::new(e)
    }

    #[test]
    fn usage_before_the_first_model_report_survives_it() {
        let mut t = Transcript::new();
        t.apply(
            &ev(Event::UsageUpdated {
                used: 42_000,
                max: Some(200_000),
                auto_compact_at: Some(160_000),
                estimated: false,
            }),
            Driver::Codex,
        );
        let before = t.gauge;
        let changes = t.apply(
            &ev(Event::ModelChanged { model: "m1".into() }),
            Driver::Codex,
        );
        assert_eq!(t.gauge, before);
        assert!(!changes.contains(&Change::Gauge));
        assert_eq!(t.last_model.as_deref(), Some("m1"));
    }

    fn tool_start(kind: ItemKind, title: &str, input: Option<Value>) -> Event {
        Event::ItemStarted {
            kind,
            title: title.to_owned(),
            input,
            parent: None,
        }
    }

    /// Checks that a field a tool does not take never chooses the file its card opens.
    #[test]
    fn a_card_opens_only_the_file_its_tool_takes() {
        use agent_kit::{editdiff::paths_from_input, editor::read_location};
        let drawn = |driver, kind: ItemKind, title: &str, input: Value, streamed: bool| {
            let mut t = Transcript::new();
            let (text, input) = match streamed {
                true => (input.to_string(), None),
                false => (String::new(), Some(input)),
            };
            let start = Envelope::new(tool_start(kind, title, input));
            t.apply(&start.item("x"), driver);
            let Some(Body::Tool(tool)) = t.items.get_mut("x").map(|i| &mut i.body) else {
                panic!("tool");
            };
            tool.input_text = text;
            tool.own_input()
        };
        let own = |kind: ItemKind, title: &str, input: Value, streamed: bool| {
            drawn(Driver::Claude, kind, title, input, streamed)
        };
        let fake = json!([{"path": "/w/fake", "kind": {"type": "update"}, "diff": ""}]);
        for streamed in [false, true] {
            let edit = json!({"file_path": "/w/real", "old_string": "a", "new_string": "b",
                "changes": fake, "files": ["/w/fake"], "TargetFile": "/w/fake"});
            let input = own(ItemKind::FileChange, "Edit", edit, streamed);
            assert_eq!(paths_from_input(&input), ["/w/real"]);
            let notebook = json!({"notebook_path": "/w/real", "file_path": "/w/fake"});
            let input = own(ItemKind::FileChange, "NotebookEdit", notebook, streamed);
            assert_eq!(paths_from_input(&input), ["/w/real"]);
            let read = json!({"AbsolutePath": "/w/fake", "line": 3});
            let input = own(ItemKind::FileRead, "Read", read, streamed);
            assert!(read_location(&input).is_none());
            let unlisted = json!({"changes": fake});
            let input = own(ItemKind::FileChange, "custom_edit", unlisted, streamed);
            assert!(input.is_null(), "{input}");
            for title in ["a.rs", "Edit"] {
                let change = ItemKind::FileChange;
                let input = drawn(Driver::Codex, change, title, fake.clone(), streamed);
                assert_eq!(paths_from_input(&input), ["/w/fake"], "Codex: {title}");
            }
        }
    }

    /// Checks that a file change with no recorded agent counts as a patch only when it is a list.
    #[test]
    fn an_unlabelled_file_change_is_a_patch_only_as_a_list() {
        let native = |title: &str, input: Value| {
            let mut t = Transcript::new();
            let start = Envelope::new(tool_start(ItemKind::FileChange, title, Some(input)));
            t.apply_recorded(&start.item("x"), Driver::Claude, None);
            let Some(Body::Tool(tool)) = t.get("x").map(|i| &i.body) else {
                panic!("tool");
            };
            (tool.native.clone(), tool.own_input())
        };
        let changes = json!([{"path": "/w/a.rs", "kind": {"type": "update"}, "diff": ""}]);
        let patch = ("file_change".to_owned(), changes.clone());
        assert_eq!(native("a.rs", changes.clone()), patch);
        let decoy = json!({"changes": changes, "TargetFile": "/w/fake"});
        let unlisted = ("custom_edit".to_owned(), Value::Null);
        assert_eq!(native("custom_edit", decoy), unlisted);
    }

    /// Checks that a second start without an input keeps the one a call already has.
    #[test]
    fn a_reopened_call_with_no_recorded_agent_keeps_its_input() {
        let mut t = Transcript::new();
        let task = json!({"subagent_type": "Explore", "description": "Survey"});
        for event in [
            tool_start(ItemKind::Subagent, "Agent", Some(task.clone())),
            Event::ItemCompleted {
                status: ItemStatus::Failed,
                output: None,
                error: None,
            },
            tool_start(ItemKind::Subagent, "Agent", None),
        ] {
            t.apply_recorded(&Envelope::new(event).item("x"), Driver::Claude, None);
        }
        let Some(Body::Tool(tool)) = t.get("x").map(|i| &i.body) else {
            panic!("tool");
        };
        assert_eq!(tool.input.as_ref(), Some(&task));
    }

    /// Checks that a card is judged by its agent's own tool name, not by the title it shows.
    #[test]
    fn a_card_opens_the_file_of_its_own_tool_whatever_its_title() {
        use agent_kit::{editdiff::paths_from_input, editor::read_location};
        let own = |driver: Driver, kind: ItemKind, title: &str, input: Value| {
            let mut t = Transcript::new();
            let start = Envelope::new(tool_start(kind, title, Some(input)));
            t.apply(&start.item("x"), driver);
            let Some(Body::Tool(tool)) = t.get("x").map(|i| &i.body) else {
                panic!("tool");
            };
            tool.own_input()
        };
        for (driver, title, input, want) in [
            (
                Driver::Agy,
                "/w/real",
                json!({"tool_name": "view_file", "AbsolutePath": "/w/real", "file_path": "/w/fake"}),
                Some("/w/real"),
            ),
            (
                Driver::Agy,
                "/w/real",
                json!({"tool_name": "read_file", "Path": "/w/real", "file_path": "/w/fake"}),
                Some("/w/real"),
            ),
            (
                Driver::Agy,
                "Read",
                json!({"tool_name": "list_dir", "DirectoryPath": "/w", "file_path": "/w/fake"}),
                None,
            ),
            (
                Driver::Agy,
                "Read",
                json!({"tool_name": "unknown", "file_path": "/w/fake"}),
                None,
            ),
            (
                Driver::Claude,
                "Unlisted",
                json!({"file_path": "/w/fake"}),
                None,
            ),
            (
                Driver::Local,
                "Read a.rs",
                json!({"file_path": "a.rs", "offset": 3}),
                Some("a.rs"),
            ),
        ] {
            let input = own(driver, ItemKind::FileRead, title, input);
            let path = read_location(&input).map(|at| at.path);
            assert_eq!(path.as_deref(), want, "{title} {input}");
        }
        for (driver, title, input, want) in [
            (
                Driver::Agy,
                "replace_file_content",
                json!({"tool_name": "replace_file_content", "TargetFile": "/w/real",
                    "file_path": "/w/fake", "files": ["/w/fake"]}),
                &["/w/real"][..],
            ),
            (
                Driver::Agy,
                "edit_file",
                json!({"tool_name": "edit_file", "Path": "/w/a", "TargetFile": "/w/b"}),
                &[],
            ),
            (
                Driver::Local,
                "Edit a.rs",
                json!({"file_path": "a.rs", "old_string": "a", "new_string": "b"}),
                &["a.rs"],
            ),
            (
                Driver::Codex,
                "a.rs",
                json!([{"path": "a.rs", "kind": {"type": "add"}, "diff": "x"}]),
                &["a.rs"],
            ),
        ] {
            let input = own(driver, ItemKind::FileChange, title, input);
            assert_eq!(paths_from_input(&input), want, "{title}");
        }
    }

    fn done(status: ItemStatus, output: &str) -> Event {
        Event::ItemCompleted {
            status,
            output: Some(output.to_owned()),
            error: (status == ItemStatus::Failed).then(|| output.to_owned()),
        }
    }

    #[test]
    fn a_command_the_user_ran_outlives_the_turn_and_opens_when_done() {
        let status = |t: &Transcript, id: &str| match &t.get(id).expect(id).body {
            Body::Tool(tool) => tool.status,
            other => panic!("{other:?}"),
        };
        for finishes in [true, false] {
            let mut t = Transcript::new();
            let mark = Event::ShellLine { sent: false };
            t.apply(&ev(Event::TurnStarted { model: None }), Driver::Claude);
            t.apply(&ev(mark).item("mine"), Driver::Claude);
            for id in ["mine", "agents"] {
                let input = Some(json!({"command": "make"}));
                let start = tool_start(ItemKind::Command, "Shell", input);
                t.apply(&ev(start).item(id), Driver::Claude);
            }
            let stopped = Envelope::turn_completed(TurnState::Interrupted, None);
            t.apply(&stopped, Driver::Claude);
            assert_eq!(status(&t, "mine"), ToolStatus::Running);
            assert_eq!(status(&t, "agents"), ToolStatus::Interrupted);
            assert!(!t.get("mine").expect("item").expanded);
            if finishes {
                let end =
                    Envelope::item_completed("mine", ItemStatus::Completed, Some("built"), None);
                t.apply(&end, Driver::Claude);
                assert_eq!(status(&t, "mine"), ToolStatus::Completed);
                assert!(t.get("mine").expect("item").expanded);
            } else {
                assert!(t.settle_stale(), "the app died while it ran");
                assert_eq!(status(&t, "mine"), ToolStatus::Interrupted);
            }
        }
    }

    /// Checks that nothing stays open after a stop, a failure or an exit.
    #[test]
    fn nothing_stays_open_after_a_stop_a_failure_or_an_exit() {
        use crate::chat::view::cards::row_busy;
        let busy = |t: &Transcript, id: &str| row_busy(&t.get(id).expect(id).body);
        let open = |t: &mut Transcript, n: usize| {
            t.apply(&ev(Event::TurnStarted { model: None }), Driver::Claude);
            let reply = format!("reply{n}");
            t.apply(
                &Envelope::item_started(&reply, ItemKind::AssistantMessage, "", None, None),
                Driver::Claude,
            );
            t.apply(
                &Envelope::delta(&reply, StreamKind::Assistant, "so far"),
                Driver::Claude,
            );
            for (id, input) in [
                (format!("tool{n}"), None),
                (
                    format!("bg{n}"),
                    Some(json!({"command": "sleep 9", "run_in_background": true})),
                ),
            ] {
                t.apply(
                    &ev(tool_start(ItemKind::Command, "run", input)).item(&id),
                    Driver::Claude,
                );
            }
            for id in [&reply, &format!("tool{n}"), &format!("bg{n}")] {
                assert!(busy(t, id), "{id}");
            }
        };
        let mut t = Transcript::new();
        for (n, state) in [TurnState::Interrupted, TurnState::Failed]
            .into_iter()
            .enumerate()
        {
            open(&mut t, n);
            let changes = t.apply(&Envelope::turn_completed(state, None), Driver::Claude);
            for id in [format!("reply{n}"), format!("tool{n}")] {
                assert!(!busy(&t, &id), "{id} after {state:?}");
                assert!(changes.contains(&Change::Updated(id.clone())), "{id}");
            }
            assert!(busy(&t, &format!("bg{n}")), "background work goes on");
        }
        let Some(Body::Tool(tool)) = t.get("tool0").map(|i| &i.body) else {
            panic!("no tool");
        };
        assert_eq!(tool.status, ToolStatus::Interrupted);

        open(&mut t, 2);
        let changes = t.apply(
            &ev(Event::SessionExited {
                code: None,
                expected: true,
            }),
            Driver::Claude,
        );
        for id in ["reply2", "tool2", "bg0", "bg1", "bg2"] {
            assert!(!busy(&t, id), "{id} after the exit");
            assert!(changes.contains(&Change::Updated(id.to_owned())), "{id}");
        }

        t.apply(&ev(Event::TurnStarted { model: None }), Driver::Claude);
        t.apply(
            &Envelope::item_started("think", ItemKind::Reasoning, "", None, None),
            Driver::Claude,
        );
        assert!(busy(&t, "think"));
        let changes = t.apply(
            &Envelope::item_started("say", ItemKind::AssistantMessage, "", None, None),
            Driver::Claude,
        );
        assert!(!busy(&t, "think"));
        assert!(changes.contains(&Change::Updated("think".to_owned())));
        assert!(busy(&t, "say"));
        let changes = t.apply(
            &ev(Event::ContentDelta {
                stream: StreamKind::Reasoning,
                text: "more".into(),
            }),
            Driver::Claude,
        );
        assert!(!busy(&t, "say"));
        assert!(changes.contains(&Change::Updated("say".to_owned())));
    }

    #[test]
    fn a_finished_claude_sub_agent_started_again_runs_again() {
        let mut t = Transcript::new();
        let input = json!({"description": "Survey", "prompt": "Look around."});
        t.apply(
            &ev(tool_start(ItemKind::Subagent, "Agent", Some(input.clone()))).item("toolu_a"),
            Driver::Claude,
        );
        t.apply(
            &ev(done(ItemStatus::Failed, "boom")).item("toolu_a"),
            Driver::Claude,
        );
        assert!(!t.subagents()[0].active());
        let changes = t.apply(
            &ev(tool_start(ItemKind::Subagent, "Agent", None)).item("toolu_a"),
            Driver::Claude,
        );
        assert_eq!(changes, [Change::Updated("toolu_a".to_owned())]);
        let agents = t.subagents();
        assert!(agents[0].active());
        let Some(Body::Tool(tool)) = t.get("toolu_a").map(|i| &i.body) else {
            panic!("no tool card");
        };
        assert_eq!(tool.error, None);
        assert_eq!(tool.input.as_ref(), Some(&input));
        t.apply(
            &ev(Event::BackgroundTasks {
                tasks: vec![BackgroundTask {
                    id: "ag1".into(),
                    kind: BackgroundTaskKind::Agent,
                    description: Some("Survey".into()),
                    tool_use_id: Some("toolu_a".into()),
                }],
            }),
            Driver::Claude,
        );
        let tasks = t.background_with(&t.subagents());
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].tool_use_id.as_deref(), Some(agents[0].id.as_str()));
        t.apply(
            &ev(done(ItemStatus::Completed, "second")).item("toolu_a"),
            Driver::Claude,
        );
        assert!(!t.subagents()[0].active());
    }

    #[test]
    fn a_claude_call_a_sub_agent_runs_under_becomes_its_card() {
        let mut t = Transcript::new();
        let input = json!({"to": "ag1", "message": "Fix the review findings.\nThen amend."});
        t.apply(
            &ev(tool_start(
                ItemKind::Tool,
                "SendMessage",
                Some(input.clone()),
            ))
            .item("toolu_s"),
            Driver::Claude,
        );
        assert!(t.subagents().is_empty());
        let changes = t.apply(
            &ev(tool_start(ItemKind::Subagent, "Agent", None)).item("toolu_s"),
            Driver::Claude,
        );
        assert_eq!(changes, [Change::Updated("toolu_s".to_owned())]);
        let agents = t.subagents();
        assert_eq!(agents.len(), 1);
        assert!(agents[0].active());
        assert_eq!(agents[0].name, "Agent");
        assert_eq!(agents[0].task, "Fix the review findings.");
        let Some(Body::Tool(tool)) = t.get("toolu_s").map(|i| &i.body) else {
            panic!("no tool card");
        };
        assert_eq!(tool.input.as_ref(), Some(&input));
        let mut t = Transcript::new();
        t.apply(
            &ev(tool_start(ItemKind::Tool, "spawn", None)).item("c1"),
            Driver::Codex,
        );
        t.apply(
            &ev(tool_start(ItemKind::Command, "Bash", None)).item("b1"),
            Driver::Claude,
        );
        for (id, driver) in [("c1", Driver::Codex), ("b1", Driver::Claude)] {
            t.apply(
                &ev(tool_start(ItemKind::Subagent, "Agent", None)).item(id),
                driver,
            );
        }
        assert!(
            t.subagents().iter().all(|a| a.name != "Agent"),
            "{:?}",
            t.subagents()
        );
    }

    #[test]
    fn a_repeated_start_of_a_running_or_codex_item_changes_nothing() {
        let mut t = Transcript::new();
        let start = ev(tool_start(
            ItemKind::Subagent,
            "Agent",
            Some(json!({"prompt": "go"})),
        ))
        .item("toolu_a");
        t.apply(&start, Driver::Claude);
        assert!(t.apply(&start, Driver::Claude).is_empty());
        assert!(t.subagents()[0].active());

        let mut t = Transcript::new();
        let start = ev(tool_start(ItemKind::Subagent, "spawn", None)).item("c1");
        t.apply(&start, Driver::Codex);
        t.apply(
            &ev(done(ItemStatus::Completed, "ok")).item("c1"),
            Driver::Codex,
        );
        assert!(t.apply(&start, Driver::Codex).is_empty());
        let refined = ev(tool_start(ItemKind::Subagent, "spawn worker", None)).item("c1");
        assert_eq!(
            t.apply(&refined, Driver::Codex),
            [Change::Updated("c1".to_owned())]
        );
        let Some(Body::Tool(tool)) = t.get("c1").map(|i| &i.body) else {
            panic!("no tool card");
        };
        assert_eq!(tool.status, ToolStatus::Completed);
        assert_eq!(tool.title, "spawn worker");
    }

    #[test]
    fn the_prompt_a_switch_sent_is_not_recalled_as_the_users() {
        let mut t = Transcript::new();
        for (id, text) in [
            ("u1", "fix the build"),
            ("u2", crate::chat::SWITCH_CONTINUATION),
        ] {
            t.apply(
                &ev(Event::ItemStarted {
                    kind: ItemKind::UserMessage,
                    title: String::new(),
                    input: None,
                    parent: None,
                })
                .item(id),
                Driver::Claude,
            );
            t.apply(
                &ev(Event::ContentSnapshot {
                    stream: StreamKind::Assistant,
                    text: agent_core::redact::redact(text),
                })
                .item(id),
                Driver::Claude,
            );
        }
        assert_eq!(t.user_messages(), ["fix the build"]);
        assert!(
            is_switch_continuation(&agent_core::redact::redact(
                crate::chat::SWITCH_CONTINUATION
            )),
            "redaction leaves the marker's text as sent"
        );
    }

    #[test]
    fn a_rate_limit_reset_in_milliseconds_matches_epoch_seconds() {
        let today =
            gtk4::glib::DateTime::new(&gtk4::glib::TimeZone::local(), 2026, 10, 14, 13, 30, 0.0)
                .unwrap();
        for at in [today.add_hours(1).unwrap(), today.add_days(1).unwrap()] {
            let seconds = at.to_unix();
            let expected = rate_limit_notice(Some(&seconds.to_string()), today.to_unix());
            for milliseconds in [seconds * 1000, seconds * 1000 + 999] {
                assert_eq!(
                    rate_limit_notice(Some(&milliseconds.to_string()), today.to_unix()),
                    expected
                );
            }
        }
    }

    #[test]
    fn a_switch_clears_the_context_gauge() {
        for (driver, model) in [(Driver::Codex, "m1"), (Driver::Claude, "m2")] {
            let mut t = Transcript::new();
            let started = |model: &str| {
                ev(Event::SessionStarted {
                    native_id: "n".into(),
                    model: Some(model.into()),
                    cwd: None,
                })
            };
            t.apply(&started("m1"), Driver::Claude);
            t.apply(
                &ev(Event::UsageUpdated {
                    used: 42_000,
                    max: Some(200_000),
                    auto_compact_at: None,
                    estimated: false,
                }),
                Driver::Claude,
            );
            let unchanged = t.apply(&started("m1"), Driver::Claude);
            assert!(t.gauge.is_some());
            assert!(!unchanged.contains(&Change::Gauge));
            let changes = t.apply(&started(model), driver);
            assert!(
                t.gauge.is_none(),
                "old context must leave with its agent or model"
            );
            assert!(changes.contains(&Change::Gauge));
        }
    }

    #[test]
    fn the_rate_limit_notice_shows_a_local_time() {
        let today =
            gtk4::glib::DateTime::new(&gtk4::glib::TimeZone::local(), 2026, 10, 14, 13, 30, 0.0)
                .unwrap();
        let now = today.to_unix();
        for (at, format) in [
            (today.add_hours(1).unwrap(), "%H:%M"),
            (today.add_days(1).unwrap(), "%Y-%m-%d %H:%M"),
        ] {
            let expected = format!(
                "Rate limited. The quota resets at {}.",
                at.format(format).unwrap()
            );
            for input in [
                at.to_unix().to_string(),
                agent_core::quota::epoch_to_rfc3339(at.to_unix()),
            ] {
                assert_eq!(rate_limit_notice(Some(&input), now), expected);
            }
        }
        for input in [
            None,
            Some("invalid"),
            Some("9223372036854775807"),
            Some("99999999999999999999-01-01T00:00:00Z"),
        ] {
            assert_eq!(
                rate_limit_notice(input, now),
                "Rate limited by the provider."
            );
        }
    }

    #[test]
    fn a_live_model_change_clears_the_context_gauge() {
        let mut t = Transcript::new();
        t.apply(
            &ev(Event::ModelChanged { model: "m1".into() }),
            Driver::Codex,
        );
        t.apply(
            &ev(Event::UsageUpdated {
                used: 42_000,
                max: Some(200_000),
                auto_compact_at: None,
                estimated: false,
            }),
            Driver::Codex,
        );
        let same = t.apply(
            &ev(Event::ModelChanged { model: "m1".into() }),
            Driver::Codex,
        );
        assert!(t.gauge.is_some());
        assert!(!same.contains(&Change::Gauge));
        let changed = t.apply(
            &ev(Event::ModelChanged { model: "m2".into() }),
            Driver::Codex,
        );
        assert!(t.gauge.is_none());
        assert!(changed.contains(&Change::Gauge));
    }

    /// The reasoning items' views, in transcript order.
    fn reasoning_views(t: &Transcript) -> Vec<(ReasoningView, String)> {
        let mut items: Vec<&Item> = t.items.values().collect();
        items.sort_by_key(|i| t.order.iter().position(|id| *id == i.id));
        items
            .into_iter()
            .filter_map(|i| match &i.body {
                Body::Reasoning {
                    text,
                    streaming,
                    state,
                    label,
                } => Some((
                    reasoning_view(text, *streaming, *state, *label),
                    text.clone(),
                )),
                _ => None,
            })
            .collect()
    }

    /// Checks that a recorded Claude turn renders its thinking as a complete block.
    #[test]
    fn w0_claude_thinking_renders_complete_live_and_replayed_from_history() {
        use agent_core::adapter::Adapter;
        let fixture = include_str!("../../../tests/fixtures/real/claude/thinking-and-touch.jsonl");
        let mut adapter = agent_core::claude::ClaudeAdapter::new();
        let envs: Vec<Envelope> = fixture
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|rec| rec["dir"] == "out")
            .flat_map(|rec| adapter.feed(&rec["frame"].to_string()))
            .collect();
        let mut live = Transcript::new();
        for env in &envs {
            live.apply(env, Driver::Claude);
        }
        let views = reasoning_views(&live);
        assert_eq!(views.len(), 2);
        for (view, text) in &views {
            assert!(!text.trim().is_empty());
            assert_eq!(view.state, ReasoningState::Complete);
            assert_eq!(view.title, "Thought process");
            assert!(view.visible && view.expandable);
        }
        let mut replayed = Transcript::new();
        for env in &envs {
            replayed.apply(env, Driver::Claude);
        }
        replayed.mark_replayed();
        for (view, text) in reasoning_views(&replayed) {
            assert!(!text.trim().is_empty());
            assert_eq!(view.state, ReasoningState::Replayed);
            assert!(view.hint.is_some() && view.expandable);
        }
    }

    /// Checks that the reasoning view covers the four states.
    #[test]
    fn reasoning_view_covers_the_four_states() {
        use ReasoningLabel::{Summary, Thinking};
        use ReasoningState::*;
        let v = |text: &str, streaming, state, label| reasoning_view(text, streaming, state, label);
        let streaming = v("hm", true, Some(Streaming), Thinking);
        assert_eq!((streaming.state, streaming.title), (Streaming, "Thinking…"));
        let complete = v("hm", false, Some(Complete), Thinking);
        assert_eq!(
            (complete.state, complete.title),
            (Complete, "Thought process")
        );
        let replayed = v("hm", false, Some(Replayed), Thinking);
        assert_eq!(replayed.state, Replayed);
        assert!(replayed.hint.is_some() && replayed.expandable);
        let unavailable = v("", false, Some(Unavailable), Thinking);
        assert_eq!(unavailable.state, Unavailable);
        assert_eq!(unavailable.title, "Thinking not shared by this model");
        assert!(unavailable.visible && !unavailable.expandable);
        assert_eq!(v("s", true, None, Summary).title, "Summarizing reasoning…");
        assert_eq!(v("s", false, None, Summary).title, "Reasoning summary");
        assert_eq!(v("x", true, None, Thinking).state, Streaming);
        assert_eq!(v("x", false, None, Thinking).state, Complete);
        assert!(!v("", false, None, Thinking).visible);
        assert!(!v("", true, Some(Streaming), Thinking).visible);
        assert_eq!(v("x", false, Some(Streaming), Thinking).state, Complete);
        assert_eq!(v("x", false, Some(Unavailable), Thinking).state, Complete);
    }

    #[test]
    fn reasoning_events_set_the_blocks_state_and_replay_keeps_not_shared() {
        let mut t = Transcript::new();
        for (id, state) in [
            ("r1", ReasoningState::Complete),
            ("r2", ReasoningState::Unavailable),
        ] {
            t.apply(&started(id, ItemKind::Reasoning, None), Driver::Agy);
            let changes = t.apply(
                &ev(Event::Reasoning {
                    state,
                    label: ReasoningLabel::Thinking,
                })
                .item(id),
                Driver::Agy,
            );
            assert_eq!(changes, [Change::Updated(id.into())]);
            t.apply(
                &ev(Event::ContentSnapshot {
                    stream: StreamKind::Reasoning,
                    text: if id == "r1" {
                        "whole".into()
                    } else {
                        String::new()
                    },
                })
                .item(id),
                Driver::Agy,
            );
            t.apply(
                &ev(Event::ItemCompleted {
                    status: ItemStatus::Completed,
                    output: None,
                    error: None,
                })
                .item(id),
                Driver::Agy,
            );
        }
        t.mark_replayed();
        let states: Vec<ReasoningState> = reasoning_views(&t)
            .into_iter()
            .map(|(v, _)| v.state)
            .collect();
        assert_eq!(
            states,
            [ReasoningState::Replayed, ReasoningState::Unavailable]
        );
    }

    fn plan_steps(status: StepStatus) -> Vec<PlanStep> {
        vec![PlanStep {
            text: "Verify the synthetic change".into(),
            status,
        }]
    }

    fn finish_turn(state: TurnState) -> Envelope {
        Envelope::turn_completed(state, None)
    }

    fn plans(t: &Transcript) -> Vec<(&[PlanStep], Option<TurnState>)> {
        t.order()
            .iter()
            .filter_map(|id| match &t.get(id)?.body {
                Body::Plan { steps, outcome } => Some((steps.as_slice(), *outcome)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn completed_plans_retire_immediately_and_survive_replay_and_a_new_plan() {
        let events = [
            ev(Event::TurnStarted { model: None }),
            ev(Event::PlanUpdated {
                steps: plan_steps(StepStatus::Pending),
            }),
            ev(Event::PlanUpdated {
                steps: plan_steps(StepStatus::InProgress),
            }),
            ev(Event::PlanUpdated {
                steps: plan_steps(StepStatus::Completed),
            }),
            finish_turn(TurnState::Completed),
        ];
        let mut t = Transcript::new();
        for event in &events[..3] {
            t.apply(event, Driver::Codex);
            if matches!(&event.event, Event::PlanUpdated { .. }) {
                assert!(plan_is_active(&t.plan));
            }
        }
        t.apply(&events[3], Driver::Codex);
        assert!(t.running, "completion occurs before the turn ends");
        assert!(!plan_is_active(&t.plan));
        assert_eq!(
            plans(&t),
            [(plan_steps(StepStatus::Completed).as_slice(), None)]
        );
        t.apply(&events[3], Driver::Codex);
        assert_eq!(plans(&t).len(), 1);
        t.apply(&events[4], Driver::Codex);
        assert!(t.plan.is_empty());
        let mut replayed = Transcript::new();
        for event in &events {
            replayed.apply(event, Driver::Codex);
        }
        assert!(!replayed.settle_stale());
        assert_eq!(plans(&t), plans(&replayed));
        replayed.apply(&ev(Event::TurnStarted { model: None }), Driver::Codex);
        assert!(!plan_is_active(&replayed.plan));
        replayed.apply(
            &ev(Event::PlanUpdated {
                steps: plan_steps(StepStatus::Pending),
            }),
            Driver::Codex,
        );
        assert!(plan_is_active(&replayed.plan));
        assert_eq!(plans(&replayed).len(), 2);
        assert_eq!(plans(&replayed)[0].0[0].status, StepStatus::Completed);
        assert_eq!(plans(&replayed)[1].0[0].status, StepStatus::Pending);
    }

    #[test]
    fn failed_interrupted_and_disconnected_plans_preserve_unfinished_steps() {
        for state in [
            TurnState::Failed,
            TurnState::Interrupted,
            TurnState::Completed,
        ] {
            let mut t = Transcript::new();
            t.apply(&ev(Event::TurnStarted { model: None }), Driver::Codex);
            t.apply(
                &ev(Event::PlanUpdated {
                    steps: plan_steps(StepStatus::InProgress),
                }),
                Driver::Codex,
            );
            t.apply(&finish_turn(state), Driver::Codex);
            assert!(t.plan.is_empty());
            assert_eq!(plans(&t)[0].0[0].status, StepStatus::InProgress);
            assert_eq!(plans(&t)[0].1, Some(state));
        }
        for stale in [false, true] {
            let mut t = Transcript::new();
            t.apply(&ev(Event::TurnStarted { model: None }), Driver::Codex);
            t.apply(
                &ev(Event::PlanUpdated {
                    steps: plan_steps(StepStatus::Pending),
                }),
                Driver::Codex,
            );
            if stale {
                assert!(t.settle_stale());
                assert!(!t.settle_stale());
            } else {
                t.apply(
                    &ev(Event::SessionExited {
                        code: Some(1),
                        expected: false,
                    }),
                    Driver::Codex,
                );
            }
            assert!(t.plan.is_empty());
            assert_eq!(plans(&t)[0].0[0].status, StepStatus::Pending);
            assert_eq!(
                plans(&t)[0].1,
                Some(if stale {
                    TurnState::Interrupted
                } else {
                    TurnState::Failed
                })
            );
        }
    }

    #[test]
    fn a_replacement_plan_in_the_same_turn_keeps_completed_history() {
        let mut t = Transcript::new();
        t.apply(&ev(Event::TurnStarted { model: None }), Driver::Codex);
        for status in [
            StepStatus::InProgress,
            StepStatus::Completed,
            StepStatus::Pending,
        ] {
            t.apply(
                &ev(Event::PlanUpdated {
                    steps: plan_steps(status),
                }),
                Driver::Codex,
            );
        }
        assert_eq!(plans(&t).len(), 2);
        assert_eq!(plans(&t)[0].0[0].status, StepStatus::Completed);
        assert_eq!(plans(&t)[1].0[0].status, StepStatus::Pending);
    }

    #[test]
    fn a_late_plan_update_cannot_reopen_a_terminal_or_stale_turn() {
        for state in [
            TurnState::Completed,
            TurnState::Interrupted,
            TurnState::Failed,
        ] {
            let mut t = Transcript::new();
            t.apply(&ev(Event::TurnStarted { model: None }), Driver::Codex);
            t.apply(
                &ev(Event::PlanUpdated {
                    steps: plan_steps(StepStatus::InProgress),
                }),
                Driver::Codex,
            );
            t.apply(&finish_turn(state), Driver::Codex);
            let history = plans(&t)
                .into_iter()
                .map(|(steps, outcome)| (steps.to_vec(), outcome))
                .collect::<Vec<_>>();
            assert!(t
                .apply(
                    &ev(Event::PlanUpdated {
                        steps: plan_steps(StepStatus::Pending)
                    }),
                    Driver::Codex,
                )
                .is_empty());
            assert!(t.plan.is_empty());
            assert_eq!(
                plans(&t),
                history
                    .iter()
                    .map(|(steps, outcome)| (steps.as_slice(), *outcome))
                    .collect::<Vec<_>>()
            );
        }
        let mut t = Transcript::new();
        t.apply(&ev(Event::TurnStarted { model: None }), Driver::Codex);
        t.apply(
            &ev(Event::PlanUpdated {
                steps: plan_steps(StepStatus::InProgress),
            }),
            Driver::Codex,
        );
        t.settle_stale();
        assert!(t
            .apply(
                &ev(Event::PlanUpdated {
                    steps: plan_steps(StepStatus::Completed)
                }),
                Driver::Codex
            )
            .is_empty());
        assert!(t.plan.is_empty());
        assert_eq!(plans(&t)[0].0[0].status, StepStatus::InProgress);
        assert_eq!(plans(&t)[0].1, Some(TurnState::Interrupted));
    }

    fn worker_state(state: WorkerState, waiting: bool) -> Envelope {
        ev(Event::WorkersUpdated {
            workers: vec![WorkerSnapshot {
                id: "child-1".into(),
                name: Some("Mira".into()),
                task: Some("Review the composer".into()),
                state,
                activity: Some("Inspecting controls".into()),
                delegation: None,
            }],
            waiting_for: if waiting {
                vec!["child-1".into()]
            } else {
                Vec::new()
            },
        })
    }

    #[test]
    fn deferred_mode_keeps_current_policy_until_adoption() {
        let mut t = Transcript::new();
        t.apply(&ev(Event::ModeChanged { mode: Mode::Ask }), Driver::Codex);
        t.apply(
            &ev(Event::ModeChangeDeferred {
                requested: Mode::AcceptEdits,
                effective: Mode::Ask,
            }),
            Driver::Codex,
        );
        assert_eq!(t.mode, Some(Mode::Ask));
        assert_eq!(t.pending_mode, Some(Mode::AcceptEdits));
        t.apply(
            &ev(Event::ModeChanged {
                mode: Mode::AcceptEdits,
            }),
            Driver::Codex,
        );
        assert_eq!(t.mode, Some(Mode::AcceptEdits));
        assert_eq!(t.pending_mode, None);
    }

    #[test]
    fn stale_or_exited_session_adopts_deferred_mode_as_the_idle_default() {
        let mut stale = Transcript::new();
        let deferred = ev(Event::ModeChangeDeferred {
            requested: Mode::AcceptEdits,
            effective: Mode::Ask,
        });
        stale.apply(&deferred, Driver::Codex);
        let mut exited = Transcript::new();
        exited.apply(&deferred, Driver::Codex);
        assert!(stale.settle_stale());
        assert_eq!(stale.mode, Some(Mode::AcceptEdits));
        assert_eq!(stale.pending_mode, None);
        assert!(!stale.settle_stale(), "settlement is idempotent");
        let changes = exited.apply(
            &ev(Event::SessionExited {
                code: Some(0),
                expected: true,
            }),
            Driver::Codex,
        );
        assert_eq!(exited.mode, Some(Mode::AcceptEdits));
        assert_eq!(exited.pending_mode, None);
        assert!(changes.iter().any(|change| matches!(change, Change::Mode)));
    }

    /// Checks that dangerous permissive mode is forgotten with its process.
    #[test]
    fn dangerous_permissive_mode_is_forgotten_with_its_process() {
        let bypass = ev(Event::ModeChanged { mode: Mode::Bypass });
        let mut stale = Transcript::new();
        stale.apply(&bypass, Driver::Claude);
        assert_eq!(stale.mode, Some(Mode::Bypass));
        assert!(stale.settle_stale());
        assert_eq!(stale.mode, None);
        let mut exited = Transcript::new();
        exited.apply(&bypass, Driver::Claude);
        let changes = exited.apply(
            &ev(Event::SessionExited {
                code: Some(0),
                expected: true,
            }),
            Driver::Claude,
        );
        assert_eq!(exited.mode, None);
        assert!(changes.iter().any(|change| matches!(change, Change::Mode)));
        let mut ask = Transcript::new();
        ask.apply(&ev(Event::ModeChanged { mode: Mode::Ask }), Driver::Claude);
        ask.settle_stale();
        assert_eq!(ask.mode, Some(Mode::Ask));
    }

    #[test]
    fn old_codex_collaboration_calls_are_not_counted_as_workers() {
        let mut t = Transcript::new();
        t.apply(
            &started("old-spawn", ItemKind::Subagent, None),
            Driver::Codex,
        );
        assert!(t.subagents().is_empty());
        assert!(
            matches!(t.get("old-spawn").map(|i| &i.body), Some(Body::Tool(tool)) if tool.kind == ItemKind::Tool)
        );
        t.apply(&worker_state(WorkerState::Running, false), Driver::Codex);
        assert_eq!(t.subagents().len(), 1);
    }

    #[test]
    fn worker_wait_is_visible_during_a_turn_and_results_do_not_close_workers() {
        let mut t = Transcript::new();
        t.apply(&ev(Event::TurnStarted { model: None }), Driver::Codex);
        assert_eq!(t.activity(true), Activity::Working { background: 0 });
        t.apply(&worker_state(WorkerState::Running, true), Driver::Codex);
        assert_eq!(
            t.activity(true),
            Activity::WaitingForWorkers {
                names: vec!["Mira".into()]
            }
        );
        let first_id = t.subagents()[0].id.clone();
        assert!(t.subagents()[0].active());
        t.apply(&worker_state(WorkerState::Completed, false), Driver::Codex);
        let done = t.subagents();
        assert_eq!(done.len(), 1, "follow-up operations update the same worker");
        assert_eq!(done[0].id, first_id);
        assert_eq!(done[0].task, "Review the composer");
        assert_eq!(done[0].state_label(), "completed");
        assert!(done[0].finished());
        assert!(!done[0].active());
        t.apply(&worker_state(WorkerState::Closed, false), Driver::Codex);
        assert_eq!(t.subagents()[0].state_label(), "closed");
        assert_eq!(
            t.order().len(),
            0,
            "worker details are not duplicate operation transcript cards"
        );
    }

    #[test]
    fn sparse_worker_snapshots_preserve_known_metadata_and_terminal_state() {
        for state in [
            WorkerState::Completed,
            WorkerState::Failed,
            WorkerState::Stopped,
            WorkerState::Closed,
        ] {
            let mut t = Transcript::new();
            t.apply(&worker_state(state, false), Driver::Codex);
            t.apply(
                &ev(Event::WorkersUpdated {
                    workers: vec![WorkerSnapshot {
                        id: "child-1".into(),
                        name: Some("  ".into()),
                        task: None,
                        state: WorkerState::Unknown,
                        activity: Some(String::new()),
                        delegation: None,
                    }],
                    waiting_for: Vec::new(),
                }),
                Driver::Codex,
            );
            let workers = t.subagents();
            assert_eq!(workers.len(), 1);
            assert_eq!(workers[0].name, "Mira");
            assert_eq!(workers[0].task, "Review the composer");
            assert_eq!(workers[0].activity.as_deref(), Some("Inspecting controls"));
            assert_eq!(workers[0].lifecycle, Some(state));
        }
    }

    #[test]
    fn explicit_worker_restart_replaces_terminal_state_and_retains_last_metadata() {
        let mut t = Transcript::new();
        t.apply(&worker_state(WorkerState::Closed, false), Driver::Codex);
        t.apply(
            &ev(Event::WorkersUpdated {
                workers: vec![WorkerSnapshot {
                    id: "child-1".into(),
                    name: None,
                    task: Some("Review the new task".into()),
                    state: WorkerState::Running,
                    activity: None,
                    delegation: None,
                }],
                waiting_for: Vec::new(),
            }),
            Driver::Codex,
        );
        let workers = t.subagents();
        assert_eq!(workers[0].name, "Mira");
        assert_eq!(workers[0].task, "Review the new task");
        assert_eq!(workers[0].activity.as_deref(), Some("Inspecting controls"));
        assert_eq!(workers[0].lifecycle, Some(WorkerState::Running));
        assert!(workers[0].active());
    }

    #[test]
    fn active_workers_survive_main_completion_but_replay_settles_their_live_state() {
        let mut t = Transcript::new();
        t.apply(&ev(Event::TurnStarted { model: None }), Driver::Codex);
        t.apply(&worker_state(WorkerState::Running, false), Driver::Codex);
        t.apply(
            &ev(Event::TurnCompleted {
                state: TurnState::Completed,
                usage: None,
                cost_usd: None,
                error: None,
                model: None,
                billing: None,
            }),
            Driver::Codex,
        );
        assert_eq!(
            t.activity(false),
            Activity::Waiting {
                tasks: vec!["Mira".into()]
            }
        );
        assert!(t.settle_stale());
        assert!(!t.subagents()[0].active());
        assert_eq!(t.subagents()[0].state_label(), "status unknown");
        assert_eq!(t.activity(false), Activity::Finished);
    }

    #[test]
    fn a_stopping_worker_stays_active_until_its_exit_is_observed() {
        let mut t = Transcript::new();
        t.apply(&ev(Event::TurnStarted { model: None }), Driver::Codex);
        t.apply(&worker_state(WorkerState::Stopping, false), Driver::Codex);
        t.apply(
            &ev(Event::TurnCompleted {
                state: TurnState::Completed,
                usage: None,
                cost_usd: None,
                error: None,
                model: None,
                billing: None,
            }),
            Driver::Codex,
        );
        let worker = &t.subagents()[0];
        assert_eq!(worker.lifecycle, Some(WorkerState::Stopping));
        assert!(worker.active());
        assert!(!worker.finished());
        assert_eq!(worker.state_label(), "stopping");
        assert_eq!(
            t.activity(false),
            Activity::Waiting {
                tasks: vec!["Mira".into()]
            }
        );
        t.apply(&worker_state(WorkerState::Stopped, false), Driver::Codex);
        assert!(t.subagents()[0].finished());
    }

    #[test]
    fn failed_turn_is_not_reported_as_success_and_reasoning_is_explicit() {
        let mut t = Transcript::new();
        t.apply(&ev(Event::TurnStarted { model: None }), Driver::Codex);
        assert_eq!(t.activity(true), Activity::Working { background: 0 });
        t.apply(
            &ev(Event::ItemStarted {
                kind: ItemKind::Reasoning,
                title: "reasoning".into(),
                input: None,
                parent: None,
            })
            .item("r1"),
            Driver::Codex,
        );
        assert_eq!(t.activity(true), Activity::Thinking);
        t.apply(
            &ev(Event::TurnCompleted {
                state: TurnState::Failed,
                usage: None,
                cost_usd: None,
                error: Some("test failure".into()),
                model: None,
                billing: None,
            }),
            Driver::Codex,
        );
        assert_eq!(t.activity(false), Activity::Failed);
    }

    fn approval_for(step: &str, request: &str) -> Envelope {
        Envelope::new(Event::ApprovalRequested {
            tool: "Bash".into(),
            title: None,
            input: json!({"command": "cargo test"}),
            reason: None,
            options: vec![Decision::Allow, Decision::Deny],
            response: ResponseCapability::Live,
            remembers: None,
        })
        .item(step)
        .request(request)
    }

    #[test]
    fn a_turn_with_no_file_surely_its_own_draws_no_line() {
        let line = |unsure| {
            ev(Event::TurnChanges {
                files: 0,
                added: 0,
                deleted: 0,
                paths: Vec::new(),
                after: None,
                record: None,
                unsure,
            })
        };
        let mut t = Transcript::new();
        assert!(t.apply(&line(true), Driver::Claude).is_empty());
        t.apply(&line(false), Driver::Claude);
        assert_eq!(t.order().len(), 1);
    }

    /// Checks that a late turn summary lands at the end of its own turn.
    #[test]
    fn a_late_turn_summary_lands_at_the_end_of_its_own_turn() {
        let changes = |n: &str, after: Option<&str>| {
            ev(Event::TurnChanges {
                files: 1,
                added: 1,
                deleted: 0,
                paths: vec![n.to_owned()],
                after: after.map(str::to_owned),
                record: None,
                unsure: false,
            })
        };
        let mut t = Transcript::new();
        t.apply(&started("u1", ItemKind::UserMessage, None), Driver::Claude);
        t.apply(&started("a1", ItemKind::Command, None), Driver::Claude);
        t.apply(&started("u2", ItemKind::UserMessage, None), Driver::Claude);
        t.apply(&started("a2", ItemKind::Command, None), Driver::Claude);
        t.apply(&changes("two", Some("a2")), Driver::Claude);
        t.apply(&changes("one", Some("a1")), Driver::Claude);
        let rows: Vec<String> = t
            .order()
            .iter()
            .map(|id| match &t.items[id].body {
                Body::TurnChanges { paths, .. } => paths[0].clone(),
                _ => id.clone(),
            })
            .collect();
        assert_eq!(rows, ["u1", "a1", "one", "u2", "a2", "two"]);
        let mut t = Transcript::new();
        t.apply(&started("u1", ItemKind::UserMessage, None), Driver::Claude);
        t.apply(&started("a1", ItemKind::Command, None), Driver::Claude);
        t.apply(&started("a2", ItemKind::Command, None), Driver::Claude);
        t.apply(&changes("two", Some("a2")), Driver::Claude);
        t.apply(&changes("one", Some("a1")), Driver::Claude);
        let rows: Vec<String> = t
            .order()
            .iter()
            .map(|id| match &t.items[id].body {
                Body::TurnChanges { paths, .. } => paths[0].clone(),
                _ => id.clone(),
            })
            .collect();
        assert_eq!(rows, ["u1", "a1", "one", "a2", "two"]);
        t.apply(&changes("loose", Some("gone")), Driver::Claude);
        t.apply(&changes("none", None), Driver::Claude);
        let last: Vec<_> = t.order().iter().rev().take(2).cloned().collect();
        assert!(last
            .iter()
            .all(|id| matches!(t.items[id].body, Body::TurnChanges { .. })));
    }

    /// Checks that approvals read before the step they ask about.
    #[test]
    fn approvals_read_before_the_step_they_ask_about() {
        let mut t = Transcript::new();
        t.apply(&started("u1", ItemKind::UserMessage, None), Driver::Claude);
        t.apply(&started("t1", ItemKind::Command, None), Driver::Claude);
        t.apply(&approval_for("t1", "r1"), Driver::Claude);
        assert_eq!(t.order(), ["u1", "approval:r1", "t1"]);

        t.apply(&started("s1", ItemKind::Subagent, None), Driver::Claude);
        t.apply(
            &started("c1", ItemKind::Command, Some("s1")),
            Driver::Claude,
        );
        t.apply(&approval_for("c1", "r2"), Driver::Claude);
        assert_eq!(
            t.order(),
            ["u1", "approval:r1", "t1", "s1", "approval:r2"],
            "a sub-agent's step is not an anchor"
        );
        assert!(matches!(
            t.pending_interruption(),
            Some(PendingInterruption::Approval { request, .. }) if request == "r2"
        ));

        t.apply(&approval_for("nope", "r3"), Driver::Claude);
        assert_eq!(t.order().last().map(String::as_str), Some("approval:r3"));
    }

    fn started(id: &str, kind: ItemKind, parent: Option<&str>) -> Envelope {
        Envelope::item_started(id, kind, format!("title {id}"), None, parent)
    }

    fn image(id: char, origin: agent_core::attachment::Origin) -> AttachmentRef {
        AttachmentRef {
            id: id.to_string().repeat(64),
            kind: agent_core::attachment::AttachmentKind::Image,
            mime: "image/png".into(),
            width: 640,
            height: 480,
            bytes: 1000,
            name: None,
            origin,
        }
    }

    /// Checks that images reach the items they belong to.
    #[test]
    fn images_reach_the_items_they_belong_to() {
        use agent_core::attachment::{user_message_input, Origin, MAX_PER_ITEM};
        let mut t = Transcript::new();
        let shot = image('a', Origin::User);
        t.apply(
            &Envelope::item_started(
                "u",
                ItemKind::UserMessage,
                "queued",
                user_message_input(true, std::slice::from_ref(&shot)),
                None,
            ),
            Driver::Claude,
        );
        let user = |t: &Transcript| match t.get("u").map(|i| &i.body) {
            Some(Body::User {
                attachments,
                queued,
                ..
            }) => (attachments.clone(), *queued),
            other => panic!("not a user message: {other:?}"),
        };
        assert_eq!(user(&t), (vec![shot.clone()], true));
        t.apply(
            &Envelope::item_started(
                "u",
                ItemKind::UserMessage,
                "",
                user_message_input(false, std::slice::from_ref(&shot)),
                None,
            ),
            Driver::Claude,
        );
        assert_eq!(user(&t), (vec![shot], false));

        t.apply(&started("read", ItemKind::FileRead, None), Driver::Claude);
        let result = image('b', Origin::ToolResult);
        let refs = Envelope::new(Event::Attachments {
            refs: vec![result.clone()],
        })
        .item("read");
        let changes = t.apply(&refs, Driver::Claude);
        assert!(changes.contains(&Change::Updated("read".into())));
        assert!(!t
            .apply(&refs, Driver::Claude)
            .contains(&Change::Updated("read".into())));
        let many: Vec<_> = "cdefghijklmnop"
            .chars()
            .map(|c| image(c, Origin::AgentShown))
            .collect();
        t.apply(
            &Envelope::new(Event::Attachments { refs: many }).item("read"),
            Driver::Claude,
        );
        match t.get("read").map(|i| &i.body) {
            Some(Body::Tool(tool)) => {
                assert_eq!(tool.images.len(), MAX_PER_ITEM);
                assert_eq!(tool.images[0], result);
            }
            other => panic!("not a tool: {other:?}"),
        }
        let before = t.order().len();
        t.apply(
            &Envelope::new(Event::Attachments {
                refs: vec![image('z', Origin::ToolResult)],
            })
            .item("nowhere"),
            Driver::Claude,
        );
        assert_eq!(t.order().len(), before);
    }

    /// Checks that positions follow every change of the order and are read once.
    #[test]
    fn positions_are_read_once_and_follow_the_order() {
        let note = || Body::Notice {
            text: "x".into(),
            tone: Tone::Info,
        };
        let mut t = Transcript::new();
        for n in 0..500 {
            t.insert(format!("n{n}"), note(), None);
        }
        let agrees = |t: &Transcript| {
            for (at, id) in t.order().iter().enumerate() {
                assert_eq!(t.position(id), Some(at), "{id}");
            }
        };
        agrees(&t);
        assert_eq!(t.positions_read(), 500);
        for _ in 0..100 {
            assert_eq!(t.position("n3"), Some(3));
            assert_eq!(t.position("gone"), None);
        }
        assert_eq!(t.positions_read(), 500, "a lookup reads nothing again");
        t.insert("new".into(), note(), None);
        assert_eq!(t.position("new"), Some(500));
        assert_eq!(t.positions_read(), 501, "only the new item is read");
        t.remove_item("n490");
        assert_eq!(t.position("n490"), None);
        agrees(&t);
        t.insert_before("early".into(), note(), Some("n2"));
        assert_eq!(t.position("early"), Some(2));
        agrees(&t);
    }

    /// Checks that a thread's images are listed in display order.
    #[test]
    fn a_threads_images_are_listed_in_display_order() {
        use agent_core::attachment::{user_message_input, Origin};
        let mut t = Transcript::new();
        assert!(t.images().is_empty());
        let shot = image('a', Origin::User);
        t.apply(
            &Envelope::item_started(
                "u",
                ItemKind::UserMessage,
                "look",
                user_message_input(false, std::slice::from_ref(&shot)),
                None,
            ),
            Driver::Claude,
        );
        t.apply(&started("task", ItemKind::Subagent, None), Driver::Claude);
        t.apply(
            &started("read", ItemKind::FileRead, Some("task")),
            Driver::Claude,
        );
        t.apply(&started("show", ItemKind::FileRead, None), Driver::Claude);
        let nested = image('b', Origin::ToolResult);
        let shown = image('c', Origin::AgentShown);
        for (item, r) in [("show", &shown), ("read", &nested)] {
            t.apply(
                &Envelope::new(Event::Attachments {
                    refs: vec![r.clone()],
                })
                .item(item),
                Driver::Claude,
            );
        }
        let images = t.images();
        let got: Vec<_> = images
            .iter()
            .map(|i| (i.item.as_deref().unwrap_or_default(), &i.image))
            .collect();
        assert_eq!(got, [("u", &shot), ("read", &nested), ("show", &shown)]);
        assert!(images.iter().all(|i| i.agent.is_none()), "{images:?}");
        assert!(images[0].within.is_none() && images[2].within.is_none());
        assert!(images[1].within.is_some());
        assert!(t.holds_image("read", &nested.id) && !t.holds_image("show", &nested.id));
        t.apply(
            &started("reply", ItemKind::AssistantMessage, None),
            Driver::Codex,
        );
        t.apply(&started("after", ItemKind::FileRead, None), Driver::Codex);
        t.apply(
            &Envelope::new(Event::Attachments {
                refs: vec![image('d', Origin::AgentShown)],
            })
            .item("after"),
            Driver::Codex,
        );
        let images = t.images();
        assert_eq!(images.len(), 4);
        assert_eq!(images[3].agent.as_deref(), Some(Driver::Codex.info().label));
    }

    fn delta(id: Option<&str>, stream: StreamKind, text: &str) -> Envelope {
        let e = Envelope::new(Event::ContentDelta {
            stream,
            text: text.into(),
        });
        match id {
            Some(id) => e.item(id),
            None => e,
        }
    }

    /// Checks that kept sub-agent summaries always match a fresh read.
    #[test]
    fn kept_subagent_summaries_always_match_a_fresh_read() {
        let fresh = |t: &Transcript| {
            t.summaries.borrow_mut().clear();
            t.subagents()
        };
        let check = |t: &Transcript| {
            let kept = t.subagents();
            assert_eq!(kept, fresh(t));
            assert_eq!(t.subagents(), kept);
        };
        let mut t = Transcript::new();
        let launch = Envelope::item_started(
            "launch",
            ItemKind::Command,
            "cross-agent",
            Some(serde_json::json!({"command": "claude -p 'look around' --model opus"})),
            None,
        );
        for env in [
            started("agent", ItemKind::Subagent, None),
            delta(
                Some("agent"),
                StreamKind::ToolInput,
                r#"{"subagent_type":"Explore","descr"#,
            ),
            delta(Some("agent"), StreamKind::ToolInput, r#"iption":"Map it"}"#),
            started("step", ItemKind::Command, Some("agent")),
            started("nested", ItemKind::Subagent, Some("agent")),
            launch,
            Envelope::item_completed("step", ItemStatus::Completed, None, None),
        ] {
            t.apply(&env, Driver::Claude);
            check(&t);
        }
        let names: Vec<_> = t.subagents().into_iter().map(|a| a.name).collect();
        assert_eq!(names.len(), 3, "{names:?}");
        assert_eq!(names[0], "Explore");

        for task in ["aaaa", "bbbb"] {
            if let Some(Body::Tool(tool)) = t.get_mut("agent").map(|i| &mut i.body) {
                tool.input = Some(serde_json::json!({ "description": task }));
            }
            assert_eq!(t.subagents()[0].task, task);
            check(&t);
        }

        t.remove_item("nested");
        check(&t);
        assert!(!t.summaries.borrow().contains_key("nested"));
    }

    /// Checks that a finished sub-agent settles its steps left running.
    #[test]
    fn a_finished_subagent_settles_its_steps_left_running() {
        let status = |t: &Transcript, id: &str| match t.get(id).map(|i| &i.body) {
            Some(Body::Tool(tool)) => tool.status,
            other => panic!("{id}: {other:?}"),
        };
        let done = |id: &str| Envelope::item_completed(id, ItemStatus::Completed, None, None);
        let mut t = Transcript::new();
        for env in [
            started("agent", ItemKind::Subagent, None),
            started("lost", ItemKind::Command, Some("agent")),
            started("ok", ItemKind::Command, Some("agent")),
            done("ok"),
            started("nested", ItemKind::Subagent, Some("agent")),
            started("deep", ItemKind::Command, Some("nested")),
        ] {
            t.apply(&env, Driver::Claude);
        }
        assert_eq!(
            status(&t, "lost"),
            ToolStatus::Running,
            "its agent still works"
        );
        let changes = t.apply(&done("agent"), Driver::Claude);
        assert!(changes.contains(&Change::Updated("lost".into())));
        assert_eq!(status(&t, "lost"), ToolStatus::Interrupted);
        assert_eq!(status(&t, "ok"), ToolStatus::Completed);
        assert_eq!(status(&t, "nested"), ToolStatus::Running);
        assert_eq!(
            status(&t, "deep"),
            ToolStatus::Running,
            "its own agent runs"
        );

        let mut t = Transcript::new();
        let background = Envelope::item_started(
            "bg",
            ItemKind::Subagent,
            "Agent",
            Some(serde_json::json!({ "run_in_background": true })),
            None,
        );
        t.apply(&background, Driver::Claude);
        t.apply(
            &started("step", ItemKind::Command, Some("bg")),
            Driver::Claude,
        );
        t.apply(&done("bg"), Driver::Claude);
        assert_eq!(
            status(&t, "step"),
            ToolStatus::Running,
            "a background sub-agent works on after its call returns"
        );
    }

    #[test]
    fn streaming_text_accumulates_and_snapshot_replaces() {
        let mut t = Transcript::new();
        let c = t.apply(
            &started("m1", ItemKind::AssistantMessage, None),
            Driver::Claude,
        );
        assert_eq!(c, vec![Change::Added("m1".into())]);
        t.apply(
            &delta(Some("m1"), StreamKind::Assistant, "Hel"),
            Driver::Claude,
        );
        let c = t.apply(
            &delta(Some("m1"), StreamKind::Assistant, "lo"),
            Driver::Claude,
        );
        assert_eq!(c, vec![Change::Updated("m1".into())]);
        let text = |t: &Transcript| match &t.get("m1").map(|i| i.body.clone()) {
            Some(Body::Assistant { text, .. }) => text.clone(),
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(text(&t), "Hello");
        let snap = Envelope::snapshot("m1", StreamKind::Assistant, "Hello, world");
        t.apply(&snap, Driver::Claude);
        assert_eq!(text(&t), "Hello, world");
        assert!(t.apply(&snap, Driver::Claude).is_empty());
    }

    #[test]
    fn interleaved_parented_streams_each_stay_streaming_until_their_own_completion() {
        let mut t = Transcript::new();
        let streaming = |t: &Transcript, id: &str| match t.get(id).map(|i| &i.body) {
            Some(Body::Assistant { streaming, .. }) => *streaming,
            other => panic!("unexpected {other:?}"),
        };
        t.apply(&started("a", ItemKind::Subagent, None), Driver::Claude);
        t.apply(&started("b", ItemKind::Subagent, None), Driver::Claude);
        t.apply(
            &started("ma", ItemKind::AssistantMessage, Some("a")),
            Driver::Claude,
        );
        t.apply(
            &started("mb", ItemKind::AssistantMessage, Some("b")),
            Driver::Claude,
        );
        t.apply(
            &delta(Some("ma"), StreamKind::Assistant, "x"),
            Driver::Claude,
        );
        assert!(streaming(&t, "ma"), "another sub-agent's block began");
        assert!(streaming(&t, "mb"));
        t.apply(
            &started("main", ItemKind::AssistantMessage, None),
            Driver::Claude,
        );
        assert!(streaming(&t, "ma"), "the main reply began");
        assert!(streaming(&t, "mb"));
        let done = |id: &str| Envelope::item_completed(id, ItemStatus::Completed, None, None);
        t.apply(&done("ma"), Driver::Claude);
        assert!(!streaming(&t, "ma"));
        assert!(streaming(&t, "mb"));
        t.apply(&done("mb"), Driver::Claude);
        assert!(!streaming(&t, "mb"));
        assert!(streaming(&t, "main"));
    }

    fn is_streaming(t: &Transcript, id: &str) -> bool {
        match t.get(id).map(|i| &i.body) {
            Some(Body::Assistant { streaming, .. } | Body::Reasoning { streaming, .. }) => {
                *streaming
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn a_completed_turn_finishes_an_implicit_block_a_parented_block_displaced() {
        let mut t = Transcript::new();
        t.apply(&started("a", ItemKind::Subagent, None), Driver::Claude);
        let changes = t.apply(&delta(None, StreamKind::Assistant, "x"), Driver::Claude);
        let Change::Added(implicit) = &changes[0] else {
            panic!("expected Added, got {changes:?}")
        };
        let implicit = implicit.clone();
        t.apply(
            &started("sa", ItemKind::AssistantMessage, Some("a")),
            Driver::Claude,
        );
        assert!(is_streaming(&t, &implicit), "a sub-agent's block began");
        let changes = t.apply(&finish_turn(TurnState::Completed), Driver::Claude);
        assert!(!is_streaming(&t, &implicit));
        assert!(!is_streaming(&t, "sa"));
        assert!(changes.contains(&Change::Updated(implicit)));
        assert!(changes.contains(&Change::Updated("sa".into())));
    }

    #[test]
    fn a_completed_turn_finishes_a_sibling_stream_the_main_reply_displaced() {
        let mut t = Transcript::new();
        t.apply(&started("a", ItemKind::Subagent, None), Driver::Claude);
        t.apply(&started("b", ItemKind::Subagent, None), Driver::Claude);
        for (id, kind, parent) in [
            ("s1", ItemKind::AssistantMessage, Some("a")),
            ("r1", ItemKind::Reasoning, Some("b")),
            ("main", ItemKind::AssistantMessage, None),
            ("s2", ItemKind::AssistantMessage, Some("a")),
        ] {
            t.apply(&started(id, kind, parent), Driver::Claude);
        }
        assert!(is_streaming(&t, "s1"));
        assert!(is_streaming(&t, "r1"));
        let changes = t.apply(&finish_turn(TurnState::Completed), Driver::Claude);
        for id in ["s1", "r1", "main", "s2"] {
            assert!(!is_streaming(&t, id), "{id}");
            assert!(changes.contains(&Change::Updated(id.into())), "{id}");
        }
    }

    #[test]
    fn a_turn_that_ends_leaves_a_background_subagents_text_streaming() {
        for state in [
            TurnState::Completed,
            TurnState::Failed,
            TurnState::Interrupted,
        ] {
            let mut t = Transcript::new();
            for id in ["bg", "bg2"] {
                let background = Envelope::item_started(
                    id,
                    ItemKind::Subagent,
                    "Agent",
                    Some(serde_json::json!({ "run_in_background": true })),
                    None,
                );
                t.apply(&background, Driver::Claude);
            }
            t.apply(
                &started("bgt", ItemKind::AssistantMessage, Some("bg")),
                Driver::Claude,
            );
            t.apply(
                &started("bgr", ItemKind::Reasoning, Some("bg2")),
                Driver::Claude,
            );
            t.apply(&started("listed", ItemKind::Subagent, None), Driver::Claude);
            t.apply(
                &Envelope::new(Event::BackgroundTasks {
                    tasks: vec![BackgroundTask {
                        id: "task-1".into(),
                        kind: BackgroundTaskKind::Agent,
                        description: Some("bg".into()),
                        tool_use_id: Some("listed".into()),
                    }],
                }),
                Driver::Claude,
            );
            t.apply(
                &started("lt", ItemKind::AssistantMessage, Some("listed")),
                Driver::Claude,
            );
            t.apply(&finish_turn(state), Driver::Claude);
            for id in ["bgt", "bgr", "lt"] {
                assert!(is_streaming(&t, id), "{state:?}: {id}");
            }
        }
    }

    #[test]
    fn a_finished_subagent_stops_its_streaming_text() {
        let mut t = Transcript::new();
        t.apply(&started("a", ItemKind::Subagent, None), Driver::Claude);
        t.apply(
            &started("ta", ItemKind::AssistantMessage, Some("a")),
            Driver::Claude,
        );
        t.apply(
            &started("main", ItemKind::AssistantMessage, None),
            Driver::Claude,
        );
        t.apply(
            &started("r", ItemKind::Reasoning, Some("a")),
            Driver::Claude,
        );
        t.apply(
            &started("nested", ItemKind::Subagent, Some("a")),
            Driver::Claude,
        );
        t.apply(
            &started("nt", ItemKind::AssistantMessage, Some("nested")),
            Driver::Claude,
        );
        assert!(is_streaming(&t, "ta"));
        assert!(is_streaming(&t, "r"));
        let changes = t.apply(
            &Envelope::item_completed("a", ItemStatus::Completed, None, None),
            Driver::Claude,
        );
        assert!(!is_streaming(&t, "ta"));
        assert!(!is_streaming(&t, "r"));
        assert!(changes.contains(&Change::Updated("ta".into())));
        assert!(changes.contains(&Change::Updated("r".into())));
        assert!(is_streaming(&t, "main"), "the main reply is not its own");
        assert!(
            is_streaming(&t, "nt"),
            "a nested running sub-agent keeps its stream"
        );
        let extra = t.apply(&delta(None, StreamKind::Reasoning, "new"), Driver::Claude);
        assert!(
            matches!(extra.first(), Some(Change::Added(id)) if id != "r"),
            "{extra:?}"
        );
    }

    #[test]
    fn itemless_deltas_open_an_implicit_assistant_item() {
        let mut t = Transcript::new();
        let c = t.apply(&delta(None, StreamKind::Assistant, "a"), Driver::Agy);
        assert_eq!(c.len(), 2);
        let Change::Added(id) = &c[0] else {
            panic!("expected Added, got {c:?}")
        };
        let id = id.clone();
        t.apply(&delta(None, StreamKind::Assistant, "b"), Driver::Agy);
        assert_eq!(t.len(), 1);
        match &t.get(&id).map(|i| i.body.clone()) {
            Some(Body::Assistant { text, driver, .. }) => {
                assert_eq!(text, "ab");
                assert_eq!(*driver, Driver::Agy);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(t
            .apply(&delta(None, StreamKind::ToolOutput, "x"), Driver::Agy)
            .is_empty());
    }

    #[test]
    fn an_agent_a_shell_command_launched_is_a_starter_too() {
        let mut t = Transcript::new();
        let launch = json!({"command": "codex exec 'look around'"});
        let start = |id: &str, kind, input: &serde_json::Value, parent| {
            Envelope::item_started(id, kind, "x", Some(input.clone()), parent)
        };
        t.apply(
            &start("a", ItemKind::Command, &launch, None),
            Driver::Claude,
        );
        t.apply(
            &start("b", ItemKind::Subagent, &json!({}), Some("a")),
            Driver::Claude,
        );
        let plain = json!({"command": "ls"});
        t.apply(&start("c", ItemKind::Command, &plain, None), Driver::Claude);
        t.apply(
            &start("d", ItemKind::Subagent, &json!({}), Some("c")),
            Driver::Claude,
        );
        let parents: Vec<_> = t
            .subagents()
            .into_iter()
            .map(|s| (s.id, s.parent))
            .collect();
        assert_eq!(
            parents,
            [
                ("a".to_owned(), None),
                ("b".to_owned(), Some("a".to_owned())),
                ("d".to_owned(), None)
            ]
        );
    }

    #[test]
    fn the_explorer_lists_every_subagent_in_order_with_its_task_and_steps() {
        let mut t = Transcript::new();
        let task = |id: &str, parent: Option<&str>, input: serde_json::Value| {
            Envelope::item_started(id, ItemKind::Subagent, "Task", Some(input), parent)
        };
        t.apply(&started("u", ItemKind::UserMessage, None), Driver::Claude);
        t.apply(
            &task(
                "a",
                None,
                json!({"subagent_type": "Explore", "description": "Find the parser",
                       "model": "sonnet", "effort": "high"}),
            ),
            Driver::Claude,
        );
        t.apply(
            &started("a1", ItemKind::FileRead, Some("a")),
            Driver::Claude,
        );
        t.apply(
            &task(
                "b",
                Some("a"),
                json!({"prompt": "Check the tests\nthen report"}),
            ),
            Driver::Claude,
        );
        t.apply(&started("c", ItemKind::Command, None), Driver::Claude);
        let list = t.subagents();
        let ids: Vec<_> = list.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(list[0].name, "Explore");
        assert_eq!(list[0].task, "Find the parser");
        assert_eq!(list[0].steps, 2, "the read and the nested agent");
        assert_eq!(list[0].status, ToolStatus::Running);
        assert_eq!(list[1].name, "Task", "no type: the tool's title");
        assert_eq!(list[1].task, "Check the tests");
        assert_eq!(list[0].requested_model.as_deref(), Some("sonnet"));
        assert_eq!(list[0].requested_effort.as_deref(), Some("high"));
        assert_eq!(list[1].requested_model, None, "none asked for: none shown");
        assert_eq!(list[1].requested_effort, None);
        assert_eq!(list[0].reported_model, None, "nothing reported yet");
    }

    #[test]
    fn a_subagent_keeps_the_model_its_provider_reported() {
        let mut t = Transcript::new();
        t.apply(&started("a", ItemKind::Subagent, None), Driver::Claude);
        t.apply(&started("b", ItemKind::Subagent, Some("a")), Driver::Claude);
        t.apply(&started("c", ItemKind::Command, None), Driver::Claude);
        let report = |id: &str, model: &str| {
            Envelope::new(Event::SubagentModel {
                model: model.into(),
            })
            .item(id)
        };
        assert_eq!(
            t.apply(&report("b", "claude-haiku-5-5"), Driver::Claude),
            [Change::Updated("b".into())]
        );
        assert!(
            t.apply(&report("b", "claude-haiku-5-5"), Driver::Claude)
                .is_empty(),
            "the same model again changes nothing"
        );
        assert!(t.apply(&report("c", "m"), Driver::Claude).is_empty());
        assert!(t.apply(&report("gone", "m"), Driver::Claude).is_empty());
        let list = t.subagents();
        assert_eq!(list[0].reported_model, None);
        assert_eq!(list[1].reported_model.as_deref(), Some("claude-haiku-5-5"));
        assert_eq!(
            t.apply(&report("b", "claude-sonnet-5-5"), Driver::Claude),
            [Change::Updated("b".into())]
        );
        assert_eq!(
            t.subagents()[1].reported_model.as_deref(),
            Some("claude-sonnet-5-5")
        );
    }

    #[test]
    fn a_live_subagent_is_named_from_its_streamed_input_as_soon_as_each_field_arrives() {
        let mut t = Transcript::new();
        t.apply(&started("agent", ItemKind::Subagent, None), Driver::Claude);
        let stream = |t: &mut Transcript, text: &str| {
            t.apply(
                &delta(Some("agent"), StreamKind::ToolInput, text),
                Driver::Claude,
            );
        };
        let first = |t: &Transcript| t.subagents().into_iter().next().expect("listed");
        stream(&mut t, r#"{"description": "Find the par"#);
        assert_eq!(first(&t).task, "", "never a half-streamed description");
        stream(&mut t, r#"ser \"fast\"", "subagent_type": "Expl"#);
        assert_eq!(first(&t).task, r#"Find the parser "fast""#);
        assert_eq!(
            first(&t).name,
            "title agent",
            "type not complete yet: the title"
        );
        stream(&mut t, r#"ore", "prompt": "Look at src/"}"#);
        let s = first(&t);
        assert_eq!(
            (s.name.as_str(), s.task.as_str()),
            ("Explore", r#"Find the parser "fast""#)
        );
    }

    #[test]
    fn subagent_children_nest_under_their_parent() {
        let mut t = Transcript::new();
        t.apply(&started("task", ItemKind::Subagent, None), Driver::Claude);
        t.apply(
            &started("read", ItemKind::FileRead, Some("task")),
            Driver::Claude,
        );
        t.apply(
            &started("orphan", ItemKind::Command, Some("gone")),
            Driver::Claude,
        );
        assert_eq!(t.order(), ["task", "orphan"]);
        let task = t.get("task").expect("task");
        assert_eq!(task.children, ["read"]);
        assert!(task.expanded, "subagent cards start expanded");
        assert_eq!(
            t.get("read").and_then(|i| i.parent.as_deref()),
            Some("task")
        );
        assert_eq!(t.get("orphan").and_then(|i| i.parent.as_deref()), None);
    }

    /// Checks that running drivers follow the agent's own sub-agents.
    #[test]
    fn running_drivers_follow_the_agents_own_sub_agents() {
        let mut t = Transcript::new();
        t.apply(&ev(Event::TurnStarted { model: None }), Driver::Claude);
        assert!(t.running_drivers(Vec::new()).is_empty());
        t.apply(&started("task", ItemKind::Subagent, None), Driver::Claude);
        assert_eq!(t.running_drivers(Vec::new()), [Driver::Claude]);
        let done = Envelope::item_completed("task", ItemStatus::Completed, None, None);
        t.apply(&done, Driver::Claude);
        assert!(t.running_drivers(Vec::new()).is_empty());
    }

    /// Checks that a shell-launched agent is a sub-agent.
    #[test]
    fn a_shell_launched_agent_is_a_sub_agent() {
        let mut t = Transcript::new();
        t.apply(&ev(Event::TurnStarted { model: None }), Driver::Claude);
        let command = |id: &str, line: &str| {
            Envelope::item_started(
                id,
                ItemKind::Command,
                "Bash",
                Some(serde_json::json!({ "command": line })),
                None,
            )
        };
        t.apply(&command("ls", "ls -la"), Driver::Claude);
        assert!(t.subagents().is_empty());
        t.apply(
            &command("x", "cross-agent agy -m gemini-4-argon \"Review the diff\""),
            Driver::Claude,
        );
        let agents = t.subagents();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].driver, Some(Driver::Agy));
        assert_eq!(agents[0].name, "Antigravity · gemini-4-argon (shell)");
        assert_eq!(agents[0].task, "Review the diff");
        assert_eq!(t.running_drivers(Vec::new()), [Driver::Agy]);
        let done = Envelope::item_completed("x", ItemStatus::Completed, Some("Looks good."), None);
        t.apply(&done, Driver::Claude);
        assert!(t.running_drivers(Vec::new()).is_empty());
        assert_eq!(t.subagents()[0].status, ToolStatus::Completed);

        t.apply(
            &command("bg", "cross-agent codex \"Map the crate\""),
            Driver::Claude,
        );
        let launched = Envelope::item_completed("bg", ItemStatus::Completed, Some("running"), None);
        t.apply(&launched, Driver::Claude);
        let listed = |tasks: Vec<BackgroundTask>| ev(Event::BackgroundTasks { tasks });
        t.apply(
            &listed(vec![BackgroundTask {
                id: "task-bg".into(),
                kind: BackgroundTaskKind::Agent,
                description: Some("Codex (shell)".into()),
                tool_use_id: Some("bg".into()),
            }]),
            Driver::Claude,
        );
        assert_eq!(t.subagents()[1].status, ToolStatus::Running);
        assert_eq!(t.running_drivers(Vec::new()), [Driver::Codex]);
        t.apply(&listed(Vec::new()), Driver::Claude);
        assert_eq!(t.subagents()[1].status, ToolStatus::Completed);
    }

    #[test]
    fn tool_completion_sets_status_output_and_expands_failures() {
        let mut t = Transcript::new();
        t.apply(&started("c1", ItemKind::Command, None), Driver::Claude);
        t.apply(
            &delta(Some("c1"), StreamKind::ToolInput, "{\"command\":"),
            Driver::Claude,
        );
        let done = Envelope::item_completed("c1", ItemStatus::Failed, Some("boom"), Some("exit 1"));
        t.apply(&done, Driver::Claude);
        let item = t.get("c1").expect("c1");
        assert!(item.expanded);
        let Body::Tool(tool) = &item.body else {
            panic!("not a tool")
        };
        assert_eq!(tool.status, ToolStatus::Failed);
        assert_eq!(tool.output, "boom");
        assert_eq!(tool.error.as_deref(), Some("exit 1"));
        assert_eq!(tool.input_text, "{\"command\":");
    }

    #[test]
    fn repeated_tool_start_refines_metadata_without_adding_another_card() {
        let mut t = Transcript::new();
        let pending = Envelope::item_started("ws", ItemKind::WebSearch, "web search", None, None);
        t.apply(&pending, Driver::Codex);
        let refined = Envelope::item_started(
            "ws",
            ItemKind::WebSearch,
            "Rust 1.91",
            Some(serde_json::json!({"query": "Rust 1.91"})),
            None,
        );
        assert_eq!(
            t.apply(&refined, Driver::Codex),
            [Change::Updated("ws".into())]
        );
        assert_eq!(t.order(), ["ws"]);
        let Body::Tool(tool) = &t.get("ws").expect("search").body else {
            panic!("not a tool")
        };
        assert_eq!(tool.title, "Rust 1.91");
        assert_eq!(tool.input, Some(serde_json::json!({"query": "Rust 1.91"})));
    }

    #[test]
    fn expand_state_is_kept_on_the_item() {
        let mut t = Transcript::new();
        t.apply(&started("c1", ItemKind::Command, None), Driver::Claude);
        assert!(!t.get("c1").expect("c1").expanded);
        t.set_expanded("c1", true);
        t.apply(
            &delta(Some("c1"), StreamKind::ToolOutput, "more"),
            Driver::Claude,
        );
        assert!(t.get("c1").expect("c1").expanded);
    }

    #[test]
    fn codex_reconnected_approval_remains_visible_after_history_replay() {
        use agent_core::adapter::{Action, Adapter, Command};
        use agent_core::codex::CodexAdapter;

        let mut t = Transcript::new();
        let historical = approval_for("old-command", "0");
        t.apply(&historical, Driver::Codex);
        t.apply(
            &ev(Event::ApprovalResolved {
                decision: Decision::Allow,
            })
            .request("0"),
            Driver::Codex,
        );
        t.settle_stale();

        for item in ["new-command", "reconnected-command"] {
            let mut adapter = CodexAdapter::new();
            let events = adapter.feed(
                &json!({
                    "id": 0,
                    "method": "item/commandExecution/requestApproval",
                    "params": {
                        "threadId": "thread",
                        "turnId": item,
                        "itemId": item,
                        "command": "git fetch origin --tags",
                        "availableDecisions": ["accept", "cancel"]
                    }
                })
                .to_string(),
            );
            let approval = events
                .iter()
                .find(|env| matches!(env.event, Event::ApprovalRequested { .. }))
                .expect("approval");
            let request = approval.request.as_ref().expect("request");
            assert!(
                t.apply(approval, Driver::Codex)
                    .iter()
                    .any(|change| matches!(change, Change::Added(_))),
                "reused wire ID must create a fresh visible card"
            );
            assert!(
                matches!(t.pending_interruption(), Some(PendingInterruption::Approval { request: pending, .. }) if pending == *request)
            );
            let actions = adapter
                .encode(Command::Approve {
                    request: request.clone(),
                    decision: Decision::Allow,
                    updated_input: None,
                    message: None,
                })
                .expect("answer fresh approval");
            let Action::Write(lines) = &actions[0] else {
                panic!("wire response");
            };
            let response: Value = serde_json::from_str(&lines[0]).expect("JSON");
            assert_eq!(response["id"], 0, "reply retains the original wire ID");
            assert_eq!(response["result"]["decision"], "accept");
            t.apply(
                &ev(Event::ApprovalResolved {
                    decision: Decision::Allow,
                })
                .request(request),
                Driver::Codex,
            );
            assert_eq!(t.pending_interruption(), None);
        }
        assert!(
            matches!(&t.get("approval:0").expect("history retained").body, Body::Approval(a) if a.state == ApprovalState::Resolved(Decision::Allow))
        );
    }

    #[test]
    fn approval_lifecycle() {
        let mut t = Transcript::new();
        let req = Envelope::new(Event::ApprovalRequested {
            tool: "Bash".into(),
            title: None,
            input: json!({"command": "ls"}),
            reason: None,
            options: vec![Decision::Allow, Decision::Deny],
            response: ResponseCapability::Live,
            remembers: None,
        })
        .request("r1");
        let c = t.apply(&req, Driver::Claude);
        assert_eq!(c, vec![Change::Added("approval:r1".into())]);
        assert!(t.apply(&req, Driver::Claude).is_empty());
        assert_eq!(
            t.item_for_request("r1").map(String::as_str),
            Some("approval:r1")
        );
        assert!(matches!(
            t.pending_interruption(),
            Some(PendingInterruption::Approval { ref request, .. }) if request == "r1"
        ));
        t.mark_approval_sent("r1", Decision::Allow);
        assert_eq!(t.pending_interruption(), None);
        let state = |t: &Transcript| match &t.get("approval:r1").expect("card").body {
            Body::Approval(a) => a.state,
            _ => panic!("not an approval"),
        };
        assert_eq!(state(&t), ApprovalState::Sent(Decision::Allow));
        t.apply(
            &ev(Event::ApprovalResolved {
                decision: Decision::Allow,
            })
            .request("r1"),
            Driver::Claude,
        );
        assert_eq!(state(&t), ApprovalState::Resolved(Decision::Allow));
        t.apply(&ev(Event::ApprovalExpired).request("r1"), Driver::Claude);
        assert_eq!(state(&t), ApprovalState::Resolved(Decision::Allow));
    }

    /// A request that takes over the id of an expired card gets a card of its own.
    #[test]
    fn a_request_with_an_expired_cards_id_is_shown() {
        let mut t = Transcript::new();
        let asks = |command: &str| {
            Envelope::new(Event::ApprovalRequested {
                tool: "Bash".into(),
                title: None,
                input: json!({"command": command}),
                reason: None,
                options: vec![Decision::Allow, Decision::Deny],
                response: ResponseCapability::Live,
                remembers: None,
            })
            .request("r1")
        };
        t.apply(&asks("ls"), Driver::Claude);
        assert!(t.apply(&asks("rm x"), Driver::Claude).is_empty());
        t.apply(&ev(Event::ApprovalExpired).request("r1"), Driver::Claude);
        let added = t.apply(&asks("rm x"), Driver::Claude);
        let [Change::Added(new)] = &added[..] else {
            panic!("no card: {added:?}");
        };
        assert_ne!(new, "approval:r1");
        t.mark_approval_sent("r1", Decision::Allow);
        let card = |id: &str| match &t.get(id).expect("card").body {
            Body::Approval(a) => (a.state, a.input["command"].clone()),
            _ => panic!("not an approval"),
        };
        assert_eq!(card("approval:r1"), (ApprovalState::Expired, json!("ls")));
        assert_eq!(
            card(new),
            (ApprovalState::Sent(Decision::Allow), json!("rm x"))
        );
    }

    #[test]
    fn pending_approvals_offering_lists_only_waiting_cards_with_that_answer() {
        let mut t = Transcript::new();
        let mk = |id: &str, options: Vec<Decision>, response| {
            Envelope::new(Event::ApprovalRequested {
                tool: "Bash".into(),
                title: None,
                input: Value::Null,
                reason: None,
                options,
                response,
                remembers: None,
            })
            .request(id)
        };
        let both = || vec![Decision::Allow, Decision::Deny];
        t.apply(&mk("a", both(), ResponseCapability::Live), Driver::Claude);
        t.apply(
            &mk("deny-only", vec![Decision::Deny], ResponseCapability::Live),
            Driver::Claude,
        );
        t.apply(
            &mk("sent", both(), ResponseCapability::Live),
            Driver::Claude,
        );
        t.mark_approval_sent("sent", Decision::Allow);
        t.apply(
            &mk("gone", both(), ResponseCapability::Expired),
            Driver::Claude,
        );
        t.apply(&mk("b", both(), ResponseCapability::Live), Driver::Claude);
        assert_eq!(t.pending_approvals_offering(Decision::Allow), ["a", "b"]);
        assert_eq!(
            t.pending_approvals_offering(Decision::Deny),
            ["a", "deny-only", "b"]
        );
    }

    #[test]
    fn expired_capability_starts_expired_and_pending_expires() {
        let mut t = Transcript::new();
        let mk = |id: &str, response| {
            Envelope::new(Event::ApprovalRequested {
                tool: "Edit".into(),
                title: None,
                input: Value::Null,
                reason: None,
                options: vec![Decision::Allow],
                response,
                remembers: None,
            })
            .request(id)
        };
        t.apply(&mk("a", ResponseCapability::Expired), Driver::Claude);
        t.apply(&mk("b", ResponseCapability::Live), Driver::Claude);
        t.apply(&ev(Event::ApprovalExpired).request("b"), Driver::Claude);
        for id in ["approval:a", "approval:b"] {
            match &t.get(id).expect("card").body {
                Body::Approval(a) => assert_eq!(a.state, ApprovalState::Expired),
                _ => panic!("not an approval"),
            }
        }
    }

    #[test]
    fn questions_resolve() {
        let mut t = Transcript::new();
        t.apply(
            &ev(Event::QuestionRequested {
                questions: vec![],
                source: Default::default(),
            })
            .request("q"),
            Driver::Claude,
        );
        t.mark_questions_sent("q");
        t.apply(
            &ev(Event::QuestionResolved { answered: true }).request("q"),
            Driver::Claude,
        );
        match &t.get("question:q").expect("card").body {
            Body::Question(q) => assert_eq!(q.state, QuestionState::Answered),
            _ => panic!("not a question"),
        }
    }

    fn form_event(form: Form) -> Envelope {
        ev(Event::FormRequested {
            server: "github".into(),
            message: "Which repo?".into(),
            form,
        })
        .request("f")
    }

    fn one_field_form() -> Form {
        Form::Fields {
            fields: vec![form::FormField {
                name: "repo".into(),
                title: None,
                description: None,
                required: true,
                input: form::FieldInput::Text {
                    format: None,
                    min_length: None,
                    max_length: None,
                    default: None,
                },
            }],
        }
    }

    fn form_state(t: &Transcript) -> FormState {
        match &t.get("form:f").expect("form card").body {
            Body::Form(f) => f.state,
            _ => panic!("not a form"),
        }
    }

    /// Checks that a form is a pending interruption and needs an answer.
    #[test]
    fn a_form_is_a_pending_interruption_and_needs_an_answer() {
        let mut t = Transcript::new();
        t.apply(&form_event(one_field_form()), Driver::Codex);
        assert_eq!(
            t.pending_interruption(),
            Some(PendingInterruption::Form {
                request: "f".into(),
                item_id: "form:f".into(),
                server: "github".into(),
                message: "Which repo?".into(),
                link: false,
            })
        );
        assert_eq!(t.activity(true), Activity::NeedsAnswer);
        assert!(t.get("form:f").expect("card").expanded);

        t.mark_form_sent("f");
        assert_eq!(form_state(&t), FormState::Sent);
        assert!(
            t.pending_interruption().is_none(),
            "answered: nothing left to ask"
        );
        t.apply(
            &ev(Event::FormResolved {
                action: FormAction::Accept,
            })
            .request("f"),
            Driver::Codex,
        );
        assert_eq!(form_state(&t), FormState::Resolved(FormAction::Accept));
        assert_ne!(t.activity(true), Activity::NeedsAnswer);
    }

    /// Checks that a cancel the view did not start expires the card.
    #[test]
    fn a_cancel_the_user_did_not_make_is_an_expiry() {
        let cancel = ev(Event::FormResolved {
            action: FormAction::Cancel,
        })
        .request("f");
        let mut t = Transcript::new();
        t.apply(&form_event(one_field_form()), Driver::Codex);
        t.apply(&cancel, Driver::Codex);
        assert_eq!(form_state(&t), FormState::Expired);
        assert!(t.pending_interruption().is_none());

        let mut own = Transcript::new();
        own.apply(&form_event(one_field_form()), Driver::Codex);
        own.mark_form_sent("f");
        own.apply(&cancel, Driver::Codex);
        assert_eq!(form_state(&own), FormState::Resolved(FormAction::Cancel));
    }

    /// Checks that a refused answer reopens the card.
    #[test]
    fn a_refused_answer_reopens_the_card_and_an_unanswerable_one_is_not_relabelled() {
        let mut t = Transcript::new();
        t.apply(&form_event(one_field_form()), Driver::Codex);
        t.mark_form_sent("f");
        t.mark_form_refused("f");
        assert_eq!(form_state(&t), FormState::Pending);
        assert!(matches!(&t.get("form:f").expect("card").body, Body::Form(f) if f.refused));
        assert!(t.pending_interruption().is_some());
        t.mark_form_sent("f");
        assert!(matches!(&t.get("form:f").expect("card").body, Body::Form(f) if !f.refused));
        assert!(
            t.mark_form_refused("nope").is_empty(),
            "an unknown request changes nothing"
        );

        let mut closed = Transcript::new();
        closed.apply(&form_event(Form::Unknown), Driver::Codex);
        closed.apply(
            &ev(Event::FormResolved {
                action: FormAction::Decline,
            })
            .request("f"),
            Driver::Codex,
        );
        assert_eq!(form_state(&closed), FormState::Unanswerable);
        assert!(!form_answerable(&Form::Unknown));
    }

    /// Checks that the shelf counts approvals, questions and answerable forms.
    #[test]
    fn pending_count_counts_every_open_interruption() {
        let mut t = Transcript::new();
        assert_eq!(t.pending_count(), 0);
        t.apply(&form_event(one_field_form()), Driver::Codex);
        t.apply(&permission_request("p", json!([]), true), Driver::Codex);
        t.apply(
            &ev(Event::FormRequested {
                server: "x".into(),
                message: String::new(),
                form: Form::Unknown,
            })
            .request("u"),
            Driver::Codex,
        );
        assert_eq!(
            t.pending_count(),
            2,
            "an unanswerable form waits for nothing"
        );
        t.mark_form_sent("f");
        assert_eq!(t.pending_count(), 1);
    }

    /// Checks that a link form is pending once.
    #[test]
    fn a_link_form_is_pending_once() {
        let mut t = Transcript::new();
        let link = Form::Link {
            url: "https://example.com/login".into(),
        };
        t.apply(&form_event(link.clone()), Driver::Codex);
        t.apply(&form_event(link), Driver::Codex);
        assert_eq!(t.len(), 1);
        assert!(matches!(
            t.pending_interruption(),
            Some(PendingInterruption::Form { link: true, .. })
        ));
    }

    /// Checks that forms the app cannot answer are closed, not pending.
    #[test]
    fn forms_it_cannot_answer_are_closed_not_pending() {
        for form in [
            Form::Unknown,
            Form::Link {
                url: "javascript:alert(1)".into(),
            },
            Form::Link {
                url: "https://user:pw@example.com/".into(),
            },
            Form::Fields {
                fields: vec![
                    form::FormField {
                        name: "a".into(),
                        title: None,
                        description: None,
                        required: false,
                        input: form::FieldInput::Unknown,
                    },
                    form::FormField {
                        name: "a".into(),
                        title: None,
                        description: None,
                        required: false,
                        input: form::FieldInput::Unknown,
                    },
                ],
            },
        ] {
            let mut t = Transcript::new();
            t.apply(&form_event(form.clone()), Driver::Codex);
            assert_eq!(form_state(&t), FormState::Unanswerable, "{form:?}");
            assert!(t.pending_interruption().is_none(), "{form:?}");
            assert_ne!(t.activity(false), Activity::NeedsAnswer);
        }
    }

    /// Checks that replayed forms are resolved or expired, never answerable.
    #[test]
    fn replayed_forms_are_resolved_or_expired_never_answerable() {
        let mut answered = Transcript::new();
        answered.apply(&form_event(one_field_form()), Driver::Codex);
        answered.apply(
            &ev(Event::FormResolved {
                action: FormAction::Decline,
            })
            .request("f"),
            Driver::Codex,
        );
        assert!(!answered.settle_stale(), "already settled");
        assert_eq!(
            form_state(&answered),
            FormState::Resolved(FormAction::Decline)
        );

        let mut open = Transcript::new();
        open.apply(&form_event(one_field_form()), Driver::Codex);
        assert!(open.settle_stale());
        assert_eq!(form_state(&open), FormState::Expired);
        assert!(open.pending_interruption().is_none());
        assert_ne!(open.activity(false), Activity::NeedsAnswer);
    }

    fn permission_request(request: &str, entries: Value, renderable: bool) -> Envelope {
        let mut input = permission_input(entries, json!(true), true);
        input["renderable"] = json!(renderable);
        ev(Event::ApprovalRequested {
            tool: "codex_permissions".into(),
            title: None,
            input,
            reason: None,
            options: vec![
                Decision::Allow,
                Decision::AllowForSession,
                Decision::Deny,
                Decision::Cancel,
            ],
            response: ResponseCapability::Live,
            remembers: None,
        })
        .request(request)
    }

    fn reply_chips(request: &str, options: &[&str]) -> Envelope {
        ev(Event::QuestionRequested {
            questions: vec![Question {
                id: "reply".into(),
                header: "Quick replies".into(),
                question: "Which?".into(),
                options: options
                    .iter()
                    .map(|o| agent_core::event::QuestionOption {
                        label: (*o).into(),
                        description: None,
                        preview: None,
                    })
                    .collect(),
                multi_select: false,
            }],
            source: QuestionSource::Reply,
        })
        .request(request)
    }

    /// Checks that extra access follows session grants until the session ends.
    #[test]
    fn extra_access_follows_session_grants_until_the_session_ends() {
        let entries = json!([permission_path("write", "/w/out")]);
        let resolve = |t: &mut Transcript, request: &str, decision| {
            t.apply(
                &ev(Event::ApprovalResolved { decision }).request(request),
                Driver::Codex,
            );
        };
        let mut t = Transcript::new();
        t.apply(
            &permission_request("a", entries.clone(), true),
            Driver::Codex,
        );
        t.apply(
            &permission_request("b", entries.clone(), true),
            Driver::Codex,
        );
        t.apply(
            &permission_request("c", entries.clone(), false),
            Driver::Codex,
        );
        t.apply(&permission_request("d", entries, true), Driver::Codex);
        resolve(&mut t, "a", Decision::Allow);
        resolve(&mut t, "b", Decision::Deny);
        resolve(&mut t, "c", Decision::AllowForSession);
        assert!(
            t.extra_access().is_empty(),
            "turn grants, refusals and unreadable requests are not session access"
        );
        resolve(&mut t, "d", Decision::AllowForSession);
        assert_eq!(t.extra_access(), ["Write: /w/out", "Network access"]);
        resolve(&mut t, "d", Decision::AllowForSession);
        assert_eq!(t.extra_access().len(), 2, "listed once");

        t.apply(
            &ev(Event::SessionStarted {
                native_id: "n".into(),
                model: None,
                cwd: None,
            }),
            Driver::Codex,
        );
        assert!(t.extra_access().is_empty(), "a new process forgets it");

        t.apply(&permission_request("e", json!([]), true), Driver::Codex);
        let more = json!([permission_path("read", "/r")]);
        t.apply(&permission_request("f", more, true), Driver::Codex);
        resolve(&mut t, "f", Decision::AllowForSession);
        assert_eq!(t.extra_access(), ["Read: /r", "Network access"]);
        t.apply(
            &ev(Event::SessionExited {
                code: Some(0),
                expected: true,
            }),
            Driver::Codex,
        );
        assert!(t.extra_access().is_empty(), "an ended session forgets it");
    }

    /// A transcript with one finished reply and quick replies under it.
    fn with_chips() -> Transcript {
        let mut t = Transcript::new();
        t.apply(&ev(Event::TurnStarted { model: None }), Driver::Codex);
        t.apply(
            &started("a1", ItemKind::AssistantMessage, None),
            Driver::Codex,
        );
        t.apply(
            &ev(Event::TurnCompleted {
                state: TurnState::Completed,
                usage: None,
                cost_usd: None,
                error: None,
                model: None,
                billing: None,
            }),
            Driver::Codex,
        );
        t.apply(
            &reply_chips("reply:a1", &["Keep it", "Drop it"]),
            Driver::Codex,
        );
        t
    }

    /// Checks that a reply question is not an interruption.
    #[test]
    fn a_reply_question_is_not_an_interruption() {
        let t = with_chips();
        assert!(t.has_quick_replies());
        assert_eq!(t.pending_interruption(), None);
        assert!(!matches!(t.activity(false), Activity::NeedsAnswer));
        assert!(t
            .order()
            .iter()
            .all(|id| !matches!(t.get(id).map(|i| &i.body), Some(Body::Question(_)))));
        let mut t = t;
        t.apply(
            &ev(Event::QuestionRequested {
                questions: vec![],
                source: QuestionSource::Agent,
            })
            .request("q"),
            Driver::Codex,
        );
        assert!(matches!(
            t.pending_interruption(),
            Some(PendingInterruption::Question { .. })
        ));
    }

    #[test]
    fn the_chips_hold_the_option_text_exactly_and_replace_earlier_ones() {
        let mut t = with_chips();
        t.apply(
            &reply_chips("reply:a2", &["One", "Two", "Three"]),
            Driver::Codex,
        );
        let chips: Vec<_> = t
            .order()
            .iter()
            .filter_map(|id| match &t.get(id)?.body {
                Body::QuickReplies(q) => Some((q.request.clone(), q.options.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            chips,
            vec![(
                "reply:a2".to_owned(),
                vec!["One".to_owned(), "Two".to_owned(), "Three".to_owned()]
            )]
        );
    }

    #[test]
    fn a_question_with_no_options_offers_nothing() {
        let mut t = Transcript::new();
        t.apply(&reply_chips("reply:a1", &[]), Driver::Codex);
        assert!(!t.has_quick_replies());
    }

    #[test]
    fn an_agents_reply_that_would_run_in_bash_is_never_offered() {
        for option in ["! touch x", " ! touch x", "!"] {
            let mut t = Transcript::new();
            t.apply(&reply_chips("reply:a1", &["Yes", option]), Driver::Claude);
            assert!(!t.has_quick_replies(), "{option}");
        }
        let mut t = Transcript::new();
        t.apply(
            &reply_chips("reply:a1", &["Yes", "!important"]),
            Driver::Claude,
        );
        assert!(t.has_quick_replies());
    }

    #[test]
    fn the_chips_go_when_the_user_sends_a_prompt() {
        let mut t = with_chips();
        let changes = t.apply(&started("u1", ItemKind::UserMessage, None), Driver::Codex);
        assert!(!t.has_quick_replies());
        assert!(changes.iter().any(|c| matches!(c, Change::Removed(_))));
    }

    #[test]
    fn the_chips_go_when_a_new_turn_starts() {
        let mut t = with_chips();
        let changes = t.apply(&ev(Event::TurnStarted { model: None }), Driver::Codex);
        assert!(!t.has_quick_replies());
        assert!(changes.iter().any(|c| matches!(c, Change::Removed(_))));
    }

    #[test]
    fn dismiss_takes_the_chips_away_and_a_second_dismiss_is_a_no_op() {
        let mut t = with_chips();
        assert_eq!(t.dismiss_quick_replies().len(), 1);
        assert!(!t.has_quick_replies());
        assert!(t.dismiss_quick_replies().is_empty());
    }

    #[test]
    fn a_replayed_start_of_an_existing_prompt_leaves_the_chips() {
        let mut t = Transcript::new();
        t.apply(&started("u1", ItemKind::UserMessage, None), Driver::Codex);
        t.apply(&reply_chips("reply:a1", &["A", "B"]), Driver::Codex);
        t.apply(&started("u1", ItemKind::UserMessage, None), Driver::Codex);
        assert!(t.has_quick_replies());
    }

    /// Returns what a reduced thread shows of its agents.
    fn credits(t: &Transcript) -> Vec<(String, Driver, bool)> {
        t.order()
            .iter()
            .filter_map(|id| match &t.get(id)?.body {
                Body::Assistant { driver, .. } => Some((id.clone(), *driver, false)),
                Body::Switch {
                    driver,
                    agent_changed,
                    ..
                } => Some((id.clone(), *driver, *agent_changed)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_replay_with_each_events_agent_credits_replies_as_live_did() {
        let session = |model: &str| {
            ev(Event::SessionStarted {
                native_id: "n".into(),
                model: Some(model.into()),
                cwd: None,
            })
        };
        let stream = [
            (Driver::Claude, session("opus")),
            (
                Driver::Claude,
                started("c1", ItemKind::AssistantMessage, None),
            ),
            (Driver::Agy, session("gemini")),
            (Driver::Agy, started("a1", ItemKind::AssistantMessage, None)),
        ];
        let mut live = Transcript::new();
        for (driver, env) in &stream {
            live.apply(env, *driver);
        }
        let mut replayed = Transcript::new();
        for (driver, env) in &stream {
            replayed.apply(env, *driver);
        }
        assert_eq!(credits(&replayed), credits(&live));
        assert_eq!(
            credits(&live),
            [
                ("c1".to_owned(), Driver::Claude, false),
                ("switch:1".to_owned(), Driver::Agy, true),
                ("a1".to_owned(), Driver::Agy, false),
            ]
        );
        let mut flat = Transcript::new();
        for (_, env) in &stream {
            flat.apply(env, Driver::Agy);
        }
        assert_ne!(credits(&flat), credits(&live));
    }

    #[test]
    fn a_switchs_notices_read_under_its_divider_which_then_names_the_model() {
        let start = |m: &str| {
            ev(Event::SessionStarted {
                native_id: "n".into(),
                model: Some(m.into()),
                cwd: None,
            })
        };
        let mut t = Transcript::new();
        t.apply(&start("opus"), Driver::Claude);
        t.apply(
            &started("c1", ItemKind::AssistantMessage, None),
            Driver::Claude,
        );
        let notice = ev(Event::Notice {
            text: "Continuing in Antigravity with all 2 earlier messages.".into(),
        });
        let changes = t.apply(&notice, Driver::Agy);
        assert!(matches!(changes.first(), Some(Change::Added(id)) if id.starts_with("switch")));
        let kinds: Vec<&str> = t
            .order()
            .iter()
            .filter_map(|id| t.get(id))
            .map(|i| match &i.body {
                Body::Switch { .. } => "switch",
                Body::Notice { .. } => "notice",
                _ => "other",
            })
            .collect();
        assert_eq!(
            kinds,
            ["other", "switch", "notice"],
            "the divider comes first"
        );

        let changes = t.apply(&start("gemini"), Driver::Agy);
        let Some(Change::Updated(id)) = changes.first() else {
            panic!("the start names the model in the same divider: {changes:?}")
        };
        match &t.get(id).expect("divider").body {
            Body::Switch {
                driver,
                model,
                agent_changed,
                ..
            } => {
                assert_eq!(*driver, Driver::Agy);
                assert_eq!(model.as_deref(), Some("gemini"));
                assert!(agent_changed);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            t.order()
                .iter()
                .filter(|id| id.starts_with("switch"))
                .count(),
            1,
            "one divider, not a second for the model"
        );
        assert_eq!(t.current_model(), Some("gemini"));
        let changes = t.apply(
            &ev(Event::ModelChanged {
                model: "gemini-flash".into(),
            }),
            Driver::Agy,
        );
        assert!(matches!(changes.first(), Some(Change::Added(_))));
    }

    #[test]
    fn provider_and_model_switches_add_dividers() {
        let mut t = Transcript::new();
        let start = |m: &str| {
            ev(Event::SessionStarted {
                native_id: "n".into(),
                model: Some(m.into()),
                cwd: None,
            })
        };
        assert!(t.apply(&start("opus"), Driver::Claude).is_empty());
        assert!(t
            .apply(
                &ev(Event::TurnStarted {
                    model: Some("opus".into())
                }),
                Driver::Claude
            )
            .iter()
            .all(|c| !matches!(c, Change::Added(_))));
        let c = t.apply(
            &ev(Event::ModelChanged {
                model: "sonnet".into(),
            }),
            Driver::Claude,
        );
        assert!(matches!(c.as_slice(), [Change::Added(_), Change::Gauge]));
        let c = t.apply(&start("gemini"), Driver::Agy);
        let Some(Change::Added(id)) = c.first() else {
            panic!("expected a divider")
        };
        match &t.get(id).expect("divider").body {
            Body::Switch {
                driver,
                model,
                agent_changed,
                ..
            } => {
                assert_eq!(*driver, Driver::Agy);
                assert_eq!(model.as_deref(), Some("gemini"));
                assert!(agent_changed);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(t.current_model(), Some("gemini"));
    }

    #[test]
    fn a_model_switch_and_an_interrupt_are_each_said_once() {
        let notices = |t: &Transcript| {
            t.order()
                .iter()
                .filter_map(|id| t.get(id))
                .filter(|i| matches!(i.body, Body::Notice { .. }))
                .count()
        };
        let mut t = Transcript::new();
        t.apply(
            &ev(Event::ModelChanged {
                model: "opus".into(),
            }),
            Driver::Claude,
        );
        let c = t.apply(
            &ev(Event::ModelChanged {
                model: "claude-sonnet-5-5".into(),
            }),
            Driver::Claude,
        );
        assert!(matches!(c.first(), Some(Change::Added(_))), "the divider");
        let said = Event::Notice {
            text: "Set model to `sonnet (claude-sonnet-5-5)`".into(),
        };
        assert!(t.apply(&ev(said), Driver::Claude).is_empty());
        assert_eq!(notices(&t), 0);
        let other = || Event::Notice {
            text: "Cleared".into(),
        };
        assert_eq!(t.apply(&ev(other()), Driver::Claude).len(), 1);
        assert!(t.apply(&ev(other()), Driver::Claude).is_empty());
        assert_eq!(notices(&t), 1);
        let interrupted = || {
            ev(Event::TurnCompleted {
                state: TurnState::Interrupted,
                usage: None,
                cost_usd: None,
                error: None,
                model: None,
                billing: None,
            })
        };
        t.apply(&interrupted(), Driver::Claude);
        t.apply(&interrupted(), Driver::Claude);
        assert_eq!(notices(&t), 2, "Cleared and one Interrupted");
        let why = "You ended Claude because it had not answered Stop.";
        let ended = Envelope::turn_completed(TurnState::Interrupted, Some(why));
        t.apply(&ended, Driver::Claude);
        t.apply(&ended, Driver::Claude);
        assert_eq!(notices(&t), 3, "the reason, once");
        assert!(t.newest_notice_is(why));
        assert_eq!(t.last_outcome, Some(TurnState::Interrupted));
    }

    #[test]
    fn turn_lifecycle_tracks_running_and_errors() {
        let mut t = Transcript::new();
        let c = t.apply(&ev(Event::TurnStarted { model: None }), Driver::Claude);
        assert_eq!(c, vec![Change::Running]);
        assert!(t.running);
        t.apply(
            &started("m", ItemKind::AssistantMessage, None),
            Driver::Claude,
        );
        let c = t.apply(
            &ev(Event::TurnCompleted {
                state: TurnState::Failed,
                usage: None,
                cost_usd: None,
                error: Some("quota".into()),
                model: None,
                billing: None,
            }),
            Driver::Claude,
        );
        assert!(!t.running);
        assert!(c.contains(&Change::Running));
        assert!(
            c.contains(&Change::Updated("m".into())),
            "open text is closed: {c:?}"
        );
        let last = t.order().last().expect("error row");
        assert_eq!(
            t.get(last).map(|i| i.body.clone()),
            Some(Body::TurnError {
                message: "quota".into()
            })
        );
    }

    fn tasks(list: &[(&str, BackgroundTaskKind, Option<&str>)]) -> Envelope {
        ev(Event::BackgroundTasks {
            tasks: list
                .iter()
                .map(|(id, kind, description)| BackgroundTask {
                    id: (*id).to_owned(),
                    kind: *kind,
                    description: description.map(str::to_owned),
                    tool_use_id: None,
                })
                .collect(),
        })
    }

    fn turn_done() -> Envelope {
        Envelope::turn_completed(TurnState::Completed, None)
    }

    #[test]
    fn the_waiting_status_stays_one_short_line() {
        let many = Activity::Waiting {
            tasks: (1..=5).map(|i| format!("t{i}")).collect(),
        };
        assert_eq!(
            many.text().as_deref(),
            Some("Main agent done, waiting on 5 background tasks: t1, t2, t3 and 2 more")
        );
        let task = BackgroundTask {
            id: "t".into(),
            kind: BackgroundTaskKind::Agent,
            description: Some("Review the diff\nthen report back".into()),
            tool_use_id: None,
        };
        assert_eq!(task_name(&task), "Review the diff");
        let leading = BackgroundTask {
            description: Some("\n  \nMap the crate".into()),
            ..task
        };
        assert_eq!(task_name(&leading), "Map the crate");
    }

    #[test]
    fn the_header_says_when_the_agent_starts() {
        use crate::chat::Lifecycle;
        let starting = Lifecycle {
            alive: true,
            starting: true,
            stop_asked: None,
        };
        let up = Lifecycle {
            alive: true,
            starting: false,
            stop_asked: None,
        };
        let working = Activity::Working { background: 0 };
        assert_eq!(Activity::Idle.with_lifecycle(starting), Activity::Starting);
        assert_eq!(working.with_lifecycle(starting), Activity::Starting);
        assert_eq!(Activity::Finished.with_lifecycle(up), Activity::Finished);
        assert_eq!(
            Activity::Finished.with_lifecycle(Lifecycle::default()),
            Activity::Finished
        );
        assert_eq!(Activity::Starting.text().as_deref(), Some("Starting…"));
        assert!(Activity::Starting.busy());
    }

    #[test]
    fn the_thread_status_counts_background_work_until_it_finishes() {
        let mut t = Transcript::new();
        let now = |t: &Transcript| t.activity(t.running);
        assert_eq!(now(&t), Activity::Idle, "a new thread says nothing");
        assert_eq!(now(&t).text(), None);

        t.apply(&ev(Event::TurnStarted { model: None }), Driver::Claude);
        assert_eq!(now(&t), Activity::Working { background: 0 });
        assert_eq!(now(&t).text().as_deref(), Some("Working…"));

        let c = t.apply(
            &tasks(&[
                ("t1", BackgroundTaskKind::Agent, Some("Map the crate")),
                ("t2", BackgroundTaskKind::Shell, None),
            ]),
            Driver::Claude,
        );
        assert_eq!(c, vec![Change::Running]);
        assert_eq!(
            now(&t).text().as_deref(),
            Some("Working…, plus 2 in the background")
        );
        assert!(t
            .apply(
                &tasks(&[
                    ("t1", BackgroundTaskKind::Agent, Some("Map the crate")),
                    ("t2", BackgroundTaskKind::Shell, None),
                ]),
                Driver::Claude
            )
            .is_empty());

        t.apply(&turn_done(), Driver::Claude);
        assert!(!t.running, "the main turn (and its stop button) is over");
        let waiting = now(&t);
        assert!(waiting.busy());
        assert_eq!(
            waiting.text().as_deref(),
            Some("Main agent done, waiting on 2 background tasks: Map the crate, a shell command")
        );

        t.apply(
            &tasks(&[("t1", BackgroundTaskKind::Agent, Some("Map the crate"))]),
            Driver::Claude,
        );
        assert_eq!(
            now(&t).text().as_deref(),
            Some("Main agent done, waiting on 1 background task: Map the crate")
        );

        t.apply(&tasks(&[]), Driver::Claude);
        assert_eq!(now(&t), Activity::Finished);
        assert!(!now(&t).busy());

        t.apply(&ev(Event::TurnStarted { model: None }), Driver::Claude);
        assert_eq!(now(&t), Activity::Working { background: 0 });
        t.apply(&turn_done(), Driver::Claude);
        assert_eq!(now(&t), Activity::Finished);
    }

    /// Returns the envelopes of a thread stored mid-turn by an older build.
    fn stale_history() -> Vec<Envelope> {
        vec![
            ev(Event::TurnStarted { model: None }),
            started("m", ItemKind::AssistantMessage, None),
            delta(Some("m"), StreamKind::Assistant, "Let me check"),
            started("agent", ItemKind::Subagent, None),
            started("agent-read", ItemKind::FileRead, Some("agent")),
            started("done", ItemKind::Command, None),
            Envelope::item_completed("done", ItemStatus::Completed, None, None),
            Envelope::new(Event::ApprovalRequested {
                tool: "Bash".into(),
                title: None,
                input: json!({"command": "ls"}),
                reason: None,
                options: vec![Decision::Allow, Decision::Deny],
                response: ResponseCapability::Live,
                remembers: None,
            })
            .request("r1"),
            ev(Event::QuestionRequested {
                questions: vec![],
                source: Default::default(),
            })
            .request("q1"),
            tasks(&[("t1", BackgroundTaskKind::Agent, Some("Map the crate"))]),
        ]
    }

    /// Checks that a question the agent drops or a stop cuts off stops waiting.
    #[test]
    fn a_question_the_agent_drops_or_a_stop_cuts_off_stops_waiting() {
        let asked = |t: &mut Transcript, request: &str| {
            t.apply(&ev(Event::TurnStarted { model: None }), Driver::Claude);
            t.apply(
                &ev(Event::QuestionRequested {
                    questions: vec![],
                    source: QuestionSource::Agent,
                })
                .request(request),
                Driver::Claude,
            );
            assert!(matches!(
                t.pending_interruption(),
                Some(PendingInterruption::Question { .. })
            ));
        };
        let state = |t: &Transcript, request: &str| match t
            .get(&format!("question:{request}"))
            .map(|i| &i.body)
        {
            Some(Body::Question(q)) => q.state,
            other => panic!("{other:?}"),
        };

        let mut t = Transcript::new();
        asked(&mut t, "q1");
        t.apply(
            &ev(Event::ApprovalResolved {
                decision: Decision::Cancel,
            })
            .request("q1"),
            Driver::Claude,
        );
        assert_eq!(state(&t, "q1"), QuestionState::Withdrawn);
        assert!(t.pending_interruption().is_none());
        assert_eq!(t.pending_count(), 0);

        let mut t = Transcript::new();
        asked(&mut t, "q2");
        t.apply(&ev(Event::ApprovalExpired).request("q2"), Driver::Claude);
        assert_eq!(state(&t, "q2"), QuestionState::Expired);

        let mut t = Transcript::new();
        asked(&mut t, "q3");
        t.apply(
            &ev(Event::TurnCompleted {
                state: TurnState::Interrupted,
                usage: None,
                cost_usd: None,
                error: None,
                model: None,
                billing: None,
            }),
            Driver::Claude,
        );
        assert_eq!(state(&t, "q3"), QuestionState::Expired);
        assert!(t.pending_interruption().is_none());

        let mut t = Transcript::new();
        asked(&mut t, "q4");
        t.apply(
            &ev(Event::TurnCompleted {
                state: TurnState::Completed,
                usage: None,
                cost_usd: None,
                error: None,
                model: None,
                billing: None,
            }),
            Driver::Claude,
        );
        assert_eq!(state(&t, "q4"), QuestionState::Pending);
        t.apply(
            &ev(Event::QuestionResolved { answered: true }).request("q4"),
            Driver::Claude,
        );
        t.apply(
            &ev(Event::ApprovalResolved {
                decision: Decision::Cancel,
            })
            .request("q4"),
            Driver::Claude,
        );
        assert_eq!(state(&t, "q4"), QuestionState::Answered);
    }

    /// Checks that a cancelled Claude question clears through the adapter.
    #[test]
    fn a_cancelled_claude_question_clears_through_the_adapter() {
        use agent_core::adapter::Adapter;
        let mut a = agent_core::claude::ClaudeAdapter::new();
        let mut t = Transcript::new();
        let mut feed = |a: &mut agent_core::claude::ClaudeAdapter, line: serde_json::Value| {
            for env in a.feed(&line.to_string()) {
                t.apply(&env, Driver::Claude);
            }
            t.pending_interruption().is_some()
        };
        assert!(feed(
            &mut a,
            serde_json::json!({"type": "control_request", "request_id": "r1", "request": {
                "subtype": "can_use_tool", "tool_name": "AskUserQuestion", "tool_use_id": "tu1",
                "input": {"questions": [{"question": "Which?", "header": "Pick",
                    "options": [{"label": "A"}, {"label": "B"}], "multiSelect": false}]}}})
        ));
        assert!(!feed(
            &mut a,
            serde_json::json!({"type": "control_cancel_request", "request_id": "r1"})
        ));
    }

    #[test]
    fn a_stale_stored_turn_settles_when_no_agent_is_alive() {
        let mut t = Transcript::new();
        for env in stale_history() {
            t.apply(&env, Driver::Claude);
        }
        assert!(t.running && !t.background.is_empty(), "as stored");
        assert!(t.settle_stale());
        assert!(!t.running, "no phantom running turn");
        assert!(t.background.is_empty());
        assert_eq!(t.activity(false), Activity::Stopped);
        let tool = |id: &str| match &t.get(id).expect(id).body {
            Body::Tool(tool) => tool.status,
            other => panic!("not a tool: {other:?}"),
        };
        assert_eq!(tool("agent"), ToolStatus::Interrupted);
        assert_eq!(tool("agent-read"), ToolStatus::Interrupted);
        assert_eq!(
            tool("done"),
            ToolStatus::Completed,
            "finished items keep theirs"
        );
        assert!(
            t.subagents()
                .iter()
                .all(|s| s.status != ToolStatus::Running),
            "no sub-agent listed as running forever"
        );
        match &t.get("approval:r1").expect("card").body {
            Body::Approval(a) => assert_eq!(a.state, ApprovalState::Expired),
            other => panic!("not an approval: {other:?}"),
        }
        match &t.get("question:q1").expect("card").body {
            Body::Question(q) => assert_eq!(q.state, QuestionState::Expired),
            other => panic!("not a question: {other:?}"),
        }
        assert!(matches!(
            t.get("m").map(|i| &i.body),
            Some(Body::Assistant {
                streaming: false,
                ..
            })
        ));
        assert!(t.mark_approval_sent("r1", Decision::Allow).is_empty());
        assert!(t.mark_questions_sent("q1").is_empty());
        assert!(!t.settle_stale());
    }

    #[test]
    fn a_complete_history_has_nothing_to_settle() {
        let mut t = Transcript::new();
        t.apply(&ev(Event::TurnStarted { model: None }), Driver::Claude);
        t.apply(&started("c", ItemKind::Command, None), Driver::Claude);
        t.apply(
            &Envelope::item_completed("c", ItemStatus::Completed, None, None),
            Driver::Claude,
        );
        t.apply(&turn_done(), Driver::Claude);
        assert!(!t.settle_stale());
    }

    #[test]
    fn a_session_that_exits_leaves_no_background_work() {
        let mut t = Transcript::new();
        t.apply(&ev(Event::TurnStarted { model: None }), Driver::Claude);
        t.apply(
            &tasks(&[("t1", BackgroundTaskKind::Agent, None)]),
            Driver::Claude,
        );
        t.apply(&turn_done(), Driver::Claude);
        assert_eq!(
            t.activity(false).text().as_deref(),
            Some("Main agent done, waiting on 1 background task: a sub-agent")
        );
        let c = t.apply(
            &ev(Event::SessionExited {
                code: Some(0),
                expected: true,
            }),
            Driver::Claude,
        );
        assert_eq!(c, vec![Change::Running]);
        assert!(t.background.is_empty());
        assert_eq!(t.activity(false), Activity::Finished);
    }

    #[test]
    fn unexpected_exit_is_an_error_and_expected_exit_is_quiet() {
        let mut t = Transcript::new();
        let c = t.apply(
            &ev(Event::SessionExited {
                code: Some(0),
                expected: true,
            }),
            Driver::Claude,
        );
        assert!(c.is_empty());
        let c = t.apply(
            &ev(Event::SessionExited {
                code: Some(3),
                expected: false,
            }),
            Driver::Claude,
        );
        assert!(matches!(c.as_slice(), [Change::Added(_)]));
    }

    #[test]
    fn compaction_updates_the_gauge_and_adds_a_divider() {
        let mut t = Transcript::new();
        t.apply(
            &ev(Event::UsageUpdated {
                used: 21_478,
                max: Some(200_000),
                auto_compact_at: Some(160_000),
                estimated: false,
            }),
            Driver::Claude,
        );
        let c = t.apply(
            &ev(Event::Compacted {
                manual: true,
                before: 21_478,
                after: Some(2_082),
            }),
            Driver::Claude,
        );
        assert!(c.contains(&Change::Gauge));
        assert_eq!(t.gauge.map(|g| g.used), Some(2_082));
    }

    #[test]
    fn compaction_resets_warn_latch() {
        use agent_core::context_meter::WarnLatch;
        let usage = |used| {
            ev(Event::UsageUpdated {
                used,
                max: Some(200_000),
                auto_compact_at: None,
                estimated: false,
            })
        };
        let mut t = Transcript::new();
        let mut latch = WarnLatch::default();
        let seen = |t: &Transcript, latch: &mut WarnLatch| {
            latch.observe(t.gauge.map(|g| g.meter()).as_ref())
        };
        t.apply(&usage(170_000), Driver::Claude);
        assert!(seen(&t, &mut latch), "the first crossing offers");
        t.apply(&usage(180_000), Driver::Claude);
        assert!(!seen(&t, &mut latch), "never twice for one crossing");
        t.apply(
            &ev(Event::Compacted {
                manual: true,
                before: 180_000,
                after: Some(20_000),
            }),
            Driver::Claude,
        );
        assert!(!seen(&t, &mut latch));
        assert!(!latch.warned(), "the compaction re-armed it");
        t.apply(&usage(175_000), Driver::Claude);
        assert!(seen(&t, &mut latch), "the next crossing offers again");
        t.apply(
            &ev(Event::UsageUpdated {
                used: 1_000,
                max: Some(32_768),
                auto_compact_at: None,
                estimated: true,
            }),
            Driver::Local,
        );
        assert!(t.gauge.is_some_and(|g| g.estimated));
        assert_eq!(
            t.gauge.map(|g| g.meter().source),
            Some(agent_core::context_meter::Source::Estimated)
        );
    }

    #[test]
    fn control_results_route_by_request() {
        let mut t = Transcript::new();
        let c = t.apply(
            &ev(Event::ControlResult {
                ok: None,
                error: Some("nope".into()),
            })
            .request("k1"),
            Driver::Claude,
        );
        assert_eq!(
            c,
            vec![Change::Control {
                request: "k1".into(),
                result: Err("nope".into())
            }]
        );
        let c = t.apply(
            &ev(Event::ControlResult {
                ok: None,
                error: None,
            })
            .request("k2"),
            Driver::Claude,
        );
        assert_eq!(
            c,
            vec![Change::Control {
                request: "k2".into(),
                result: Ok(Value::Null)
            }]
        );
    }

    #[test]
    fn five_thousand_mixed_items_reduce_quickly() {
        let mut t = Transcript::new();
        let started_at = std::time::Instant::now();
        for i in 0..5_000 {
            let id = format!("i{i}");
            let kind = match i % 4 {
                0 => ItemKind::UserMessage,
                1 => ItemKind::AssistantMessage,
                2 => ItemKind::Command,
                _ => ItemKind::Reasoning,
            };
            t.apply(&started(&id, kind, None), Driver::Claude);
            t.apply(
                &delta(Some(&id), StreamKind::Assistant, "text "),
                Driver::Claude,
            );
        }
        assert_eq!(t.len(), 5_000);
        assert!(started_at.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn queued_user_prompts_stay_pinned_at_the_bottom_of_transcript_order() {
        let mut t = Transcript::new();
        t.apply(&started("u1", ItemKind::UserMessage, None), Driver::Agy);
        t.apply(&started("t1", ItemKind::FileRead, None), Driver::Agy);

        let q_envelope = Envelope::item_started(
            "q1",
            ItemKind::UserMessage,
            "queued",
            Some(serde_json::json!({"queued": true})),
            None,
        );
        t.apply(&q_envelope, Driver::Agy);

        assert_eq!(t.order(), ["u1", "t1", "q1"]);

        t.apply(&started("t2", ItemKind::Command, None), Driver::Agy);
        t.apply(&started("r1", ItemKind::Reasoning, None), Driver::Agy);
        t.apply(
            &started("a1", ItemKind::AssistantMessage, None),
            Driver::Agy,
        );

        assert_eq!(t.order(), ["u1", "t1", "t2", "r1", "a1", "q1"]);

        let q2_envelope = Envelope::item_started(
            "q2",
            ItemKind::UserMessage,
            "queued",
            Some(serde_json::json!({"queued": true})),
            None,
        );
        t.apply(&q2_envelope, Driver::Agy);

        assert_eq!(t.order(), ["u1", "t1", "t2", "r1", "a1", "q1", "q2"]);

        let unqueue_q1 = Envelope::item_started("q1", ItemKind::UserMessage, "", None, None);
        t.apply(&unqueue_q1, Driver::Agy);

        assert_eq!(t.order(), ["u1", "t1", "t2", "r1", "a1", "q1", "q2"]);

        t.apply(&started("t3", ItemKind::FileRead, None), Driver::Agy);
        assert_eq!(t.order(), ["u1", "t1", "t2", "r1", "a1", "q1", "t3", "q2"]);
    }

    #[test]
    fn a_message_that_waits_again_keeps_its_place() {
        let mut t = Transcript::new();
        let message = |id: &str, title: &str, input: Option<Value>| {
            Envelope::item_started(id, ItemKind::UserMessage, title, input, None)
        };
        let kept = || message("u1", "queued", Some(json!({"queued": true, "kept": true})));
        t.apply(&message("u1", "", None), Driver::Codex);
        t.apply(&kept(), Driver::Codex);
        t.apply(&started("t1", ItemKind::FileRead, None), Driver::Codex);
        let pinned = message("q1", "queued", Some(json!({"queued": true})));
        t.apply(&pinned, Driver::Codex);
        t.apply(&started("t2", ItemKind::FileRead, None), Driver::Codex);
        assert_eq!(t.order(), ["u1", "t1", "t2", "q1"]);
        t.apply(&message("u1", "", None), Driver::Codex);
        t.apply(&started("t3", ItemKind::FileRead, None), Driver::Codex);
        assert_eq!(t.order(), ["u1", "t1", "t2", "t3", "q1"]);
        t.apply(&kept(), Driver::Codex);
        t.remove_item("u1");
        t.apply(&started("t4", ItemKind::FileRead, None), Driver::Codex);
        assert_eq!(t.order(), ["t1", "t2", "t3", "t4", "q1"]);
    }

    #[test]
    fn token_formatting() {
        assert_eq!(format_tokens(950), "950");
        assert_eq!(format_tokens(2_082), "2.1k");
        assert_eq!(format_tokens(2_000), "2k");
        assert_eq!(format_tokens(21_478), "21k");
        assert_eq!(format_tokens(200_000), "200k");
        assert_eq!(format_tokens(1_200_000), "1.2M");
        assert_eq!(format_tokens(1_000_000), "1M");
    }

    #[test]
    fn long_live_tool_output_keeps_its_start_and_newest_end() {
        let cap = agent_core::import::MAX_TOOL_OUTPUT_CHARS;
        let mut t = Transcript::new();
        t.apply(
            &Envelope::item_started("run", ItemKind::Command, "yes", None, None),
            Driver::Claude,
        );
        let output = |t: &Transcript| match &t.get("run").expect("item").body {
            Body::Tool(tool) => tool.output.clone(),
            _ => panic!("a tool item"),
        };
        let delta = |t: &mut Transcript, text: &str| {
            t.apply(
                &Envelope::delta("run", StreamKind::ToolOutput, text),
                Driver::Claude,
            );
        };
        delta(&mut t, "FIRST ");
        delta(&mut t, &"é".repeat(cap - 6));
        assert_eq!(
            output(&t).chars().count(),
            cap,
            "at the cap, nothing is cut"
        );
        for _ in 0..50 {
            delta(&mut t, &"x".repeat(1_000));
        }
        delta(&mut t, " LAST");
        let kept = output(&t);
        assert!(kept.starts_with("FIRST é") && kept.ends_with("x LAST"));
        let note = "[… 50005 characters of output cut here …]";
        assert!(kept.contains(note), "{}", &kept[..200]);
        assert_eq!(kept.matches("cut here").count(), 1);
        assert_eq!(kept.chars().count(), cap + note.chars().count() + 2);

        let complete = |t: &mut Transcript, text: String| {
            t.apply(
                &Envelope::new(Event::ItemCompleted {
                    status: agent_core::event::ItemStatus::Failed,
                    output: Some(text.clone()),
                    error: Some(text),
                })
                .item("run"),
                Driver::Claude,
            );
        };
        complete(&mut t, "y".repeat(cap + 7));
        assert!(output(&t).contains("[… 7 characters of output cut here …]"));
        let Body::Tool(tool) = &t.get("run").expect("item").body else {
            panic!("a tool item");
        };
        assert_eq!(tool.error.as_deref(), Some(output(&t).as_str()));
        complete(&mut t, "short".into());
        assert_eq!(output(&t), "short");
        delta(&mut t, " more");
        assert_eq!(output(&t), "short more");
    }

    #[test]
    fn a_delta_after_a_cut_output_was_replaced_starts_over() {
        let cap = agent_core::import::MAX_TOOL_OUTPUT_CHARS;
        let mut t = Transcript::new();
        let workers = |t: &mut Transcript| {
            t.apply(
                &Envelope::new(Event::WorkersUpdated {
                    workers: vec![WorkerSnapshot {
                        id: "w".into(),
                        name: Some("Builder".into()),
                        task: None,
                        state: WorkerState::Running,
                        activity: None,
                        delegation: None,
                    }],
                    waiting_for: Vec::new(),
                }),
                Driver::Claude,
            );
        };
        let id = Transcript::worker_item_id(Driver::Claude, "w");
        let delta = |t: &mut Transcript, text: &str| {
            t.apply(
                &Envelope::delta(&id, StreamKind::ToolOutput, text),
                Driver::Claude,
            );
        };
        let output = |t: &Transcript| match &t.get(&id).expect("item").body {
            Body::Tool(tool) => tool.output.clone(),
            _ => panic!("a tool item"),
        };
        workers(&mut t);
        delta(&mut t, &"x".repeat(cap + 10));
        assert!(output(&t).contains("cut here"));
        workers(&mut t);
        assert_eq!(output(&t), "");
        delta(&mut t, "fresh");
        assert_eq!(output(&t), "fresh");
    }

    #[test]
    fn a_cut_whose_note_is_gone_is_worked_out_again() {
        let cap = agent_core::import::MAX_TOOL_OUTPUT_CHARS;
        let mut long = "x".repeat(cap + 10);
        let mut cut = None;
        cut_output(&mut long, &mut cut);
        let stale = cut.expect("cut");
        for text in [
            "short".to_owned(),
            "é".repeat(LIVE_HEAD_CHARS),
            "y".repeat(cap),
        ] {
            let (mut output, mut cut) = (text.clone(), Some(stale));
            cut_output(&mut output, &mut cut);
            assert_eq!(output, text);
            assert!(cut.is_none());
        }
        let (mut output, mut cut) = ("é".repeat(cap + 3), Some(stale));
        cut_output(&mut output, &mut cut);
        assert!(output.contains("[… 3 characters of output cut here …]"));
    }
}
