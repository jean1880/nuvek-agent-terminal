//! A thread's activity as a graph: what the main thread, its sub-agents and its workers did, in
//! the order it happened, folded into phases and laid out as branches off the main line.
//!
//! Pure: the view feeds it the envelopes it already receives (the root thread's, and each
//! worker's under its id) with the time it saw them, and draws [`Activity::rows`] and the
//! summaries. It reads only stored, already-scrubbed text, so it adds no redaction path, and it
//! never invents a target an agent did not report: such a step has none, which the summaries
//! show as "not reported".
//!
//! - A [`Track`] is one line of work: the main thread, a provider's own sub-agent (its steps
//!   are the items whose `parent` is the sub-agent's item), or a worker the thread delegated to.
//! - A [`Step`] is one tool call, its target read with [`crate::tool_title::classify`], so every
//!   agent's names read the same.
//! - A [`Phase`] is a run of consecutive steps of one [`PhaseKind`] on one track. Thinking rides
//!   with the next phase. A phase ends at every fork, join, reply and turn boundary.
//! - [`Row`]s are what the Map draws, in order: turn headers, phases, replies, forks, joins,
//!   ends, messages between workers and requests waiting for the user.

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;

use crate::delegation::mailbox::Direction;
use crate::event::{Envelope, Event, ItemKind, ItemStatus, StreamKind, TurnState, WorkerState};
use crate::tool_title::{classify, edit_paths, ToolKind};

/// Characters kept of a prompt, a reply's summary or a message.
pub const TEXT_MAX: usize = 600;
/// Characters kept of a track's last reply (what "Bring result into main thread" offers).
pub const RESULT_MAX: usize = 24_000;
/// Steps kept across the whole graph; past it, steps are counted and not kept.
pub const STEPS_MAX: usize = 50_000;
/// Rows kept; past it, rows are counted and not kept.
pub const ROWS_MAX: usize = 20_000;
/// Tracks kept (the main thread included).
pub const TRACKS_MAX: usize = 512;
/// Requests kept for the needs-you list; past it a request is not tracked.
pub const NEEDS_MAX: usize = 2_000;
/// Item ids remembered over all streams; past it a new item is folded without being kept.
pub const ITEMS_MAX: usize = 200_000;
/// What joins a run's scope to an item or request id it reuses across runs.
const RUN_SEP: char = '\u{1f}';

/// A track's index in [`Activity::tracks`]. The main thread is always 0.
pub type TrackId = usize;

/// The main thread's track.
pub const MAIN: TrackId = 0;

/// What a track is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackOrigin {
    /// The thread itself.
    Main,
    /// A provider's own sub-agent (Claude's `Task`, a Codex collaboration worker).
    Native,
    /// A worker started through delegation (`cross_agent_spawn`).
    Supervised,
}

/// How a branch came back to the line that started it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    /// The parent waited for it (`cross_agent_wait`).
    Wait,
    /// The parent read its result (`cross_agent_read`).
    Read,
    /// Its result woke the parent (a turn with no prompt from the user).
    Wake,
    /// A sub-agent call returned its result to the call.
    Returned,
}

impl JoinKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Wait => "by waiting",
            Self::Read => "by reading its result",
            Self::Wake => "when it woke the thread",
            Self::Returned => "with its result",
        }
    }
}

/// How a branch ended without being collected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndKind {
    Failed,
    Stopped,
    Closed,
}

impl EndKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Failed => "Failed",
            Self::Stopped => "Stopped",
            Self::Closed => "Closed",
        }
    }
}

/// What a branch is doing now, judged from what it reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackState {
    /// Still working (or waiting to be told more).
    Running,
    /// Finished and its result taken back.
    Joined(JoinKind),
    /// Finished with a result nobody took back yet.
    Uncollected,
    Ended(EndKind),
}

impl TrackState {
    pub fn is_live(self) -> bool {
        matches!(self, Self::Running)
    }
}

/// What a step did, by the sort the Map colours and counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StepSort {
    Read,
    Search,
    Edit,
    Command,
    Mcp,
    Web,
    Agent,
    Other,
}

impl StepSort {
    /// Every sort, in the order counts are shown.
    pub const ALL: [StepSort; 8] = [
        StepSort::Read,
        StepSort::Search,
        StepSort::Edit,
        StepSort::Command,
        StepSort::Mcp,
        StepSort::Web,
        StepSort::Agent,
        StepSort::Other,
    ];

    pub fn index(self) -> usize {
        match self {
            Self::Read => 0,
            Self::Search => 1,
            Self::Edit => 2,
            Self::Command => 3,
            Self::Mcp => 4,
            Self::Web => 5,
            Self::Agent => 6,
            Self::Other => 7,
        }
    }

    /// One word and its plural, for counts ("3 reads").
    pub fn noun(self, n: usize) -> String {
        let (one, many) = match self {
            Self::Read => ("read", "reads"),
            Self::Search => ("search", "searches"),
            Self::Edit => ("edit", "edits"),
            Self::Command => ("command", "commands"),
            Self::Mcp => ("MCP call", "MCP calls"),
            Self::Web => ("web call", "web calls"),
            Self::Agent => ("sub-agent", "sub-agents"),
            Self::Other => ("tool call", "tool calls"),
        };
        format!("{n} {}", if n == 1 { one } else { many })
    }

    fn phase(self) -> PhaseKind {
        match self {
            Self::Read | Self::Search | Self::Web => PhaseKind::Explored,
            Self::Edit => PhaseKind::Changed,
            Self::Command | Self::Other => PhaseKind::Ran,
            Self::Mcp => PhaseKind::Called,
            Self::Agent => PhaseKind::Delegated,
        }
    }

    /// Its name as a heading or tooltip says it ("Shell command").
    pub fn title(self) -> &'static str {
        match self {
            Self::Read => "Read",
            Self::Search => "Search",
            Self::Edit => "Edit",
            Self::Command => "Shell command",
            Self::Mcp => "MCP tool",
            Self::Web => "Web",
            Self::Agent => "Sub-agent",
            Self::Other => "Other tool",
        }
    }
}

/// What a step acted on, as the agent reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Files (an edit can name several).
    Files(Vec<String>),
    /// A search: its pattern, as the title reads.
    Pattern(String),
    Command(String),
    Url(String),
    Mcp {
        server: String,
        tool: String,
    },
    /// A sub-agent's task.
    Agent(String),
    /// Nothing reported.
    None,
}

/// How a step finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepStatus {
    Running,
    Completed,
    Failed,
    Declined,
    Interrupted,
}

impl StepStatus {
    pub fn failed(self) -> bool {
        matches!(self, Self::Failed | Self::Declined)
    }
}

/// One tool call.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub track: TrackId,
    /// The item's id in its own stream (the root's, or the worker's).
    pub item: String,
    pub sort: StepSort,
    /// The card's title (`Read src/lib.rs`).
    pub title: String,
    pub target: Target,
    pub status: StepStatus,
    /// Milliseconds since the epoch, when the view saw it start and end (`None`: replayed
    /// history, which has no times).
    pub started: Option<u64>,
    pub ended: Option<u64>,
    /// The turn it ran in (main thread's turns; 0 before the first).
    pub turn: usize,
}

/// A phase's kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhaseKind {
    Explored,
    Changed,
    /// Shell commands (and tools of no known sort).
    Ran,
    /// MCP tool calls: a phase of their own, so they never read as shell commands.
    Called,
    Delegated,
}

impl PhaseKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Explored => "Explored",
            Self::Changed => "Changed",
            Self::Ran => "Ran",
            Self::Called => "Called",
            Self::Delegated => "Delegated",
        }
    }
}

/// Consecutive steps of one kind on one track.
#[derive(Debug, Clone, PartialEq)]
pub struct Phase {
    pub track: TrackId,
    pub kind: PhaseKind,
    /// Indexes into [`Activity::steps`], in order.
    pub steps: Vec<usize>,
    /// Reasoning blocks folded into it (thinking before its first step).
    pub thinking: usize,
}

/// What a request waiting on the user is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeedKind {
    Approval,
    Question,
    Form,
}

/// A request a track raised for the user.
#[derive(Debug, Clone, PartialEq)]
pub struct Need {
    pub track: TrackId,
    /// The request's id in its own stream.
    pub request: String,
    pub kind: NeedKind,
    pub title: String,
    pub open: bool,
    pub opened: Option<u64>,
    pub closed: Option<u64>,
}

/// One line of work.
#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    pub origin: TrackOrigin,
    /// `Main`, `S1`, `W1`, …
    pub label: String,
    /// What it was asked to do or what it calls itself, when reported.
    pub name: Option<String>,
    /// The agent it runs on (a worker's driver: `Codex`), when reported.
    pub agent: Option<String>,
    /// The worker's id (supervised and provider workers) or the sub-agent call's item id.
    pub key: String,
    pub parent: Option<TrackId>,
    pub state: TrackState,
    /// Its last reply: the result it would bring back. Capped at [`RESULT_MAX`].
    pub last_reply: Option<String>,
    /// Its latest reported activity (a worker's `activity`), or its last step's title.
    pub activity: Option<String>,
    /// Steps it ran.
    pub steps: usize,
    pub failures: usize,
    /// Whether the main thread is explicitly waiting on it now.
    pub awaited: bool,
}

/// One row of the Map.
#[derive(Debug, Clone, PartialEq)]
pub enum RowKind {
    /// A turn of the main thread starts: the user's prompt, or none when the app or a worker
    /// woke it.
    Turn {
        index: usize,
        prompt: Option<String>,
        /// The turn's end, once it came.
        state: Option<TurnState>,
    },
    /// Index into [`Activity::phases`].
    Phase(usize),
    /// A reply (the main thread's or a branch's): a summary of its text.
    Reply { text: String },
    /// The track started `child`.
    Fork { child: TrackId },
    /// `child` came back to the track.
    Join { child: TrackId, how: JoinKind },
    /// The track ended without coming back.
    End { how: EndKind },
    /// A message between a worker and the thread that started it.
    Message {
        from: TrackId,
        to: TrackId,
        text: String,
    },
    /// Index into [`Activity::needs`].
    Need(usize),
}

/// A row and the track it sits on.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub track: TrackId,
    pub kind: RowKind,
    pub at: Option<u64>,
    /// The main thread's turn it belongs to.
    pub turn: usize,
    /// The revision that last changed what the row says, so a view redraws only those.
    pub changed: u64,
}

/// Where an item lives: which track, and which step or sub-agent it is.
#[derive(Debug, Clone, Copy)]
enum ItemRef {
    Step(usize),
    /// A sub-agent call: its step and the track it started.
    Agent(usize, TrackId),
    /// An assistant message: its reply row.
    Reply(usize),
    /// The user's prompt: its turn row once sent (`None` while it is queued).
    Prompt(Option<usize>),
    Other,
}

#[derive(Debug, Default)]
struct TrackFold {
    /// The phase still taking steps.
    open_phase: Option<usize>,
    /// Reasoning blocks waiting for the next phase.
    thinking: usize,
    /// Items by their id in this track's stream.
    items: HashMap<String, ItemRef>,
    /// Open requests by id, into `needs`.
    requests: HashMap<String, usize>,
    /// A `cross_agent_wait` or `cross_agent_read` step's named workers, when it named any.
    collects: HashMap<usize, Vec<String>>,
}

/// What the supervisor's registry says of one worker.
#[derive(Debug, Clone, Copy)]
pub struct WorkerFacts<'a> {
    pub id: &'a str,
    pub parent: Option<&'a str>,
    pub name: &'a str,
    /// The agent's display name.
    pub agent: Option<&'a str>,
    pub state: WorkerState,
    pub doing: Option<&'a str>,
}

impl<'a> WorkerFacts<'a> {
    pub fn of(w: &'a crate::delegation::wire::WorkerSummary) -> Self {
        Self {
            id: w.worker_id.as_str(),
            parent: w.parent_id.as_ref().map(|p| p.as_str()),
            name: &w.name,
            agent: w.identity.as_ref().map(|i| i.driver.info().label),
            state: w.state,
            doing: w.last_activity.as_deref(),
        }
    }
}

/// The whole fold.
#[derive(Debug)]
pub struct Activity {
    pub tracks: Vec<Track>,
    pub steps: Vec<Step>,
    pub phases: Vec<Phase>,
    pub needs: Vec<Need>,
    pub rows: Vec<Row>,
    /// The main thread's turn now (0 before the first).
    pub turn: usize,
    /// Steps not kept past [`STEPS_MAX`], and rows past [`ROWS_MAX`].
    pub dropped_steps: usize,
    pub dropped_rows: usize,
    folds: Vec<TrackFold>,
    /// The main thread's prompt waiting for its turn to start.
    turn_open: bool,
    /// Tracks by key: a worker's id or a sub-agent call's item id.
    by_key: HashMap<String, TrackId>,
    native_count: usize,
    worker_count: usize,
    /// Bumped on every change, so a view redraws only when something moved.
    pub revision: u64,
    /// Bumped on every change but a reply's streamed text, for views that draw no reply.
    pub shape: u64,
    /// The revision that last renamed a track: every row naming it may then read differently.
    pub renamed: u64,
    /// Item ids kept over all streams (bounded by [`ITEMS_MAX`]).
    items_kept: usize,
    /// Each phase's and each request's row, when it was kept.
    phase_rows: Vec<Option<usize>>,
    need_rows: Vec<Option<usize>>,
    /// The phase holding each step.
    step_phase: Vec<usize>,
}

impl Default for Activity {
    fn default() -> Self {
        Self::new()
    }
}

/// `text` on one line, cut to `max` characters with `…`.
pub fn summary(text: &str, max: usize) -> String {
    let mut line = String::new();
    let mut chars = 0;
    for (i, word) in text.split_whitespace().enumerate() {
        let gap = (i > 0).then_some(' ');
        for c in gap.into_iter().chain(word.chars()) {
            line.push(c);
            chars += 1;
            // Nothing past the cut is read: a long reply costs no more than a short one.
            if chars > max {
                let mut cut: String = line.chars().take(max.saturating_sub(1)).collect();
                cut.push('…');
                return cut;
            }
        }
    }
    line
}

fn cap(mut text: String, max: usize) -> String {
    if text.len() > max {
        let end = crate::text::truncate_bytes(&text, max).len();
        text.truncate(end);
    }
    text
}

fn sort_of(kind: ToolKind, item: ItemKind) -> StepSort {
    match kind {
        ToolKind::Read => StepSort::Read,
        ToolKind::Search if item == ItemKind::WebSearch => StepSort::Web,
        ToolKind::Search => StepSort::Search,
        ToolKind::Edit | ToolKind::Create => StepSort::Edit,
        ToolKind::Run => StepSort::Command,
        ToolKind::Fetch => StepSort::Web,
        ToolKind::Mcp => StepSort::Mcp,
        ToolKind::Subagent => StepSort::Agent,
        ToolKind::Other => match item {
            ItemKind::McpTool => StepSort::Mcp,
            ItemKind::WebSearch => StepSort::Web,
            ItemKind::Command => StepSort::Command,
            _ => StepSort::Other,
        },
    }
}

fn target_of(
    kind: ToolKind,
    item: ItemKind,
    action: &str,
    target: &str,
    input: Option<&Value>,
) -> Target {
    match kind {
        ToolKind::Read if !target.is_empty() => Target::Files(vec![target.to_owned()]),
        ToolKind::Edit | ToolKind::Create => {
            let paths = input.map(edit_paths).unwrap_or_default();
            if paths.is_empty() {
                if target.is_empty() {
                    Target::None
                } else {
                    Target::Files(vec![target.to_owned()])
                }
            } else {
                Target::Files(paths)
            }
        }
        ToolKind::Search if item == ItemKind::WebSearch && !target.is_empty() => {
            Target::Url(target.to_owned())
        }
        ToolKind::Search if !target.is_empty() => Target::Pattern(target.to_owned()),
        ToolKind::Run if !target.is_empty() => Target::Command(target.to_owned()),
        ToolKind::Fetch if !target.is_empty() => Target::Url(target.to_owned()),
        ToolKind::Subagent if !target.is_empty() => Target::Agent(target.to_owned()),
        ToolKind::Mcp => match action.split_once('/') {
            Some((server, tool)) => Target::Mcp {
                server: server.to_owned(),
                tool: tool.to_owned(),
            },
            None => Target::Mcp {
                server: "other".to_owned(),
                tool: action.to_owned(),
            },
        },
        _ => Target::None,
    }
}

/// The workers a `cross_agent_wait` (`workers`) or `cross_agent_read` (`target`) names.
fn named_workers(input: &Value) -> Vec<String> {
    let mut names: Vec<String> = input
        .get("workers")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if let Some(t) = input.get("target").and_then(Value::as_str) {
        names.push(t.to_owned());
    }
    names
}

fn worker_state_label(origin: TrackOrigin) -> &'static str {
    match origin {
        TrackOrigin::Main => "Main",
        TrackOrigin::Native => "S",
        TrackOrigin::Supervised => "W",
    }
}

impl Activity {
    pub fn new() -> Self {
        Self {
            tracks: vec![Track {
                origin: TrackOrigin::Main,
                label: "Main".to_owned(),
                name: None,
                agent: None,
                key: String::new(),
                parent: None,
                state: TrackState::Running,
                last_reply: None,
                activity: None,
                steps: 0,
                failures: 0,
                awaited: false,
            }],
            steps: Vec::new(),
            phases: Vec::new(),
            needs: Vec::new(),
            rows: Vec::new(),
            turn: 0,
            dropped_steps: 0,
            dropped_rows: 0,
            folds: vec![TrackFold::default()],
            turn_open: false,
            by_key: HashMap::new(),
            native_count: 0,
            worker_count: 0,
            revision: 0,
            shape: 0,
            renamed: 0,
            phase_rows: Vec::new(),
            need_rows: Vec::new(),
            step_phase: Vec::new(),
            items_kept: 0,
        }
    }

    /// The track a worker's envelopes go to, made when first seen.
    #[cfg(test)]
    pub fn worker_track(&self, worker: &str) -> Option<TrackId> {
        self.by_key.get(worker).copied()
    }

    /// Requests still waiting for the user, oldest first.
    pub fn open_needs(&self) -> impl Iterator<Item = (usize, &Need)> {
        self.needs.iter().enumerate().filter(|(_, n)| n.open)
    }

    /// One envelope of the main thread's stream, seen at `at` (milliseconds since the epoch;
    /// `None` for replayed history).
    pub fn apply_root(&mut self, env: &Envelope, at: Option<u64>) {
        self.apply_on(MAIN, env, at);
    }

    /// One envelope of a worker's stream (`worker`: its id), seen at `at`. A worker not seen
    /// before gets a branch of its own, off the main thread.
    pub fn apply_worker(&mut self, worker: &str, env: &Envelope, at: Option<u64>) {
        let Some(track) = self.ensure_track(worker, TrackOrigin::Supervised, MAIN, at) else {
            return;
        };
        self.apply_on(track, env, at);
    }

    /// One envelope of a worker's run: `run` names the process and run it came from, so ids
    /// a worker reuses in a later run never meet an earlier run's.
    pub fn apply_worker_in(&mut self, worker: &str, run: &str, env: &Envelope, at: Option<u64>) {
        if run.is_empty() {
            return self.apply_worker(worker, env, at);
        }
        let scoped = |id: &str| format!("{run}{RUN_SEP}{id}");
        let mut event = env.event.clone();
        if let Event::ItemStarted {
            parent: Some(p), ..
        } = &mut event
        {
            *p = scoped(p);
        }
        let env = Envelope {
            item: env.item.as_deref().map(scoped),
            request: env.request.as_deref().map(scoped),
            event,
            raw: None,
            at: None,
        };
        self.apply_worker(worker, &env, at);
    }

    /// A worker as the supervisor's registry lists it (never the root itself): its branch made
    /// under its parent's when new, then its name, agent, state and doing brought up to date.
    pub fn set_worker(&mut self, w: &WorkerFacts<'_>, at: Option<u64>) {
        let parent = w
            .parent
            .and_then(|p| self.by_key.get(p).copied())
            .unwrap_or(MAIN);
        let Some(t) = self.ensure_track(w.id, TrackOrigin::Supervised, parent, at) else {
            return;
        };
        let name = (!w.name.trim().is_empty()).then(|| summary(w.name, 120));
        let agent = w.agent.map(str::to_owned);
        let activity = w.doing.map(|a| summary(a, 200));
        let track = &mut self.tracks[t];
        let named = (track.name.clone(), track.agent.clone());
        let mut moved = false;
        for (slot, new) in [
            (&mut track.name, name),
            (&mut track.agent, agent),
            (&mut track.activity, activity),
        ] {
            if new.is_some() && *slot != new {
                *slot = new;
                moved = true;
            }
        }
        let before = self.tracks[t].state;
        self.worker_state(t, w.state, at);
        if named != (self.tracks[t].name.clone(), self.tracks[t].agent.clone()) {
            self.renamed = self.revision.wrapping_add(1);
        }
        if moved || self.tracks[t].state != before {
            self.touch();
        }
    }

    fn touch(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.shape = self.shape.wrapping_add(1);
    }

    /// A change only a reply's text shows.
    fn touch_text(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    /// Keeps where item `id` of `stream` lives, unless [`ITEMS_MAX`] ids are kept already.
    fn remember(&mut self, stream: TrackId, id: String, r: ItemRef) {
        let items = &mut self.folds[stream].items;
        if let Some(slot) = items.get_mut(&id) {
            *slot = r;
        } else if self.items_kept < ITEMS_MAX {
            items.insert(id, r);
            self.items_kept += 1;
        }
    }

    fn push_row(&mut self, track: TrackId, kind: RowKind, at: Option<u64>) -> Option<usize> {
        if self.rows.len() >= ROWS_MAX {
            self.dropped_rows += 1;
            return None;
        }
        self.rows.push(Row {
            track,
            kind,
            at,
            turn: self.turn,
            changed: self.revision.wrapping_add(1),
        });
        Some(self.rows.len() - 1)
    }

    /// Marks `row` as changed by the change about to be counted.
    fn mark_row(&mut self, row: usize) {
        let next = self.revision.wrapping_add(1);
        if let Some(row) = self.rows.get_mut(row) {
            row.changed = next;
        }
    }

    fn mark_phase(&mut self, phase: usize) {
        if let Some(row) = self.phase_rows.get(phase).copied().flatten() {
            self.mark_row(row);
        }
    }

    /// Ends the track's open phase (a fork, join, reply or turn boundary).
    fn close_phase(&mut self, track: TrackId) {
        if let Some(f) = self.folds.get_mut(track) {
            f.open_phase = None;
        }
    }

    /// The track for `key`, made (with a fork row on `parent`) when new.
    fn ensure_track(
        &mut self,
        key: &str,
        origin: TrackOrigin,
        parent: TrackId,
        at: Option<u64>,
    ) -> Option<TrackId> {
        if let Some(&t) = self.by_key.get(key) {
            return Some(t);
        }
        if self.tracks.len() >= TRACKS_MAX || key.is_empty() {
            return None;
        }
        let number = match origin {
            TrackOrigin::Native => {
                self.native_count += 1;
                self.native_count
            }
            _ => {
                self.worker_count += 1;
                self.worker_count
            }
        };
        let id = self.tracks.len();
        self.tracks.push(Track {
            origin,
            label: format!("{}{number}", worker_state_label(origin)),
            name: None,
            agent: None,
            key: key.to_owned(),
            parent: Some(parent),
            state: TrackState::Running,
            last_reply: None,
            activity: None,
            steps: 0,
            failures: 0,
            awaited: false,
        });
        self.folds.push(TrackFold::default());
        self.by_key.insert(key.to_owned(), id);
        self.close_phase(parent);
        self.push_row(parent, RowKind::Fork { child: id }, at);
        self.touch();
        Some(id)
    }

    /// The track a root item belongs to: a sub-agent's when its parent is a sub-agent call (or
    /// one of its steps), else `track`.
    fn track_of_parent(&self, track: TrackId, parent: Option<&str>) -> TrackId {
        let Some(parent) = parent else { return track };
        match self.folds[track].items.get(parent) {
            Some(ItemRef::Agent(_, child)) => *child,
            Some(ItemRef::Step(s)) => self.steps[*s].track,
            _ => self.by_key.get(parent).copied().unwrap_or(track),
        }
    }

    /// The track an item id already belongs to (a sub-agent's step completes under the root's
    /// stream, so the lookup goes through the root's fold, then its sub-agents').
    fn item(&self, stream: TrackId, id: &str) -> Option<ItemRef> {
        self.folds[stream].items.get(id).copied()
    }

    fn apply_on(&mut self, stream: TrackId, env: &Envelope, at: Option<u64>) {
        match &env.event {
            Event::ItemStarted {
                kind,
                title,
                input,
                parent,
            } => self.item_started(stream, env, *kind, title, input.as_ref(), parent, at),
            Event::ContentDelta { stream: s, text }
            | Event::ContentSnapshot { stream: s, text }
                if *s == StreamKind::Assistant =>
            {
                let snapshot = matches!(env.event, Event::ContentSnapshot { .. });
                self.reply_text(stream, env.item.as_deref(), text, snapshot);
            }
            Event::Reasoning { .. } => {
                let fresh = env
                    .item
                    .as_deref()
                    .is_some_and(|id| !self.folds[stream].items.contains_key(id));
                if fresh {
                    if let Some(id) = env.item.clone() {
                        self.remember(stream, id, ItemRef::Other);
                    }
                    self.folds[stream].thinking += 1;
                }
            }
            Event::ItemCompleted { status, output, .. } => {
                if let Some(id) = env.item.as_deref() {
                    self.item_completed(stream, id, *status, output.as_deref(), at);
                }
            }
            Event::TurnStarted { .. } => self.turn_started(stream, at),
            Event::TurnCompleted { state, .. } => self.turn_completed(stream, *state, at),
            Event::SessionExited { code, expected } if stream != MAIN => {
                if self.tracks[stream].state.is_live() {
                    let how = if *expected || code.is_none_or(|c| c == 0) {
                        EndKind::Stopped
                    } else {
                        EndKind::Failed
                    };
                    self.end(stream, how, at);
                }
            }
            Event::WorkerLinked { worker_id, .. } => {
                let parent = env
                    .item
                    .as_deref()
                    .and_then(|i| self.item(stream, i))
                    .map(|r| match r {
                        ItemRef::Step(s) | ItemRef::Agent(s, _) => {
                            self.steps.get(s).map_or(stream, |st| st.track)
                        }
                        ItemRef::Reply(row) => self.rows.get(row).map_or(stream, |r| r.track),
                        ItemRef::Prompt(_) | ItemRef::Other => stream,
                    })
                    .unwrap_or(stream);
                self.ensure_track(worker_id.as_str(), TrackOrigin::Supervised, parent, at);
            }
            Event::WorkersUpdated {
                workers,
                waiting_for,
            } => {
                for w in workers {
                    let origin = match &w.delegation {
                        Some(_) => TrackOrigin::Supervised,
                        None => TrackOrigin::Native,
                    };
                    let parent = w
                        .delegation
                        .as_ref()
                        .and_then(|d| d.parent.as_ref())
                        .and_then(|p| self.by_key.get(p.as_str()).copied())
                        .unwrap_or(stream);
                    let Some(t) = self.ensure_track(&w.id, origin, parent, at) else {
                        continue;
                    };
                    let track = &mut self.tracks[t];
                    let named = (track.name.clone(), track.agent.clone());
                    if let Some(name) = w.name.as_ref().or(w.task.as_ref()) {
                        track.name = Some(summary(name, 120));
                    }
                    if let Some(d) = &w.delegation {
                        track.agent = Some(d.driver.info().label.to_owned());
                    }
                    if let Some(a) = &w.activity {
                        track.activity = Some(summary(a, 200));
                    }
                    track.awaited = waiting_for.iter().any(|id| id == &w.id);
                    if named != (track.name.clone(), track.agent.clone()) {
                        self.renamed = self.revision.wrapping_add(1);
                    }
                    self.worker_state(t, w.state, at);
                }
                self.touch();
            }
            Event::DelegatedMessage {
                direction,
                from,
                to,
                text,
                ..
            } => {
                let find = |id: &str| self.by_key.get(id).copied();
                let (from_t, to_t) = match direction {
                    Direction::ParentToChild => {
                        (Some(find(from.as_str()).unwrap_or(MAIN)), find(to.as_str()))
                    }
                    Direction::ChildToParent => {
                        (find(from.as_str()), Some(find(to.as_str()).unwrap_or(MAIN)))
                    }
                    Direction::Peer => (find(from.as_str()), find(to.as_str())),
                };
                if let (Some(from_t), Some(to_t)) = (from_t, to_t) {
                    if from_t != to_t {
                        self.push_row(
                            from_t,
                            RowKind::Message {
                                from: from_t,
                                to: to_t,
                                text: summary(text, TEXT_MAX),
                            },
                            at,
                        );
                        self.touch();
                    }
                }
            }
            Event::ApprovalRequested { tool, title, .. } => {
                let title = title.clone().unwrap_or_else(|| tool.clone());
                self.need(stream, env, NeedKind::Approval, &title, at);
            }
            Event::QuestionRequested { questions, source } => {
                if *source == crate::event::QuestionSource::Agent {
                    let title = questions
                        .first()
                        .map(|q| q.question.clone())
                        .unwrap_or_else(|| "A question".to_owned());
                    self.need(stream, env, NeedKind::Question, &title, at);
                }
            }
            Event::FormRequested { server, .. } => {
                self.need(
                    stream,
                    env,
                    NeedKind::Form,
                    &format!("A form from {server}"),
                    at,
                );
            }
            Event::ApprovalResolved { .. }
            | Event::ApprovalExpired
            | Event::QuestionResolved { .. }
            | Event::FormResolved { .. } => {
                if let Some(id) = env.request.as_deref() {
                    if let Some(n) = self.folds[stream].requests.remove(id) {
                        if let Some(need) = self.needs.get_mut(n) {
                            need.open = false;
                            need.closed = at;
                        }
                        if let Some(row) = self.need_rows.get(n).copied().flatten() {
                            self.mark_row(row);
                        }
                        self.touch();
                    }
                }
            }
            _ => {}
        }
    }

    fn need(
        &mut self,
        track: TrackId,
        env: &Envelope,
        kind: NeedKind,
        title: &str,
        at: Option<u64>,
    ) {
        let Some(request) = env.request.clone() else {
            return;
        };
        if self.folds[track].requests.contains_key(&request) || self.needs.len() >= NEEDS_MAX {
            return;
        }
        let n = self.needs.len();
        // The id the request is answered by, without the run it was scoped to.
        let own = request
            .split_once(RUN_SEP)
            .map_or(request.as_str(), |(_, r)| r)
            .to_owned();
        self.needs.push(Need {
            track,
            request: own,
            kind,
            title: summary(title, 200),
            open: true,
            opened: at,
            closed: None,
        });
        self.folds[track].requests.insert(request, n);
        let row = self.push_row(track, RowKind::Need(n), at);
        self.need_rows.push(row);
        self.touch();
    }

    #[allow(clippy::too_many_arguments)]
    fn item_started(
        &mut self,
        stream: TrackId,
        env: &Envelope,
        kind: ItemKind,
        title: &str,
        input: Option<&Value>,
        parent: &Option<String>,
        at: Option<u64>,
    ) {
        let Some(id) = env.item.clone() else { return };
        if kind == ItemKind::UserMessage {
            // A queued prompt is started again, under the same id, when it is sent.
            let queued = title == "queued";
            let sent = matches!(
                self.folds[stream].items.get(&id),
                Some(ItemRef::Prompt(Some(_)))
            );
            if stream == MAIN && !queued && !sent {
                let row = self.user_prompt(at);
                self.remember(stream, id, ItemRef::Prompt(row));
            } else if !sent {
                self.remember(stream, id, ItemRef::Prompt(None));
            }
            return;
        }
        if self.folds[stream].items.contains_key(&id) {
            return;
        }
        let track = self.track_of_parent(stream, parent.as_deref());
        match kind {
            ItemKind::UserMessage => {}
            ItemKind::AssistantMessage => {
                self.close_phase(track);
                self.folds[track].thinking = 0;
                let row = self.push_row(
                    track,
                    RowKind::Reply {
                        text: String::new(),
                    },
                    at,
                );
                let r = row.map_or(ItemRef::Other, ItemRef::Reply);
                self.remember(stream, id, r);
                self.tracks[track].last_reply = Some(String::new());
                self.touch();
            }
            ItemKind::Reasoning => {
                self.remember(stream, id, ItemRef::Other);
                self.folds[track].thinking += 1;
            }
            _ => {
                let t = classify(kind, title, input);
                let sort = sort_of(t.kind, kind);
                let target = target_of(t.kind, kind, &t.action, &t.target, input);
                let collects = match &target {
                    Target::Mcp { tool, .. }
                        if tool == "cross_agent_wait" || tool == "cross_agent_read" =>
                    {
                        input.map(named_workers)
                    }
                    _ => None,
                };
                let Some(step) = self.add_step(track, &id, sort, t.text(), target, at) else {
                    return;
                };
                if let Some(names) = collects.filter(|n| !n.is_empty()) {
                    self.folds[track].collects.insert(step, names);
                }
                if sort == StepSort::Agent && kind == ItemKind::Subagent {
                    if let Some(child) = self.ensure_track(&id, TrackOrigin::Native, track, at) {
                        let name = match &self.steps[step].target {
                            Target::Agent(task) => Some(summary(task, 120)),
                            _ => None,
                        };
                        self.tracks[child].name = name;
                        self.renamed = self.revision.wrapping_add(1);
                        self.remember(stream, id, ItemRef::Agent(step, child));
                        return;
                    }
                }
                self.remember(stream, id, ItemRef::Step(step));
            }
        }
    }

    fn add_step(
        &mut self,
        track: TrackId,
        item: &str,
        sort: StepSort,
        title: String,
        target: Target,
        at: Option<u64>,
    ) -> Option<usize> {
        if self.steps.len() >= STEPS_MAX {
            self.dropped_steps += 1;
            return None;
        }
        let step = self.steps.len();
        self.steps.push(Step {
            track,
            item: item.to_owned(),
            sort,
            title: summary(&title, 200),
            target,
            status: StepStatus::Running,
            started: at,
            ended: None,
            turn: self.turn,
        });
        let kind = sort.phase();
        let fold = &mut self.folds[track];
        let open = fold
            .open_phase
            .filter(|&p| self.phases.get(p).is_some_and(|ph| ph.kind == kind));
        match open {
            Some(p) => {
                self.phases[p].steps.push(step);
                self.step_phase.push(p);
                self.mark_phase(p);
            }
            None => {
                let thinking = std::mem::take(&mut fold.thinking);
                let p = self.phases.len();
                self.phases.push(Phase {
                    track,
                    kind,
                    steps: vec![step],
                    thinking,
                });
                self.folds[track].open_phase = Some(p);
                let row = self.push_row(track, RowKind::Phase(p), at);
                self.phase_rows.push(row);
                self.step_phase.push(p);
            }
        }
        let t = &mut self.tracks[track];
        t.steps += 1;
        t.activity = Some(summary(&title, 200));
        self.touch();
        Some(step)
    }

    fn reply_text(&mut self, stream: TrackId, item: Option<&str>, text: &str, snapshot: bool) {
        let row = match item.and_then(|i| self.item(stream, i)) {
            Some(ItemRef::Reply(row)) => row,
            Some(ItemRef::Prompt(Some(row))) => {
                if let Some(RowKind::Turn { prompt, .. }) =
                    self.rows.get_mut(row).map(|r| &mut r.kind)
                {
                    *prompt = Some(summary(text, TEXT_MAX));
                    self.mark_row(row);
                    self.touch();
                }
                return;
            }
            _ => return,
        };
        let Some(r) = self.rows.get(row) else { return };
        let track = r.track;
        let last = self.tracks[track]
            .last_reply
            .get_or_insert_with(String::new);
        if snapshot {
            last.clear();
        }
        let before = last.len();
        if before < RESULT_MAX {
            last.push_str(crate::text::truncate_bytes(text, RESULT_MAX - before));
        }
        let grew = snapshot || last.len() != before;
        let mut shown = false;
        if let Some(RowKind::Reply { text }) = self.rows.get_mut(row).map(|r| &mut r.kind) {
            let line = summary(last, TEXT_MAX);
            shown = *text != line;
            if shown {
                *text = line;
            }
        }
        // Past both bounds a delta changes nothing, so nothing is redrawn.
        if grew || shown {
            self.mark_row(row);
            self.touch_text();
        }
    }

    fn item_completed(
        &mut self,
        stream: TrackId,
        id: &str,
        status: ItemStatus,
        output: Option<&str>,
        at: Option<u64>,
    ) {
        let status = match status {
            ItemStatus::Completed => StepStatus::Completed,
            ItemStatus::Failed => StepStatus::Failed,
            ItemStatus::Declined => StepStatus::Declined,
            ItemStatus::Interrupted => StepStatus::Interrupted,
        };
        match self.item(stream, id) {
            Some(ItemRef::Step(s)) => {
                self.finish_step(s, status, at);
                self.collect_after(s, at);
            }
            Some(ItemRef::Agent(s, child)) => {
                self.finish_step(s, status, at);
                // A sub-agent's result is what its call returned, when it said nothing else.
                if let Some(out) = output.filter(|o| !o.trim().is_empty()) {
                    let last = &mut self.tracks[child].last_reply;
                    if last.as_ref().is_none_or(|r| r.trim().is_empty()) {
                        *last = Some(cap(out.to_owned(), RESULT_MAX));
                    }
                }
                if self.tracks[child].state.is_live() {
                    let parent = self.tracks[child].parent.unwrap_or(MAIN);
                    match status {
                        StepStatus::Completed => self.join(child, parent, JoinKind::Returned, at),
                        StepStatus::Interrupted => self.end(child, EndKind::Stopped, at),
                        _ => self.end(child, EndKind::Failed, at),
                    }
                }
            }
            _ => {}
        }
    }

    fn finish_step(&mut self, s: usize, status: StepStatus, at: Option<u64>) {
        let Some(step) = self.steps.get_mut(s) else {
            return;
        };
        if step.status != StepStatus::Running {
            return;
        }
        step.status = status;
        step.ended = at;
        if status.failed() {
            self.tracks[step.track].failures += 1;
        }
        if let Some(&phase) = self.step_phase.get(s) {
            self.mark_phase(phase);
        }
        self.touch();
    }

    /// A finished `cross_agent_wait` or `cross_agent_read` collects every branch of its track
    /// that finished and was not collected yet.
    fn collect_after(&mut self, s: usize, at: Option<u64>) {
        let step = &self.steps[s];
        if step.status != StepStatus::Completed {
            return;
        }
        let how = match &step.target {
            Target::Mcp { tool, .. } if tool == "cross_agent_wait" => JoinKind::Wait,
            Target::Mcp { tool, .. } if tool == "cross_agent_read" => JoinKind::Read,
            _ => return,
        };
        let parent = step.track;
        let named = self.folds[parent].collects.remove(&s);
        self.collect_named(parent, how, named.as_deref(), at);
    }

    fn collect(&mut self, parent: TrackId, how: JoinKind, at: Option<u64>) {
        self.collect_named(parent, how, None, at);
    }

    /// Joins `parent`'s finished branches: those `named` (worker ids), or every one.
    fn collect_named(
        &mut self,
        parent: TrackId,
        how: JoinKind,
        named: Option<&[String]>,
        at: Option<u64>,
    ) {
        let ready: Vec<TrackId> = (0..self.tracks.len())
            .filter(|&t| {
                let track = &self.tracks[t];
                track.parent == Some(parent)
                    && track.state == TrackState::Uncollected
                    && named.is_none_or(|n| n.contains(&track.key))
            })
            .collect();
        for child in ready {
            self.join(child, parent, how, at);
        }
    }

    fn join(&mut self, child: TrackId, parent: TrackId, how: JoinKind, at: Option<u64>) {
        self.close_phase(child);
        self.close_phase(parent);
        self.tracks[child].state = TrackState::Joined(how);
        self.tracks[child].awaited = false;
        self.push_row(parent, RowKind::Join { child, how }, at);
        self.touch();
    }

    fn end(&mut self, track: TrackId, how: EndKind, at: Option<u64>) {
        self.close_phase(track);
        self.tracks[track].state = TrackState::Ended(how);
        self.tracks[track].awaited = false;
        self.push_row(track, RowKind::End { how }, at);
        self.touch();
    }

    fn worker_state(&mut self, t: TrackId, state: WorkerState, at: Option<u64>) {
        let now = self.tracks[t].state;
        match state {
            WorkerState::Completed if now.is_live() => {
                self.close_phase(t);
                self.tracks[t].state = TrackState::Uncollected;
            }
            WorkerState::Failed if !matches!(now, TrackState::Ended(_)) => {
                self.end(t, EndKind::Failed, at)
            }
            WorkerState::Stopped if !matches!(now, TrackState::Ended(_)) => {
                self.end(t, EndKind::Stopped, at)
            }
            WorkerState::Closed if !matches!(now, TrackState::Ended(_) | TrackState::Joined(_)) => {
                self.end(t, EndKind::Closed, at)
            }
            WorkerState::Starting | WorkerState::Running | WorkerState::Waiting
                if now == TrackState::Uncollected || matches!(now, TrackState::Joined(_)) =>
            {
                // Told more after it finished: it works again on the same branch.
                self.tracks[t].state = TrackState::Running;
            }
            _ => {}
        }
    }

    fn user_prompt(&mut self, at: Option<u64>) -> Option<usize> {
        // The prompt opens the turn; `TurnStarted` then finds it open.
        let row = self.new_turn(None, at);
        self.turn_open = true;
        row
    }

    fn new_turn(&mut self, prompt: Option<String>, at: Option<u64>) -> Option<usize> {
        self.close_phase(MAIN);
        self.folds[MAIN].thinking = 0;
        self.turn += 1;
        let row = self.push_row(
            MAIN,
            RowKind::Turn {
                index: self.turn,
                prompt,
                state: None,
            },
            at,
        );
        self.touch();
        row
    }

    fn turn_started(&mut self, stream: TrackId, at: Option<u64>) {
        if stream != MAIN {
            self.close_phase(stream);
            if !self.tracks[stream].state.is_live()
                && !matches!(self.tracks[stream].state, TrackState::Ended(_))
            {
                self.tracks[stream].state = TrackState::Running;
            }
            return;
        }
        if std::mem::take(&mut self.turn_open) {
            return;
        }
        // A turn nobody prompted: a worker's news (or the app) woke it.
        self.new_turn(None, at);
        self.collect(MAIN, JoinKind::Wake, at);
    }

    fn turn_completed(&mut self, stream: TrackId, state: TurnState, _at: Option<u64>) {
        self.close_phase(stream);
        if stream != MAIN {
            // A worker's finished run waits to be collected, as the registry says once it
            // catches up.
            let track = &mut self.tracks[stream];
            if state == TurnState::Completed
                && track.origin == TrackOrigin::Supervised
                && track.state == TrackState::Running
            {
                track.state = TrackState::Uncollected;
                self.touch();
            }
            return;
        }
        self.turn_open = false;
        if let Some(row) = self
            .rows
            .iter()
            .rposition(|r| matches!(r.kind, RowKind::Turn { .. }))
        {
            if let RowKind::Turn { state: s, .. } = &mut self.rows[row].kind {
                *s = Some(state);
            }
            self.mark_row(row);
        }
        self.touch();
    }

    /// Counts of a phase's steps by sort, in [`StepSort::ALL`] order, with its failures.
    pub fn phase_counts(&self, phase: &Phase) -> ([usize; 8], usize) {
        let mut counts = [0usize; 8];
        let mut failed = 0;
        for &s in &phase.steps {
            if let Some(step) = self.steps.get(s) {
                counts[step.sort.index()] += 1;
                failed += usize::from(step.status.failed());
            }
        }
        (counts, failed)
    }

    /// What a phase row says: `Explored · 4 reads, 2 searches · src/chat`.
    pub fn phase_text(&self, phase: &Phase) -> String {
        let (counts, failed) = self.phase_counts(phase);
        let parts: Vec<String> = StepSort::ALL
            .iter()
            .filter(|s| counts[s.index()] > 0)
            .map(|s| s.noun(counts[s.index()]))
            .collect();
        let mut text = format!("{} · {}", phase.kind.label(), parts.join(", "));
        if failed > 0 {
            text.push_str(&format!(" · {failed} failed"));
        }
        if let Some(focus) = self.phase_focus(phase) {
            text.push_str(" · ");
            text.push_str(&focus);
        }
        text
    }

    /// The one thing a phase was about, when there is one: its only target, or the folder its
    /// files share.
    pub fn phase_focus(&self, phase: &Phase) -> Option<String> {
        let steps: Vec<&Step> = phase
            .steps
            .iter()
            .filter_map(|&s| self.steps.get(s))
            .collect();
        if steps.len() == 1 {
            return Some(steps[0].title.clone());
        }
        // MCP calls to one server: that server.
        let mut servers = steps.iter().map(|s| match &s.target {
            Target::Mcp { server, .. } if !server.is_empty() => Some(server.as_str()),
            _ => None,
        });
        if let Some(Some(first)) = servers.next() {
            if servers.all(|s| s == Some(first)) {
                return Some(first.to_owned());
            }
        }
        let files: Vec<&str> = steps
            .iter()
            .flat_map(|s| match &s.target {
                Target::Files(f) => f.iter().map(String::as_str).collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .collect();
        if files.is_empty() {
            return None;
        }
        let first = folder_of(files[0]);
        let mut common: Vec<&str> = first.split('/').collect();
        for f in &files[1..] {
            let parts: Vec<&str> = folder_of(f).split('/').collect();
            let same = common
                .iter()
                .zip(&parts)
                .take_while(|(a, b)| a == b)
                .count();
            common.truncate(same);
        }
        let joined = common.join("/");
        (!joined.is_empty() && joined != "/").then_some(joined)
    }

    /// Turn `index`'s steps, counted by sort (the session strip).
    pub fn turn_counts(&self) -> Vec<[usize; 8]> {
        let mut turns = vec![[0usize; 8]; self.turn + 1];
        for s in &self.steps {
            if let Some(t) = turns.get_mut(s.turn) {
                t[s.sort.index()] += 1;
            }
        }
        turns
    }

    /// Every file a step named, by folder: how often it was read and changed.
    pub fn footprint(&self) -> Footprint {
        let mut files: BTreeMap<String, FileUse> = BTreeMap::new();
        let mut unreported = 0;
        for s in &self.steps {
            match (&s.target, s.sort) {
                (Target::Files(paths), StepSort::Read | StepSort::Edit) => {
                    for p in paths {
                        let u = files.entry(p.clone()).or_default();
                        if s.sort == StepSort::Edit {
                            u.changed += 1;
                        } else {
                            u.read += 1;
                        }
                    }
                }
                (Target::None, StepSort::Read | StepSort::Edit) => unreported += 1,
                _ => {}
            }
        }
        let mut folders: BTreeMap<String, Vec<(String, FileUse)>> = BTreeMap::new();
        for (path, u) in files {
            let folder = folder_of(&path).to_owned();
            let name = path.rsplit('/').next().unwrap_or(&path).to_owned();
            folders.entry(folder).or_default().push((name, u));
        }
        let mut folders: Vec<FolderUse> = folders
            .into_iter()
            .map(|(folder, mut files)| {
                files.sort_by(|a, b| b.1.total().cmp(&a.1.total()).then(a.0.cmp(&b.0)));
                FolderUse { folder, files }
            })
            .collect();
        folders.sort_by(|a, b| b.total().cmp(&a.total()).then(a.folder.cmp(&b.folder)));
        Footprint {
            folders,
            unreported,
        }
    }

    /// MCP calls by server and tool, busiest first.
    pub fn mcp_usage(&self) -> Vec<McpServerUse> {
        let mut servers: BTreeMap<&str, BTreeMap<&str, (usize, usize)>> = BTreeMap::new();
        for s in &self.steps {
            if let Target::Mcp { server, tool } = &s.target {
                let c = servers.entry(server).or_default().entry(tool).or_default();
                c.0 += 1;
                c.1 += usize::from(s.status.failed());
            }
        }
        let mut out: Vec<McpServerUse> = servers
            .into_iter()
            .map(|(server, tools)| {
                let mut tools: Vec<McpToolUse> = tools
                    .into_iter()
                    .map(|(tool, (calls, failed))| McpToolUse {
                        tool: tool.to_owned(),
                        calls,
                        failed,
                    })
                    .collect();
                tools.sort_by(|a, b| b.calls.cmp(&a.calls).then(a.tool.cmp(&b.tool)));
                McpServerUse {
                    server: server.to_owned(),
                    tools,
                }
            })
            .collect();
        out.sort_by(|a, b| b.calls().cmp(&a.calls()).then(a.server.cmp(&b.server)));
        out
    }

    /// The lanes the Map's gutter draws.
    pub fn layout(&self) -> Layout {
        layout(self)
    }
}

/// A path's folder (`.` for a bare name).
pub fn folder_of(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) => "/",
        Some(i) => &path[..i],
        None => ".",
    }
}

/// How often a file was read and changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileUse {
    pub read: usize,
    pub changed: usize,
}

impl FileUse {
    pub fn total(&self) -> usize {
        self.read + self.changed
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderUse {
    pub folder: String,
    /// File names in it, busiest first.
    pub files: Vec<(String, FileUse)>,
}

impl FolderUse {
    pub fn total(&self) -> usize {
        self.files.iter().map(|f| f.1.total()).sum()
    }
}

/// The files a session touched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Footprint {
    /// Busiest first.
    pub folders: Vec<FolderUse>,
    /// Reads and edits that named no file.
    pub unreported: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolUse {
    pub tool: String,
    pub calls: usize,
    pub failed: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerUse {
    pub server: String,
    pub tools: Vec<McpToolUse>,
}

impl McpServerUse {
    pub fn calls(&self) -> usize {
        self.tools.iter().map(|t| t.calls).sum()
    }
}

/// One row's gutter: the lane its track runs in, the lanes passing through it, and the branch
/// it forks or joins.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lanes {
    /// The row's own lane.
    pub lane: usize,
    /// Lanes with a branch running past this row (its own included when it continues).
    pub through: Vec<usize>,
    /// A fork row: the lane its new branch starts in.
    pub fork_to: Option<usize>,
    /// A join row: the lane the returning branch comes from.
    pub join_from: Option<usize>,
    /// The track ends here (an end or a join's child).
    pub ends: bool,
}

/// The gutter of every row, and how many lanes it needs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Layout {
    pub rows: Vec<Lanes>,
    pub width: usize,
    /// Each track's lane (the last one it had).
    pub track_lanes: Vec<Option<usize>>,
}

/// Lanes like a git graph: the main thread in lane 0, a branch in the lowest lane free when it
/// forks, freed once it joins or ends, so later branches reuse it.
fn layout(a: &Activity) -> Layout {
    let mut lane_of: Vec<Option<usize>> = vec![None; a.tracks.len()];
    lane_of[MAIN] = Some(0);
    let mut last_lane = lane_of.clone();
    let mut used: Vec<bool> = vec![true];
    let mut rows = Vec::with_capacity(a.rows.len());
    let mut width = 1;
    for row in &a.rows {
        let lane = match lane_of.get(row.track).copied().flatten() {
            Some(l) => l,
            None => {
                // A track seen before its fork (a fork row dropped), or working again after it
                // joined or ended: a lane free now.
                let l = take_lane(&mut used);
                if let Some(slot) = lane_of.get_mut(row.track) {
                    *slot = Some(l);
                }
                if let Some(slot) = last_lane.get_mut(row.track) {
                    *slot = Some(l);
                }
                l
            }
        };
        let mut lanes = Lanes {
            lane,
            ..Lanes::default()
        };
        match &row.kind {
            RowKind::Fork { child } => {
                let l = take_lane(&mut used);
                if let Some(slot) = lane_of.get_mut(*child) {
                    *slot = Some(l);
                }
                if let Some(slot) = last_lane.get_mut(*child) {
                    *slot = Some(l);
                }
                lanes.fork_to = Some(l);
            }
            RowKind::Join { child, .. } => {
                if let Some(l) = lane_of.get_mut(*child).and_then(Option::take) {
                    lanes.join_from = Some(l);
                    if let Some(u) = used.get_mut(l) {
                        *u = false;
                    }
                }
            }
            RowKind::End { .. } => {
                lanes.ends = true;
                if lane != 0 {
                    if let Some(u) = used.get_mut(lane) {
                        *u = false;
                    }
                    if let Some(slot) = lane_of.get_mut(row.track) {
                        *slot = None;
                    }
                }
            }
            _ => {}
        }
        lanes.through = used
            .iter()
            .enumerate()
            .filter(|(_, u)| **u)
            .map(|(i, _)| i)
            .collect();
        width = width.max(used.len());
        rows.push(lanes);
    }
    Layout {
        rows,
        width,
        track_lanes: last_lane,
    }
}

fn take_lane(used: &mut Vec<bool>) -> usize {
    match used.iter().position(|u| !u) {
        Some(i) => {
            used[i] = true;
            i
        }
        None => {
            used.push(true);
            used.len() - 1
        }
    }
}

/// Fuzzing entry over text: one envelope's JSON per line, a worker's prefixed with its id and a
/// tab; a line that does not parse is skipped. Each line's number is its time.
pub fn fold_lines(text: &str) -> Activity {
    let envs: Vec<(Option<String>, Envelope, Option<u64>)> = text
        .lines()
        .enumerate()
        .filter_map(|(n, line)| {
            let (worker, json) = match line.split_once('\t') {
                Some((w, j)) => (Some(w.to_owned()), j),
                None => (None, line),
            };
            let env: Envelope = serde_json::from_str(json).ok()?;
            Some((worker, env, (n % 3 != 0).then_some(n as u64)))
        })
        .collect();
    fold_all(&envs)
}

/// Fuzzing entry: any envelopes, any order, any times, never a panic.
pub fn fold_all(envs: &[(Option<String>, Envelope, Option<u64>)]) -> Activity {
    let mut a = Activity::new();
    for (worker, env, at) in envs {
        match worker {
            Some(w) => a.apply_worker(w, env, *at),
            None => a.apply_root(env, *at),
        }
    }
    let _ = a.layout();
    let _ = a.footprint();
    let _ = a.mcp_usage();
    let _ = a.turn_counts();
    for p in &a.phases {
        let _ = a.phase_text(p);
    }
    a
}

#[cfg(test)]
mod tests;
