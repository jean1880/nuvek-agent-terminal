//! Claude Code adapter: `claude --input-format stream-json` plus the control protocol.
//!
//! A pure, sans-I/O state machine. The wire facts come from probes of the real CLI
//! and are replayed against the recordings in `tests/fixtures/claude-*.ndjson`.
//!
//! Frames are read as untyped [`serde_json::Value`]s, so a field the CLI adds or drops never
//! aborts the stream: anything this adapter does not map becomes [`Event::Unknown`] with the whole
//! frame in `raw`. The first envelope produced from a frame carries it as `raw` (once, not per
//! envelope, so the store keeps one copy).
//!
//! Known limits (each with its upgrade path):
//! - Assistant snapshots carry no block index. The adapter numbers them per message in arrival
//!   order, which matches the stream indices while the CLI sends one snapshot per block. If it
//!   ever batches blocks, switch to matching on block type and content.
//! - The `seen` dedup set is capped at [`SEEN_CAP`] entries and then cleared; a replay older than
//!   that window would be shown twice.
//! - `ApprovalResolved` is only emitted for approvals the CLI cancels or that die with the
//!   process. The CLI never acknowledges an answer, so the session resolves the card itself once
//!   the answer is written (`ChatSession::respond_approval`).
//! - A backgrounded sub-agent (`task_started` with `is_backgrounded`, or an `Agent` result whose
//!   metadata says `async_launched`) stays open past its launch result and its turn's `result`
//!   and completes on `task_notification`. The per-turn snapshot numbering is reset by the
//!   parent's `result`; a sub-agent message split across frames on either side of it would
//!   reuse a block index. Upgrade path: key `snap_counts` cleanup by parent.
//! - A sub-agent continued with `SendMessage` runs again on its first `Agent` card, but only
//!   when this process saw that call (`agent_items`). Continued from a new process, the task
//!   is started under the `SendMessage` call, which then stands in for it as before. Upgrade
//!   path: read the first call from the transcript the session resumed.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::adapter::{
    Action, Adapter, AdapterError, Command, Control, Driver, Mode, OpenSession, OpenSessionDelta,
    Outbox,
};
use crate::attachment::{self, PromptAttachment, ToolImageSource};
use crate::caps::Capabilities;
use crate::event::{
    AgentCommand, AgentCommandKind, BackgroundTask, BackgroundTaskKind, Decision, Envelope, Event,
    ItemKind, ItemStatus, Question, QuestionOption, QuestionSource, ReasoningLabel, ReasoningState,
    ResponseCapability, StreamKind, TurnState, Usage,
};

/// Dedup window for replayed frames (see the module notes).
const SEEN_CAP: usize = 20_000;

/// An unanswered `can_use_tool` request.
#[derive(Debug, Clone)]
struct PendingApproval {
    tool_use_id: String,
    input: Value,
    own_bridge: bool,
}

/// A content block opened by a `content_block_start` stream event.
#[derive(Debug, Clone)]
struct Block {
    item: String,
    /// Tool blocks finish on their `tool_result`; text and thinking blocks on `content_block_stop`.
    tool: bool,
    /// A thinking block: its stop says whether its reasoning was shared ([`Event::Reasoning`]).
    reasoning: bool,
}

/// The Claude Code stream-json adapter.
#[derive(Debug)]
pub struct ClaudeAdapter {
    caps: Capabilities,
    counter: u64,
    init_id: Option<String>,
    /// The process answered `init_id` with success ([`Adapter::handshake_answered`]).
    init_answered: bool,
    session_started: bool,
    model: Option<String>,
    turn_open: bool,
    interrupt_pending: bool,
    // Commands: the bare init names are replaced by the richer `commands_changed` list.
    commands: Vec<AgentCommand>,
    commands_seen: bool,
    init_seen: bool,
    skills: Vec<String>,
    terminal_only: Vec<String>,
    // Streaming bookkeeping, keyed by parent tool use (None = main thread).
    msg_ids: HashMap<Option<String>, String>,
    blocks: HashMap<(Option<String>, u64), Block>,
    snap_counts: HashMap<String, u64>,
    started_items: HashSet<String>,
    open_items: Vec<String>,
    /// Thinking items that received any text: one that closes without is
    /// [`ReasoningState::Unavailable`] (Claude sends a signature-only block when it withholds
    /// its thinking, as it does without `--thinking-display summarized`).
    reasoning_shared: HashSet<String>,
    /// Backgrounded sub-agents (`Agent` tool uses) still running: they outlive the turn that
    /// launched them and finish on their `task_notification`.
    background: HashSet<String>,
    /// Items opened inside a backgrounded sub-agent, mapped to that sub-agent's tool-use id.
    background_children: HashMap<String, String>,
    /// The running background tasks last reported (`background_tasks_changed`).
    tasks: Vec<BackgroundTask>,
    /// The task list last announced (`Event::BackgroundTasks`), which also carries the
    /// backgrounded sub-agents `tasks` lacks.
    announced: Vec<BackgroundTask>,
    /// Background task id → the tool call that started it (`task_started`).
    task_tools: HashMap<String, String>,
    /// Shell calls that launch an agent (`cross-agent codex …`, `claude -p …`), by tool-use id:
    /// backgrounded, their task is listed as the sub-agent it is, not as a shell command.
    shell_agents: HashMap<String, crate::agent_command::AgentCommand>,
    /// Sub-agent task id (its `agentId`) → the `Agent` call that first ran it. A continuation
    /// (`SendMessage` to that id) restarts the same task under the `SendMessage` call's id, but
    /// its steps nest under the original call, so the original card is the one that runs again.
    /// Kept past the task list (a continuation comes after the task ended) and past an exit: the
    /// next process resumes the same session (a mode or model restart), and a
    /// sub-agent it continues is still the one on that card.
    agent_items: HashMap<String, String>,
    /// Open `Agent` calls. A sub-agent task started under any other open call (a `SendMessage`
    /// continuing a sub-agent whose first call this adapter never saw) makes that call its card.
    agent_calls: HashSet<String>,
    /// Sub-agent tool-use id → the model last reported for it ([`Event::SubagentModel`]).
    subagent_models: HashMap<String, String>,
    seen: HashSet<String>,
    // Requests in flight.
    pending: HashMap<String, PendingApproval>,
    pending_controls: HashSet<String>,
    context_requests: HashSet<String>,
    /// `get_usage` requests in flight, whose replies also become `QuotaUpdated`.
    usage_requests: HashSet<String>,
    /// `set_permission_mode` requests in flight: Claude's success reply is the only sign the mode
    /// changed, so it becomes `ModeChanged` (without it the picker snapped back on the next
    /// status refresh).
    mode_requests: HashMap<String, Mode>,
    /// Model controls await acknowledgement; request order prevents a delayed reply from
    /// replacing a newer successfully selected model.
    model_requests: HashMap<String, (u64, String)>,
    model_ack_order: u64,
    outbox: Outbox,
    /// The permission mode Claude last reported in `init` (it changes it itself too, as when
    /// a plan is accepted).
    mode: Option<Mode>,
    /// `--effort` of the running process (set by `argv`, which takes `&self`).
    current_effort: std::cell::RefCell<Option<String>>,
    /// The prepared child binding owns the restricted permission/tool arguments.
    child: bool,
    /// The `total_cost_usd` of the last `result` frame: Claude's total for the life of its
    /// process, so a turn's own cost is the step from it. Forgotten when the process exits.
    last_total_cost: Option<f64>,
    /// The process being launched resumes a session, which may start its total from what the
    /// session already cost. Its first total is then only a base (no cost is reported for it),
    /// and later turns report the step from it. Set by `argv`, which takes `&self`; a fresh
    /// launch reports its first total in full.
    resume_base_pending: std::cell::Cell<bool>,
    /// How the running process is paid for, from what it said of itself: its `init` frame's
    /// `apiKeySource`, and its `initialize` reply's `apiProvider` and `subscriptionType`
    /// ([`crate::spend::claude_billing`]). Forgotten when the process exits.
    api_key_source: Option<String>,
    api_provider: Option<String>,
    plan: Option<String>,
    /// The extra usage last reported ([`Event::ExtraUsageUpdated`]), so a repeat says nothing.
    extra_usage: Option<crate::event::ExtraUsage>,
}

impl Default for ClaudeAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl ClaudeAdapter {
    pub fn new() -> Self {
        Self {
            caps: Capabilities::claude(),
            counter: 0,
            init_id: None,
            init_answered: false,
            session_started: false,
            model: None,
            turn_open: false,
            interrupt_pending: false,
            commands: Vec::new(),
            commands_seen: false,
            init_seen: false,
            skills: Vec::new(),
            terminal_only: Vec::new(),
            msg_ids: HashMap::new(),
            blocks: HashMap::new(),
            snap_counts: HashMap::new(),
            started_items: HashSet::new(),
            open_items: Vec::new(),
            reasoning_shared: HashSet::new(),
            background: HashSet::new(),
            background_children: HashMap::new(),
            tasks: Vec::new(),
            announced: Vec::new(),
            task_tools: HashMap::new(),
            shell_agents: HashMap::new(),
            agent_items: HashMap::new(),
            agent_calls: HashSet::new(),
            subagent_models: HashMap::new(),
            seen: HashSet::new(),
            pending: HashMap::new(),
            pending_controls: HashSet::new(),
            context_requests: HashSet::new(),
            usage_requests: HashSet::new(),
            mode_requests: HashMap::new(),
            model_requests: HashMap::new(),
            model_ack_order: 0,
            outbox: Outbox::default(),
            mode: None,
            current_effort: std::cell::RefCell::new(None),
            child: false,
            last_total_cost: None,
            resume_base_pending: std::cell::Cell::new(false),
            api_key_source: None,
            api_provider: None,
            plan: None,
            extra_usage: None,
        }
    }

    fn next_id(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!("{prefix}-{}", self.counter)
    }

    fn control_line(&mut self, id: &str, request: Value) -> String {
        self.pending_controls.insert(id.to_owned());
        json!({"type": "control_request", "request_id": id, "request": request}).to_string()
    }

    /// [`Event::SubagentModel`] for sub-agent `id`, the first time `model` is reported for it and
    /// on a change. Claude's `<synthetic>` placeholder and a blank are no model.
    fn subagent_model(&mut self, id: &str, model: Option<&str>) -> Option<Envelope> {
        let model = model
            .map(str::trim)
            .filter(|m| !m.is_empty() && *m != "<synthetic>")?;
        if self.subagent_models.get(id).map(String::as_str) == Some(model) {
            return None;
        }
        if self.subagent_models.len() >= SEEN_CAP {
            self.subagent_models.clear();
        }
        self.subagent_models.insert(id.to_owned(), model.to_owned());
        Some(
            Envelope::new(Event::SubagentModel {
                model: model.to_owned(),
            })
            .item(id),
        )
    }

    /// First sighting of `key` returns true; a replay returns false.
    fn first_time(&mut self, key: String) -> bool {
        if self.seen.len() >= SEEN_CAP {
            self.seen.clear();
        }
        self.seen.insert(key)
    }

    fn open_item(&mut self, id: &str) {
        self.started_items.insert(id.to_owned());
        self.open_items.push(id.to_owned());
    }

    /// [`open_item`](Self::open_item) for an item nested under `parent`: an item inside a
    /// backgrounded sub-agent (at any depth) is remembered as that sub-agent's, so the parent
    /// turn's end does not settle it.
    fn open_child(&mut self, id: &str, parent: Option<&str>) {
        self.open_item(id);
        let Some(parent) = parent else {
            return;
        };
        let root = if self.background.contains(parent) {
            Some(parent.to_owned())
        } else {
            self.background_children.get(parent).cloned()
        };
        if let Some(root) = root {
            self.background_children.insert(id.to_owned(), root);
        }
    }

    fn close_item(&mut self, id: &str) {
        self.open_items.retain(|i| i != id);
    }

    /// Whether `id` belongs to a backgrounded sub-agent (the `Agent` call itself or anything
    /// inside it).
    fn in_background(&self, id: &str) -> bool {
        self.background.contains(id) || self.background_children.contains_key(id)
    }

    // ----- background sub-agents -----

    /// `task_started`: a backgrounded `Agent` call stays open past its immediate "launched"
    /// tool result. A foreground one keeps the usual tool-result completion, and so does a
    /// backgrounded shell command (its "running in background" result is its answer; the
    /// task list says it is still running). The tool-use id also fills in the task list,
    /// which may have shown the task first.
    ///
    /// A sub-agent task this process already ran (continued with `SendMessage`, or started
    /// again after its notification) belongs to its first `Agent` call: that card runs again,
    /// and the `SendMessage` call completes on its own result like any tool.
    fn task_started(&mut self, v: &Value) -> Vec<Envelope> {
        let mut out = self.task_started_cards(v);
        out.extend(self.tasks_changed_event());
        out
    }

    /// The task list as it should now be shown, if it differs from what was last announced.
    fn tasks_changed_event(&mut self) -> Option<Envelope> {
        let shown = self.shown_tasks();
        if shown == self.announced {
            return None;
        }
        self.announced.clone_from(&shown);
        Some(Envelope::new(Event::BackgroundTasks { tasks: shown }))
    }

    fn task_started_cards(&mut self, v: &Value) -> Vec<Envelope> {
        let Some(tool) = str_of(v, "tool_use_id") else {
            return Vec::new();
        };
        let agent =
            str_of(v, "task_type").is_none_or(|t| task_kind(t) == BackgroundTaskKind::Agent);
        let task = str_of(v, "task_id");
        let known = task
            .filter(|_| agent)
            .and_then(|t| self.agent_items.get(t))
            .cloned();
        let mut out = Vec::new();
        match &known {
            // Its card was closed by its notification: it runs again until the next one, which
            // is the only thing left that can close it.
            Some(item) if !self.open_items.contains(item) => {
                self.open_item(item);
                self.background.insert(item.clone());
                out.push(
                    Envelope::new(Event::ItemStarted {
                        kind: ItemKind::Subagent,
                        title: "Agent".to_owned(),
                        input: None,
                        parent: None,
                    })
                    .item(item.clone()),
                );
            }
            Some(_) => {}
            // The first start of a sub-agent whose call is on screen names its card.
            None if agent && self.open_items.iter().any(|i| i == tool) => {
                if let Some(task) = task {
                    self.remember_agent(task, tool);
                }
                // A continuation of a sub-agent this adapter never saw start (one from before
                // the app was restarted): the `SendMessage` call stands in as its card.
                if self.agent_calls.insert(tool.to_owned()) {
                    out.push(
                        Envelope::new(Event::ItemStarted {
                            kind: ItemKind::Subagent,
                            title: "Agent".to_owned(),
                            input: None,
                            parent: None,
                        })
                        .item(tool),
                    );
                }
            }
            None => {}
        }
        let item = known.unwrap_or_else(|| tool.to_owned());
        if agent && v.get("is_backgrounded").and_then(Value::as_bool) == Some(true) {
            self.background.insert(item.clone());
        }
        let Some(task) = task else {
            return out;
        };
        self.task_tools.insert(task.to_owned(), item.clone());
        if let Some(t) = self.tasks.iter_mut().find(|t| t.id == task) {
            if t.tool_use_id.is_none() {
                t.tool_use_id = Some(item);
            }
        }
        out
    }

    /// Remember `item` as the card of sub-agent task `task`, unless one already is.
    fn remember_agent(&mut self, task: &str, item: &str) {
        if self.agent_items.contains_key(task) {
            return;
        }
        if self.agent_items.len() >= SEEN_CAP {
            self.agent_items.clear();
        }
        self.agent_items.insert(task.to_owned(), item.to_owned());
    }

    /// Remembers `item` as an `Agent` call when `kind` says it is one.
    fn note_call(&mut self, item: &str, kind: ItemKind) {
        if kind != ItemKind::Subagent {
            return;
        }
        if self.agent_calls.len() >= SEEN_CAP {
            self.agent_calls.clear();
        }
        self.agent_calls.insert(item.to_owned());
    }

    /// Remembers shell call `id` when its input launches an agent.
    fn note_shell_agent(&mut self, id: &str, name: &str, input: &Value) {
        let Some(launch) = crate::agent_command::from_tool_input(name, input) else {
            return;
        };
        if self.shell_agents.len() >= SEEN_CAP {
            self.shell_agents.clear();
        }
        self.shell_agents.insert(id.to_owned(), launch);
    }

    /// The task list as shown: a shell task whose call launched an agent is that sub-agent,
    /// named as its card is (Claude's description of it is whatever the call said, even a log
    /// line).
    ///
    /// A backgrounded sub-agent the task list does not carry (Claude's list is the usual
    /// source, but a sub-agent known only from `task_started` or its launch result is still
    /// running) is listed under an id of its own, so whatever counts running tasks, such as the
    /// idle pause of a delegated worker, counts it too.
    fn shown_tasks(&self) -> Vec<BackgroundTask> {
        let listed = |item: &str| {
            self.tasks.iter().any(|t| {
                t.tool_use_id.as_deref() == Some(item)
                    || self.task_tools.get(&t.id).map(String::as_str) == Some(item)
            })
        };
        let mut unlisted: Vec<&String> = self
            .background
            .iter()
            .filter(|item| self.open_items.contains(item) && !listed(item))
            .collect();
        unlisted.sort();
        let unlisted = unlisted.into_iter().map(|item| BackgroundTask {
            id: format!("agent:{item}"),
            kind: BackgroundTaskKind::Agent,
            description: None,
            tool_use_id: Some(item.clone()),
        });
        self.tasks
            .iter()
            .map(|task| {
                let launch = (task.kind != BackgroundTaskKind::Agent)
                    .then_some(task.tool_use_id.as_deref())
                    .flatten()
                    .and_then(|tool| self.shell_agents.get(tool));
                let Some(launch) = launch else {
                    return task.clone();
                };
                let label = launch.driver.info().label;
                BackgroundTask {
                    kind: BackgroundTaskKind::Agent,
                    description: Some(match &launch.model {
                        Some(model) => format!("{label} · {model} (shell)"),
                        None => format!("{label} (shell)"),
                    }),
                    ..task.clone()
                }
            })
            .chain(unlisted)
            .collect()
    }

    /// `background_tasks_changed`: the full list of running background tasks.
    fn background_tasks(&mut self, v: &Value) -> Vec<Envelope> {
        let tasks: Vec<BackgroundTask> = array_of(v, "tasks")
            .iter()
            .filter_map(|t| {
                let id = str_of(t, "task_id")?.to_owned();
                Some(BackgroundTask {
                    kind: task_kind(str_of(t, "task_type").unwrap_or("")),
                    description: str_of(t, "description").map(str::to_owned),
                    tool_use_id: self.task_tools.get(&id).cloned(),
                    id,
                })
            })
            .collect();
        // Forget the tool ids of tasks that ended.
        self.task_tools.retain(|task, _| {
            tasks.iter().any(|t| t.id == *task) || !self.tasks.iter().any(|t| t.id == *task)
        });
        if tasks == self.tasks {
            return Vec::new();
        }
        self.tasks = tasks;
        self.tasks_changed_event().into_iter().collect()
    }

    /// `task_notification`: a backgrounded sub-agent finished. Its item completes with the
    /// notification's summary; anything still open inside it never got a result. A continued
    /// sub-agent's notification names the `SendMessage` call; its card is the first `Agent` call.
    fn task_notification(&mut self, v: &Value) -> Vec<Envelope> {
        let task = str_of(v, "task_id");
        if let Some(task) = task {
            if !self.tasks.iter().any(|t| t.id == task) {
                self.task_tools.remove(task);
            }
        }
        let candidates = [
            task.and_then(|t| self.agent_items.get(t)).cloned(),
            str_of(v, "tool_use_id").map(str::to_owned),
        ];
        // A foreground sub-agent's own tool result follows and completes it.
        let Some(id) = candidates
            .into_iter()
            .flatten()
            .find(|id| self.background.contains(id))
        else {
            return Vec::new();
        };
        self.background.remove(&id);
        let id = id.as_str();
        let mut out = Vec::new();
        let children: Vec<String> = self
            .open_items
            .iter()
            .filter(|i| self.background_children.get(*i).map(String::as_str) == Some(id))
            .cloned()
            .collect();
        for child in children {
            self.close_item(&child);
            out.push(
                Envelope::new(Event::ItemCompleted {
                    status: ItemStatus::Interrupted,
                    output: None,
                    error: None,
                })
                .item(child),
            );
        }
        self.background_children.retain(|_, root| root != id);
        self.close_item(id);
        let status = task_status(str_of(v, "status").unwrap_or(""));
        let summary = str_of(v, "summary").map(str::to_owned);
        out.push(
            Envelope::new(Event::ItemCompleted {
                status,
                error: (status == ItemStatus::Failed).then(|| {
                    summary
                        .clone()
                        .unwrap_or_else(|| "the sub-agent failed".to_owned())
                }),
                output: summary,
            })
            .item(id),
        );
        out.extend(self.tasks_changed_event());
        out
    }

    // ----- commands -----

    fn commands_event(&self) -> Event {
        let mut commands: Vec<AgentCommand> = self
            .commands
            .iter()
            .map(|c| AgentCommand {
                kind: if self.skills.contains(&c.name) {
                    AgentCommandKind::Skill
                } else {
                    AgentCommandKind::Command
                },
                ..c.clone()
            })
            .collect();
        commands.extend(self.terminal_only.iter().map(|name| AgentCommand {
            name: name.clone(),
            description: None,
            argument_hint: None,
            kind: AgentCommandKind::TerminalOnly,
        }));
        Event::CommandsChanged { commands }
    }

    /// Adopt the rich `{name, description, argumentHint}` list (replace, never merge).
    fn adopt_commands(&mut self, list: &[Value]) -> Event {
        self.commands = list
            .iter()
            .filter_map(|c| {
                let name = str_of(c, "name")?.trim_start_matches('/').to_owned();
                Some(AgentCommand {
                    name,
                    description: str_of(c, "description").map(str::to_owned),
                    argument_hint: str_of(c, "argumentHint")
                        .filter(|h| !h.is_empty())
                        .map(str::to_owned),
                    kind: AgentCommandKind::Command,
                })
            })
            .filter(|c| !self.terminal_only.contains(&c.name))
            .collect();
        self.commands_seen = true;
        self.commands_event()
    }

    /// [`Event::ExtraUsageUpdated`] when `v` (an assistant frame's `usage_report`, or a
    /// `get_usage` reply) says what the plan's extra usage stands at, and it changed since the
    /// last one: the assistant frames repeat it.
    fn extra_usage(&mut self, v: &Value) -> Option<Envelope> {
        let extra = crate::quota::claude_extra_usage(v)?;
        if self.extra_usage.as_ref() == Some(&extra) {
            return None;
        }
        self.extra_usage = Some(extra.clone());
        Some(Envelope::new(Event::ExtraUsageUpdated { extra }))
    }

    // ----- frame mapping -----

    fn map_frame(&mut self, v: &Value) -> Vec<Envelope> {
        match str_of(v, "type").unwrap_or("") {
            "system" => self.system(v),
            "stream_event" => self.stream_event(v),
            "assistant" => {
                let mut out = self.assistant(v);
                out.extend(self.extra_usage(v));
                out
            }
            "user" => self.user(v),
            "control_request" => self.control_request(v),
            "control_response" => self.control_response(v),
            "control_cancel_request" => self.control_cancel(v),
            "rate_limit_event" => self.rate_limit(v),
            "result" => self.result(v),
            "keep_alive" => Vec::new(),
            _ => vec![Envelope::new(Event::Unknown)],
        }
    }

    fn system(&mut self, v: &Value) -> Vec<Envelope> {
        match str_of(v, "subtype").unwrap_or("") {
            "init" => self.init(v),
            "commands_changed" => {
                let list = array_of(v, "commands");
                vec![Envelope::new(self.adopt_commands(&list))]
            }
            "compact_boundary" => {
                let meta = v.get("compact_metadata").unwrap_or(&Value::Null);
                vec![Envelope::new(Event::Compacted {
                    manual: str_of(meta, "trigger") == Some("manual"),
                    before: u64_of(meta, "pre_tokens").unwrap_or(0),
                    after: u64_of(meta, "post_tokens"),
                })]
            }
            "local_command_output" => {
                let text =
                    strip_local_tags(&content_text(v.get("content").unwrap_or(&Value::Null)));
                notice(text)
            }
            "task_started" => self.task_started(v),
            "task_notification" => self.task_notification(v),
            "background_tasks_changed" => self.background_tasks(v),
            // Progress chatter that carries nothing the UI renders. A sub-agent's
            // `task_updated` status patch is repeated by its `task_notification`.
            "status"
            | "thinking_tokens"
            | "hook_started"
            | "hook_progress"
            | "hook_response"
            | "session_state_changed"
            | "task_updated"
            | "task_progress" => Vec::new(),
            _ => vec![Envelope::new(Event::Unknown)],
        }
    }

    fn init(&mut self, v: &Value) -> Vec<Envelope> {
        let mut out = Vec::new();
        let model = str_of(v, "model").map(str::to_owned);
        if let Some(source) = str_of(v, "apiKeySource") {
            self.api_key_source = Some(source.to_owned());
        }

        if !self.session_started {
            self.session_started = true;
            self.model = model.clone();
            out.push(Envelope::new(Event::SessionStarted {
                native_id: str_of(v, "session_id").unwrap_or_default().to_owned(),
                model: model.clone(),
                cwd: str_of(v, "cwd").map(str::to_owned),
            }));
        } else if let Some(m) = &model {
            if self.model.as_ref() != Some(m) {
                self.model = Some(m.clone());
                out.push(Envelope::new(Event::ModelChanged { model: m.clone() }));
            }
        }

        // Claude reports its permission mode in every `init`; a change it made itself (leaving
        // plan mode once a plan is accepted) shows here. The first one is what it was started
        // with, which the host already knows — unless it starts in `Bypass` on its own (such as
        // a remote setting or wrapper forcing dangerous permissive mode), which must be reported
        // so the host can refuse it.
        if let Some(mode) = str_of(v, "permissionMode").and_then(mode_from_name) {
            if self.mode.is_some_and(|m| m != mode) || (self.mode.is_none() && mode == Mode::Bypass)
            {
                out.push(Envelope::new(Event::ModeChanged { mode }));
            }
            self.mode = Some(mode);
        }

        // `init` is re-emitted at the start of every turn.
        self.turn_open = true;
        out.push(Envelope::new(Event::TurnStarted { model }));

        let skills = strings_of(v, "skills");
        let terminal = strings_of(v, "terminal_slash_commands");
        let mut changed =
            !self.init_seen || skills != self.skills || terminal != self.terminal_only;
        self.init_seen = true;
        self.skills = skills;
        self.terminal_only = terminal;
        if !self.commands_seen {
            let bare: Vec<AgentCommand> = strings_of(v, "slash_commands")
                .into_iter()
                .filter(|n| !self.terminal_only.contains(n))
                .map(|name| AgentCommand {
                    name,
                    description: None,
                    argument_hint: None,
                    kind: AgentCommandKind::Command,
                })
                .collect();
            changed |= bare != self.commands;
            self.commands = bare;
        } else {
            self.commands
                .retain(|c| !self.terminal_only.contains(&c.name));
        }
        if changed {
            out.push(Envelope::new(self.commands_event()));
        }
        out
    }

    fn stream_event(&mut self, v: &Value) -> Vec<Envelope> {
        let parent = str_of(v, "parent_tool_use_id").map(str::to_owned);
        let ev = v.get("event").unwrap_or(&Value::Null);
        let index = u64_of(ev, "index").unwrap_or(0);
        match str_of(ev, "type").unwrap_or("") {
            "message_start" => {
                if let Some(id) = ev.get("message").and_then(|m| str_of(m, "id")) {
                    self.msg_ids.insert(parent.clone(), id.to_owned());
                }
                self.blocks.retain(|(p, _), _| *p != parent);
                Vec::new()
            }
            "content_block_start" => {
                let cb = ev.get("content_block").unwrap_or(&Value::Null);
                self.block_start(parent, index, cb)
            }
            "content_block_delta" => {
                let Some(block) = self.blocks.get(&(parent, index)).cloned() else {
                    return Vec::new();
                };
                let delta = ev.get("delta").unwrap_or(&Value::Null);
                let (stream, text) = match str_of(delta, "type").unwrap_or("") {
                    "text_delta" => (StreamKind::Assistant, str_of(delta, "text")),
                    "thinking_delta" => (StreamKind::Reasoning, str_of(delta, "thinking")),
                    "input_json_delta" => (StreamKind::ToolInput, str_of(delta, "partial_json")),
                    // `signature_delta` and any future delta carry nothing to render.
                    _ => return Vec::new(),
                };
                match text {
                    Some(t) if !t.is_empty() => {
                        if block.reasoning {
                            self.reasoning_shared.insert(block.item.clone());
                        }
                        vec![Envelope::new(Event::ContentDelta {
                            stream,
                            text: t.to_owned(),
                        })
                        .item(block.item)]
                    }
                    _ => Vec::new(),
                }
            }
            "content_block_stop" => match self.blocks.get(&(parent, index)).cloned() {
                Some(block) if !block.tool => {
                    self.close_item(&block.item);
                    let mut out = Vec::new();
                    if block.reasoning {
                        let state = if self.reasoning_shared.remove(&block.item) {
                            ReasoningState::Complete
                        } else {
                            ReasoningState::Unavailable
                        };
                        out.push(reasoning(state).item(block.item.clone()));
                    }
                    out.push(
                        Envelope::new(Event::ItemCompleted {
                            status: ItemStatus::Completed,
                            output: None,
                            error: None,
                        })
                        .item(block.item),
                    );
                    out
                }
                _ => Vec::new(),
            },
            "message_delta" | "message_stop" | "ping" => Vec::new(),
            _ => vec![Envelope::new(Event::Unknown)],
        }
    }

    fn block_start(&mut self, parent: Option<String>, index: u64, cb: &Value) -> Vec<Envelope> {
        let msg = self.msg_ids.get(&parent).cloned().unwrap_or_default();
        let (item, kind, title, input, tool) = match str_of(cb, "type").unwrap_or("") {
            "text" => (
                format!("{msg}:{index}"),
                ItemKind::AssistantMessage,
                String::new(),
                None,
                false,
            ),
            "thinking" | "redacted_thinking" => (
                format!("{msg}:{index}"),
                ItemKind::Reasoning,
                "Thinking".to_owned(),
                None,
                false,
            ),
            "tool_use" | "server_tool_use" | "mcp_tool_use" => {
                let (Some(id), Some(name)) = (str_of(cb, "id"), str_of(cb, "name")) else {
                    return vec![Envelope::new(Event::Unknown)];
                };
                (
                    id.to_owned(),
                    tool_kind(name),
                    name.to_owned(),
                    non_empty_object(cb.get("input")),
                    true,
                )
            }
            _ => return vec![Envelope::new(Event::Unknown)],
        };
        let is_reasoning = kind == ItemKind::Reasoning;
        self.blocks.insert(
            (parent.clone(), index),
            Block {
                item: item.clone(),
                tool,
                reasoning: is_reasoning,
            },
        );
        self.open_child(&item, parent.as_deref());
        self.note_call(&item, kind);
        let mut out = vec![Envelope::new(Event::ItemStarted {
            kind,
            title,
            input,
            parent,
        })
        .item(item.clone())];
        if is_reasoning {
            out.push(reasoning(ReasoningState::Streaming).item(item));
        }
        out
    }

    fn assistant(&mut self, v: &Value) -> Vec<Envelope> {
        let msg = v.get("message").unwrap_or(&Value::Null);
        let uuid = str_of(v, "uuid").unwrap_or_default().to_owned();
        let content = array_of(msg, "content");

        // The CLI's own output (local commands) is a synthetic assistant message.
        if str_of(msg, "model") == Some("<synthetic>") {
            if !self.first_time(format!("{uuid}#synthetic")) {
                return Vec::new();
            }
            return notice(content_text(&Value::Array(content)));
        }

        let parent = str_of(v, "parent_tool_use_id").map(str::to_owned);
        let msg_id = str_of(msg, "id").unwrap_or_default().to_owned();
        let mut out = Vec::new();
        // A sub-agent's own messages name the model it runs on. A replayed frame is an old
        // observation: only a frame seen for the first time may update it. A frame with no
        // uuid cannot be told from a replay, so it counts (the model is still sent only when
        // it changes); a frame that names no model leaves its uuid free.
        if let Some(parent) = &parent {
            let model = str_of(msg, "model")
                .map(str::trim)
                .filter(|m| !m.is_empty() && *m != "<synthetic>");
            if model.is_some() && (uuid.is_empty() || self.first_time(format!("{uuid}#model"))) {
                out.extend(self.subagent_model(parent, model));
            }
        }
        for (pos, block) in content.iter().enumerate() {
            let index = {
                let n = self.snap_counts.entry(msg_id.clone()).or_insert(0);
                let i = *n;
                *n += 1;
                i
            };
            if !self.first_time(format!("{uuid}#{pos}")) {
                continue;
            }
            match str_of(block, "type").unwrap_or("") {
                "text" | "thinking" => {
                    let (kind, stream, text, title) = if str_of(block, "type") == Some("text") {
                        (
                            ItemKind::AssistantMessage,
                            StreamKind::Assistant,
                            str_of(block, "text"),
                            "",
                        )
                    } else {
                        (
                            ItemKind::Reasoning,
                            StreamKind::Reasoning,
                            str_of(block, "thinking"),
                            "Thinking",
                        )
                    };
                    let text = text.unwrap_or_default();
                    if text.is_empty() {
                        continue; // redacted thinking: nothing to show
                    }
                    let item = format!("{msg_id}:{index}");
                    let fresh = !self.started_items.contains(&item);
                    let is_reasoning = kind == ItemKind::Reasoning;
                    if fresh {
                        self.open_item(&item);
                        out.push(
                            Envelope::new(Event::ItemStarted {
                                kind,
                                title: title.to_owned(),
                                input: None,
                                parent: parent.clone(),
                            })
                            .item(item.clone()),
                        );
                        if is_reasoning {
                            // Delivered whole, with no stream before it.
                            out.push(reasoning(ReasoningState::Complete).item(item.clone()));
                        }
                    } else if is_reasoning {
                        // The streamed block's own stop closes it as shared.
                        self.reasoning_shared.insert(item.clone());
                    }
                    out.push(
                        Envelope::new(Event::ContentSnapshot {
                            stream,
                            text: text.to_owned(),
                        })
                        .item(item.clone()),
                    );
                    if fresh {
                        // No stream preceded this snapshot, so nothing will close the item.
                        self.close_item(&item);
                        out.push(
                            Envelope::new(Event::ItemCompleted {
                                status: ItemStatus::Completed,
                                output: None,
                                error: None,
                            })
                            .item(item),
                        );
                    }
                }
                "tool_use" | "server_tool_use" | "mcp_tool_use" => {
                    let (Some(id), Some(name)) = (str_of(block, "id"), str_of(block, "name"))
                    else {
                        out.push(Envelope::new(Event::Unknown));
                        continue;
                    };
                    let input = block.get("input").cloned().unwrap_or(Value::Null);
                    self.note_shell_agent(id, name, &input);
                    if self.started_items.contains(id) {
                        out.push(
                            Envelope::new(Event::ContentSnapshot {
                                stream: StreamKind::ToolInput,
                                text: input.to_string(),
                            })
                            .item(id),
                        );
                    } else {
                        self.open_child(id, parent.as_deref());
                        self.note_call(id, tool_kind(name));
                        out.push(
                            Envelope::new(Event::ItemStarted {
                                kind: tool_kind(name),
                                title: name.to_owned(),
                                input: Some(input),
                                parent: parent.clone(),
                            })
                            .item(id),
                        );
                    }
                }
                _ => out.push(Envelope::new(Event::Unknown)),
            }
        }
        out
    }

    fn user(&mut self, v: &Value) -> Vec<Envelope> {
        let uuid = str_of(v, "uuid").unwrap_or_default().to_owned();
        let content = v
            .get("message")
            .and_then(|m| m.get("content"))
            .unwrap_or(&Value::Null);
        let mut out = Vec::new();

        // Tool results complete their item.
        if let Value::Array(blocks) = content {
            let results: Vec<&Value> = blocks
                .iter()
                .filter(|b| str_of(b, "type") == Some("tool_result"))
                .collect();
            // The frame-level result metadata describes a frame's single result.
            let async_launch = results.len() == 1 && is_async_launch(v);
            // A sub-agent's result names the model it ran on, which a transcript (whose
            // sub-agent messages are elsewhere) has no other record of.
            let resolved = if results.len() == 1 {
                resolved_model(v)
            } else {
                None
            };
            let had_results = !results.is_empty();
            for b in results {
                let Some(id) = str_of(b, "tool_use_id") else {
                    continue;
                };
                out.extend(self.subagent_model(id, resolved));
                // A backgrounded sub-agent answers its `Agent` call at once with internal
                // "launched" metadata; the item stays open until its `task_notification`.
                // `task_started` says so first; the structured result is the fallback.
                if self.background.contains(id) || async_launch {
                    if async_launch && self.open_items.iter().any(|i| i == id) {
                        // The launch names the sub-agent a continuation addresses.
                        if let Some(agent) = launched_agent_id(v) {
                            self.remember_agent(agent, id);
                        }
                    }
                    self.background.insert(id.to_owned());
                    out.extend(self.tasks_changed_event());
                    continue;
                }
                let content = b.get("content").unwrap_or(&Value::Null);
                let text = tool_result_text(content);
                let failed = b.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                // Transient: the app stores each image and replaces it with a ref before anything
                // is persisted or shown.
                out.extend(
                    tool_result_images(content)
                        .into_iter()
                        .map(|(mime, data_base64)| {
                            Envelope::new(Event::ToolImage {
                                image: ToolImageSource::Inline { mime, data_base64 },
                            })
                            .item(id)
                        }),
                );
                self.close_item(id);
                out.push(
                    Envelope::new(Event::ItemCompleted {
                        status: if failed {
                            ItemStatus::Failed
                        } else {
                            ItemStatus::Completed
                        },
                        output: Some(text.clone()),
                        error: failed.then_some(text),
                    })
                    .item(id),
                );
            }
            if had_results {
                return out;
            }
        }

        let text = content_text(content);
        let synthetic = v.get("isSynthetic").and_then(Value::as_bool) == Some(true);
        let local =
            text.contains("<local-command-stdout>") || text.contains("<local-command-stderr>");
        let interrupted = text.starts_with("[Request interrupted");
        if (synthetic || local || interrupted) && self.first_time(format!("{uuid}#user")) {
            // TurnCompleted supplies the stop notice; a tool-use rejection keeps its own notice.
            if interrupted
                && (self.interrupt_pending
                    || (self.turn_open && text == "[Request interrupted by user]"))
            {
                return Vec::new();
            }
            return notice(strip_local_tags(&text));
        }
        Vec::new()
    }

    fn control_request(&mut self, v: &Value) -> Vec<Envelope> {
        let req = v.get("request").unwrap_or(&Value::Null);
        let Some(request_id) = str_of(v, "request_id") else {
            return vec![Envelope::new(Event::Unknown)];
        };
        if str_of(req, "subtype") != Some("can_use_tool") {
            return vec![Envelope::new(Event::Unknown)];
        }
        let tool = str_of(req, "tool_name").unwrap_or("tool").to_owned();
        let tool_use_id = str_of(req, "tool_use_id").unwrap_or(request_id).to_owned();
        let input = req.get("input").cloned().unwrap_or(Value::Null);
        // "Allow for session" and "Always allow" are the app's: it records the rule
        // and answers later matching requests itself, so Claude's `permission_suggestions` are
        // never forwarded. The app narrows these options to what a rule can describe. Stop turn
        // (Cancel) denies with `interrupt`, ending the turn.
        let options = vec![
            Decision::Allow,
            Decision::AllowForSession,
            Decision::AllowAlways,
            Decision::Deny,
            Decision::Cancel,
        ];
        self.pending.insert(
            request_id.to_owned(),
            PendingApproval {
                tool_use_id: tool_use_id.clone(),
                input: input.clone(),
                own_bridge: tool.starts_with("mcp__agent_terminal__")
                    && req.get("mcp_server").is_some_and(|server| {
                        crate::delegation::launch::is_own_bridge_call(
                            str_of(server, "name").unwrap_or(""),
                            str_of(server, "source"),
                        )
                    }),
            },
        );

        let event = if tool == "AskUserQuestion" {
            Event::QuestionRequested {
                questions: questions_of(&input),
                source: QuestionSource::Agent,
            }
        } else {
            Event::ApprovalRequested {
                title: str_of(req, "title")
                    .or_else(|| str_of(req, "description"))
                    .map(str::to_owned),
                reason: str_of(req, "decision_reason").map(str::to_owned),
                tool,
                input,
                options,
                response: ResponseCapability::Live,
                remembers: None,
            }
        };
        vec![Envelope::new(event).item(tool_use_id).request(request_id)]
    }

    fn control_cancel(&mut self, v: &Value) -> Vec<Envelope> {
        let Some(id) = str_of(v, "request_id") else {
            return vec![Envelope::new(Event::Unknown)];
        };
        match self.pending.remove(id) {
            Some(p) => vec![Envelope::new(Event::ApprovalResolved {
                decision: Decision::Cancel,
            })
            .item(p.tool_use_id)
            .request(id)],
            None => Vec::new(),
        }
    }

    fn control_response(&mut self, v: &Value) -> Vec<Envelope> {
        let resp = v.get("response").unwrap_or(&Value::Null);
        let Some(id) = str_of(resp, "request_id") else {
            return vec![Envelope::new(Event::Unknown)];
        };
        self.pending_controls.remove(id);
        let body = resp.get("response").cloned();
        let mut out = Vec::new();

        let mode_set = self.mode_requests.remove(id);
        let model_set = self.model_requests.remove(id);
        if str_of(resp, "subtype") == Some("error") {
            self.usage_requests.remove(id);
            self.context_requests.remove(id);
            let error = str_of(resp, "error")
                .unwrap_or("control request failed")
                .to_owned();
            out.push(
                Envelope::new(Event::ControlResult {
                    ok: None,
                    error: Some(error.clone()),
                })
                .request(id),
            );
            if let Some((_, model)) = model_set {
                out.push(
                    Envelope::new(Event::ModelChangeFailed {
                        message: format!("Claude set_model to {model} failed: {error}"),
                        model,
                    })
                    .request(id),
                );
            }
            return out;
        }

        out.push(
            Envelope::new(Event::ControlResult {
                ok: Some(body.clone().unwrap_or_else(|| json!({}))),
                error: None,
            })
            .request(id),
        );
        if let Some(mode) = mode_set {
            self.mode = Some(mode);
            out.push(Envelope::new(Event::ModeChanged { mode }));
        }
        if let Some((order, model)) = model_set {
            if str_of(resp, "subtype") == Some("success") && order > self.model_ack_order {
                self.model_ack_order = order;
                self.model = Some(model.clone());
                out.push(Envelope::new(Event::ModelChanged { model }).request(id));
            }
        }
        let body = body.unwrap_or(Value::Null);
        if self.init_id.as_deref() == Some(id) && str_of(resp, "subtype") == Some("success") {
            self.init_answered = true;
            if let Some(account) =
                crate::adapter::response_chain(&body).find_map(|r| r.get("account"))
            {
                self.api_provider = str_of(account, "apiProvider").map(str::to_owned);
                self.plan = str_of(account, "subscriptionType").map(str::to_owned);
            }
            if let Some(account) = crate::quota::claude_account(&body) {
                out.push(Envelope::new(Event::QuotaUpdated {
                    account: Some(account),
                    windows: Vec::new(),
                }));
            }
            if let Value::Array(list) = body.get("commands").unwrap_or(&Value::Null) {
                out.push(Envelope::new(self.adopt_commands(list)));
            }
        }
        if self.usage_requests.remove(id) {
            let windows = crate::quota::claude_usage(&body);
            if !windows.is_empty() {
                out.push(Envelope::new(Event::QuotaUpdated {
                    account: None,
                    windows,
                }));
            }
            out.extend(self.extra_usage(&body));
        }
        if self.context_requests.remove(id) {
            if let Some(used) = u64_of(&body, "totalTokens") {
                out.push(Envelope::new(Event::UsageUpdated {
                    used,
                    max: u64_of(&body, "maxTokens"),
                    auto_compact_at: u64_of(&body, "autoCompactThreshold"),
                    estimated: false,
                }));
            }
        }
        out
    }

    /// The CLI sends `rate_limit_event` every turn, mostly with `status: "allowed"`. Only a refusal
    /// is a rate limit (it drives "Continue in …"); a warning is a notice; anything else is quiet.
    fn rate_limit(&mut self, v: &Value) -> Vec<Envelope> {
        let info = v.get("rate_limit_info").cloned();
        let status = info
            .as_ref()
            .and_then(|i| str_of(i, "status"))
            .unwrap_or("")
            .to_owned();
        let resets_at = info
            .as_ref()
            .and_then(|i| i.get("resetsAt"))
            .and_then(Value::as_u64)
            .map(|s| s.to_string()); // epoch seconds; the UI formats it
                                     // Every event carries the plan windows, whatever its status: the usage indicator
                                     // updates on every turn. `account: None` leaves the known account unchanged.
        let windows = info
            .as_ref()
            .map(crate::quota::claude_turn_windows)
            .unwrap_or_default();
        let mut out = Vec::new();
        if !windows.is_empty() {
            out.push(Envelope::new(Event::QuotaUpdated {
                account: None,
                windows,
            }));
        }
        match status.as_str() {
            "rejected" => out.push(Envelope::new(Event::RateLimited {
                resets_at,
                detail: info,
            })),
            "allowed_warning" => out.extend(notice("Approaching the usage limit.".to_owned())),
            _ => {}
        }
        out
    }

    fn result(&mut self, v: &Value) -> Vec<Envelope> {
        // A turn Claude ran itself to report a finished background task ends with a `result`
        // whose `origin.kind` is "task-notification". It normally follows its own `init`; one
        // with no turn open (print mode flushes both results at the end) ends nothing new.
        let from_task =
            v.get("origin").and_then(|o| str_of(o, "kind")) == Some("task-notification");
        if from_task && !self.turn_open {
            return Vec::new();
        }
        self.turn_open = false;
        let interrupted_by_us = std::mem::take(&mut self.interrupt_pending);
        self.blocks.clear();
        self.reasoning_shared.clear();
        self.msg_ids.clear();
        self.snap_counts.clear();
        self.started_items.clear();

        let is_error = v.get("is_error").and_then(Value::as_bool).unwrap_or(false);
        let success = str_of(v, "subtype") == Some("success");
        // An abort, or an error result whose `errors` say the user stopped the run. Only those
        // phrases: a bare "cancel" or "interrupt" ("connection cancelled by server",
        // "interrupted system call") is a real failure and keeps its error text.
        let said_cancelled = (is_error || !success)
            && strings_of(v, "errors").iter().any(|e| {
                let e = e.to_ascii_lowercase();
                [
                    "interrupted by user",
                    "cancelled by user",
                    "canceled by user",
                    "request was aborted",
                ]
                .iter()
                .any(|p| e.contains(p))
            });
        let aborted = matches!(
            str_of(v, "terminal_reason"),
            Some("aborted_streaming" | "aborted_tools")
        ) || said_cancelled;
        let (state, error) = if aborted || (interrupted_by_us && (is_error || !success)) {
            (TurnState::Interrupted, None)
        } else if success && !is_error {
            (TurnState::Completed, None)
        } else {
            (TurnState::Failed, Some(failure_text(v)))
        };
        let usage = v.get("usage").map(usage_of);
        // Anything still open never got its own close: the turn is over, so settle it. A
        // backgrounded sub-agent and everything inside it outlive the turn: they finish on
        // their `task_notification`.
        let (keep, settle): (Vec<String>, Vec<String>) = std::mem::take(&mut self.open_items)
            .into_iter()
            .partition(|i| self.in_background(i));
        self.open_items = keep;
        let mut out: Vec<Envelope> = settle
            .into_iter()
            .map(|item| {
                let interrupted = state == TurnState::Interrupted;
                Envelope::new(Event::ItemCompleted {
                    status: if interrupted {
                        ItemStatus::Interrupted
                    } else {
                        ItemStatus::Failed
                    },
                    output: None,
                    error: (!interrupted).then(|| "no result for this item".to_owned()),
                })
                .item(item)
            })
            .collect();
        // A turn refused for the account's limit ("You've hit your session limit · resets …")
        // comes with no `rate_limit_event` when it is not the first refusal: say so from the
        // result itself, so the UI can offer another agent whatever the wording.
        if state == TurnState::Failed && limit_refusal(v) {
            let info = v.pointer("/api_error_params/rate_limit_info").cloned();
            out.push(Envelope::new(Event::RateLimited {
                resets_at: info
                    .as_ref()
                    .and_then(|i| i.get("resetsAt"))
                    .and_then(Value::as_u64)
                    .map(|s| s.to_string()),
                detail: info,
            }));
        }
        // `total_cost_usd` runs on for the whole process; report this turn's share of it.
        // A resumed process's first total only sets the base: it may hold the session's earlier
        // cost, which no turn of this process spent.
        let cost_usd = v
            .get("total_cost_usd")
            .and_then(Value::as_f64)
            .and_then(|now| {
                if self.resume_base_pending.replace(false) {
                    self.last_total_cost = crate::spend::next_base(None, now);
                    return None;
                }
                let delta = crate::spend::cumulative_to_delta(self.last_total_cost, now);
                self.last_total_cost = crate::spend::next_base(self.last_total_cost, now);
                Some(delta)
            });
        out.push(Envelope::new(Event::TurnCompleted {
            state,
            usage,
            cost_usd,
            error,
            // The session stamps the model it knows the turn ran on.
            model: None,
            billing: self.billing(),
        }));
        out
    }

    /// How the running process is paid for, as far as it said ([`crate::spend::claude_billing`]).
    fn billing(&self) -> Option<crate::spend::Billing> {
        crate::spend::claude_billing(
            self.api_key_source.as_deref(),
            self.api_provider.as_deref(),
            self.plan.as_deref(),
        )
    }
}

impl Adapter for ClaudeAdapter {
    fn driver(&self) -> Driver {
        Driver::Claude
    }

    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    fn pending_request_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.pending.keys().cloned().collect();
        ids.sort();
        ids
    }

    fn is_own_bridge_approval(&self, request: &str) -> bool {
        self.pending
            .get(request)
            .is_some_and(|pending| pending.own_bridge)
    }

    fn argv(&self, session: &OpenSession) -> Vec<String> {
        let mut argv = vec![session.program.clone()];
        argv.extend(session.extra_args.iter().cloned());
        argv.extend(
            [
                "--output-format",
                "stream-json",
                "--verbose",
                "--input-format",
                "stream-json",
            ]
            .map(str::to_owned),
        );
        if !self.child {
            argv.extend(["--permission-prompt-tool", "stdio"].map(str::to_owned));
        }
        argv.push("--include-partial-messages".to_owned());
        if let Some(model) = &session.model {
            argv.push("--model".to_owned());
            argv.push(model.clone());
        }
        if let Some(effort) = &session.effort {
            argv.push("--effort".to_owned());
            argv.push(effort.clone());
        }
        // The effort this process runs with, for `SetModel`'s respawn decision.
        *self.current_effort.borrow_mut() = session.effort.clone();
        if !self.child {
            argv.extend(["--permission-mode", mode_name(session.mode)].map(str::to_owned));
        }
        self.resume_base_pending.set(session.resume.is_some());
        // Session flags take `=`; resuming wins over naming a new session.
        if let Some(id) = &session.resume {
            argv.push(format!("--resume={id}"));
        } else if let Some(id) = &session.new_session_id {
            argv.push(format!("--session-id={id}"));
        }
        argv
    }

    fn supervise_as_child(&mut self) {
        self.child = true;
    }

    fn handshake(&mut self) -> Vec<String> {
        // The host reuses this adapter when effort changes respawn the process. Its first
        // init must confirm the restarted session even if only effort changed.
        self.session_started = false;
        self.init_seen = false;
        self.commands_seen = false;
        self.mode = None;
        self.interrupt_pending = false;
        let id = self.next_id("init");
        self.init_id = Some(id.clone());
        self.init_answered = false;
        vec![self.control_line(&id, json!({"subtype": "initialize"}))]
    }

    fn handshake_answered(&self) -> bool {
        self.init_answered
    }

    fn encode(&mut self, command: Command) -> Result<Vec<Action>, AdapterError> {
        let line = match command {
            Command::ConfigureLocal { .. } => return Err(AdapterError::Unsupported("Local setup")),
            // A steer is the same user line: written while a turn runs, Claude folds it into
            // that turn (one `result`, no new `init`); written as the turn ends, it starts the
            // next one, which opens with its own `init` like any prompt.
            Command::Prompt { text, attachments } | Command::Steer { text, attachments } => json!({
                "type": "user",
                "message": {"role": "user", "content": user_content(text, &attachments)},
                "parent_tool_use_id": null,
            })
            .to_string(),
            // A strict steer pinned to a turn: Claude has no such guarantee (its live lines are
            // best effort), so delegated live input goes as `Steer`.
            Command::DelegatedSteer { .. } => {
                return Err(AdapterError::Unsupported(
                    "Claude cannot pin a message to a running turn",
                ))
            }
            Command::Interrupt => {
                // Only an open turn can be interrupted; a stale flag would mislabel the next
                // result or exit.
                self.interrupt_pending = self.turn_open;
                let id = self.next_id("int");
                self.control_line(&id, json!({"subtype": "interrupt"}))
            }
            Command::Approve {
                request,
                decision,
                updated_input,
                message,
            } => {
                let line = self.answer_line(&request, decision, updated_input, message)?;
                // Stop turn: the deny carries `interrupt`, so the result that follows is the
                // user's stop, like Command::Interrupt's.
                if decision == Decision::Cancel {
                    self.interrupt_pending = self.turn_open;
                }
                line
            }
            Command::Answer {
                request,
                answers,
                annotations,
            } => {
                let input = self
                    .pending
                    .get(&request)
                    .map(|p| p.input.clone())
                    .ok_or_else(|| unknown_request(&request))?;
                let mut merged = match input {
                    Value::Object(m) => m,
                    _ => Map::new(),
                };
                merged.insert("answers".to_owned(), answers);
                // Only when a question has something to carry: no empty `annotations` key.
                if let Some(annotations) =
                    annotations.filter(|a| a.as_object().is_some_and(|m| !m.is_empty()))
                {
                    merged.insert("annotations".to_owned(), annotations);
                }
                self.answer_line(&request, Decision::Allow, Some(Value::Object(merged)), None)?
            }
            Command::SetModel { model, effort } => {
                // There is no in-session effort control: a different effort means a new process
                // (`--effort`) resumed on the same session. The same effort (or none given)
                // stays a live `set_model`.
                if effort.is_some() && effort != *self.current_effort.borrow() {
                    return Ok(vec![Action::Respawn(OpenSessionDelta {
                        model: Some(model),
                        effort,
                        mode: None,
                        // The host fills in the native session id it already holds.
                        resume: None,
                    })]);
                }
                let id = self.next_id("model");
                self.model_requests
                    .insert(id.clone(), (self.counter, model.clone()));
                self.outbox.events.push(
                    Envelope::new(Event::ModelChangeRequested {
                        model: model.clone(),
                    })
                    .request(&id),
                );
                self.control_line(&id, json!({"subtype": "set_model", "model": model}))
            }
            // A live `setMode` to `bypassPermissions` is a no-op unless the process was launched
            // with bypass available (Claude Code docs, hooks: permission update entries), and
            // no launch carries it otherwise: entering it is a resumed restart in that mode.
            Command::SetMode { mode: Mode::Bypass } => {
                return Ok(vec![Action::Respawn(OpenSessionDelta {
                    model: None,
                    effort: None,
                    mode: Some(Mode::Bypass),
                    resume: None,
                })]);
            }
            Command::SetMode { mode } => {
                let id = self.next_id("mode");
                self.mode_requests.insert(id.clone(), mode);
                self.control_line(
                    &id,
                    json!({"subtype": "set_permission_mode", "mode": mode_name(mode)}),
                )
            }
            Command::SubmitForm { .. } => {
                return Err(AdapterError::Unsupported(
                    "Claude's MCP forms are not raised through this adapter",
                ))
            }
            Command::Control { id, control } => {
                if matches!(control, Control::ContextUsage) {
                    self.context_requests.insert(id.clone());
                }
                if matches!(control, Control::Usage) {
                    self.usage_requests.insert(id.clone());
                }
                let request = control_request_body(&control);
                self.control_line(&id, request)
            }
        };
        Ok(vec![Action::Write(vec![line])])
    }

    fn feed(&mut self, line: &str) -> Vec<Envelope> {
        // The line as given, untrimmed, is what a malformed one keeps.
        crate::adapter::map_json_frame(line, |frame| self.map_frame(frame))
    }

    fn drain_outbox(&mut self) -> Outbox {
        std::mem::take(&mut self.outbox)
    }

    fn feed_stderr(&mut self, line: &str) -> Vec<Envelope> {
        let lower = line.to_ascii_lowercase();
        let looks_bad = ["error", "fatal", "panic", "exception", "failed"]
            .iter()
            .any(|w| lower.contains(w));
        if !looks_bad {
            return Vec::new();
        }
        vec![Envelope::new(Event::Error {
            message: line.trim().to_owned(),
        })
        .raw(Value::String(line.to_owned()))]
    }

    fn feed_side(&mut self, _id: &str, stdout: &str, _success: bool) -> Vec<Envelope> {
        // Claude has no side processes; keep whatever arrives rather than lose it.
        vec![Envelope::new(Event::Unknown).raw(Value::String(stdout.to_owned()))]
    }

    fn on_exit(&mut self, code: Option<i32>) -> Vec<Envelope> {
        let expected = self.interrupt_pending;
        let mut out = Vec::new();
        // Background tasks die with the process: sub-agents are settled with everything else,
        // and the task list empties. Which card each sub-agent ran on is kept for the resumed
        // session that may continue it.
        self.background.clear();
        self.background_children.clear();
        self.task_tools.clear();
        self.agent_calls.clear();
        self.tasks.clear();
        if !std::mem::take(&mut self.announced).is_empty() {
            out.push(Envelope::new(Event::BackgroundTasks { tasks: Vec::new() }));
        }
        for item in std::mem::take(&mut self.open_items) {
            out.push(
                Envelope::new(Event::ItemCompleted {
                    status: ItemStatus::Interrupted,
                    output: None,
                    error: None,
                })
                .item(item),
            );
        }
        let mut pending: Vec<_> = std::mem::take(&mut self.pending).into_iter().collect();
        pending.sort_by(|a, b| a.0.cmp(&b.0));
        for (request, p) in pending {
            out.push(
                Envelope::new(Event::ApprovalResolved {
                    decision: Decision::Cancel,
                })
                .item(p.tool_use_id)
                .request(request),
            );
        }
        let mut controls: Vec<_> = std::mem::take(&mut self.pending_controls)
            .into_iter()
            .collect();
        controls.sort();
        for id in controls {
            out.push(
                Envelope::new(Event::ControlResult {
                    ok: None,
                    error: Some("agent exited".to_owned()),
                })
                .request(&id),
            );
            if let Some((_, model)) = self.model_requests.remove(&id) {
                out.push(Envelope::new(Event::ModelChangeFailed {
                    message: format!("Claude set_model to {model} failed: agent exited before acknowledgement"),
                    model,
                }).request(id));
            }
        }
        self.model_requests.clear();
        self.mode_requests.clear();
        self.context_requests.clear();
        self.usage_requests.clear();
        self.outbox = Outbox::default();
        if std::mem::take(&mut self.turn_open) {
            out.push(Envelope::new(Event::TurnCompleted {
                state: if expected {
                    TurnState::Interrupted
                } else {
                    TurnState::Failed
                },
                usage: None,
                cost_usd: None,
                error: (!expected).then(|| format!("agent exited unexpectedly (code {code:?})")),
                model: None,
                billing: None,
            }));
        }
        out.push(Envelope::new(Event::SessionExited { code, expected }));
        // The next process counts its cost from zero, and says again how it is paid for.
        self.last_total_cost = None;
        self.api_key_source = None;
        self.api_provider = None;
        self.plan = None;
        // The next process's first reading is said again, whatever the last one was: what it
        // fed may have been forgotten meanwhile (a sign-out, another account).
        self.extra_usage = None;
        self.blocks.clear();
        self.reasoning_shared.clear();
        self.started_items.clear();
        out
    }
}

impl ClaudeAdapter {
    /// Build the `control_response` for a pending `can_use_tool` request.
    fn answer_line(
        &mut self,
        request: &str,
        decision: Decision,
        updated_input: Option<Value>,
        message: Option<String>,
    ) -> Result<String, AdapterError> {
        let p = self
            .pending
            .remove(request)
            .ok_or_else(|| unknown_request(request))?;
        let mut body = Map::new();
        match decision {
            Decision::Allow | Decision::AllowForSession | Decision::AllowAlways => {
                body.insert("behavior".to_owned(), json!("allow"));
                body.insert(
                    "updatedInput".to_owned(),
                    updated_input.unwrap_or_else(|| p.input.clone()),
                );
                // Never `updatedPermissions`: the scope is the app's. Claude gets no
                // `setMode`, no `addRules` and no `addDirectories`, so its mode stays as the user
                // set it and nothing is written to `.claude/settings.local.json`.
            }
            Decision::Deny | Decision::Cancel => {
                body.insert("behavior".to_owned(), json!("deny"));
                body.insert(
                    "message".to_owned(),
                    json!(message.unwrap_or_else(|| "The user denied this request".to_owned())),
                );
                if decision == Decision::Cancel {
                    body.insert("interrupt".to_owned(), json!(true));
                }
            }
        }
        body.insert("toolUseID".to_owned(), json!(p.tool_use_id));
        Ok(json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": request,
                "response": Value::Object(body),
            },
        })
        .to_string())
    }
}

// ----- free helpers -----

fn unknown_request(id: &str) -> AdapterError {
    AdapterError::Invalid(format!(
        "no pending approval {id} (answered, cancelled or expired)"
    ))
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Ask => "default",
        Mode::AcceptEdits => "acceptEdits",
        Mode::Plan => "plan",
        Mode::Bypass => "bypassPermissions",
    }
}

/// [`mode_name`] backwards; `None` for Claude's modes the picker has no entry for (`dontAsk`).
fn mode_from_name(name: &str) -> Option<Mode> {
    match name {
        "default" => Some(Mode::Ask),
        "acceptEdits" => Some(Mode::AcceptEdits),
        "plan" => Some(Mode::Plan),
        "bypassPermissions" => Some(Mode::Bypass),
        _ => None,
    }
}

fn control_request_body(control: &Control) -> Value {
    match control {
        Control::McpStatus => json!({"subtype": "mcp_status"}),
        Control::McpToggle { server, enabled } => {
            json!({"subtype": "mcp_toggle", "serverName": server, "enabled": enabled})
        }
        Control::McpReconnect { server } => {
            json!({"subtype": "mcp_reconnect", "serverName": server})
        }
        Control::GetSettings => json!({"subtype": "get_settings"}),
        Control::ListModels => json!({"subtype": "list_models"}),
        Control::FileSuggestions { query } => {
            json!({"subtype": "file_suggestions", "query": query})
        }
        Control::ContextUsage => json!({"subtype": "get_context_usage"}),
        Control::Usage => json!({"subtype": "get_usage"}),
        Control::TaskOutput { task_id } => {
            json!({"subtype": "get_task_output", "task_id": task_id})
        }
    }
}

// ----- `--thinking-display summarized` -----
//
// Without it Claude sends signature-only thinking blocks (nothing to read). The flag is hidden
// (absent from `--help`), so it is passed only to versions known to accept it, and a CLI that
// refuses it at start is retried once without it (the host's job; these are the pure parts).

/// The arguments that make Claude share (a summary of) its thinking as `thinking_delta` text.
pub const THINKING_DISPLAY_ARGS: [&str; 2] = ["--thinking-display", "summarized"];

/// The oldest Claude Code version known to accept [`THINKING_DISPLAY_ARGS`], verified by
/// `tests/fixtures/real/claude/thinking-and-touch.jsonl` recorded on 2.1.293.
pub const THINKING_DISPLAY_MIN_VERSION: (u32, u32, u32) = (2, 1, 293);

/// The first `major.minor.patch` in `text` (`claude --version` prints "2.1.293 (Claude Code)";
/// `init` carries `claude_code_version: "2.1.293"`). A pre-release suffix is ignored.
pub fn parse_version(text: &str) -> Option<(u32, u32, u32)> {
    text.split(|c: char| c.is_whitespace() || c == '(' || c == ')')
        .find_map(|word| {
            let core = word.trim_start_matches('v').split(['-', '+']).next()?;
            let mut parts = core.split('.');
            let major = parts.next()?.parse().ok()?;
            let minor = parts.next()?.parse().ok()?;
            let patch = parts.next()?.parse().ok()?;
            parts.next().is_none().then_some((major, minor, patch))
        })
}

/// Whether a Claude of `version` is known to accept [`THINKING_DISPLAY_ARGS`]. An unreadable
/// version is not.
pub fn accepts_thinking_display(version: &str) -> bool {
    parse_version(version).is_some_and(|v| v >= THINKING_DISPLAY_MIN_VERSION)
}

/// Whether a stderr line is the CLI refusing [`THINKING_DISPLAY_ARGS`] (commander's
/// "error: unknown option '--thinking-display'", or a value it does not take).
pub fn refuses_thinking_display(stderr_line: &str) -> bool {
    let lower = stderr_line.to_ascii_lowercase();
    lower.contains("thinking-display")
        && ["unknown option", "unrecognized", "invalid", "not allowed"]
            .iter()
            .any(|w| lower.contains(w))
}

/// The Claude Code version an `init` frame reports (`claude_code_version`).
pub fn session_version(frame: &Value) -> Option<&str> {
    (str_of(frame, "type") == Some("system") && str_of(frame, "subtype") == Some("init"))
        .then(|| str_of(frame, "claude_code_version"))
        .flatten()
}

/// A Claude thinking block's state (Claude shares its thinking, never a summary of it).
fn reasoning(state: ReasoningState) -> Envelope {
    Envelope::new(Event::Reasoning {
        state,
        label: ReasoningLabel::Thinking,
    })
}

fn tool_kind(name: &str) -> ItemKind {
    match name {
        "Bash" => ItemKind::Command,
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => ItemKind::FileChange,
        "Read" | "Glob" | "Grep" => ItemKind::FileRead,
        "WebSearch" | "WebFetch" => ItemKind::WebSearch,
        "Task" | "Agent" => ItemKind::Subagent,
        n if n.starts_with("mcp__") => ItemKind::McpTool,
        _ => ItemKind::Tool,
    }
}

/// Whether a `user` record holding a tool result is a backgrounded sub-agent's immediate
/// "launched" answer. Stream-json names the metadata `tool_use_result`, the transcript
/// `toolUseResult`; both carry `{"isAsync": true, "status": "async_launched", …}`.
pub(crate) fn is_async_launch(record: &Value) -> bool {
    ["tool_use_result", "toolUseResult"]
        .iter()
        .filter_map(|k| record.get(*k))
        .any(|r| {
            r.get("isAsync").and_then(Value::as_bool) == Some(true)
                || str_of(r, "status") == Some("async_launched")
        })
}

/// The sub-agent id an async launch result names (`toolUseResult.agentId`): the task id its
/// `task_started` carries and a `SendMessage` continuation addresses.
fn launched_agent_id(record: &Value) -> Option<&str> {
    ["tool_use_result", "toolUseResult"]
        .iter()
        .filter_map(|k| record.get(*k))
        .find_map(|r| str_of(r, "agentId"))
        .filter(|a| !a.is_empty())
}

/// The model a sub-agent's result says it ran on (`toolUseResult.resolvedModel`).
fn resolved_model(record: &Value) -> Option<&str> {
    ["tool_use_result", "toolUseResult"]
        .iter()
        .filter_map(|k| record.get(*k))
        .find_map(|r| str_of(r, "resolvedModel"))
}

/// A background task's `task_type`. Seen: `local_agent`, `local_bash`, `bash`.
fn task_kind(task_type: &str) -> BackgroundTaskKind {
    match task_type {
        t if t.ends_with("agent") => BackgroundTaskKind::Agent,
        t if t.ends_with("bash") || t.ends_with("shell") => BackgroundTaskKind::Shell,
        _ => BackgroundTaskKind::Other,
    }
}

/// A background task's final status (`task_notification.status`) as an item status. Claude
/// reports `completed`, `failed`, `killed` and `stopped`; an unknown one counts as a failure.
pub(crate) fn task_status(status: &str) -> ItemStatus {
    match status {
        "completed" => ItemStatus::Completed,
        "killed" | "stopped" | "cancelled" | "canceled" | "interrupted" => ItemStatus::Interrupted,
        _ => ItemStatus::Failed,
    }
}

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn u64_of(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(Value::as_u64)
}

fn array_of(v: &Value, key: &str) -> Vec<Value> {
    v.get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn strings_of(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim_start_matches('/').to_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn non_empty_object(v: Option<&Value>) -> Option<Value> {
    match v {
        Some(Value::Object(m)) if !m.is_empty() => v.cloned(),
        _ => None,
    }
}

/// Text of a message `content`: a plain string, or the `text` of each block.
fn content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| str_of(b, "text"))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// A user message's `content`: the bare text, or, with images, their base64 blocks followed by
/// the text block (left out when empty: an image alone is a valid message).
fn user_content(text: String, attachments: &[PromptAttachment]) -> Value {
    if attachments.is_empty() {
        return Value::String(text);
    }
    let mut blocks: Vec<Value> = attachments
        .iter()
        .map(|a| {
            json!({"type": "image", "source": {
                "type": "base64", "media_type": a.meta.mime, "data": a.data_base64,
            }})
        })
        .collect();
    if !text.trim().is_empty() {
        blocks.push(json!({"type": "text", "text": text}));
    }
    Value::Array(blocks)
}

/// The images of a `tool_result`'s `content` (`{type: image, source: {type: base64, …}}`, what
/// Read of an image file returns, live 2026-11-02): `(media_type, base64)` each, at most
/// [`attachment::MAX_PER_ITEM`].
fn tool_result_images(content: &Value) -> Vec<(String, String)> {
    let Value::Array(blocks) = content else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter(|b| str_of(b, "type") == Some("image"))
        .filter_map(|b| {
            let source = b.get("source")?;
            (str_of(source, "type")? == "base64").then_some(())?;
            Some((
                str_of(source, "media_type")?.to_owned(),
                str_of(source, "data")?.to_owned(),
            ))
        })
        .take(attachment::MAX_PER_ITEM)
        .collect()
}

/// Text of a `tool_result`'s `content`: like [`content_text`], but a block with
/// no text (an image, a `tool_reference`) shows as a `[type]` placeholder, so a
/// result made only of those is not an empty output.
fn tool_result_text(content: &Value) -> String {
    let Value::Array(blocks) = content else {
        return content_text(content);
    };
    blocks
        .iter()
        .filter_map(|b| match (str_of(b, "text"), str_of(b, "type")) {
            (Some(t), _) => Some(t.to_owned()),
            (None, Some(kind)) => Some(format!("[{kind}]")),
            (None, None) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn strip_local_tags(text: &str) -> String {
    let mut s = text.to_owned();
    for tag in [
        "<local-command-stdout>",
        "</local-command-stdout>",
        "<local-command-stderr>",
        "</local-command-stderr>",
    ] {
        s = s.replace(tag, "");
    }
    s.trim().to_owned()
}

fn notice(text: String) -> Vec<Envelope> {
    if text.is_empty() {
        Vec::new()
    } else {
        vec![Envelope::new(Event::Notice { text })]
    }
}

/// Input includes cache reads and writes; output already includes thinking tokens.
fn usage_of(u: &Value) -> Usage {
    let n = |k: &str| u64_of(u, k);
    let cached = n("cache_read_input_tokens");
    Usage {
        input_tokens: n("input_tokens")
            .map(|i| i + cached.unwrap_or(0) + n("cache_creation_input_tokens").unwrap_or(0)),
        output_tokens: n("output_tokens"),
        cached_input_tokens: cached,
        reasoning_tokens: u
            .get("output_tokens_details")
            .and_then(|d| u64_of(d, "thinking_tokens")),
    }
}

/// Whether a failed `result` is the account's limit: HTTP 429, or the CLI's `api_error`
/// `usage_limit_reached` / `rate_limit` (as recorded 2026-10-11).
fn limit_refusal(v: &Value) -> bool {
    v.get("api_error_status").and_then(Value::as_u64) == Some(429)
        || matches!(
            str_of(v, "api_error"),
            Some("usage_limit_reached" | "rate_limit")
        )
}

/// Why a turn failed. `subtype: "success"` with `is_error` is a real failure (401, 429, 529).
fn failure_text(v: &Value) -> String {
    if let Some(r) = str_of(v, "result").filter(|r| !r.is_empty()) {
        return r.to_owned();
    }
    let errors: Vec<&str> = v
        .get("errors")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if !errors.is_empty() {
        return errors.join("; ");
    }
    if let Some(status) = v.get("api_error_status").filter(|s| !s.is_null()) {
        return format!("API error {status}");
    }
    str_of(v, "subtype").unwrap_or("error").to_owned()
}

fn questions_of(input: &Value) -> Vec<Question> {
    array_of(input, "questions")
        .iter()
        .enumerate()
        .map(|(i, q)| Question {
            id: format!("q{i}"),
            header: str_of(q, "header").unwrap_or_default().to_owned(),
            question: str_of(q, "question").unwrap_or_default().to_owned(),
            options: array_of(q, "options")
                .iter()
                .map(|o| QuestionOption {
                    label: str_of(o, "label").unwrap_or_default().to_owned(),
                    description: str_of(o, "description").map(str::to_owned),
                    preview: str_of(o, "preview")
                        .filter(|p| !p.is_empty())
                        .map(str::to_owned),
                })
                .collect(),
            multi_select: q
                .get("multiSelect")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{stdout_frames, Malformed};

    #[test]
    fn only_a_refused_rate_limit_is_reported() {
        let frame = |status: &str| {
            json!({"type": "rate_limit_event", "rate_limit_info": {"status": status, "resetsAt": 1_800_000_000u64}})
                .to_string()
        };
        let mut a = ClaudeAdapter::new();
        assert!(a.feed(&frame("allowed")).is_empty());
        let warn = a.feed(&frame("allowed_warning"));
        assert!(matches!(warn.as_slice(), [e] if matches!(e.event, Event::Notice { .. })));
        let refused = a.feed(&frame("rejected"));
        assert!(matches!(
            refused.as_slice(),
            [e] if matches!(&e.event, Event::RateLimited { resets_at: Some(r), .. } if r == "1800000000")
        ));
    }

    #[test]
    fn a_pinned_delegated_steer_is_unsupported() {
        let mut a = ClaudeAdapter::new();
        assert!(matches!(
            a.encode(Command::DelegatedSteer {
                text: "x".into(),
                turn: "t".into(),
                tag: "op".into(),
            }),
            Err(AdapterError::Unsupported(_))
        ));
    }

    const APPROVAL: &str = include_str!("../tests/fixtures/claude-turn-approval.ndjson");
    const CONTROLS: &str = include_str!("../tests/fixtures/claude-controls-slash.ndjson");
    const INTERRUPT: &str = include_str!("../tests/fixtures/claude-interrupt.ndjson");

    /// Feed every stdout frame of a recording.
    fn replay(fixture: &str) -> (ClaudeAdapter, Vec<Envelope>) {
        let mut a = ClaudeAdapter::new();
        let mut out = Vec::new();
        for frame in stdout_frames(fixture, Malformed::Panic) {
            out.extend(a.feed(&frame));
        }
        (a, out)
    }

    fn written(a: &mut ClaudeAdapter, c: Command) -> Value {
        let actions = a.encode(c).expect("encodes");
        match actions.as_slice() {
            [Action::Write(lines)] if lines.len() == 1 => {
                serde_json::from_str(&lines[0]).expect("line is JSON")
            }
            other => panic!("expected one Write, got {other:?}"),
        }
    }

    fn events(out: &[Envelope]) -> Vec<&Event> {
        out.iter().map(|e| &e.event).collect()
    }

    #[test]
    fn a_mode_claude_accepts_or_reports_becomes_mode_changed() {
        let mut a = ClaudeAdapter::new();
        let init = |mode: &str| {
            json!({"type": "system", "subtype": "init", "model": "m", "session_id": "s",
                   "permissionMode": mode})
            .to_string()
        };
        let changed = |out: &[Envelope]| -> Vec<Mode> {
            out.iter()
                .filter_map(|e| match e.event {
                    Event::ModeChanged { mode } => Some(mode),
                    _ => None,
                })
                .collect()
        };
        // The first init is the mode it was started with: nothing new.
        assert!(changed(&a.feed(&init("default"))).is_empty());
        // The picker asks; Claude's success reply is the change.
        let req = written(
            &mut a,
            Command::SetMode {
                mode: Mode::AcceptEdits,
            },
        );
        let id = req["request_id"].as_str().expect("id").to_owned();
        let ok = json!({"type": "control_response",
                        "response": {"subtype": "success", "request_id": id}});
        assert_eq!(changed(&a.feed(&ok.to_string())), [Mode::AcceptEdits]);
        // Reported again as it already is: nothing.
        assert!(changed(&a.feed(&init("acceptEdits"))).is_empty());
        // A refused request changes nothing.
        let req = written(&mut a, Command::SetMode { mode: Mode::Plan });
        let id = req["request_id"].as_str().expect("id").to_owned();
        let err = json!({"type": "control_response",
                         "response": {"subtype": "error", "request_id": id, "error": "no"}});
        assert!(changed(&a.feed(&err.to_string())).is_empty());
        // Claude changing it itself (a plan accepted) shows at the next turn.
        assert_eq!(changed(&a.feed(&init("default"))), [Mode::Ask]);
        // A mode the picker has no entry for is not forced onto it.
        assert!(changed(&a.feed(&init("dontAsk"))).is_empty());
        // Bypass (the dangerous permissive entry) is reported as itself, including on the first
        // init when Claude starts in it on its own.
        assert_eq!(changed(&a.feed(&init("bypassPermissions"))), [Mode::Bypass]);
        let mut fresh = ClaudeAdapter::new();
        assert_eq!(
            changed(&fresh.feed(&init("bypassPermissions"))),
            [Mode::Bypass]
        );
        // Claude entering plan or accept-edits on its own is reported as exactly that.
        assert_eq!(changed(&a.feed(&init("plan"))), [Mode::Plan]);
        assert_eq!(changed(&a.feed(&init("acceptEdits"))), [Mode::AcceptEdits]);
    }

    #[test]
    fn every_turn_updates_the_quota_and_initialize_brings_the_account() {
        // The per-turn rate_limit_event carries both plan windows, with the account unchanged.
        let (_, out) = replay(APPROVAL);
        let quotas: Vec<_> = events(&out)
            .into_iter()
            .filter_map(|e| match e {
                Event::QuotaUpdated { account, windows } => Some((account, windows)),
                _ => None,
            })
            .collect();
        assert_eq!(quotas.len(), 1, "one rate_limit_event in the recording");
        assert!(quotas[0].0.is_none());
        assert_eq!(quotas[0].1.len(), 2);
        assert!(
            events(&out)
                .iter()
                .all(|e| !matches!(e, Event::RateLimited { .. })),
            "an allowed event is not a rate limit"
        );

        // The initialize reply carries the account and no windows.
        let mut a = ClaudeAdapter::new();
        a.handshake(); // the recording starts with the same request id
        let mut out = Vec::new();
        for line in CONTROLS.lines().filter(|l| !l.trim().is_empty()) {
            let rec: Value = serde_json::from_str(line).expect("fixture line is JSON");
            if str_of(&rec, "dir") == Some("out") {
                out.extend(a.feed(&rec["frame"].to_string()));
            }
        }
        let account = events(&out).into_iter().find_map(|e| match e {
            Event::QuotaUpdated {
                account: Some(a),
                windows,
            } if windows.is_empty() => Some(a),
            _ => None,
        });
        assert_eq!(account.expect("account").label, "user@example.com");
    }

    #[test]
    fn a_get_usage_reply_becomes_a_quota_update() {
        let mut a = ClaudeAdapter::default();
        a.encode(Command::Control {
            id: "usage-1".into(),
            control: Control::Usage,
        })
        .expect("encode");
        let reply = json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": "usage-1",
            "response": {"rate_limits": {"limits": [
                {"kind": "session", "percent": 50, "resets_at": "2026-10-06T16:30:00+00:00"}]}}}});
        let out = a.feed(&reply.to_string());
        assert!(matches!(
            &out[0].event,
            Event::ControlResult { ok: Some(_), .. }
        ));
        assert!(
            matches!(&out[1].event, Event::QuotaUpdated { account: None, windows }
            if windows.len() == 1 && windows[0].used == 0.5)
        );
        // Other control replies do not.
        let out = a.feed(&reply.to_string());
        assert!(out
            .iter()
            .all(|e| !matches!(e.event, Event::QuotaUpdated { .. })));
    }

    #[test]
    fn approval_fixture_sequence() {
        let (_, out) = replay(APPROVAL);
        let evs = events(&out);
        let pos = |f: &dyn Fn(&Event) -> bool| evs.iter().position(|e| f(e));
        let started = pos(&|e| matches!(e, Event::SessionStarted { .. })).expect("SessionStarted");
        let approval =
            pos(&|e| matches!(e, Event::ApprovalRequested { tool, .. } if tool == "Edit"))
                .expect("ApprovalRequested for Edit");
        let done = evs
            .iter()
            .rposition(|e| {
                matches!(
                    e,
                    Event::TurnCompleted {
                        state: TurnState::Completed,
                        ..
                    }
                )
            })
            .expect("TurnCompleted Completed");
        assert!(started < approval && approval < done);

        // The edit's tool_result completes its item after the approval.
        let edit_done = out
            .iter()
            .position(|e| {
                e.item.as_deref() == Some("toolu_01FtAUGzxPrHFJZCNmbyLX9W")
                    && matches!(
                        e.event,
                        Event::ItemCompleted {
                            status: ItemStatus::Completed,
                            ..
                        }
                    )
            })
            .expect("ItemCompleted for the edit");
        assert!(approval < edit_done && edit_done < done);

        // The approval is addressable, tied to its tool item, and live.
        let req = &out[approval];
        assert_eq!(
            req.request.as_deref(),
            Some("db5b803e-b2b5-4786-b647-34c4702d90f0")
        );
        assert_eq!(req.item.as_deref(), Some("toolu_01FtAUGzxPrHFJZCNmbyLX9W"));
        assert!(matches!(
            req.event,
            Event::ApprovalRequested {
                response: ResponseCapability::Live,
                ..
            }
        ));

        // The edit is a file change; the read before it is a file read.
        assert!(out.iter().any(|e| matches!(
            &e.event,
            Event::ItemStarted { kind: ItemKind::FileChange, title, .. } if title == "Edit"
        )));
        assert!(out.iter().any(|e| matches!(
            &e.event,
            Event::ItemStarted {
                kind: ItemKind::FileRead,
                ..
            }
        )));
        // Tool arguments stream in, and text streams out.
        assert!(out.iter().any(|e| matches!(
            e.event,
            Event::ContentDelta {
                stream: StreamKind::ToolInput,
                ..
            }
        )));
        assert!(out.iter().any(|e| matches!(
            &e.event,
            Event::ContentDelta { stream: StreamKind::Assistant, text } if text == "Done"
        )));
        // The final text snapshot lands on the streamed item, with no second ItemStarted.
        let snapshot = out
            .iter()
            .find(|e| {
                matches!(
                    &e.event,
                    Event::ContentSnapshot {
                        stream: StreamKind::Assistant,
                        ..
                    }
                )
            })
            .expect("assistant snapshot");
        let item = snapshot.item.clone().expect("snapshot item");
        assert_eq!(
            out.iter()
                .filter(|e| e.item.as_deref() == Some(item.as_str())
                    && matches!(e.event, Event::ItemStarted { .. }))
                .count(),
            1
        );
        // Init is a turn start per turn.
        assert!(
            evs.iter()
                .filter(|e| matches!(e, Event::TurnStarted { .. }))
                .count()
                >= 1,
        );
        // Frames are kept raw (on the first envelope each produced).
        assert!(out.iter().any(|e| e.raw.is_some()));
        // Usage is normalised: input includes the cache.
        let Some(Event::TurnCompleted {
            usage: Some(u),
            cost_usd,
            ..
        }) = evs
            .iter()
            .rev()
            .find_map(|e| matches!(e, Event::TurnCompleted { .. }).then_some((*e).clone()))
        else {
            panic!("no TurnCompleted with usage");
        };
        assert_eq!(u.input_tokens, Some(26 + 57_925 + 10_633));
        assert_eq!(u.cached_input_tokens, Some(57_925));
        assert!(cost_usd.is_some());
    }

    #[test]
    fn a_count_claude_gives_no_number_for_stays_unknown() {
        let mut a = ClaudeAdapter::new();
        let out = a.feed(
            r#"{"type":"result","subtype":"success","is_error":false,"usage":{"output_tokens":7}}"#,
        );
        let usage = out.iter().find_map(|e| match &e.event {
            Event::TurnCompleted { usage, .. } => usage.clone(),
            _ => None,
        });
        assert_eq!(
            usage,
            Some(Usage {
                output_tokens: Some(7),
                ..Usage::default()
            })
        );
    }

    /// The `cost_usd` of every `TurnCompleted`, in order.
    fn turn_costs(out: &[Envelope]) -> Vec<Option<f64>> {
        out.iter()
            .filter_map(|e| match &e.event {
                Event::TurnCompleted { cost_usd, .. } => Some(*cost_usd),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn turn_cost_is_the_step_from_the_process_total() {
        // The recording's totals are 0.0173455, 0.0173455 (a slash command), 0.02596535 and
        // 0.05526575: each turn reports only what it added.
        let (_, out) = replay(CONTROLS);
        let costs: Vec<f64> = turn_costs(&out).into_iter().flatten().collect();
        assert_eq!(costs.len(), 4);
        let expected = [
            0.0173455,
            0.0,
            0.02596535 - 0.0173455,
            0.05526575 - 0.02596535,
        ];
        for (got, want) in costs.iter().zip(expected) {
            assert!((got - want).abs() < 1e-9, "{got} vs {want}");
        }
        assert!((costs.iter().sum::<f64>() - 0.05526575).abs() < 1e-9);
    }

    /// One `result` frame, with a total when `total` is given.
    fn result_frame(total: Option<f64>) -> String {
        let mut v = json!({"type": "result", "subtype": "success", "is_error": false});
        if let Some(t) = total {
            v["total_cost_usd"] = json!(t);
        }
        v.to_string()
    }

    /// The costs a launch reports for results carrying these totals.
    fn costs_for(a: &mut ClaudeAdapter, totals: &[Option<f64>]) -> Vec<Option<f64>> {
        let mut out = Vec::new();
        for t in totals {
            out.extend(a.feed(&result_frame(*t)));
        }
        turn_costs(&out)
    }

    fn launch(a: &ClaudeAdapter, resume: Option<&str>) {
        let s = OpenSession {
            program: "claude".into(),
            extra_args: Vec::new(),
            cwd: "/w".into(),
            model: None,
            effort: None,
            mode: Mode::AcceptEdits,
            resume: resume.map(str::to_owned),
            new_session_id: None,

            forced_permissive: false,
            delegation: None,
        };
        let _ = a.argv(&s);
    }

    #[test]
    fn a_resumed_launch_reports_nothing_for_its_first_total_then_steps() {
        let mut a = ClaudeAdapter::new();
        launch(&a, Some("abc"));
        // The session's earlier 3.0 is not this process's spend.
        let costs = costs_for(&mut a, &[Some(3.0), Some(3.5), Some(3.5)]);
        assert_eq!(costs, [None, Some(0.5), Some(0.0)]);
        // A reused adapter resumed after an exit does the same.
        a.on_exit(Some(0));
        launch(&a, Some("abc"));
        assert_eq!(
            costs_for(&mut a, &[Some(4.0), Some(4.25)]),
            [None, Some(0.25)]
        );
        // A fresh launch on that adapter reports its first total in full.
        a.on_exit(Some(0));
        launch(&a, None);
        assert_eq!(costs_for(&mut a, &[Some(0.25)]), [Some(0.25)]);
    }

    #[test]
    fn a_resumed_launch_waits_for_a_result_that_has_a_total() {
        let mut a = ClaudeAdapter::new();
        launch(&a, Some("abc"));
        assert_eq!(
            costs_for(&mut a, &[None, Some(3.0), Some(3.5)]),
            [None, None, Some(0.5)]
        );
    }

    #[test]
    fn a_fresh_launch_reports_its_first_total_in_full() {
        let mut a = ClaudeAdapter::new();
        launch(&a, None);
        assert_eq!(
            costs_for(&mut a, &[Some(0.5), Some(0.75)]),
            [Some(0.5), Some(0.25)]
        );
    }

    #[test]
    fn a_zero_cost_interrupted_result_does_not_recount_the_session() {
        let mut a = ClaudeAdapter::new();
        let costs = costs_for(&mut a, &[Some(0.5), Some(0.0), Some(0.75)]);
        assert_eq!(costs, [Some(0.5), Some(0.0), Some(0.25)]);
    }

    #[test]
    fn a_result_without_a_total_reports_none_and_keeps_the_base() {
        let mut a = ClaudeAdapter::new();
        let costs = costs_for(&mut a, &[Some(0.5), None, Some(0.75)]);
        assert_eq!(costs, [Some(0.5), None, Some(0.25)]);
    }

    fn turn_payment_kinds(out: &[Envelope]) -> Vec<Option<crate::spend::Billing>> {
        out.iter()
            .filter_map(|e| match &e.event {
                Event::TurnCompleted { billing, .. } => Some(*billing),
                _ => None,
            })
            .collect()
    }

    /// The assistant frames' usage report names the plan's extra usage: said once, and again
    /// only when it changes; a `get_usage` reply says it too.
    #[test]
    fn extra_usage_is_reported_once_and_on_change() {
        let (mut a, out) = replay(CONTROLS);
        let extras: Vec<crate::event::ExtraUsage> = out
            .iter()
            .filter_map(|e| match &e.event {
                Event::ExtraUsageUpdated { extra } => Some(extra.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(extras.len(), 1, "{extras:?}");
        assert_eq!(extras[0].limit, Some(40.0));
        let extras_in = |a: &mut ClaudeAdapter| {
            let mut out = Vec::new();
            for frame in stdout_frames(CONTROLS, Malformed::Panic) {
                out.extend(a.feed(&frame));
            }
            out.iter()
                .filter(|e| matches!(e.event, Event::ExtraUsageUpdated { .. }))
                .count()
        };
        assert_eq!(extras_in(&mut a), 0, "the same process repeats nothing");
        // The next process says its reading again: what the last one fed may have been
        // forgotten (a sign-out, another account) meanwhile.
        a.on_exit(Some(0));
        assert_eq!(extras_in(&mut a), 1, "a new process reports its reading");
        a.encode(Command::Control {
            id: "usage-9".into(),
            control: Control::Usage,
        })
        .expect("encode");
        let reply = json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": "usage-9",
            "response": {"rate_limits": {"extra_usage": {"is_enabled": true,
                "used_credits": 250, "monthly_limit": 4000, "currency": "CAD"}}}}});
        let out = a.feed(&reply.to_string());
        let used: Vec<f64> = out
            .iter()
            .filter_map(|e| match &e.event {
                Event::ExtraUsageUpdated { extra } => Some(extra.used),
                _ => None,
            })
            .collect();
        assert_eq!(used, [2.5]);
    }

    /// The recording is a plan account signed in with no key: its turns are at list price. A
    /// key in `init` makes them metered, and an exit forgets both.
    #[test]
    fn each_turn_says_how_the_process_is_paid_for() {
        use crate::spend::Billing;
        // Without its initialize reply, "no key" alone says nothing of a plan.
        let (_, out) = replay(CONTROLS);
        let kinds = turn_payment_kinds(&out);
        assert!(!kinds.is_empty());
        assert!(kinds.iter().all(Option::is_none), "{kinds:?}");
        let mut a = ClaudeAdapter::new();
        a.handshake(); // the recording starts with the same request id
        let mut out = Vec::new();
        for line in CONTROLS.lines().filter(|l| !l.trim().is_empty()) {
            let rec: Value = serde_json::from_str(line).expect("fixture line is JSON");
            if str_of(&rec, "dir") == Some("out") {
                out.extend(a.feed(&rec["frame"].to_string()));
            }
        }
        let kinds = turn_payment_kinds(&out);
        assert!(!kinds.is_empty());
        assert!(kinds.iter().all(|b| *b == Some(Billing::Plan)), "{kinds:?}");

        let mut a = ClaudeAdapter::new();
        let init = json!({"type": "system", "subtype": "init", "model": "m", "session_id": "s",
            "apiKeySource": "ANTHROPIC_API_KEY"});
        a.feed(&init.to_string());
        let out = a.feed(&result_frame(Some(0.5)));
        assert_eq!(turn_payment_kinds(&out), [Some(Billing::Metered)]);
        a.on_exit(Some(0));
        let out = a.feed(&result_frame(Some(0.5)));
        assert_eq!(
            turn_payment_kinds(&out),
            [None],
            "a new process has said nothing yet"
        );
    }

    #[test]
    fn a_new_process_counts_its_cost_from_zero() {
        let (mut a, first) = replay(CONTROLS);
        let (_, second) = replay(CONTROLS);
        assert_eq!(turn_costs(&first), turn_costs(&second));
        // The same adapter after its process exits starts over too.
        a.on_exit(Some(0));
        let mut again = Vec::new();
        for frame in stdout_frames(CONTROLS, Malformed::Panic) {
            again.extend(a.feed(&frame));
        }
        assert_eq!(turn_costs(&again), turn_costs(&first));
    }

    #[test]
    fn controls_fixture_sequence() {
        let (_, out) = replay(CONTROLS);
        let results: Vec<&str> = out
            .iter()
            .filter(|e| matches!(e.event, Event::ControlResult { .. }))
            .filter_map(|e| e.request.as_deref())
            .collect();
        for id in [
            "init-1", "mcp-1", "set-1", "models-1", "files-1", "ctx-1", "model-1",
        ] {
            assert!(
                results.contains(&id),
                "missing ControlResult for {id}: {results:?}"
            );
        }
        assert!(out
            .iter()
            .all(|e| !matches!(e.event, Event::ControlResult { error: Some(_), .. })));

        // /cost: a synthetic assistant message becomes one Notice (the replay is deduped).
        let cost_notices = out
            .iter()
            .filter(
                |e| matches!(&e.event, Event::Notice { text } if text.contains("Current session")),
            )
            .count();
        assert_eq!(cost_notices, 1);

        assert!(out.iter().any(|e| matches!(
            e.event,
            Event::Compacted {
                manual: true,
                before: 21_478,
                after: Some(2_082)
            }
        )));
        // The synthetic summary and the "Compacted" stdout are notices too.
        assert!(out
            .iter()
            .any(|e| matches!(&e.event, Event::Notice { text } if text == "Compacted")));

        // set_model: the next init reports the new model.
        let changes: Vec<&str> = out
            .iter()
            .filter_map(|e| match &e.event {
                Event::ModelChanged { model } => Some(model.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(changes, ["claude-sonnet-5-5"]);
        assert!(out.iter().any(|e| matches!(
            &e.event,
            Event::Notice { text } if text.starts_with("Set model to")
        )));

        // The context gauge comes from get_context_usage only when the request was ours, so a
        // bare replay (no encode) must not invent one.
        assert!(!out
            .iter()
            .any(|e| matches!(e.event, Event::UsageUpdated { .. })));
        // Local commands close their turn.
        assert!(
            out.iter()
                .filter(|e| matches!(
                    e.event,
                    Event::TurnCompleted {
                        state: TurnState::Completed,
                        ..
                    }
                ))
                .count()
                >= 4
        );
    }

    #[test]
    fn context_usage_reply_updates_the_gauge() {
        let mut a = ClaudeAdapter::new();
        written(
            &mut a,
            Command::Control {
                id: "ctx-1".into(),
                control: Control::ContextUsage,
            },
        );
        let mut out = Vec::new();
        for line in CONTROLS.lines() {
            let rec: Value = serde_json::from_str(line).expect("json");
            if str_of(&rec, "dir") == Some("out")
                && rec["frame"]["response"]["request_id"] == "ctx-1"
            {
                out.extend(a.feed(&rec["frame"].to_string()));
            }
        }
        assert!(out.iter().any(|e| matches!(
            e.event,
            Event::UsageUpdated {
                used: 17_859,
                max: Some(200_000),
                auto_compact_at: Some(167_000),
                estimated: false,
            }
        )));
    }

    #[test]
    fn commands_come_from_commands_changed_with_terminal_entries_marked() {
        let (_, out) = replay(APPROVAL);
        let last = out
            .iter()
            .rev()
            .find_map(|e| match &e.event {
                Event::CommandsChanged { commands } => Some(commands),
                _ => None,
            })
            .expect("CommandsChanged");
        let find = |n: &str| last.iter().find(|c| c.name == n);
        // Rich entries (description + hint) win over init's bare names.
        let design = find("design").expect("design");
        assert!(design.description.is_some());
        assert_eq!(design.argument_hint.as_deref(), Some("consent | revoke"));
        // Terminal-only commands are present but tagged for hiding.
        for n in ["doctor", "color", "focus", "reload-plugins"] {
            assert_eq!(find(n).expect(n).kind, AgentCommandKind::TerminalOnly);
        }
        // Skills are tagged as skills.
        assert!(last.iter().any(|c| c.kind == AgentCommandKind::Skill));
        assert!(last.iter().any(|c| c.kind == AgentCommandKind::Command));
    }

    #[test]
    fn a_claude_stop_shows_one_interruption_notice() {
        let (_, out) = replay(INTERRUPT);
        assert_eq!(
            out.iter()
                .filter(|e| matches!(
                    e.event,
                    Event::TurnCompleted {
                        state: TurnState::Interrupted,
                        ..
                    }
                ))
                .count(),
            1
        );
        assert!(!out.iter().any(|e| matches!(
            &e.event, Event::Notice { text } if text.starts_with("[Request interrupted")
        )));
    }

    #[test]
    fn an_interruption_echo_is_deduplicated_but_an_idle_notice_is_kept() {
        let echo = json!({"type": "user", "uuid": "echo", "message": {
            "role": "user", "content": "[Request interrupted by user]"
        }})
        .to_string();
        for pending in [false, true] {
            let mut a = ClaudeAdapter::new();
            a.turn_open = !pending;
            a.interrupt_pending = pending;
            assert!(a.feed(&echo).is_empty());
            a.turn_open = false;
            a.interrupt_pending = false;
            assert!(a.feed(&echo).is_empty(), "replayed echoes stay suppressed");
        }
        let mut idle = ClaudeAdapter::new();
        assert!(matches!(idle.feed(&echo).as_slice(), [Envelope {
            event: Event::Notice { text }, ..
        }] if text == "[Request interrupted by user]"));
    }

    #[test]
    fn a_tool_use_interruption_keeps_its_notice_in_an_open_turn() {
        let echo = include_str!("../tests/fixtures/claude-transcript-synthetic.jsonl")
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("fixture line"))
            .find(|frame| frame["uuid"] == "u9")
            .expect("tool-use interruption");
        let mut a = ClaudeAdapter::new();
        a.turn_open = true;
        let out = a.feed(&echo.to_string());
        assert!(matches!(out.as_slice(), [Envelope {
            event: Event::Notice { text }, ..
        }] if text == "[Request interrupted by user for tool use]"));
        assert!(
            a.feed(&echo.to_string()).is_empty(),
            "the notice is not replayed"
        );
        let completed = a.feed(r#"{"type":"result","subtype":"success","is_error":false}"#);
        assert!(completed.iter().any(|e| matches!(
            e.event,
            Event::TurnCompleted {
                state: TurnState::Completed,
                ..
            }
        )));
        assert!(!completed.iter().any(|e| matches!(
            e.event,
            Event::TurnCompleted {
                state: TurnState::Interrupted,
                ..
            }
        )));
    }

    #[test]
    fn interrupt_fixture_ends_interrupted() {
        let (_, out) = replay(INTERRUPT);
        let last = out
            .iter()
            .rev()
            .find_map(|e| match &e.event {
                Event::TurnCompleted { state, error, .. } => Some((*state, error.clone())),
                _ => None,
            })
            .expect("TurnCompleted");
        assert_eq!(last, (TurnState::Interrupted, None));
        // The interrupt's own ack is a control result.
        assert!(out.iter().any(|e| e.request.as_deref() == Some("int-1")
            && matches!(e.event, Event::ControlResult { error: None, .. })));
    }

    /// Claude's card offers Stop turn; answering it denies with `interrupt` and the error
    /// result that follows ends the turn Interrupted, not Failed. Deny alone does not.
    #[test]
    fn stop_turn_on_an_approval_ends_the_turn_interrupted() {
        for (decision, expected) in [
            (Decision::Cancel, TurnState::Interrupted),
            (Decision::Deny, TurnState::Failed),
        ] {
            let mut a = ClaudeAdapter::new();
            a.feed(&json!({"type": "system", "subtype": "init", "model": "m"}).to_string());
            let out = a.feed(
                &json!({"type": "control_request", "request_id": "r1", "request": {
                    "subtype": "can_use_tool", "tool_name": "Bash", "tool_use_id": "t1",
                    "input": {"command": "rm -rf build"}}})
                .to_string(),
            );
            assert!(matches!(&out[0].event,
                Event::ApprovalRequested { options, .. } if options.contains(&Decision::Cancel)));
            let line = written(&mut a, approve(decision, "r1"));
            assert_eq!(line["response"]["response"]["behavior"], "deny");
            let state = a
                .feed(
                    &json!({"type": "result", "subtype": "error_during_execution", "is_error": true})
                        .to_string(),
                )
                .into_iter()
                .find_map(|e| match e.event {
                    Event::TurnCompleted { state, .. } => Some(state),
                    _ => None,
                })
                .expect("turn end");
            assert_eq!(state, expected, "{decision:?}");
        }
    }

    /// 2026-10-11: a retry refused for the account's limit ends with a 429 `result` and no
    /// `rate_limit_event`; the result itself raises the rate limit, with the reset when it has one.
    /// Any other failure (a 529 overload) does not.
    #[test]
    fn a_turn_refused_for_the_limit_raises_a_rate_limit() {
        let limited = |frame: Value| {
            ClaudeAdapter::new()
                .feed(&frame.to_string())
                .into_iter()
                .find_map(|e| match e.event {
                    Event::RateLimited { resets_at, .. } => Some(resets_at),
                    _ => None,
                })
        };
        let refused = json!({"type": "result", "subtype": "success", "is_error": true,
            "result": "You've hit your session limit · resets 2:10pm (Europe/Paris)",
            "api_error": "usage_limit_reached", "api_error_status": 429,
            "api_error_params": {"rate_limit_info": {"status": "rejected",
                "rateLimitType": "five_hour", "resetsAt": 1_791_742_200u64}}});
        assert_eq!(limited(refused), Some(Some("1791742200".to_owned())));
        assert_eq!(
            limited(
                json!({"type": "result", "subtype": "success", "is_error": true, "result": "",
                       "api_error_status": 429})
            ),
            Some(None)
        );
        assert_eq!(
            limited(
                json!({"type": "result", "subtype": "success", "is_error": true, "result": "",
                       "api_error_status": 529})
            ),
            None
        );
        assert!(crate::quota::is_rate_limit_or_quota(
            "You've hit your session limit · resets 2:10pm (Europe/Paris)"
        ));
    }

    #[test]
    fn result_classification() {
        let mut a = ClaudeAdapter::new();
        let turn = |a: &mut ClaudeAdapter, frame: Value| -> (TurnState, Option<String>) {
            match a.feed(&frame.to_string()).remove(0).event {
                Event::TurnCompleted { state, error, .. } => (state, error),
                other => panic!("not a TurnCompleted: {other:?}"),
            }
        };
        // success + is_error is a failure, with the API status explained.
        let (s, e) = turn(
            &mut a,
            json!({"type": "result", "subtype": "success", "is_error": true, "result": "", "api_error_status": 529}),
        );
        assert_eq!(s, TurnState::Failed);
        assert_eq!(e.as_deref(), Some("API error 529"));
        // A pending interrupt (of an open turn) turns an error result into Interrupted.
        a.feed(&json!({"type": "system", "subtype": "init", "model": "m"}).to_string());
        written(&mut a, Command::Interrupt);
        let (s, _) = turn(
            &mut a,
            json!({"type": "result", "subtype": "error_during_execution", "is_error": true}),
        );
        assert_eq!(s, TurnState::Interrupted);
        // ... once; the flag does not leak into the next turn.
        let (s, _) = turn(
            &mut a,
            json!({"type": "result", "subtype": "error_during_execution", "is_error": true, "errors": ["boom"]}),
        );
        assert_eq!(s, TurnState::Failed);
    }

    #[test]
    fn aborted_tools_and_cancel_errors_are_interrupted() {
        let mut a = ClaudeAdapter::new();
        let state = |a: &mut ClaudeAdapter, frame: Value| match a
            .feed(&frame.to_string())
            .remove(0)
            .event
        {
            Event::TurnCompleted { state, .. } => state,
            other => panic!("not a TurnCompleted: {other:?}"),
        };
        assert_eq!(
            state(
                &mut a,
                json!({"type": "result", "subtype": "error_during_execution", "is_error": true, "terminal_reason": "aborted_tools"})
            ),
            TurnState::Interrupted
        );
        assert_eq!(
            state(
                &mut a,
                json!({"type": "result", "subtype": "error_during_execution", "is_error": true, "errors": ["Request was Cancelled by user"]})
            ),
            TurnState::Interrupted
        );
        // A genuine failure stays one, even when its text mentions cancelling.
        for error in [
            "boom",
            "connection cancelled by server",
            "interrupted system call",
        ] {
            assert_eq!(
                state(
                    &mut a,
                    json!({"type": "result", "subtype": "error_during_execution", "is_error": true, "errors": [error]})
                ),
                TurnState::Failed,
                "{error}"
            );
        }
    }

    #[test]
    fn a_tool_result_of_only_non_text_blocks_is_not_empty() {
        let mut a = ClaudeAdapter::new();
        let frame = json!({"type": "user", "uuid": "u1", "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t1", "content": [
                {"type": "image", "source": {"type": "base64", "data": "AAAA"}},
                {"type": "tool_reference", "tool_name": "Grep"}
            ]}
        ]}});
        let out = a.feed(&frame.to_string());
        match &out[0].event {
            Event::ItemCompleted { output, .. } => {
                assert_eq!(output.as_deref(), Some("[image]\n[tool_reference]"));
            }
            other => panic!("not an ItemCompleted: {other:?}"),
        }
    }

    /// Read of an image file answers with a base64 image block (live, 2026-11-02): it becomes a
    /// transient `ToolImage` for that item, ahead of its completion, which keeps the `[image]` text.
    #[test]
    fn a_tool_result_image_becomes_a_transient_tool_image() {
        let mut a = ClaudeAdapter::new();
        let frame = json!({"type": "user", "uuid": "u2", "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t2", "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBO"}}
            ]}
        ]}});
        let out = a.feed(&frame.to_string());
        assert_eq!(out.len(), 2, "{out:?}");
        assert_eq!(out[0].item.as_deref(), Some("t2"));
        assert_eq!(
            out[0].event,
            Event::ToolImage {
                image: ToolImageSource::Inline {
                    mime: "image/png".into(),
                    data_base64: "iVBO".into(),
                }
            }
        );
        assert!(matches!(&out[1].event, Event::ItemCompleted { output, .. }
            if output.as_deref() == Some("[image]")));
    }

    fn image(id: char) -> PromptAttachment {
        PromptAttachment {
            meta: attachment::AttachmentRef {
                id: id.to_string().repeat(64),
                kind: attachment::AttachmentKind::Image,
                mime: "image/png".into(),
                width: 2,
                height: 2,
                bytes: 3,
                name: None,
                origin: attachment::Origin::User,
            },
            path: "/data/a.png".into(),
            data_base64: format!("DATA{id}"),
        }
    }

    fn first_line(actions: Vec<Action>) -> Value {
        let Some(Action::Write(lines)) = actions.into_iter().next() else {
            panic!("no write")
        };
        serde_json::from_str(&lines[0]).expect("json")
    }

    #[test]
    fn a_prompt_with_images_sends_base64_blocks_then_its_text() {
        let mut a = ClaudeAdapter::new();
        let line = first_line(
            a.encode(Command::Prompt {
                text: "what is this?".into(),
                attachments: vec![image('a'), image('b')],
            })
            .expect("encoded"),
        );
        assert_eq!(
            line["message"]["content"],
            json!([
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "DATAa"}},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "DATAb"}},
                {"type": "text", "text": "what is this?"},
            ])
        );
        // An image alone is a message; a steer carries images the same way.
        let line = first_line(
            a.encode(Command::Steer {
                text: " ".into(),
                attachments: vec![image('c')],
            })
            .expect("encoded"),
        );
        assert_eq!(line["message"]["content"].as_array().map(Vec::len), Some(1));
        // No images: the bare string, exactly as before.
        let line = first_line(a.encode(Command::prompt("hi")).expect("encoded"));
        assert_eq!(line["message"]["content"], json!("hi"));
    }

    #[test]
    fn a_ping_stream_event_is_not_unknown() {
        let mut a = ClaudeAdapter::new();
        let out = a.feed(
            &json!({"type": "stream_event", "parent_tool_use_id": null, "event": {"type": "ping"}})
                .to_string(),
        );
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn bad_and_unknown_lines_become_unknown_with_raw() {
        let mut a = ClaudeAdapter::new();
        let out = a.feed("not json {");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].event, Event::Unknown);
        assert_eq!(out[0].raw, Some(json!("not json {")));
        let out = a.feed(r#"{"type":"brand_new_frame","x":1}"#);
        assert_eq!(out[0].event, Event::Unknown);
        assert_eq!(out[0].raw, Some(json!({"type": "brand_new_frame", "x": 1})));
        assert!(a.feed("   ").is_empty());
    }

    #[test]
    fn tool_kinds() {
        assert_eq!(tool_kind("Bash"), ItemKind::Command);
        for n in ["Edit", "Write", "MultiEdit", "NotebookEdit"] {
            assert_eq!(tool_kind(n), ItemKind::FileChange);
        }
        for n in ["Read", "Glob", "Grep"] {
            assert_eq!(tool_kind(n), ItemKind::FileRead);
        }
        assert_eq!(tool_kind("WebFetch"), ItemKind::WebSearch);
        assert_eq!(tool_kind("Task"), ItemKind::Subagent);
        assert_eq!(tool_kind("Agent"), ItemKind::Subagent);
        assert_eq!(tool_kind("mcp__x__y"), ItemKind::McpTool);
        assert_eq!(tool_kind("TodoWrite"), ItemKind::Tool);
    }

    #[test]
    fn snapshot_without_stream_opens_and_closes_its_item_once() {
        let mut a = ClaudeAdapter::new();
        let frame = json!({
            "type": "assistant", "uuid": "u1", "parent_tool_use_id": "toolu_parent",
            "message": {"id": "msg_1", "model": "m", "content": [
                {"type": "text", "text": "hi"},
                {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}},
            ]},
        })
        .to_string();
        let out = a.feed(&frame);
        let kinds: Vec<&str> = out
            .iter()
            .map(|e| match &e.event {
                Event::ItemStarted { .. } => "start",
                Event::ContentSnapshot { .. } => "snap",
                Event::ItemCompleted { .. } => "done",
                Event::SubagentModel { .. } => "model",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["model", "start", "snap", "done", "start"]);
        assert!(matches!(
            &out[4].event,
            Event::ItemStarted { kind: ItemKind::Command, parent: Some(p), .. } if p == "toolu_parent"
        ));
        // A replay of the same frame is ignored.
        assert!(a.feed(&frame).is_empty());
    }

    #[test]
    fn ask_user_question_becomes_a_question() {
        let mut a = ClaudeAdapter::new();
        let frame = json!({
            "type": "control_request", "request_id": "r1",
            "request": {"subtype": "can_use_tool", "tool_name": "AskUserQuestion", "tool_use_id": "t1",
                "input": {"questions": [{"question": "Which?", "header": "Pick", "multiSelect": true,
                    "options": [{"label": "A", "description": "first"}, {"label": "B"}]}]}},
        })
        .to_string();
        let out = a.feed(&frame);
        let Event::QuestionRequested { questions, .. } = &out[0].event else {
            panic!("expected a question, got {:?}", out[0].event);
        };
        assert_eq!(questions.len(), 1);
        assert!(questions[0].multi_select);
        assert_eq!(
            questions[0].options[0].description.as_deref(),
            Some("first")
        );
        assert_eq!(out[0].request.as_deref(), Some("r1"));

        let sent = written(
            &mut a,
            Command::Answer {
                request: "r1".into(),
                answers: json!({"Which?": "A"}),
                annotations: None,
            },
        );
        assert_eq!(sent["response"]["response"]["behavior"], "allow");
        assert_eq!(
            sent["response"]["response"]["updatedInput"]["answers"],
            json!({"Which?": "A"})
        );
        assert!(sent["response"]["response"]["updatedInput"]["questions"].is_array());
        assert!(
            sent["response"]["response"]["updatedInput"]
                .get("annotations")
                .is_none(),
            "no annotations when there is neither a preview nor a note"
        );
    }

    const ASK_PREVIEW: &str = include_str!("../tests/fixtures/claude-ask-question-preview.ndjson");

    #[test]
    fn an_options_preview_is_read_whole_from_the_stream() {
        let (_, out) = replay(ASK_PREVIEW);
        let questions = out
            .iter()
            .find_map(|e| match &e.event {
                Event::QuestionRequested { questions, .. } => Some(questions),
                _ => None,
            })
            .expect("a question");
        let preview = questions[0].options[0].preview.as_deref().expect("preview");
        assert_eq!(preview.lines().count(), 20);
        assert!(preview.starts_with("Backlog outline\n"));
        assert!(preview.contains("\n  T-203  Resume after an interruption     [8]\n"));
        assert!(preview.ends_with("Review: after each epic"));
        assert_eq!(questions[0].options[1].preview, None);
    }

    #[test]
    fn an_answer_sends_annotations_only_when_there_is_something_to_say() {
        let answer = |annotations: Option<Value>| {
            let (mut a, _) = replay(ASK_PREVIEW);
            let sent = written(
                &mut a,
                Command::Answer {
                    request: "ask-1".into(),
                    answers: json!({"How should the backlog be laid out?": "By epic"}),
                    annotations,
                },
            );
            sent["response"]["response"]["updatedInput"].clone()
        };
        let q = "How should the backlog be laid out?";

        // A note, with no preview.
        let sent = answer(Some(json!({q: {"notes": "Keep it short"}})));
        assert_eq!(sent["annotations"][q]["notes"], "Keep it short");
        assert!(sent["annotations"][q].get("preview").is_none());
        assert_eq!(sent["answers"][q], "By epic");
        assert!(sent["questions"].is_array());

        // The chosen option's preview.
        let sent = answer(Some(json!({q: {"preview": "Backlog outline"}})));
        assert_eq!(sent["annotations"][q]["preview"], "Backlog outline");
        assert!(sent["annotations"][q].get("notes").is_none());

        // Neither: no `annotations` key at all, whether none or an empty map was given.
        for none in [None, Some(json!({}))] {
            assert!(answer(none).get("annotations").is_none());
        }
    }

    #[test]
    fn cancel_request_resolves_the_approval() {
        let mut a = ClaudeAdapter::new();
        a.feed(
            &json!({"type": "control_request", "request_id": "r1",
                "request": {"subtype": "can_use_tool", "tool_name": "Bash", "tool_use_id": "t1", "input": {}}})
            .to_string(),
        );
        let out =
            a.feed(&json!({"type": "control_cancel_request", "request_id": "r1"}).to_string());
        assert!(matches!(
            out[0].event,
            Event::ApprovalResolved {
                decision: Decision::Cancel
            }
        ));
        assert!(a.encode(approve(Decision::Allow, "r1")).is_err());
    }

    #[test]
    fn on_exit_closes_everything_open() {
        let mut a = ClaudeAdapter::new();
        a.feed(
            &json!({"type": "system", "subtype": "init", "model": "m", "session_id": "s"})
                .to_string(),
        );
        a.feed(
            &json!({"type": "stream_event", "parent_tool_use_id": null, "event": {"type": "message_start", "message": {"id": "m1"}}})
                .to_string(),
        );
        a.feed(
            &json!({"type": "stream_event", "parent_tool_use_id": null, "event": {"type": "content_block_start", "index": 0,
                "content_block": {"type": "tool_use", "id": "t1", "name": "Bash", "input": {}}}})
            .to_string(),
        );
        a.feed(
            &json!({"type": "control_request", "request_id": "r1",
                "request": {"subtype": "can_use_tool", "tool_name": "Bash", "tool_use_id": "t1", "input": {}}})
            .to_string(),
        );
        written(&mut a, Command::Interrupt);
        let out = a.on_exit(Some(130));
        let evs = events(&out);
        assert!(matches!(
            evs[0],
            Event::ItemCompleted {
                status: ItemStatus::Interrupted,
                ..
            }
        ));
        assert!(evs.iter().any(|e| matches!(
            e,
            Event::ApprovalResolved {
                decision: Decision::Cancel
            }
        )));
        assert!(evs.iter().any(|e| matches!(
            e,
            Event::TurnCompleted {
                state: TurnState::Interrupted,
                ..
            }
        )));
        assert!(matches!(
            evs.last(),
            Some(Event::SessionExited {
                code: Some(130),
                expected: true
            })
        ));
        // An exit nobody asked for is not expected.
        let mut b = ClaudeAdapter::new();
        assert!(matches!(
            b.on_exit(Some(1)).last().map(|e| &e.event),
            Some(Event::SessionExited {
                code: Some(1),
                expected: false
            })
        ));
    }

    fn init_frame() -> String {
        json!({"type": "system", "subtype": "init", "model": "m", "session_id": "s"}).to_string()
    }

    fn open_tool_frame() -> String {
        json!({"type": "stream_event", "parent_tool_use_id": null, "event": {"type": "content_block_start", "index": 0,
            "content_block": {"type": "tool_use", "id": "t1", "name": "Bash", "input": {}}}})
        .to_string()
    }

    #[test]
    fn result_closes_items_still_open() {
        // Failed turn: the dangling tool fails with a reason.
        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        a.feed(&open_tool_frame());
        let out = a.feed(&json!({"type": "result", "subtype": "success"}).to_string());
        assert!(matches!(
            &out[0].event,
            Event::ItemCompleted { status: ItemStatus::Failed, error: Some(e), .. }
                if e == "no result for this item"
        ));
        assert_eq!(out[0].item.as_deref(), Some("t1"));
        assert!(matches!(out[1].event, Event::TurnCompleted { .. }));
        // An exit afterwards has nothing left to close.
        assert!(!a
            .on_exit(Some(0))
            .iter()
            .any(|e| matches!(e.event, Event::ItemCompleted { .. })));

        // Interrupted turn: the item is Interrupted.
        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        a.feed(&open_tool_frame());
        written(&mut a, Command::Interrupt);
        let out = a.feed(
            &json!({"type": "result", "subtype": "error_during_execution", "is_error": true})
                .to_string(),
        );
        assert!(matches!(
            out[0].event,
            Event::ItemCompleted {
                status: ItemStatus::Interrupted,
                error: None,
                ..
            }
        ));
        assert!(matches!(
            out[1].event,
            Event::TurnCompleted {
                state: TurnState::Interrupted,
                ..
            }
        ));
    }

    // ----- sub-agents (shapes from claude 2.1.29x stream-json captures, ids shortened) -----

    fn model_frame(uuid: &str, parent: Option<&str>, model: &str) -> String {
        json!({"type": "assistant", "uuid": uuid, "parent_tool_use_id": parent,
            "message": {"id": format!("m-{uuid}"), "role": "assistant", "model": model,
                "content": [{"type": "text", "text": "working"}]}})
        .to_string()
    }

    fn reported_models(out: &[Envelope]) -> Vec<(String, String)> {
        out.iter()
            .filter_map(|e| match &e.event {
                Event::SubagentModel { model } => {
                    Some((e.item.clone().unwrap_or_default(), model.clone()))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_sub_agent_reports_its_model_once_and_again_only_on_a_change() {
        let mut a = ClaudeAdapter::new();
        a.feed(&agent_call("toolu_a", false));
        let first = a.feed(&model_frame("s1", Some("toolu_a"), "claude-haiku-5-5"));
        assert_eq!(
            reported_models(&first),
            [("toolu_a".to_owned(), "claude-haiku-5-5".to_owned())]
        );
        assert!(
            matches!(first[0].event, Event::SubagentModel { .. }),
            "before its steps"
        );
        let same = a.feed(&model_frame("s2", Some("toolu_a"), "claude-haiku-5-5"));
        assert!(
            reported_models(&same).is_empty(),
            "the same model is not repeated"
        );
        let changed = a.feed(&model_frame("s3", Some("toolu_a"), "claude-sonnet-5-5"));
        assert_eq!(
            reported_models(&changed),
            [("toolu_a".to_owned(), "claude-sonnet-5-5".to_owned())]
        );
        // The main thread's own model is the session's, not a sub-agent's.
        let main = a.feed(&model_frame("m1", None, "claude-opus-5-5"));
        assert!(reported_models(&main).is_empty());
    }

    #[test]
    fn a_replayed_sub_agent_frame_never_brings_back_an_older_model() {
        let mut a = ClaudeAdapter::new();
        a.feed(&agent_call("toolu_a", false));
        let first = model_frame("s1", Some("toolu_a"), "claude-haiku-5-5");
        let mut reported = reported_models(&a.feed(&first));
        reported.extend(reported_models(&a.feed(&model_frame(
            "s2",
            Some("toolu_a"),
            "claude-sonnet-5-5",
        ))));
        reported.extend(reported_models(&a.feed(&first)));
        assert_eq!(
            reported,
            [
                ("toolu_a".to_owned(), "claude-haiku-5-5".to_owned()),
                ("toolu_a".to_owned(), "claude-sonnet-5-5".to_owned()),
            ],
            "the replay of s1 reports nothing"
        );
    }

    #[test]
    fn uuid_less_sub_agent_frames_each_report_their_own_model() {
        let frame = |parent: &str, model: Option<&str>| {
            let mut message = json!({"id": format!("m-{parent}"), "role": "assistant",
                "content": [{"type": "text", "text": "working"}]});
            if let Some(model) = model {
                message["model"] = json!(model);
            }
            json!({"type": "assistant", "parent_tool_use_id": parent, "message": message})
                .to_string()
        };
        let mut a = ClaudeAdapter::new();
        a.feed(&agent_call("toolu_a", false));
        a.feed(&agent_call("toolu_b", false));
        let mut reported = reported_models(&a.feed(&frame("toolu_a", Some("claude-haiku-5-5"))));
        reported.extend(reported_models(&a.feed(&frame("toolu_b", None))));
        reported.extend(reported_models(
            &a.feed(&frame("toolu_b", Some("claude-sonnet-5-5"))),
        ));
        reported.extend(reported_models(
            &a.feed(&frame("toolu_a", Some("claude-haiku-5-5"))),
        ));
        assert_eq!(
            reported,
            [
                ("toolu_a".to_owned(), "claude-haiku-5-5".to_owned()),
                ("toolu_b".to_owned(), "claude-sonnet-5-5".to_owned()),
            ],
            "each sub-agent reports once; a frame without a model blocks nothing"
        );
    }

    #[test]
    fn a_synthetic_or_blank_model_is_not_reported() {
        let mut a = ClaudeAdapter::new();
        a.feed(&agent_call("toolu_a", false));
        let synthetic = a.feed(&model_frame("s1", Some("toolu_a"), "<synthetic>"));
        assert!(reported_models(&synthetic).is_empty());
        let blank = a.feed(&model_frame("s2", Some("toolu_a"), " "));
        assert!(reported_models(&blank).is_empty());
    }

    #[test]
    fn a_nested_sub_agent_reports_its_model_on_its_own_item() {
        let mut a = ClaudeAdapter::new();
        a.feed(&agent_call("toolu_outer", false));
        let inner_call = json!({"type": "assistant", "uuid": "u-inner",
            "parent_tool_use_id": "toolu_outer",
            "message": {"id": "m-inner", "role": "assistant", "model": "claude-sonnet-5-5",
                "content": [{"type": "tool_use", "id": "toolu_inner", "name": "Agent",
                    "input": {"description": "Inner", "prompt": "p"}}]}})
        .to_string();
        let out = a.feed(&inner_call);
        assert_eq!(
            reported_models(&out),
            [("toolu_outer".to_owned(), "claude-sonnet-5-5".to_owned())]
        );
        let out = a.feed(&model_frame("i1", Some("toolu_inner"), "claude-haiku-5-5"));
        assert_eq!(
            reported_models(&out),
            [("toolu_inner".to_owned(), "claude-haiku-5-5".to_owned())]
        );
    }

    #[test]
    fn a_sub_agent_result_reports_its_resolved_model() {
        let mut a = ClaudeAdapter::new();
        a.feed(&agent_call("toolu_a", false));
        let result = json!({"type": "user", "uuid": "r-a", "parent_tool_use_id": null,
            "message": {"role": "user", "content": [{"type": "tool_result",
                "tool_use_id": "toolu_a", "content": [{"type": "text", "text": "OK"}]}]},
            "tool_use_result": {"status": "completed", "agentId": "ag1",
                "resolvedModel": "claude-haiku-5-5"}})
        .to_string();
        let out = a.feed(&result);
        assert_eq!(
            reported_models(&out),
            [("toolu_a".to_owned(), "claude-haiku-5-5".to_owned())]
        );
        assert!(
            matches!(
                out.last().map(|e| &e.event),
                Some(Event::ItemCompleted { .. })
            ),
            "the card still completes"
        );
        // Its messages already named that model: a later result does not repeat it.
        let mut b = ClaudeAdapter::new();
        b.feed(&agent_call("toolu_a", false));
        b.feed(&model_frame("s1", Some("toolu_a"), "claude-haiku-5-5"));
        assert!(reported_models(&b.feed(&result)).is_empty());
    }

    fn agent_call(id: &str, background: bool) -> String {
        json!({"type": "assistant", "uuid": format!("u-{id}"), "parent_tool_use_id": null,
            "message": {"id": format!("m-{id}"), "role": "assistant", "content": [
                {"type": "tool_use", "id": id, "name": "Agent", "input": {
                    "description": "Test agent", "prompt": "Reply with the single word OK.",
                    "subagent_type": "general-purpose", "run_in_background": background}}]}})
        .to_string()
    }

    fn task_started(task: &str, tool: &str, background: bool) -> String {
        json!({"type": "system", "subtype": "task_started", "task_id": task, "run_id": "r1",
            "tool_use_id": tool, "description": "Test agent", "subagent_type": "general-purpose",
            "is_backgrounded": background, "spawn_depth": 1, "task_type": "local_agent"})
        .to_string()
    }

    fn tasks_changed(tasks: &[&str]) -> String {
        let tasks: Vec<Value> = tasks
            .iter()
            .map(|t| {
                json!({"task_id": t, "run_id": "r1", "task_type": "local_agent",
                            "description": "Test agent"})
            })
            .collect();
        json!({"type": "system", "subtype": "background_tasks_changed", "tasks": tasks}).to_string()
    }

    fn async_launched(tool: &str) -> String {
        json!({"type": "user", "uuid": format!("r-{tool}"), "parent_tool_use_id": null,
            "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": tool,
                "content": [{"type": "text", "text": "Async agent launched successfully. (This tool result is internal metadata.)"}]}]},
            "tool_use_result": {"isAsync": true, "status": "async_launched", "agentId": "ag1",
                "description": "Test agent"}})
        .to_string()
    }

    fn text_frame(uuid: &str, parent: Option<&str>, text: &str) -> String {
        json!({"type": "assistant", "uuid": uuid, "parent_tool_use_id": parent,
            "message": {"id": format!("m-{uuid}"), "role": "assistant",
                "content": [{"type": "text", "text": text}]}})
        .to_string()
    }

    fn task_notification(task: &str, tool: &str, status: &str, summary: &str) -> String {
        json!({"type": "system", "subtype": "task_notification", "task_id": task, "run_id": "r1",
            "tool_use_id": tool, "status": status, "output_file": "/tmp/t/tasks/x.output",
            "summary": summary})
        .to_string()
    }

    fn task_updated(task: &str) -> String {
        json!({"type": "system", "subtype": "task_updated", "task_id": task, "run_id": "r1",
            "patch": {"status": "completed", "end_time": 1}})
        .to_string()
    }

    fn completions<'a>(out: &'a [Envelope], id: &str) -> Vec<&'a Event> {
        out.iter()
            .filter(|e| {
                e.item.as_deref() == Some(id) && matches!(e.event, Event::ItemCompleted { .. })
            })
            .map(|e| &e.event)
            .collect()
    }

    fn count(out: &[Envelope], f: impl Fn(&Event) -> bool) -> usize {
        out.iter().filter(|e| f(&e.event)).count()
    }

    fn task_lists(out: &[Envelope]) -> Vec<Vec<BackgroundTask>> {
        out.iter()
            .filter_map(|e| match &e.event {
                Event::BackgroundTasks { tasks } => Some(tasks.clone()),
                _ => None,
            })
            .collect()
    }

    /// A backgrounded sub-agent known only from `task_started` or its launch result (Claude sent
    /// no `background_tasks_changed` for it) still counts as a running task until its
    /// notification, so a delegated worker with one is never paused as idle; one the task list
    /// does carry is counted once.
    #[test]
    fn a_backgrounded_sub_agent_the_task_list_lacks_is_still_a_running_task() {
        let ids = |out: &[Envelope]| task_lists(out).last().map(|l| l.len());
        // Known from `task_started` alone.
        let mut a = ClaudeAdapter::new();
        a.feed(&agent_call("toolu_bg", true));
        let out = a.feed(&task_started("t1", "toolu_bg", true));
        assert_eq!(ids(&out), Some(1), "{out:?}");
        let out = a.feed(&task_notification("t1", "toolu_bg", "completed", "OK"));
        assert_eq!(ids(&out), Some(0), "{out:?}");

        // Known from the launch result alone.
        let mut a = ClaudeAdapter::new();
        a.feed(&agent_call("toolu_bg", true));
        let out = a.feed(&async_launched("toolu_bg"));
        assert_eq!(ids(&out), Some(1), "{out:?}");
        let out = a.feed(&task_notification("t1", "toolu_bg", "completed", "OK"));
        assert_eq!(ids(&out), Some(0), "{out:?}");

        // Listed by Claude too: one task, not two, and none left once it ends.
        let mut a = ClaudeAdapter::new();
        a.feed(&agent_call("toolu_bg", true));
        a.feed(&tasks_changed(&["t1"]));
        let out = a.feed(&task_started("t1", "toolu_bg", true));
        assert_eq!(ids(&out), Some(1), "{out:?}");
        let out = a.feed(&task_notification("t1", "toolu_bg", "completed", "OK"));
        let out2 = a.feed(&tasks_changed(&[]));
        assert_eq!(
            task_lists(&out)
                .into_iter()
                .chain(task_lists(&out2))
                .last()
                .map(|l| l.len()),
            Some(0)
        );
        // The process ending empties whatever was announced.
        let mut a = ClaudeAdapter::new();
        a.feed(&agent_call("toolu_bg", true));
        a.feed(&task_started("t1", "toolu_bg", true));
        assert_eq!(ids(&a.on_exit(Some(1))), Some(0));
    }

    /// Claude Code 2.1.346 in a trusted folder, headless: an `Agent` call with `isolation:
    /// "remote"` is accepted and runs as a local sub-agent (`task_type: local_agent`, spawned
    /// and completed once in the stats), so its tool calls reach `can_use_tool`. The adapter reads
    /// that start as an ordinary local sub-agent. The delegated-worker gate's safety rests on this
    /// (and on the input check in `authority::decide` for a CLI that behaves otherwise).
    #[test]
    fn a_remote_isolation_call_is_read_as_a_local_sub_agent() {
        let rec: Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/real/claude/subagent-isolation-remote-runs-locally.json"
        ))
        .expect("fixture");
        assert_eq!(
            rec["call"]["message"]["content"][0]["input"]["isolation"],
            "remote"
        );
        assert_eq!(
            rec["subagent_stats"]["spawned"],
            rec["subagent_stats"]["completed"]
        );
        let mut a = ClaudeAdapter::new();
        let started = a.feed(&rec["call"].to_string());
        assert!(
            started.iter().any(|e| matches!(
                &e.event,
                Event::ItemStarted {
                    kind: ItemKind::Subagent,
                    ..
                }
            )),
            "{started:?}"
        );
        let out = a.feed(&rec["task_started"].to_string());
        assert!(
            matches!(
                task_lists(&out).last().map(Vec::as_slice),
                Some([t]) if t.kind == BackgroundTaskKind::Agent
                    && t.tool_use_id.as_deref() == Some("toolu_REMOTE_CALL")
            ),
            "{out:?}"
        );
    }

    /// The command list a frame announced, as (name, kind), if it announced one.
    fn announced(out: &[Envelope]) -> Option<Vec<(String, AgentCommandKind)>> {
        out.iter().find_map(|e| match &e.event {
            Event::CommandsChanged { commands } => {
                Some(commands.iter().map(|c| (c.name.clone(), c.kind)).collect())
            }
            _ => None,
        })
    }

    #[test]
    fn init_announces_the_command_list_only_when_it_changed() {
        use AgentCommandKind::{Command as C, Skill as S, TerminalOnly as T};
        let init = |slash: &[&str], skills: &[&str], terminal: &[&str]| {
            json!({"type": "system", "subtype": "init", "model": "m", "session_id": "s",
                   "slash_commands": slash, "skills": skills,
                   "terminal_slash_commands": terminal})
            .to_string()
        };
        let named = |list: &[(&str, AgentCommandKind)]| {
            Some(
                list.iter()
                    .map(|(n, k)| ((*n).to_owned(), *k))
                    .collect::<Vec<_>>(),
            )
        };
        let mut a = ClaudeAdapter::new();
        // The first init always announces; a terminal-only command is never a plain one.
        assert_eq!(
            announced(&a.feed(&init(&["a", "s", "t"], &["s"], &["t"]))),
            named(&[("a", C), ("s", S), ("t", T)])
        );
        // The same again: nothing to announce.
        assert_eq!(
            announced(&a.feed(&init(&["a", "s", "t"], &["s"], &["t"]))),
            None
        );
        // A new command, a skill change, or a terminal-only change each announce.
        assert_eq!(
            announced(&a.feed(&init(&["a", "b", "s", "t"], &["s"], &["t"]))),
            named(&[("a", C), ("b", C), ("s", S), ("t", T)])
        );
        assert_eq!(
            announced(&a.feed(&init(&["a", "b", "s", "t"], &[], &["t"]))),
            named(&[("a", C), ("b", C), ("s", C), ("t", T)])
        );
        assert_eq!(
            announced(&a.feed(&init(&["a", "b", "s", "t"], &[], &["t", "b"]))),
            named(&[("a", C), ("s", C), ("t", T), ("b", T)])
        );

        // Once the rich list has come, init only takes back what became terminal-only.
        let mut a = ClaudeAdapter::new();
        a.feed(&init(&[], &[], &[]));
        a.feed(
            &json!({"type": "system", "subtype": "commands_changed", "commands": [
                {"name": "review", "description": "Review"}, {"name": "login"}]})
            .to_string(),
        );
        assert_eq!(
            announced(&a.feed(&init(&["ignored"], &[], &["login"]))),
            named(&[("review", C), ("login", T)])
        );
    }

    /// The tool id each task in the newest task list carries.
    fn listed_tools(out: &[Envelope]) -> Vec<(String, Option<String>)> {
        task_lists(out)
            .last()
            .map(|tasks| {
                tasks
                    .iter()
                    .map(|t| (t.id.clone(), t.tool_use_id.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn task_started_of(task: &str, tool: &str, task_type: &str) -> String {
        json!({"type": "system", "subtype": "task_started", "task_id": task, "run_id": "r1",
            "tool_use_id": tool, "description": "Test", "is_backgrounded": true,
            "task_type": task_type})
        .to_string()
    }

    fn child_call(parent: &str, child: &str) -> String {
        json!({"type": "assistant", "uuid": format!("u-{child}"), "parent_tool_use_id": parent,
            "message": {"id": format!("m-{child}"), "role": "assistant", "content": [
                {"type": "tool_use", "id": child, "name": "Read", "input": {"file_path": "/x"}}]}})
        .to_string()
    }

    #[test]
    fn a_backgrounded_shell_command_completes_on_its_own_result() {
        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        let call = json!({"type": "assistant", "uuid": "u-sh", "parent_tool_use_id": null,
            "message": {"id": "m-sh", "role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_sh", "name": "Bash",
                 "input": {"command": "sleep 9", "run_in_background": true}}]}});
        a.feed(&call.to_string());
        a.feed(&task_started_of("sh1", "toolu_sh", "local_bash"));
        let result = json!({"type": "user", "uuid": "r-sh", "parent_tool_use_id": null,
            "message": {"role": "user", "content": [{"type": "tool_result",
                "tool_use_id": "toolu_sh", "content": "Command running in background"}]}});
        let out = a.feed(&result.to_string());
        // Unlike a background sub-agent, its "running in background" result is its answer.
        assert_eq!(completions(&out, "toolu_sh").len(), 1, "{out:?}");
    }

    #[test]
    fn a_task_keeps_the_first_tool_it_was_started_by() {
        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        a.feed(&tasks_changed(&["t1"]));
        let first = a.feed(&task_started("t1", "toolu_a", true));
        assert_eq!(
            listed_tools(&first),
            [("t1".to_owned(), Some("toolu_a".to_owned()))]
        );
        let again = a.feed(&task_started("t1", "toolu_b", true));
        assert!(task_lists(&again).is_empty(), "no second list: {again:?}");
    }

    #[test]
    fn a_tool_id_outlives_an_unlisted_task_but_not_a_listed_one_that_ended() {
        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        // Started before any list names it: kept through lists without it, including one that
        // arrives while other tasks are already listed.
        a.feed(&task_started("t1", "toolu_1", true));
        a.feed(&tasks_changed(&["other"]));
        a.feed(&tasks_changed(&["other"]));
        let out = a.feed(&tasks_changed(&["other", "t1"]));
        assert_eq!(
            listed_tools(&out),
            [
                ("other".to_owned(), None),
                ("t1".to_owned(), Some("toolu_1".to_owned()))
            ]
        );
        // Listed, then gone from the list: forgotten, so a reused id starts bare.
        a.feed(&tasks_changed(&["other"]));
        let out = a.feed(&tasks_changed(&["other", "t1"]));
        assert_eq!(listed_tools(&out)[1], ("t1".to_owned(), None));
    }

    #[test]
    fn a_notification_forgets_only_a_task_no_list_still_shows() {
        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        // Never listed, then finished: its tool id goes.
        a.feed(&task_started("t2", "toolu_2", true));
        a.feed(&task_notification("t2", "toolu_2", "completed", "done"));
        // Still listed when its notification came: kept.
        a.feed(&tasks_changed(&["t3"]));
        a.feed(&task_started("t3", "toolu_3", true));
        a.feed(&task_notification("t3", "toolu_3", "completed", "done"));
        let out = a.feed(&tasks_changed(&["t2", "t3"]));
        assert_eq!(
            listed_tools(&out),
            [
                ("t2".to_owned(), None),
                ("t3".to_owned(), Some("toolu_3".to_owned()))
            ]
        );
    }

    #[test]
    fn each_finished_sub_agent_interrupts_only_its_own_open_children() {
        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        for (agent, task, child) in [("toolu_x", "tx", "child_x"), ("toolu_y", "ty", "child_y")] {
            a.feed(&agent_call(agent, true));
            a.feed(&task_started(task, agent, true));
            a.feed(&async_launched(agent));
            a.feed(&child_call(agent, child));
        }
        let out = a.feed(&task_notification("tx", "toolu_x", "completed", "X"));
        assert_eq!(completions(&out, "child_x").len(), 1, "{out:?}");
        assert!(completions(&out, "child_y").is_empty(), "{out:?}");
        // Y's child is still Y's after X finished.
        let out = a.feed(&task_notification("ty", "toolu_y", "completed", "Y"));
        assert!(
            matches!(
                completions(&out, "child_y").as_slice(),
                [Event::ItemCompleted {
                    status: ItemStatus::Interrupted,
                    ..
                }]
            ),
            "{out:?}"
        );
    }

    #[test]
    fn a_background_sub_agent_runs_past_its_launch_result_and_the_turn_end() {
        let mut a = ClaudeAdapter::new();
        let mut out = Vec::new();
        let mut feed = |a: &mut ClaudeAdapter, line: String| {
            let envs = a.feed(&line);
            out.extend(envs);
            out.clone()
        };
        feed(&mut a, init_frame());
        feed(&mut a, agent_call("toolu_bg", true));
        feed(&mut a, tasks_changed(&["task1"]));
        feed(&mut a, task_started("task1", "toolu_bg", true));
        // The immediate "launched" result does not complete it.
        let so_far = feed(&mut a, async_launched("toolu_bg"));
        assert!(completions(&so_far, "toolu_bg").is_empty(), "{so_far:?}");
        feed(
            &mut a,
            text_frame("main1", None, "Agent launched in the background."),
        );
        // The sub-agent's own tool call nests under it.
        let child = json!({"type": "assistant", "uuid": "sub1", "parent_tool_use_id": "toolu_bg",
            "message": {"id": "m-sub1", "role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_child", "name": "Read", "input": {"file_path": "/x"}}]}});
        let so_far = feed(&mut a, child.to_string());
        assert!(so_far.iter().any(|e| e.item.as_deref() == Some("toolu_child")
            && matches!(&e.event, Event::ItemStarted { parent: Some(p), .. } if p == "toolu_bg")));
        // The parent turn ends: neither the sub-agent nor its open child is settled.
        let so_far = feed(
            &mut a,
            json!({"type": "result", "subtype": "success"}).to_string(),
        );
        assert!(completions(&so_far, "toolu_bg").is_empty(), "{so_far:?}");
        assert!(completions(&so_far, "toolu_child").is_empty(), "{so_far:?}");
        let child_result = json!({"type": "user", "uuid": "sub2", "parent_tool_use_id": "toolu_bg",
            "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_child", "content": "x"}]}});
        feed(&mut a, child_result.to_string());
        feed(&mut a, text_frame("sub3", Some("toolu_bg"), "OK"));
        feed(&mut a, task_updated("task1"));
        let so_far = feed(
            &mut a,
            task_notification("task1", "toolu_bg", "completed", "OK"),
        );
        assert!(matches!(
            completions(&so_far, "toolu_bg").as_slice(),
            [Event::ItemCompleted { status: ItemStatus::Completed, output: Some(o), error: None }]
                if o == "OK"
        ));
        feed(&mut a, tasks_changed(&[]));
        // Claude then runs a turn of its own about the notification.
        feed(&mut a, init_frame());
        feed(&mut a, text_frame("main2", None, "DONE"));
        let out = feed(
            &mut a,
            json!({"type": "result", "subtype": "success",
                   "origin": {"kind": "task-notification", "producer": "session-task"}})
            .to_string(),
        );

        assert_eq!(count(&out, |e| *e == Event::Unknown), 0, "{out:?}");
        assert_eq!(
            count(&out, |e| matches!(e, Event::SessionStarted { .. })),
            1
        );
        assert_eq!(count(&out, |e| matches!(e, Event::TurnStarted { .. })), 2);
        assert_eq!(count(&out, |e| matches!(e, Event::TurnCompleted { .. })), 2);
        assert_eq!(completions(&out, "toolu_bg").len(), 1);
        assert!(matches!(
            completions(&out, "toolu_child").as_slice(),
            [Event::ItemCompleted {
                status: ItemStatus::Completed,
                ..
            }]
        ));
        // The task list: shown, then given its tool call by task_started, then empty.
        let lists = task_lists(&out);
        assert_eq!(lists.len(), 3, "{lists:?}");
        assert_eq!(lists[0].len(), 1);
        assert_eq!(lists[0][0].id, "task1");
        assert_eq!(lists[0][0].kind, BackgroundTaskKind::Agent);
        assert_eq!(lists[0][0].description.as_deref(), Some("Test agent"));
        assert_eq!(lists[1][0].tool_use_id.as_deref(), Some("toolu_bg"));
        assert!(lists[2].is_empty());
    }

    #[test]
    fn print_mode_flushing_both_results_at_the_end_ends_one_turn() {
        // The recorded `-p` order: the second turn's init arrives before the first result, and
        // both results come last.
        let mut a = ClaudeAdapter::new();
        let mut out = Vec::new();
        for line in [
            init_frame(),
            agent_call("toolu_bg", true),
            tasks_changed(&["task1"]),
            task_started("task1", "toolu_bg", true),
            async_launched("toolu_bg"),
            text_frame("sub1", Some("toolu_bg"), "OK"),
            task_notification("task1", "toolu_bg", "completed", "OK"),
            tasks_changed(&[]),
            init_frame(),
            text_frame("main2", None, "DONE"),
            json!({"type": "result", "subtype": "success"}).to_string(),
            json!({"type": "result", "subtype": "success",
                   "origin": {"kind": "task-notification"}})
            .to_string(),
        ] {
            out.extend(a.feed(&line));
        }
        assert_eq!(count(&out, |e| *e == Event::Unknown), 0);
        assert_eq!(
            count(&out, |e| matches!(e, Event::SessionStarted { .. })),
            1
        );
        assert_eq!(count(&out, |e| matches!(e, Event::TurnCompleted { .. })), 1);
        assert!(matches!(
            out.last().map(|e| &e.event),
            Some(Event::TurnCompleted {
                state: TurnState::Completed,
                ..
            })
        ));
        assert!(matches!(
            completions(&out, "toolu_bg").as_slice(),
            [Event::ItemCompleted { status: ItemStatus::Completed, output: Some(o), .. }] if o == "OK"
        ));
    }

    #[test]
    fn a_foreground_sub_agent_completes_on_its_tool_result_with_no_unknowns() {
        let mut a = ClaudeAdapter::new();
        let mut out = Vec::new();
        let prompt = json!({"type": "user", "uuid": "p1", "parent_tool_use_id": "toolu_fg",
            "agent_id": "ag1", "subagent_type": "general-purpose", "task_description": "Test agent",
            "message": {"role": "user", "content": [{"type": "text", "text": "Reply with the single word OK."}]}});
        let result = json!({"type": "user", "uuid": "r1", "parent_tool_use_id": null,
            "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_fg",
                "content": [{"type": "text", "text": "[Subagent hand-back] OK"}]}]},
            "tool_use_result": {"status": "completed", "agentId": "ag1"}});
        let mut notified_at = 0;
        for line in [
            init_frame(),
            agent_call("toolu_fg", false),
            task_started("task1", "toolu_fg", false),
            prompt.to_string(),
            task_updated("task1"),
            task_notification("task1", "toolu_fg", "completed", "OK"),
            result.to_string(),
            json!({"type": "result", "subtype": "success"}).to_string(),
        ] {
            if line.contains("task_notification") {
                notified_at = out.len();
            }
            out.extend(a.feed(&line));
        }
        assert_eq!(count(&out, |e| *e == Event::Unknown), 0, "{out:?}");
        assert!(task_lists(&out).is_empty());
        let done: Vec<usize> = out
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                e.item.as_deref() == Some("toolu_fg")
                    && matches!(e.event, Event::ItemCompleted { .. })
            })
            .map(|(i, _)| i)
            .collect();
        assert_eq!(done.len(), 1);
        // The notification itself adds nothing; the tool result after it completes the card.
        assert!(done[0] >= notified_at, "completed by its tool result");
        assert!(matches!(
            &out[done[0]].event,
            Event::ItemCompleted { status: ItemStatus::Completed, output: Some(o), .. }
                if o.contains("OK")
        ));
    }

    #[test]
    fn background_task_statuses_and_exit() {
        assert_eq!(task_status("completed"), ItemStatus::Completed);
        assert_eq!(task_status("failed"), ItemStatus::Failed);
        assert_eq!(task_status("killed"), ItemStatus::Interrupted);
        assert_eq!(task_status("stopped"), ItemStatus::Interrupted);

        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        a.feed(&agent_call("toolu_bg", true));
        a.feed(&task_started("task1", "toolu_bg", true));
        a.feed(&async_launched("toolu_bg"));
        let out = a.feed(&task_notification("task1", "toolu_bg", "failed", "boom"));
        // The card fails, and the sub-agent no longer counts as a running task.
        assert!(matches!(
            out.as_slice(),
            [e, t] if matches!(&e.event, Event::ItemCompleted { status: ItemStatus::Failed, error: Some(m), .. } if m == "boom")
                && matches!(&t.event, Event::BackgroundTasks { tasks } if tasks.is_empty())
        ));

        // Still running when the process exits: interrupted, and the task list empties.
        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        a.feed(&agent_call("toolu_bg", true));
        a.feed(&tasks_changed(&["task1"]));
        a.feed(&task_started("task1", "toolu_bg", true));
        a.feed(&async_launched("toolu_bg"));
        a.feed(&json!({"type": "result", "subtype": "success"}).to_string());
        let out = a.on_exit(Some(0));
        assert!(matches!(
            completions(&out, "toolu_bg").as_slice(),
            [Event::ItemCompleted {
                status: ItemStatus::Interrupted,
                ..
            }]
        ));
        assert_eq!(task_lists(&out), vec![Vec::new()]);
    }

    fn send_message(id: &str, to: &str) -> String {
        json!({"type": "assistant", "uuid": format!("u-{id}"), "parent_tool_use_id": null,
            "message": {"id": format!("m-{id}"), "role": "assistant", "content": [
                {"type": "tool_use", "id": id, "name": "SendMessage",
                 "input": {"to": to, "message": "Go on."}}]}})
        .to_string()
    }

    fn send_message_result(id: &str, agent: &str) -> String {
        json!({"type": "user", "uuid": format!("r-{id}"), "parent_tool_use_id": null,
            "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": id,
                "content": [{"type": "text", "text": "Message sent."}]}]},
            "tool_use_result": {"success": true, "message": "Message sent.",
                "resumedAgentId": agent, "revivedAgentId": agent, "pin": false}})
        .to_string()
    }

    /// The `ItemStarted` envelopes for `id`, as their kinds.
    fn starts(out: &[Envelope], id: &str) -> Vec<ItemKind> {
        out.iter()
            .filter(|e| e.item.as_deref() == Some(id))
            .filter_map(|e| match &e.event {
                Event::ItemStarted { kind, .. } => Some(*kind),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_continued_sub_agent_runs_again_on_its_first_card() {
        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        a.feed(&agent_call("toolu_a", true));
        a.feed(&task_started("ag1", "toolu_a", true));
        a.feed(&async_launched("toolu_a"));
        a.feed(&json!({"type": "result", "subtype": "success"}).to_string());
        let out = a.feed(&task_notification("ag1", "toolu_a", "completed", "first"));
        assert_eq!(completions(&out, "toolu_a").len(), 1, "{out:?}");
        a.feed(&tasks_changed(&[]));

        // The root continues it in a turn of its own.
        a.feed(&init_frame());
        a.feed(&send_message("toolu_s", "ag1"));
        let out = a.feed(&task_started("ag1", "toolu_s", true));
        assert_eq!(starts(&out, "toolu_a"), [ItemKind::Subagent], "{out:?}");
        assert!(starts(&out, "toolu_s").is_empty(), "{out:?}");
        let out = a.feed(&tasks_changed(&["ag1"]));
        assert_eq!(
            listed_tools(&out),
            [("ag1".to_owned(), Some("toolu_a".to_owned()))]
        );
        // The SendMessage call completes on its own result, as a plain tool.
        let out = a.feed(&send_message_result("toolu_s", "ag1"));
        assert_eq!(completions(&out, "toolu_s").len(), 1, "{out:?}");
        // The resumed run's steps nest under the original call and outlive the root's turn.
        a.feed(&child_call("toolu_a", "child_1"));
        let out = a.feed(&model_frame("c-1", Some("toolu_a"), "claude-haiku-5-5"));
        assert_eq!(
            reported_models(&out),
            [("toolu_a".to_owned(), "claude-haiku-5-5".to_owned())]
        );
        let out = a.feed(&json!({"type": "result", "subtype": "success"}).to_string());
        assert!(completions(&out, "toolu_a").is_empty(), "{out:?}");
        assert!(completions(&out, "child_1").is_empty(), "{out:?}");
        // The notification names the SendMessage call; the original card finishes.
        let out = a.feed(&task_notification("ag1", "toolu_s", "completed", "second"));
        assert!(
            matches!(
                completions(&out, "toolu_a").as_slice(),
                [Event::ItemCompleted { status: ItemStatus::Completed, output: Some(o), .. }]
                    if o == "second"
            ),
            "{out:?}"
        );
        assert_eq!(completions(&out, "child_1").len(), 1, "{out:?}");
        assert!(completions(&out, "toolu_s").is_empty(), "{out:?}");
        // A repeated notification is a no-op.
        assert!(a
            .feed(&task_notification("ag1", "toolu_s", "completed", "second"))
            .is_empty());
        // A start sent again after the notification runs it again, until its notification.
        let out = a.feed(&task_started("ag1", "toolu_s", true));
        assert_eq!(starts(&out, "toolu_a"), [ItemKind::Subagent], "{out:?}");
        let out = a.feed(&task_notification("ag1", "toolu_s", "completed", "third"));
        assert_eq!(completions(&out, "toolu_a").len(), 1, "{out:?}");
        assert!(completions(&out, "toolu_s").is_empty(), "{out:?}");
        assert_eq!(count(&out, |e| *e == Event::Unknown), 0);
    }

    #[test]
    fn a_sub_agent_restarted_under_its_own_call_reopens_it() {
        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        a.feed(&agent_call("toolu_a", true));
        // Only the launch result names it: that is enough to know its card.
        a.feed(&async_launched("toolu_a"));
        a.feed(&task_notification("ag1", "toolu_a", "completed", "first"));
        let out = a.feed(&task_started("ag1", "toolu_a", true));
        assert_eq!(starts(&out, "toolu_a"), [ItemKind::Subagent], "{out:?}");
        let out = a.feed(&task_notification("ag1", "toolu_a", "completed", "again"));
        assert_eq!(completions(&out, "toolu_a").len(), 1, "{out:?}");
    }

    #[test]
    fn a_continued_sub_agent_keeps_its_card_across_a_restart() {
        // A mode or model restart resumes the same session in a new process: a sub-agent it
        // continues still runs on its first card.
        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        a.feed(&agent_call("toolu_a", true));
        a.feed(&task_started("ag1", "toolu_a", true));
        a.feed(&async_launched("toolu_a"));
        a.on_exit(None);

        a.feed(&init_frame());
        a.feed(&send_message("toolu_s", "ag1"));
        let out = a.feed(&task_started("ag1", "toolu_s", true));
        assert_eq!(starts(&out, "toolu_a"), [ItemKind::Subagent], "{out:?}");
        assert!(starts(&out, "toolu_s").is_empty(), "{out:?}");
        let out = a.feed(&tasks_changed(&["ag1"]));
        assert_eq!(
            listed_tools(&out),
            [("ag1".to_owned(), Some("toolu_a".to_owned()))]
        );
        let out = a.feed(&task_notification("ag1", "toolu_s", "completed", "OK"));
        assert_eq!(completions(&out, "toolu_a").len(), 1, "{out:?}");
    }

    #[test]
    fn a_task_whose_call_was_never_seen_runs_on_the_call_that_continued_it() {
        // A continuation from a new app run: the SendMessage call becomes the sub-agent's card.
        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        a.feed(&send_message("toolu_s", "ag1"));
        let out = a.feed(&task_started("ag1", "toolu_s", true));
        assert_eq!(starts(&out, "toolu_s"), [ItemKind::Subagent], "{out:?}");
        let out = a.feed(&tasks_changed(&["ag1"]));
        assert_eq!(
            listed_tools(&out),
            [("ag1".to_owned(), Some("toolu_s".to_owned()))]
        );
        assert!(a.feed(&send_message_result("toolu_s", "ag1")).is_empty());
        // Said once: a second start under the same call starts nothing more.
        assert!(starts(&a.feed(&task_started("ag1", "toolu_s", true)), "toolu_s").is_empty());
        let out = a.feed(&task_notification("ag1", "toolu_s", "completed", "OK"));
        assert_eq!(completions(&out, "toolu_s").len(), 1, "{out:?}");
        // A first start under an Agent call does not start its card again.
        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        a.feed(&agent_call("toolu_a", true));
        let out = a.feed(&task_started("ag2", "toolu_a", true));
        assert!(starts(&out, "toolu_a").is_empty(), "{out:?}");
        // A task first started under a call that is not open is not remembered either.
        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        a.feed(&task_started("t1", "toolu_x", true));
        let out = a.feed(&task_started("t1", "toolu_y", true));
        assert!(
            !out.iter()
                .any(|e| matches!(e.event, Event::ItemStarted { .. })),
            "{out:?}"
        );
    }

    #[test]
    fn a_background_shell_task_is_not_taken_for_a_sub_agent() {
        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        let call = json!({"type": "assistant", "uuid": "u-sh", "parent_tool_use_id": null,
            "message": {"id": "m-sh", "role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_sh", "name": "Bash",
                 "input": {"command": "sleep 9", "run_in_background": true}}]}});
        a.feed(&call.to_string());
        a.feed(&task_started_of("sh1", "toolu_sh", "local_bash"));
        let result = json!({"type": "user", "uuid": "r-sh", "parent_tool_use_id": null,
            "message": {"role": "user", "content": [{"type": "tool_result",
                "tool_use_id": "toolu_sh", "content": "Command running in background"}]}});
        assert_eq!(
            completions(&a.feed(&result.to_string()), "toolu_sh").len(),
            1
        );
        // Started again: still not a sub-agent card, and its notification completes nothing.
        let out = a.feed(&task_started_of("sh1", "toolu_sh", "local_bash"));
        assert!(starts(&out, "toolu_sh").is_empty(), "{out:?}");
        assert!(a
            .feed(&task_notification("sh1", "toolu_sh", "completed", "done"))
            .is_empty());
    }

    #[test]
    fn a_backgrounded_shell_launch_of_an_agent_is_listed_as_that_sub_agent() {
        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        let call = json!({"type": "assistant", "uuid": "u-xa", "parent_tool_use_id": null,
            "message": {"id": "m-xa", "role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_xa", "name": "Bash",
                 "input": {"command": "cross-agent codex -m gpt-6.1-sol \"Review the diff\"",
                           "run_in_background": true}}]}});
        a.feed(&call.to_string());
        let list = |task: &str, tool: Option<&str>| -> Vec<BackgroundTask> {
            vec![BackgroundTask {
                id: task.to_owned(),
                kind: BackgroundTaskKind::Shell,
                description: Some("2026-10-29T15:27:20 INFO cross-agent | delegate".to_owned()),
                tool_use_id: tool.map(str::to_owned),
            }]
        };
        let changed = json!({"type": "system", "subtype": "background_tasks_changed",
            "tasks": [{"task_id": "xa1", "task_type": "local_bash",
                       "description": "2026-10-29T15:27:20 INFO cross-agent | delegate"}]});
        // Listed before its call is known: a shell command still.
        assert_eq!(
            task_lists(&a.feed(&changed.to_string())),
            [list("xa1", None)]
        );
        // Its start names the call: from then on it is the sub-agent it launched.
        let shown = task_lists(&a.feed(&task_started_of("xa1", "toolu_xa", "local_bash")));
        let agent = BackgroundTask {
            kind: BackgroundTaskKind::Agent,
            description: Some("Codex · gpt-6.1-sol (shell)".to_owned()),
            ..list("xa1", Some("toolu_xa")).remove(0)
        };
        assert_eq!(shown, [vec![agent]]);
        // Its call still completes on its own result, like any backgrounded shell command.
        let result = json!({"type": "user", "uuid": "r-xa", "parent_tool_use_id": null,
            "message": {"role": "user", "content": [{"type": "tool_result",
                "tool_use_id": "toolu_xa", "content": "Command running in background"}]}});
        assert_eq!(
            completions(&a.feed(&result.to_string()), "toolu_xa").len(),
            1
        );

        // A plain backgrounded command keeps its kind and description.
        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        let call = json!({"type": "assistant", "uuid": "u-sh", "parent_tool_use_id": null,
            "message": {"id": "m-sh", "role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_sh", "name": "Bash",
                 "input": {"command": "sleep 9", "run_in_background": true}}]}});
        a.feed(&call.to_string());
        a.feed(&changed.to_string());
        assert_eq!(
            task_lists(&a.feed(&task_started_of("xa1", "toolu_sh", "local_bash"))),
            [list("xa1", Some("toolu_sh"))]
        );
    }

    #[test]
    fn the_launch_result_alone_keeps_a_sub_agent_open() {
        // No task_started before the result: the structured result metadata is enough.
        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        a.feed(&agent_call("toolu_bg", true));
        // It counts as a running task from then on.
        let out = a.feed(&async_launched("toolu_bg"));
        assert!(
            matches!(out.as_slice(), [e] if matches!(&e.event, Event::BackgroundTasks { tasks } if tasks.len() == 1)),
            "{out:?}"
        );
        let out = a.feed(&json!({"type": "result", "subtype": "success"}).to_string());
        assert!(completions(&out, "toolu_bg").is_empty());
        let out = a.feed(&task_notification("task1", "toolu_bg", "completed", "OK"));
        assert_eq!(completions(&out, "toolu_bg").len(), 1);
    }

    #[test]
    fn interrupt_without_an_open_turn_is_not_remembered() {
        let mut a = ClaudeAdapter::new();
        written(&mut a, Command::Interrupt);
        a.feed(&init_frame());
        let out = a.on_exit(Some(1));
        assert!(matches!(
            out.last().map(|e| &e.event),
            Some(Event::SessionExited {
                expected: false,
                ..
            })
        ));
    }

    #[test]
    fn raw_is_attached_to_the_first_envelope_only() {
        let mut a = ClaudeAdapter::new();
        // init yields SessionStarted, TurnStarted and CommandsChanged.
        let out = a.feed(&init_frame());
        assert!(out.len() > 1);
        assert!(out[0].raw.is_some());
        assert!(out[1..].iter().all(|e| e.raw.is_none()));
    }

    #[test]
    fn stderr_only_reports_errors() {
        let mut a = ClaudeAdapter::new();
        assert!(a.feed_stderr("starting up").is_empty());
        let out = a.feed_stderr("Error: boom");
        assert!(matches!(&out[0].event, Event::Error { message } if message == "Error: boom"));
        assert_eq!(a.feed_side("x", "out", true)[0].event, Event::Unknown);
    }

    // ----- encode: exact JSON -----

    #[test]
    fn argv_flags() {
        let a = ClaudeAdapter::new();
        let mut s = OpenSession {
            program: "/usr/bin/claude".into(),
            extra_args: vec!["--foo".into()],
            cwd: "/w".into(),
            model: Some("sonnet".into()),
            effort: None,
            mode: Mode::AcceptEdits,
            resume: Some("abc".into()),
            new_session_id: Some("zzz".into()),

            forced_permissive: false,
            delegation: None,
        };
        assert_eq!(
            a.argv(&s),
            [
                "/usr/bin/claude",
                "--foo",
                "--output-format",
                "stream-json",
                "--verbose",
                "--input-format",
                "stream-json",
                "--permission-prompt-tool",
                "stdio",
                "--include-partial-messages",
                "--model",
                "sonnet",
                "--permission-mode",
                "acceptEdits",
                "--resume=abc",
            ]
        );
        s.resume = None;
        s.model = None;
        s.mode = Mode::Plan;
        let argv = a.argv(&s);
        assert!(argv.ends_with(&["plan".to_owned(), "--session-id=zzz".to_owned()]));
        assert!(!argv.iter().any(|x| x == "--model"));
        s.mode = Mode::Ask;
        s.new_session_id = None;
        let argv = a.argv(&s);
        assert!(argv.ends_with(&["--permission-mode".to_owned(), "default".to_owned()]));
        s.mode = Mode::Bypass;
        let argv = a.argv(&s);
        assert!(argv.ends_with(&[
            "--permission-mode".to_owned(),
            "bypassPermissions".to_owned()
        ]));
        assert!(!argv.iter().any(|x| x.contains("dangerously")));
    }

    /// A live `setMode` to bypass is a no-op on a process not launched with it: entering it is
    /// a resumed restart in that mode. Leaving it is a plain live request.
    #[test]
    fn entering_bypass_restarts_the_process_and_leaving_it_does_not() {
        let mut a = ClaudeAdapter::new();
        assert_eq!(
            a.encode(Command::SetMode { mode: Mode::Bypass })
                .expect("ok"),
            [Action::Respawn(OpenSessionDelta {
                model: None,
                effort: None,
                mode: Some(Mode::Bypass),
                resume: None,
            })]
        );
        let req = written(&mut a, Command::SetMode { mode: Mode::Ask });
        assert_eq!(req["request"]["subtype"], "set_permission_mode");
        assert_eq!(req["request"]["mode"], "default");
    }

    #[test]
    fn handshake_is_initialize() {
        let mut a = ClaudeAdapter::new();
        let lines = a.handshake();
        assert_eq!(lines.len(), 1);
        let v: Value = serde_json::from_str(&lines[0]).expect("json");
        assert_eq!(
            v,
            json!({"type": "control_request", "request_id": "init-1", "request": {"subtype": "initialize"}})
        );
    }

    #[test]
    fn only_a_successful_initialize_reply_answers_the_handshake() {
        let reply = |subtype: &str, id: &str| {
            json!({"type": "control_response", "response": {"subtype": subtype, "request_id": id}})
                .to_string()
        };
        let mut a = ClaudeAdapter::new();
        a.handshake();
        assert!(!a.handshake_answered(), "nothing answered yet");
        // Blank or malformed output, another request's reply and a refusal answer nothing.
        for line in ["", "not json", "{\"type\":\"system\"}"] {
            a.feed(line);
        }
        a.feed(&reply("success", "other-7"));
        assert!(!a.handshake_answered());
        a.feed(&reply("unexpected", "init-1"));
        assert!(!a.handshake_answered(), "an unknown reply is not success");
        a.feed(&reply("error", "init-1"));
        assert!(!a.handshake_answered(), "a refused initialize");

        let mut a = ClaudeAdapter::new();
        a.handshake();
        a.feed(&reply("success", "init-1"));
        assert!(
            a.handshake_answered(),
            "a bare success, with no event of its own"
        );
        // A new process must answer again.
        a.handshake();
        assert!(!a.handshake_answered());
    }

    #[test]
    fn encode_prompt_and_interrupt() {
        let mut a = ClaudeAdapter::new();
        assert_eq!(
            written(
                &mut a,
                Command::Prompt {
                    attachments: Vec::new(),
                    text: "hello".into()
                }
            ),
            json!({"type": "user", "message": {"role": "user", "content": "hello"}, "parent_tool_use_id": null})
        );
        // A message mid-turn is the same line: Claude folds it into the running turn.
        assert_eq!(
            written(
                &mut a,
                Command::Steer {
                    attachments: Vec::new(),
                    text: "also".into()
                }
            ),
            json!({"type": "user", "message": {"role": "user", "content": "also"}, "parent_tool_use_id": null})
        );
        assert_eq!(
            written(&mut a, Command::Interrupt),
            json!({"type": "control_request", "request_id": "int-1", "request": {"subtype": "interrupt"}})
        );
    }

    fn pending_edit(a: &mut ClaudeAdapter) {
        a.feed(
            &json!({"type": "control_request", "request_id": "r1", "request": {
                "subtype": "can_use_tool", "tool_name": "Edit", "tool_use_id": "tu1",
                "input": {"file_path": "/x"},
                "permission_suggestions": [{"type": "setMode", "mode": "acceptEdits", "destination": "session"}]}})
            .to_string(),
        );
    }

    fn pending_bash(a: &mut ClaudeAdapter) -> Vec<Envelope> {
        a.feed(
            &json!({"type": "control_request", "request_id": "r2", "request": {
                "subtype": "can_use_tool", "tool_name": "Bash", "tool_use_id": "tu2",
                "input": {"command": "git status"},
                "permission_suggestions": [
                    {"type": "addRules", "behavior": "allow", "destination": "localSettings",
                     "rules": [{"toolName": "Bash", "ruleContent": "git status:*"}]},
                    {"type": "setMode", "mode": "acceptEdits", "destination": "localSettings"}]}})
            .to_string(),
        )
    }

    fn approve(decision: Decision, request: &str) -> Command {
        Command::Approve {
            request: request.into(),
            decision,
            updated_input: None,
            message: None,
        }
    }

    const W0_TOUCH: &str =
        include_str!("../../../tests/fixtures/real/claude/thinking-and-touch.jsonl");

    /// Every frame the CLI sent in a recording, fed in order.
    fn replay_w0(fixture: &str) -> Vec<Envelope> {
        let mut a = ClaudeAdapter::new();
        stdout_frames(fixture, Malformed::Skip)
            .iter()
            .flat_map(|frame| a.feed(frame))
            .collect()
    }

    /// Recorded frames of `--thinking-display summarized` on 2.1.293: each
    /// thinking block is one reasoning item that goes Streaming → Complete with non-empty text.
    #[test]
    fn w0_thinking_blocks_stream_then_complete_with_their_text() {
        let out = replay_w0(W0_TOUCH);
        let items: Vec<String> = out
            .iter()
            .filter(|e| {
                matches!(
                    e.event,
                    Event::ItemStarted {
                        kind: ItemKind::Reasoning,
                        ..
                    }
                )
            })
            .filter_map(|e| e.item.clone())
            .collect();
        assert_eq!(items.len(), 2, "two thinking blocks in the recording");
        for item in &items {
            let states: Vec<ReasoningState> = out
                .iter()
                .filter(|e| e.item.as_ref() == Some(item))
                .filter_map(|e| match e.event {
                    Event::Reasoning { state, label } => {
                        assert_eq!(label, ReasoningLabel::Thinking);
                        Some(state)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                states,
                [ReasoningState::Streaming, ReasoningState::Complete],
                "{item}"
            );
            let text: String = out
                .iter()
                .filter(|e| e.item.as_ref() == Some(item))
                .filter_map(|e| match &e.event {
                    Event::ContentDelta {
                        stream: StreamKind::Reasoning,
                        text,
                    } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            assert!(!text.trim().is_empty(), "{item}: thinking text streamed");
        }
    }

    /// A signature-only thinking block (Claude withholding its thinking) closes Unavailable.
    #[test]
    fn a_thinking_block_with_no_text_is_unavailable() {
        let mut a = ClaudeAdapter::new();
        let ev = |e: Value| json!({"type": "stream_event", "event": e}).to_string();
        a.feed(&ev(
            json!({"type": "message_start", "message": {"id": "m1"}}),
        ));
        let start = a.feed(&ev(
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
        ));
        assert!(start.iter().any(|e| e.event
            == Event::Reasoning {
                state: ReasoningState::Streaming,
                label: ReasoningLabel::Thinking
            }));
        a.feed(&ev(
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "abc"}}),
        ));
        let stop = a.feed(&ev(json!({"type": "content_block_stop", "index": 0})));
        assert_eq!(
            stop[0].event,
            Event::Reasoning {
                state: ReasoningState::Unavailable,
                label: ReasoningLabel::Thinking
            }
        );
        assert_eq!(stop[0].item.as_deref(), Some("m1:0"));
        assert!(matches!(stop[1].event, Event::ItemCompleted { .. }));
    }

    /// The version gate and the refusal check behind `--thinking-display summarized`.
    #[test]
    fn thinking_display_is_gated_on_known_versions() {
        assert_eq!(parse_version("2.1.293 (Claude Code)"), Some((2, 1, 293)));
        assert_eq!(parse_version("v2.2.0-beta.1"), Some((2, 2, 0)));
        assert_eq!(parse_version("Claude Code"), None);
        assert!(accepts_thinking_display("2.1.293"));
        assert!(accepts_thinking_display("2.1.300 (Claude Code)"));
        assert!(accepts_thinking_display("3.0.0"));
        assert!(!accepts_thinking_display("2.1.292"));
        assert!(!accepts_thinking_display("1.9.999"));
        assert!(!accepts_thinking_display("unknown"));
        assert!(refuses_thinking_display(
            "error: unknown option '--thinking-display'"
        ));
        assert!(refuses_thinking_display(
            "error: option '--thinking-display <mode>' argument 'summarized' is invalid."
        ));
        assert!(!refuses_thinking_display("error: unknown option '--foo'"));
        assert!(!refuses_thinking_display("thinking-display summarized"));
        // The init frame names its version.
        let init = W0_TOUCH
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find(|rec| rec["frame"]["subtype"] == "init")
            .expect("W0 init")["frame"]
            .clone();
        assert_eq!(session_version(&init), Some("2.1.293"));
        assert_eq!(session_version(&json!({"type": "assistant"})), None);
        assert_eq!(THINKING_DISPLAY_ARGS, ["--thinking-display", "summarized"]);
    }

    /// Session and always scope are the app's. Whatever Claude suggests (the frame offers
    /// `addRules`, `addDirectories` and `setMode acceptEdits`), every allow is a plain allow with
    /// no `updatedPermissions`, so Claude's mode and settings files are never changed.
    #[test]
    fn allow_for_session_and_always_send_no_updated_permissions() {
        let frame = W0_TOUCH
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find(|rec| rec["frame"]["request"]["subtype"] == "can_use_tool")
            .expect("W0 can_use_tool frame")["frame"]
            .to_string();
        for decision in [
            Decision::Allow,
            Decision::AllowForSession,
            Decision::AllowAlways,
        ] {
            let mut a = ClaudeAdapter::new();
            let out = a.feed(&frame);
            let request = out[0].request.clone().expect("request");
            match &out[0].event {
                Event::ApprovalRequested {
                    options,
                    remembers,
                    input,
                    ..
                } => {
                    assert_eq!(
                        options,
                        &[
                            Decision::Allow,
                            Decision::AllowForSession,
                            Decision::AllowAlways,
                            Decision::Deny,
                            Decision::Cancel
                        ]
                    );
                    assert_eq!(remembers, &None, "the app says what it keeps");
                    assert_eq!(input["command"], "touch x.tmp");
                }
                other => panic!("{other:?}"),
            }
            let line = written(&mut a, approve(decision, &request));
            let body = &line["response"]["response"];
            assert_eq!(body["behavior"], "allow", "{decision:?}");
            assert!(
                body.get("updatedPermissions").is_none(),
                "{decision:?}: {line}"
            );
            assert_eq!(body["updatedInput"]["command"], "touch x.tmp");
        }
        // The same holds for a hand-written Bash request with a prefix suggestion.
        let mut a = ClaudeAdapter::new();
        pending_bash(&mut a);
        let line = written(&mut a, approve(Decision::AllowAlways, "r2"));
        assert!(line["response"]["response"]
            .get("updatedPermissions")
            .is_none());
    }

    #[test]
    fn encode_approve_allow_deny_cancel_session() {
        let mut a = ClaudeAdapter::new();
        pending_edit(&mut a);
        assert_eq!(
            written(&mut a, approve(Decision::Allow, "r1")),
            json!({"type": "control_response", "response": {"subtype": "success", "request_id": "r1",
                "response": {"behavior": "allow", "updatedInput": {"file_path": "/x"}, "toolUseID": "tu1"}}})
        );
        pending_edit(&mut a);
        assert_eq!(
            written(
                &mut a,
                Command::Approve {
                    request: "r1".into(),
                    decision: Decision::AllowForSession,
                    updated_input: Some(json!({"file_path": "/y"})),
                    message: None,
                }
            ),
            json!({"type": "control_response", "response": {"subtype": "success", "request_id": "r1",
                "response": {"behavior": "allow", "updatedInput": {"file_path": "/y"}, "toolUseID": "tu1"}}})
        );
        pending_edit(&mut a);
        assert_eq!(
            written(
                &mut a,
                Command::Approve {
                    request: "r1".into(),
                    decision: Decision::Deny,
                    updated_input: None,
                    message: Some("no".into()),
                }
            ),
            json!({"type": "control_response", "response": {"subtype": "success", "request_id": "r1",
                "response": {"behavior": "deny", "message": "no", "toolUseID": "tu1"}}})
        );
        pending_edit(&mut a);
        assert_eq!(
            written(&mut a, approve(Decision::Cancel, "r1")),
            json!({"type": "control_response", "response": {"subtype": "success", "request_id": "r1",
                "response": {"behavior": "deny", "message": "The user denied this request",
                    "interrupt": true, "toolUseID": "tu1"}}})
        );
        // Answered requests are gone.
        assert!(matches!(
            a.encode(approve(Decision::Allow, "r1")),
            Err(AdapterError::Invalid(_))
        ));
    }

    #[test]
    fn effort_is_a_flag_and_a_changed_effort_respawns() {
        let mut a = ClaudeAdapter::new();
        let session = OpenSession {
            program: "claude".into(),
            extra_args: vec![],
            cwd: "/w".into(),
            model: Some("sonnet".into()),
            effort: Some("medium".into()),
            mode: Mode::Ask,
            resume: None,
            new_session_id: None,

            forced_permissive: false,
            delegation: None,
        };
        let argv = a.argv(&session);
        assert!(argv.windows(2).any(|w| w == ["--effort", "medium"]));
        // Same effort, or none given: a live set_model.
        for effort in [Some("medium".to_owned()), None] {
            let actions = a
                .encode(Command::SetModel {
                    model: "opus".into(),
                    effort,
                })
                .expect("encode");
            assert!(
                matches!(actions.as_slice(), [Action::Write(_)]),
                "{actions:?}"
            );
        }
        // A different effort restarts the process on the same session.
        assert_eq!(
            a.encode(Command::SetModel {
                model: "opus".into(),
                effort: Some("high".into()),
            })
            .expect("encode"),
            vec![Action::Respawn(OpenSessionDelta {
                model: Some("opus".into()),
                effort: Some("high".into()),
                mode: None,
                resume: None,
            })]
        );
        // A session started without an effort treats any explicit effort as a change.
        let bare = OpenSession {
            effort: None,
            ..session
        };
        let mut fresh = ClaudeAdapter::new();
        assert!(!fresh.argv(&bare).iter().any(|x| x == "--effort"));
        assert!(matches!(
            fresh
                .encode(Command::SetModel {
                    model: "opus".into(),
                    effort: Some("low".into())
                })
                .expect("encode")
                .as_slice(),
            [Action::Respawn(_)]
        ));
    }

    #[test]
    fn restarted_process_reports_session_started_for_changed_or_unchanged_model() {
        for model in ["claude-opus-4-6", "m"] {
            let mut a = ClaudeAdapter::new();
            let mut session = OpenSession {
                program: "claude".into(),
                extra_args: vec![],
                cwd: "/w".into(),
                model: Some("m".into()),
                effort: Some("medium".into()),
                mode: Mode::Ask,
                resume: None,
                new_session_id: None,

                forced_permissive: false,
                delegation: None,
            };
            a.argv(&session);
            a.handshake();
            a.feed(&init_frame());
            assert!(matches!(
                a.encode(Command::SetModel {
                    model: model.into(),
                    effort: Some("high".into())
                })
                .expect("encode")
                .as_slice(),
                [Action::Respawn(_)]
            ));
            a.on_exit(Some(0));
            session.model = Some(model.into());
            session.effort = Some("high".into());
            session.resume = Some("s".into());
            a.argv(&session);
            a.handshake();
            let init =
                json!({"type": "system", "subtype": "init", "model": model, "session_id": "s"})
                    .to_string();
            let out = a.feed(&init);
            assert_eq!(out.iter().filter(|e| matches!(&e.event, Event::SessionStarted { model: Some(reported), .. } if reported == model)).count(), 1, "first init of restarted process must confirm model, including an effort-only restart");
            assert!(out
                .iter()
                .all(|e| !matches!(e.event, Event::ModelChanged { .. })));
            let later = a.feed(&init);
            assert!(later
                .iter()
                .all(|e| !matches!(e.event, Event::SessionStarted { .. })));
            assert!(later
                .iter()
                .any(|e| matches!(e.event, Event::TurnStarted { .. })));
        }
    }

    #[test]
    fn model_control_acknowledges_only_successful_requests() {
        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        let request = written(
            &mut a,
            Command::SetModel {
                model: "sonnet".into(),
                effort: None,
            },
        );
        let id = request["request_id"].as_str().expect("wire request id");
        assert_eq!(request["request"]["model"], "sonnet");
        assert_eq!(
            a.model.as_deref(),
            Some("m"),
            "encode must not adopt the model"
        );
        let requested = a.drain_outbox().events;
        assert!(
            matches!(requested.as_slice(), [e] if e.event == Event::ModelChangeRequested { model: "sonnet".into() } && e.request.as_deref() == Some(id))
        );
        let ack = json!({"type": "control_response", "response": {"subtype": "success", "request_id": id}});
        let out = a.feed(&ack.to_string());
        assert!(out
            .iter()
            .any(|e| matches!(&e.event, Event::ModelChanged { model } if model == "sonnet")));
        assert_eq!(a.model.as_deref(), Some("sonnet"));
        assert!(a
            .feed(&ack.to_string())
            .iter()
            .all(|e| !matches!(e.event, Event::ModelChanged { .. })));

        let request = written(
            &mut a,
            Command::SetModel {
                model: "rejected".into(),
                effort: None,
            },
        );
        let ack = json!({"type": "control_response", "response": {"subtype": "error", "request_id": request["request_id"], "error": "not available"}});
        let out = a.feed(&ack.to_string());
        assert_eq!(a.model.as_deref(), Some("sonnet"));
        assert!(out
            .iter()
            .all(|e| !matches!(e.event, Event::ModelChanged { .. })));
        assert!(out.iter().any(|e| matches!(&e.event, Event::ModelChangeFailed { model, message } if model == "rejected" && message.contains("set_model") && message.contains("not available"))));
        assert!(out.iter().any(|e| matches!(&e.event, Event::ControlResult { error: Some(error), .. } if error == "not available") && e.request.as_deref() == request["request_id"].as_str()));
    }

    #[test]
    fn model_control_late_acknowledgements_cannot_revert_newer_success() {
        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        let first = written(
            &mut a,
            Command::SetModel {
                model: "sonnet".into(),
                effort: None,
            },
        );
        let second = written(
            &mut a,
            Command::SetModel {
                model: "opus".into(),
                effort: None,
            },
        );
        for (request, expected) in [(second, "opus"), (first, "opus")] {
            a.feed(&json!({"type": "control_response", "response": {"subtype": "success", "request_id": request["request_id"]}}).to_string());
            assert_eq!(a.model.as_deref(), Some(expected));
        }
    }

    #[test]
    fn model_control_exit_clears_pending_acknowledgements() {
        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        let request = written(
            &mut a,
            Command::SetModel {
                model: "sonnet".into(),
                effort: None,
            },
        );
        let out = a.on_exit(Some(1));
        assert!(out.iter().any(|e| matches!(&e.event, Event::ModelChangeFailed { model, message } if model == "sonnet" && message.contains("exited"))));
        assert!(a.model_requests.is_empty());
        assert!(a.pending_controls.is_empty());
        assert!(a.drain_outbox().is_empty());
        let late = a.feed(&json!({"type": "control_response", "response": {"subtype": "success", "request_id": request["request_id"]}}).to_string());
        assert!(late
            .iter()
            .all(|e| !matches!(e.event, Event::ModelChanged { .. })));
        assert_eq!(a.model.as_deref(), Some("m"));
    }

    #[test]
    fn model_control_keeps_earlier_success_when_newer_selection_is_rejected() {
        let mut a = ClaudeAdapter::new();
        a.feed(&init_frame());
        let first = written(
            &mut a,
            Command::SetModel {
                model: "sonnet".into(),
                effort: None,
            },
        );
        let second = written(
            &mut a,
            Command::SetModel {
                model: "opus".into(),
                effort: None,
            },
        );
        let out = a.feed(&json!({"type": "control_response", "response": {"subtype": "success", "request_id": first["request_id"]}}).to_string());
        assert!(out
            .iter()
            .any(|e| matches!(&e.event, Event::ModelChanged { model } if model == "sonnet")));
        let out = a.feed(&json!({"type": "control_response", "response": {"subtype": "error", "request_id": second["request_id"], "error": "not available"}}).to_string());
        assert!(out.iter().any(
            |e| matches!(&e.event, Event::ModelChangeFailed { model, .. } if model == "opus")
        ));
        assert_eq!(a.model.as_deref(), Some("sonnet"));
    }

    #[test]
    fn encode_model_mode_and_controls() {
        let mut a = ClaudeAdapter::new();
        assert_eq!(
            written(
                &mut a,
                Command::SetModel {
                    model: "sonnet".into(),
                    effort: None
                }
            ),
            json!({"type": "control_request", "request_id": "model-1", "request": {"subtype": "set_model", "model": "sonnet"}})
        );
        assert_eq!(
            written(&mut a, Command::SetMode { mode: Mode::Plan }),
            json!({"type": "control_request", "request_id": "mode-2", "request": {"subtype": "set_permission_mode", "mode": "plan"}})
        );
        let cases = [
            (Control::McpStatus, json!({"subtype": "mcp_status"})),
            (
                Control::McpToggle {
                    server: "s".into(),
                    enabled: false,
                },
                json!({"subtype": "mcp_toggle", "serverName": "s", "enabled": false}),
            ),
            (
                Control::McpReconnect { server: "s".into() },
                json!({"subtype": "mcp_reconnect", "serverName": "s"}),
            ),
            (Control::GetSettings, json!({"subtype": "get_settings"})),
            (Control::ListModels, json!({"subtype": "list_models"})),
            (
                Control::FileSuggestions {
                    query: "calc".into(),
                },
                json!({"subtype": "file_suggestions", "query": "calc"}),
            ),
            (
                Control::ContextUsage,
                json!({"subtype": "get_context_usage"}),
            ),
            (Control::Usage, json!({"subtype": "get_usage"})),
            (
                Control::TaskOutput {
                    task_id: "b1".into(),
                },
                json!({"subtype": "get_task_output", "task_id": "b1"}),
            ),
        ];
        for (control, body) in cases {
            assert_eq!(
                written(
                    &mut a,
                    Command::Control {
                        id: "c9".into(),
                        control
                    }
                ),
                json!({"type": "control_request", "request_id": "c9", "request": body})
            );
        }
    }
}
