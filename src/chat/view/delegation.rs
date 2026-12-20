//! Scoped worker reducers and inspectors. Child envelopes never enter `Inner::model`.
//! Native protocol request ids stay in a private lookup and only exact scoped actions leave it.
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::{Rc, Weak};

/// What a worker's file link or Read button says when the worker's files are not reachable (a
/// run replayed from history, with no workspace to resolve its paths in).
const NO_WORKER_FILES: &str = "This worker's files are not available, so nothing is opened.";

#[cfg(test)]
thread_local! {
    /// The last worker notice shown (tests).
    static LAST_WORKER_NOTICE: RefCell<Option<String>> = const { RefCell::new(None) };
}

use adw::prelude::*;
use agent_core::adapter::{Driver, Mode};
use agent_core::delegation::scope::{Scope, ScopedEnvelope};
use agent_core::delegation::wire::WorkerSummary;
use agent_core::delegation::{ProcessGeneration, WorkerId};
use agent_core::event::{BackgroundTask, BackgroundTaskKind};
use agent_core::event::{Decision, Envelope, Event, WorkerDelegation, WorkerOrigin, WorkerState};
use gtk4::subclass::prelude::*;

use super::activity_panel::{News, PanelTask};
use super::cards::{RowEvent, RowSink};
use super::model::{
    Activity, Change, PendingInterruption, SubagentSummary, ToolStatus, Transcript,
};
use super::subagents::SubagentPanel;
use super::{ChatView, Inner};
use crate::chat::{DiffAsk, WorkerAction};
use crate::delegation::seam::WorkerSubscriber;

/// The run of `scope`, as the store names it for an image.
fn image_run(scope: &Scope) -> agent_kit::store::ImageRun {
    agent_kit::store::ImageRun {
        generation: scope.generation.0,
        run: scope.run.as_ref().map(|run| run.as_str().to_owned()),
    }
}

#[derive(Default)]
pub(super) struct Workers {
    root: Option<WorkerId>,
    records: Vec<Worker>,
    pending: VecDeque<(ScopedEnvelope, bool)>,
    pending_bytes: usize,
    overflowed: bool,
    /// The overflow notice is shown once per backlog, not once per dropped envelope.
    overflow_noticed: bool,
    /// The sub-agents workers' own providers were just seen to start, by their card's id.
    begun: Vec<String>,
    /// The run an open inspector shows, never dropped from under it.
    viewed: Option<Scope>,
}

/// Runs of each worker whose transcripts stay in memory besides the live ones. An older run's is
/// dropped, and read back from the store when the inspector shows it.
const KEPT_RUNS: usize = 4;

struct Worker {
    summary: WorkerSummary,
    histories: Vec<History>,
    canonical_scope: Option<Scope>,
    /// What its process of that generation last said runs in the background, whatever run it is
    /// in by now, as it names them.
    background: (ProcessGeneration, Vec<BackgroundTask>),
}

struct History {
    scope: Scope,
    model: Transcript,
    identity: Option<agent_core::delegation::identity::Identity>,
    state: WorkerState,
    /// native → opaque, plus opaque → native for answers and diff requests.
    requests: HashMap<String, String>,
    native_requests: HashMap<String, String>,
    items: HashMap<String, String>,
    native_items: HashMap<String, String>,
    /// The items changed since the inspector last drew this history; only their rows are
    /// updated.
    dirty: RefCell<HashSet<String>>,
    /// The transcript was let go: what is still said of the run without it.
    dropped: Option<Dropped>,
}

#[derive(Default)]
struct Dropped {
    steps: usize,
    first_prompt: Option<String>,
    loading: bool,
    failed: bool,
}

impl History {
    fn new(scope: Scope) -> Self {
        Self {
            scope,
            model: Transcript::new(),
            identity: None,
            state: WorkerState::Unknown,
            requests: HashMap::new(),
            native_requests: HashMap::new(),
            items: HashMap::new(),
            native_items: HashMap::new(),
            dirty: RefCell::default(),
            dropped: None,
        }
    }

    /// Notes the items `changes` touched.
    fn note(&mut self, changes: Vec<Change>) {
        let dirty = self.dirty.get_mut();
        dirty.extend(changes.into_iter().filter_map(|change| match change {
            Change::Added(id) | Change::Updated(id) | Change::Removed(id) => Some(id),
            _ => None,
        }));
    }

    /// Settles what nothing alive will finish. Settling says only that something moved, so
    /// every row is then drawn again.
    fn settle(&mut self) {
        let settled = self.model.settle_stale();
        if self.model.mark_replayed() || settled {
            self.dirty.get_mut().extend(self.model.all_item_ids());
        }
    }

    fn steps(&self) -> usize {
        self.dropped
            .as_ref()
            .map_or_else(|| self.model.order().len(), |d| d.steps)
    }

    fn first_prompt(&self) -> Option<String> {
        match &self.dropped {
            Some(dropped) => dropped.first_prompt.clone(),
            None => self
                .model
                .user_messages()
                .into_iter()
                .next()
                .map(|text| text.lines().next().unwrap_or_default().to_owned()),
        }
    }

    /// Lets the transcript go; the store has it.
    fn release(&mut self) {
        let dropped = Dropped {
            steps: self.steps(),
            first_prompt: self.first_prompt(),
            ..Dropped::default()
        };
        *self = Self {
            identity: self.identity.take(),
            state: self.state,
            dropped: Some(dropped),
            ..Self::new(self.scope.clone())
        };
    }

    /// The history a dropped run's stored events make again.
    fn restored(&self, events: &[Envelope], driver: Driver) -> Self {
        let mut history = Self::new(self.scope.clone());
        for envelope in events {
            history.apply(envelope, driver);
        }
        history.identity.clone_from(&self.identity);
        history.state = self.state;
        history.model.settle_stale();
        history.model.mark_replayed();
        history
    }

    fn item_id(&mut self, native: &str) -> String {
        if let Some(id) = self.items.get(native) {
            return id.clone();
        }
        let id = format!("delegated-item-{}", self.items.len());
        self.items.insert(native.to_owned(), id.clone());
        self.native_items.insert(id.clone(), native.to_owned());
        id
    }

    fn request_id(&mut self, native: &str) -> String {
        if let Some(id) = self.requests.get(native) {
            return id.clone();
        }
        let id = format!("delegated-request-{}", self.requests.len());
        self.requests.insert(native.to_owned(), id.clone());
        self.native_requests.insert(id.clone(), native.to_owned());
        id
    }

    fn apply(&mut self, envelope: &Envelope, driver: Driver) {
        match &envelope.event {
            Event::TurnStarted { .. } => self.state = WorkerState::Running,
            Event::TurnCompleted { state, .. } => {
                self.state = match state {
                    agent_core::event::TurnState::Completed => WorkerState::Completed,
                    agent_core::event::TurnState::Failed => WorkerState::Failed,
                    agent_core::event::TurnState::Interrupted => WorkerState::Stopped,
                }
            }
            Event::SessionExited { code, .. } => {
                self.state = if code.is_some_and(|code| code != 0) {
                    WorkerState::Failed
                } else {
                    WorkerState::Stopped
                }
            }
            _ => {}
        }
        // Read back whole when it is next shown.
        if self.dropped.is_some() {
            return;
        }
        let mut local = envelope.clone();
        local.raw = None;
        local.item = envelope.item.as_deref().map(|id| self.item_id(id));
        local.request = envelope.request.as_deref().map(|id| self.request_id(id));
        match &mut local.event {
            Event::ItemStarted { parent, .. } => {
                *parent = parent.as_deref().map(|id| self.item_id(id));
            }
            Event::BackgroundTasks { tasks } => {
                for call in tasks.iter_mut().filter_map(|t| t.tool_use_id.as_mut()) {
                    *call = self.item_id(call);
                }
            }
            _ => {}
        }
        let changes = self.model.apply(&local, driver);
        self.note(changes);
    }
}

impl Worker {
    fn live_scope(&self) -> Option<Scope> {
        if let Some(scope) = &self.canonical_scope {
            return Some(scope.clone());
        }
        let latest = self
            .histories
            .iter()
            .max_by_key(|history| history.scope.generation.0)?;
        Some(Scope {
            run: self.summary.run_id.clone(),
            ..latest.scope.clone()
        })
    }

    /// Whether `history` is still live next to `live`: its scope is the live one, or an earlier
    /// run of the same process still has a request open that the user can answer.
    fn keeps(&self, history: &History, live: Option<&Scope>) -> bool {
        live.is_some_and(|live| {
            history.scope == *live
                || (self.summary.waiting_on_user
                    && history.scope.generation == live.generation
                    && history.scope.worker == live.worker
                    && history.model.pending_interruption().is_some())
        })
    }

    /// Drops the transcripts of all but the live runs, the `viewed` one, those with a request
    /// still open and the last [`KEPT_RUNS`].
    fn release_old(&mut self, viewed: Option<&Scope>) {
        let old = self.histories.len().saturating_sub(KEPT_RUNS);
        let live = self.live_scope();
        for at in 0..old {
            let history = &self.histories[at];
            if history.dropped.is_none()
                && Some(&history.scope) != viewed
                && !self.keeps(history, live.as_ref())
                && history.model.pending_interruption().is_none()
            {
                self.histories[at].release();
            }
        }
    }

    /// Settles the histories nothing alive will finish: those of a run that is not live, and
    /// all of them once the worker's process is over.
    fn settle_dead(&mut self) {
        let live = self.live_scope();
        let state = self.summary.state;
        // A failed turn leaves a background worker's request answerable.
        let over = matches!(
            state,
            WorkerState::Closed | WorkerState::Stopped | WorkerState::Unknown
        ) || (state == WorkerState::Failed && !self.summary.waiting_on_user);
        let keep: Vec<bool> = self
            .histories
            .iter()
            .map(|history| self.keeps(history, live.as_ref()))
            .collect();
        for (history, keep) in self.histories.iter_mut().zip(keep) {
            if over || !keep {
                history.settle();
            }
        }
    }

    fn summary(&self) -> SubagentSummary {
        let identity = self.summary.identity.as_ref();
        let delegation = identity.map(|identity| WorkerDelegation {
            worker_id: self.summary.worker_id.clone(),
            origin: self.summary.origin,
            driver: identity.driver,
            profile_id: Some(identity.profile_id.clone()),
            parent: self.summary.parent_id.clone(),
            run: self.summary.run_id.clone(),
            depth: self.summary.depth,
            model: identity.model.clone(),
            effort: identity.effort.clone(),
            controls: self.summary.controls,
            status: self.summary.delegation.clone(),
        });
        SubagentSummary {
            id: self.summary.worker_id.as_str().to_owned(),
            parent: self
                .summary
                .parent_id
                .as_ref()
                .map(|id| id.as_str().to_owned()),
            name: self.summary.name.clone(),
            task: self
                .histories
                .iter()
                .find_map(History::first_prompt)
                .unwrap_or_default(),
            status: match self.summary.state {
                WorkerState::Starting
                | WorkerState::Running
                | WorkerState::Waiting
                | WorkerState::Stopping => ToolStatus::Running,
                WorkerState::Failed => ToolStatus::Failed,
                WorkerState::Stopped | WorkerState::Unknown => ToolStatus::Interrupted,
                WorkerState::Completed | WorkerState::Closed => ToolStatus::Completed,
            },
            steps: self.histories.iter().map(History::steps).sum(),
            lifecycle: Some(self.summary.state),
            activity: self.summary.last_activity.clone(),
            driver: identity.map(|identity| identity.driver),
            delegation,
            requested_model: None,
            requested_effort: None,
            reported_model: None,
            waiting_on_user: self.summary.waiting_on_user,
        }
    }
}

/// How the activity panel names item `item` of the run `scope`: a worker's item ids are its own,
/// and come again in its other runs.
fn nested_id(scope: &Scope, item: &str) -> String {
    format!(
        "{}/{}/{}/{item}",
        scope.worker.as_str(),
        scope.generation.0,
        scope.run.as_ref().map_or("", |run| run.as_str())
    )
}

impl Workers {
    /// The sub-agents each worker's own provider started in its latest run, under that worker or
    /// under the one that started them, for the activity panel. Never a delegated worker: those
    /// have their own records.
    pub(super) fn nested(&self) -> Vec<SubagentSummary> {
        let latest = self.records.iter().filter_map(|w| w.histories.last());
        latest
            .flat_map(|history| {
                let own = history.model.subagents();
                own.into_iter()
                    .filter(|agent| {
                        let worker = agent.delegation.as_ref().map(|d| d.worker_id.as_str());
                        worker.is_none_or(|id| !self.has_worker(id))
                    })
                    .map(|mut agent| {
                        let step = super::activity_panel::current_step(&history.model, &agent.id);
                        agent.activity = agent.activity.or(step);
                        agent.parent = Some(match &agent.parent {
                            Some(starter) => nested_id(&history.scope, starter),
                            None => history.scope.worker.as_str().to_owned(),
                        });
                        agent.id = nested_id(&history.scope, &agent.id);
                        agent
                    })
            })
            .collect()
    }

    /// What runs in the background of each worker, for the activity panel: under the one of its
    /// own sub-agents that started it, else under the worker. Only while the process that said
    /// so is up (`running`: the generation of a worker's process), since it ends with it.
    pub(super) fn tasks(
        &self,
        running: impl Fn(&WorkerId) -> Option<ProcessGeneration>,
    ) -> Vec<PanelTask> {
        let mut found = Vec::new();
        for worker in &self.records {
            let (generation, tasks) = &worker.background;
            let id = &worker.summary.worker_id;
            if tasks.is_empty() || running(id) != Some(*generation) {
                continue;
            }
            let readable = worker.summary.identity.as_ref().is_some_and(|identity| {
                agent_core::caps::Capabilities::of(identity.driver).task_output
            });
            // Only its latest run's sub-agents have cards ([`Self::nested`]).
            let latest = worker.histories.last();
            let latest = latest.filter(|history| history.scope.generation == *generation);
            let own = latest.map_or_else(Vec::new, |history| history.model.subagents());
            for task in tasks {
                let call = task.tool_use_id.as_deref().unwrap_or(&task.id);
                let call = latest.and_then(|h| Some((h, h.items.get(call)?)));
                let agent = task.kind == BackgroundTaskKind::Agent;
                let carded = call.is_some_and(|(_, call)| own.iter().any(|a| a.id == *call));
                if agent && (carded || own.iter().any(|a| a.id == task.id)) {
                    continue;
                }
                let starter = call.and_then(|(history, call)| {
                    let starter = history.model.starter_of(call)?;
                    Some(nested_id(&history.scope, &starter))
                });
                found.push(PanelTask {
                    task: task.clone(),
                    worker: Some((id.clone(), *generation)),
                    owner: starter.or_else(|| Some(id.as_str().to_owned())),
                    openable: readable && !agent,
                });
            }
        }
        found
    }

    /// What a message `from` one worker `to` another says of their cards: told by the one that
    /// started it, said back to that one, or (for peers) up from the sender and down to the
    /// recipient along their tree lines.
    fn heard(&self, from: &WorkerId, to: &WorkerId) -> Vec<News> {
        let sender = self.worker(from.as_str());
        let recipient = self.worker(to.as_str());
        let up = sender.is_some_and(|w| w.summary.parent_id.as_ref() == Some(to));
        if up {
            return vec![News::Said(from.as_str().to_owned())];
        }
        let down = recipient.is_some_and(|w| w.summary.parent_id.as_ref() == Some(from));
        if down || sender.is_none() {
            return vec![News::Told(to.as_str().to_owned())];
        }
        vec![
            News::Said(from.as_str().to_owned()),
            News::Told(to.as_str().to_owned()),
        ]
    }

    pub(super) fn summaries(&self) -> Vec<SubagentSummary> {
        self.records.iter().map(Worker::summary).collect()
    }

    /// The run a worker's actions go to now, when it has a live one.
    pub(super) fn live_scope_of(&self, id: &str) -> Option<Scope> {
        self.worker(id).and_then(Worker::live_scope)
    }

    pub(super) fn has_worker(&self, id: &str) -> bool {
        self.worker(id).is_some()
    }

    fn live_histories(&self) -> impl Iterator<Item = (&Worker, &History)> {
        self.records.iter().flat_map(|worker| {
            let live = worker.live_scope();
            worker
                .histories
                .iter()
                .filter(move |history| worker.keeps(history, live.as_ref()))
                .map(move |history| (worker, history))
        })
    }

    /// What a worker waits on the user for, as the parent's status says it: an approval
    /// (`NeedsApproval`) before a question or form (`NeedsAnswer`); `None` when none waits.
    /// A worker's requests count as its parent's own: the thread is held up either way.
    pub(super) fn needs_user(&self) -> Option<Activity> {
        let mut needs = None;
        for (_, history) in self.live_histories() {
            match history.model.pending_interruption() {
                Some(PendingInterruption::Approval { .. }) => return Some(Activity::NeedsApproval),
                Some(_) => needs = Some(Activity::NeedsAnswer),
                None => {}
            }
        }
        needs
    }

    fn worker(&self, id: &str) -> Option<&Worker> {
        self.records
            .iter()
            .find(|worker| worker.summary.worker_id.as_str() == id)
    }

    fn registry(&mut self, summaries: &[WorkerSummary]) {
        if let Some(root) = summaries
            .iter()
            .find(|summary| summary.origin == WorkerOrigin::Root)
        {
            if self.root.as_ref().is_some_and(|id| *id != root.worker_id) {
                return;
            }
            self.root = Some(root.worker_id.clone());
        }
        for summary in summaries
            .iter()
            .filter(|summary| summary.origin != WorkerOrigin::Root)
        {
            if let Some(worker) = self
                .records
                .iter_mut()
                .find(|worker| worker.summary.worker_id == summary.worker_id)
            {
                worker.summary = summary.clone();
                worker.settle_dead();
            } else {
                self.records.push(Worker {
                    summary: summary.clone(),
                    histories: Vec::new(),
                    canonical_scope: None,
                    background: Default::default(),
                });
            }
        }
        let pending = std::mem::take(&mut self.pending);
        self.pending_bytes = 0;
        let mut history = false;
        for (envelope, replayed) in pending {
            history |= replayed;
            self.apply(&envelope, replayed);
        }
        // History that waited for its worker to be listed missed the end of the replay.
        if history {
            self.finish_replay();
        }
        if self.pending.is_empty() {
            self.overflow_noticed = false;
        }
    }

    /// Whether a drop since the last call still needs its notice.
    fn take_overflow_notice(&mut self) -> bool {
        let notice = self.overflowed && !self.overflow_noticed;
        self.overflow_noticed |= self.overflowed;
        self.overflowed = false;
        notice
    }

    fn set_scope(&mut self, worker: &WorkerId, scope: Option<Scope>) {
        if let Some(scope) = scope.as_ref() {
            if scope.worker != *worker || self.root.as_ref().is_some_and(|root| *root != scope.root)
            {
                return;
            }
            self.root.get_or_insert_with(|| scope.root.clone());
        }
        if let Some(record) = self
            .records
            .iter_mut()
            .find(|record| record.summary.worker_id == *worker)
        {
            let before = record.live_scope();
            record.canonical_scope = scope;
            let live = record.live_scope();
            // Asked before every event, replayed ones included: history is settled only when
            // the live run moves, never between two events of the same run.
            let moved = live != before;
            let keep: Vec<bool> = record
                .histories
                .iter()
                .map(|history| record.keeps(history, live.as_ref()))
                .collect();
            for (history, keep) in record.histories.iter_mut().zip(keep) {
                if keep {
                    history.identity = record.summary.identity.clone();
                } else if moved {
                    history.settle();
                }
            }
        }
    }

    fn apply(&mut self, scoped: &ScopedEnvelope, replayed: bool) {
        if scoped.scope.worker == scoped.scope.root {
            return;
        }
        if self
            .root
            .as_ref()
            .is_some_and(|root| *root != scoped.scope.root)
        {
            return;
        }
        let index = self.records.iter().position(|worker| {
            worker.summary.worker_id == scoped.scope.worker && worker.summary.identity.is_some()
        });
        let Some(index) = index else {
            let bytes =
                serde_json::to_vec(&scoped.envelope).map_or(usize::MAX, |bytes| bytes.len());
            if self.pending.len() < 64
                && self.pending_bytes.saturating_add(bytes) <= 4 * 1024 * 1024
            {
                self.pending_bytes += bytes;
                self.pending.push_back((scoped.clone(), replayed));
            } else {
                self.overflowed = true;
            }
            return;
        };
        self.root.get_or_insert_with(|| scoped.scope.root.clone());
        let worker = &mut self.records[index];
        let Some(driver) = worker
            .summary
            .identity
            .as_ref()
            .map(|identity| identity.driver)
        else {
            return;
        };
        // A request is settled in the history that holds it, even when a later run of the same
        // process is the one reporting that it was answered or expired.
        let holder = match (&scoped.envelope.event, scoped.envelope.request.as_deref()) {
            (
                Event::ApprovalResolved { .. }
                | Event::ApprovalExpired
                | Event::QuestionResolved { .. }
                | Event::FormResolved { .. },
                Some(native),
            ) => worker.histories.iter().position(|history| {
                history.scope.generation == scoped.scope.generation
                    && history.requests.contains_key(native)
            }),
            _ => None,
        };
        let new_run = !worker
            .histories
            .iter()
            .any(|history| history.scope == scoped.scope);
        let at = holder
            .or_else(|| {
                worker
                    .histories
                    .iter()
                    .position(|history| history.scope == scoped.scope)
            })
            .unwrap_or_else(|| {
                let mut history = History::new(scoped.scope.clone());
                history.identity = worker.summary.identity.clone();
                worker.histories.push(history);
                worker.histories.len() - 1
            });
        if !replayed {
            let history = &mut worker.histories[at];
            let named = super::model::begun(&scoped.envelope, driver);
            // A call's id is the history's own for it; a listed worker's is its own already.
            let call = matches!(scoped.envelope.event, Event::ItemStarted { .. });
            for id in named {
                let id = if call { history.item_id(&id) } else { id };
                self.begun.push(nested_id(&history.scope, &id));
            }
        }
        worker.histories[at].apply(&scoped.envelope, driver);
        if !replayed {
            let history = &worker.histories[at];
            let native = scoped.envelope.item.as_deref();
            let item = native.and_then(|id| history.items.get(id));
            if let Some(id) = item.filter(|i| history.model.launches(i, &scoped.envelope.event)) {
                self.begun.push(nested_id(&history.scope, id));
            }
        }
        let generation = scoped.scope.generation;
        match &scoped.envelope.event {
            Event::BackgroundTasks { tasks } if generation >= worker.background.0 => {
                worker.background = (generation, tasks.clone());
            }
            Event::SessionExited { .. } if generation == worker.background.0 => {
                worker.background.1.clear();
            }
            _ => {}
        }
        if new_run {
            worker.release_old(self.viewed.as_ref());
        }
    }

    /// Settles what every worker's replayed history left open and nothing alive will finish.
    fn finish_replay(&mut self) {
        for worker in &mut self.records {
            worker.settle_dead();
            worker.release_old(self.viewed.as_ref());
        }
    }
}

struct Subscriber {
    root_thread: String,
    view: gtk4::glib::WeakRef<ChatView>,
}

impl WorkerSubscriber for Subscriber {
    fn scoped(&self, envelope: &ScopedEnvelope) {
        self.apply(envelope, false);
    }
    fn replayed(&self, envelope: &ScopedEnvelope) {
        self.apply(envelope, true);
    }
    fn replay_finished(&self) {
        let view = self.view.upgrade();
        let Some(inner) = view.and_then(|view| view.imp().inner.borrow().clone()) else {
            return;
        };
        inner.delegation.borrow_mut().finish_replay();
        inner.queue_worker_flush();
    }
    fn spoke(&self, from: &WorkerId, to: &WorkerId) {
        let view = self.view.upgrade();
        let Some(inner) = view.and_then(|view| view.imp().inner.borrow().clone()) else {
            return;
        };
        for news in inner.delegation.borrow().heard(from, to) {
            inner.activity_panel.tell(news);
        }
        inner.queue_worker_flush();
    }
    fn registry(&self, root_thread: &str, workers: &[WorkerSummary]) {
        if root_thread != self.root_thread {
            return;
        }
        let Some(view) = self.view.upgrade() else {
            return;
        };
        let Some(inner) = view.imp().inner.borrow().clone() else {
            return;
        };
        let scopes: Vec<_> = workers
            .iter()
            .map(|worker| {
                (
                    worker.worker_id.clone(),
                    inner.backend.worker_scope(&worker.worker_id),
                )
            })
            .collect();
        let mut state = inner.delegation.borrow_mut();
        state.registry(workers);
        for (worker, scope) in scopes {
            state.set_scope(&worker, scope);
        }
        drop(state);
        inner.queue_worker_flush();
        inner.open_pending_inspect();
        let at = Some(super::activity_map::now_ms());
        let revision = inner.activity.borrow().revision;
        {
            let mut activity = inner.activity.borrow_mut();
            for worker in workers {
                activity.set_worker(&agent_core::activity::WorkerFacts::of(worker), at);
            }
        }
        if inner.activity.borrow().revision != revision {
            inner.queue_activity();
        }
    }
}

impl Subscriber {
    fn apply(&self, envelope: &ScopedEnvelope, replayed: bool) {
        let Some(view) = self.view.upgrade() else {
            return;
        };
        let Some(inner) = view.imp().inner.borrow().clone() else {
            return;
        };
        if envelope.scope.worker != envelope.scope.root {
            inner.note_image(&envelope.envelope);
            let at = (!replayed).then(super::activity_map::now_ms);
            // A worker's ids are its own, and may come again in a later process or run.
            let scope = &envelope.scope;
            let run = format!(
                "{}/{}",
                scope.generation.0,
                scope.run.as_ref().map_or("", |r| r.as_str())
            );
            inner.activity.borrow_mut().apply_worker_in(
                scope.worker.as_str(),
                &run,
                &envelope.envelope,
                at,
            );
            inner.queue_activity();
        }
        let scope = inner.backend.worker_scope(&envelope.scope.worker);
        let mut state = inner.delegation.borrow_mut();
        state.set_scope(&envelope.scope.worker, scope);
        state.apply(envelope, replayed);
        let begun = std::mem::take(&mut state.begun);
        drop(state);
        for id in begun {
            inner.activity_panel.tell(News::Began(id));
        }
        inner.queue_worker_flush();
        if inner.delegation.borrow_mut().take_overflow_notice() {
            inner.worker_notice("Some worker activity could not be shown here.");
        }
    }
}

impl ChatView {
    /// Opens `worker` in the inspector, at once or when the registry first lists it.
    pub(crate) fn inspect_worker(&self, worker: &str) {
        let Some(inner) = self.imp().inner.borrow().clone() else {
            return;
        };
        *inner.pending_inspect.borrow_mut() = Some(worker.to_owned());
        inner.open_pending_inspect();
    }

    pub(crate) fn delegation_subscriber(&self, root_thread: &str) -> Rc<dyn WorkerSubscriber> {
        Rc::new(Subscriber {
            root_thread: root_thread.to_owned(),
            view: self.downgrade(),
        })
    }
}

pub(super) struct Inspector {
    worker: String,
    panel: Rc<SubagentPanel>,
    history: gtk4::DropDown,
    scopes: RefCell<Vec<Scope>>,
    selected: RefCell<Option<Scope>>,
    /// What the controls last showed. A click never retargets itself to a replacement run.
    action_scope: RefCell<Option<Scope>>,
    updating: Cell<bool>,
    follow_latest: Cell<bool>,
    entry: gtk4::Entry,
    send: gtk4::Button,
    cancel: gtk4::Button,
    close: gtk4::Button,
    merge_branch: gtk4::Button,
    state: gtk4::Label,
}

impl Inspector {
    fn new(inner: &Rc<Inner>, worker: &str) -> Rc<Self> {
        let weak = Rc::downgrade(inner);
        let id = worker.to_owned();
        let sink: RowSink = Rc::new(move |event| {
            if let Some(inner) = weak.upgrade() {
                inner.worker_row(&id, event);
            }
        });
        let panel = SubagentPanel::new(worker, sink);
        let weak = Rc::downgrade(inner);
        panel.set_refresher(move || {
            if let Some(inner) = weak.upgrade() {
                inner.refresh_worker_inspector();
            }
        });
        let history = gtk4::DropDown::from_strings(&[]);
        history.set_tooltip_text(Some("Worker run and process history"));
        let state = gtk4::Label::new(None);
        state.set_xalign(0.0);
        state.set_wrap(true);
        let entry = gtk4::Entry::new();
        entry.set_placeholder_text(Some("Send this worker a message"));
        entry.set_hexpand(true);
        let send = gtk4::Button::with_label("Send");
        // Enter sends, as it does in the composer.
        let send_weak = send.downgrade();
        entry.connect_activate(move |_| {
            if let Some(send) = send_weak.upgrade() {
                send.emit_clicked();
            }
        });
        let cancel = gtk4::Button::with_label("Stop Run");
        cancel.set_tooltip_text(Some("Stop what this worker is doing now; it stays open"));
        let close = gtk4::Button::with_label("Close Worker");
        close.set_tooltip_text(Some(
            "End this worker and everything it started; its queued work is dropped",
        ));
        close.add_css_class("destructive-action");
        let merge_branch = gtk4::Button::with_label("Merge Branch…");
        merge_branch.set_tooltip_text(Some(
            "Merge this worker's isolated branch back into the thread's branch",
        ));
        merge_branch.set_visible(false);
        let actions = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        actions.append(&entry);
        actions.append(&send);
        let controls = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        controls.append(&cancel);
        controls.append(&close);
        controls.append(&merge_branch);
        panel.add_controls(&history);
        panel.add_controls(&state);
        panel.add_controls(&actions);
        panel.add_controls(&controls);
        let inspector = Rc::new(Self {
            worker: worker.to_owned(),
            panel,
            history,
            scopes: RefCell::new(Vec::new()),
            selected: RefCell::new(None),
            action_scope: RefCell::new(None),
            updating: Cell::new(false),
            follow_latest: Cell::new(true),
            entry,
            send,
            cancel,
            close,
            merge_branch,
            state,
        });
        let weak = Rc::downgrade(inner);
        let own = Rc::downgrade(&inspector);
        inspector.history.connect_selected_notify(move |dropdown| {
            let (Some(inner), Some(inspector)) = (weak.upgrade(), own.upgrade()) else {
                return;
            };
            if inspector.updating.get() {
                return;
            }
            inspector.follow_latest.set(false);
            *inspector.selected.borrow_mut() = inspector
                .scopes
                .borrow()
                .get(dropdown.selected() as usize)
                .cloned();
            inspector.panel.reset_steps();
            inner.refresh_worker_inspector();
        });
        for (button, kind) in [
            (&inspector.send, 0),
            (&inspector.cancel, 1),
            (&inspector.close, 2),
        ] {
            let weak = Rc::downgrade(inner);
            let own = Rc::downgrade(&inspector);
            button.connect_clicked(move |_| {
                let (Some(inner),Some(inspector)) = (weak.upgrade(), own.upgrade()) else { return };
                let scope = inspector.action_scope.borrow().clone();
                let Some(scope) = scope else { inner.worker_notice("This worker is not running, so there is nothing to act on."); return };
                let action = match kind {
                    0 => {
                        let text = inspector.entry.text().trim().to_owned();
                        if text.is_empty() { return; }
                        WorkerAction::Send { scope, text }
                    }
                    1 => WorkerAction::Cancel { scope },
                    _ => WorkerAction::Close { scope },
                };
                if inner.backend.worker_action(action) { if kind == 0 { inspector.entry.set_text(""); } }
                else { inner.worker_notice("The worker has moved on, or this action is not available now. Pick its latest run in the history list and try again."); }
            });
        }
        {
            let weak = Rc::downgrade(inner);
            let worker_id = worker.to_owned();
            let dlg_w = inspector.panel.dialog().downgrade();
            inspector.merge_branch.connect_clicked(move |_| {
                if let Some(dialog) = dlg_w.upgrade() {
                    adw::prelude::AdwDialogExt::close(&dialog);
                }
                if let Some(view) = weak
                    .upgrade()
                    .and_then(|i| i.view())
                    .and_then(|v| v.inner())
                {
                    view.emit(super::ViewAction::MergeWorker(worker_id.clone()));
                }
            });
        }
        inspector
    }
}

impl Inner {
    /// Keep the root's request first, then a live worker's. The scope is the one displayed,
    /// never inferred from a request id (which another worker can also use).
    pub(super) fn refresh_interruption(&self) {
        let model = self.model.borrow();
        let workers = self.delegation.borrow();
        let waiting: usize = workers
            .live_histories()
            .map(|(_, history)| history.model.pending_count())
            .sum();
        let root = model.pending_interruption();
        if root.is_some() || waiting == 0 {
            *self.interruption_scope.borrow_mut() = None;
            if waiting == 0 {
                self.interruption.update(&model);
            } else {
                self.interruption
                    .update_pending(root, model.pending_count() + waiting, None);
            }
            return;
        }
        let child = workers.live_histories().find_map(|(worker, history)| {
            history
                .model
                .pending_interruption()
                .map(|pending| (worker, history, pending))
        });
        if let Some((worker, history, pending)) = child {
            *self.interruption_scope.borrow_mut() = Some(history.scope.clone());
            self.interruption
                .update_pending(Some(pending), waiting, Some(&worker.summary.name));
        }
    }

    /// Dangerous permissive mode approves whatever still reaches the thread, its live workers'
    /// approvals included. A worker's session answers its own requests before they are shown
    /// while the root is in the mode (`LiveAuthority::root_bypass`), so what reaches here is a
    /// card already shown when the mode was entered: each is answered Allow (once, no rule) on
    /// the shelf's own route, so the worker re-checks its inherited authority at the answer and
    /// still denies what that forbids. Questions and forms, and a card that offers no Allow,
    /// still wait for the user. Called deferred, never while the supervisor publishes.
    fn allow_worker_requests(self: &Rc<Self>) {
        if self.backend.status().mode != Mode::Bypass {
            return;
        }
        let pending: Vec<(Scope, String)> = self
            .delegation
            .borrow()
            .live_histories()
            .flat_map(|(_, history)| {
                history
                    .model
                    .pending_approvals_offering(Decision::Allow)
                    .into_iter()
                    .map(|request| (history.scope.clone(), request))
            })
            .collect();
        // One attempt per request: one the worker could not take stays on the shelf.
        self.worker_auto_allowed
            .borrow_mut()
            .retain(|tried| pending.contains(tried));
        for (scope, request) in pending {
            if !self
                .worker_auto_allowed
                .borrow_mut()
                .insert((scope.clone(), request.clone()))
            {
                continue;
            }
            tracing::info!("dangerous permissive mode: allowing a delegated agent's request");
            self.worker_request(
                &scope,
                RowEvent::Approve {
                    request,
                    decision: Decision::Allow,
                    custom_rule: None,
                },
            );
        }
    }

    pub(super) fn interruption_row(self: &Rc<Self>, event: RowEvent) {
        let scope = self.interruption_scope.borrow().clone();
        if let Some(scope) = scope {
            self.worker_request(&scope, event);
        } else {
            self.row_event(event);
        }
    }

    pub(super) fn jump_interruption(self: &Rc<Self>, id: &str) {
        let scope = self.interruption_scope.borrow().clone();
        let Some(scope) = scope else {
            self.transcript.focus_pending_card(id);
            return;
        };
        // A queued jump must not land in a replacement process with the same local ids.
        if !self
            .delegation
            .borrow()
            .worker(scope.worker.as_str())
            .is_some_and(|worker| {
                let live = worker.live_scope();
                worker
                    .histories
                    .iter()
                    .any(|history| history.scope == scope && worker.keeps(history, live.as_ref()))
            })
        {
            return;
        }
        if self.open_worker(scope.worker.as_str()) {
            if let Some(inspector) = self.worker_inspector.borrow().clone() {
                *inspector.selected.borrow_mut() = Some(scope);
                inspector.follow_latest.set(false);
                self.refresh_worker_inspector();
                inspector.panel.focus_pending_card(id);
            }
        }
    }

    pub(super) fn queue_worker_flush(self: &Rc<Self>) {
        if self.worker_flush_queued.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        gtk4::glib::idle_add_local_once(move || {
            if let Some(inner) = weak.upgrade() {
                inner.worker_flush_queued.set(false);
                // A worker's run starting or ending changes the parent's status and dots too.
                inner.refresh_status();
                inner.refresh_subagents(&[]);
                inner.refresh_worker_inspector();
                inner.allow_worker_requests();
            }
        });
    }

    pub(super) fn worker_notice(&self, message: &str) {
        #[cfg(test)]
        LAST_WORKER_NOTICE.with(|last| *last.borrow_mut() = Some(message.to_owned()));
        if let Some(overlay) = self.widget.upgrade().and_then(|view| view.toast_overlay()) {
            overlay.add_toast(adw::Toast::new(message));
        }
    }

    fn open_pending_inspect(self: &Rc<Self>) {
        let Some(id) = self.pending_inspect.borrow().clone() else {
            return;
        };
        let open = self.worker_inspector.borrow().clone();
        if let Some(open) = open {
            if open.worker == id {
                self.pending_inspect.borrow_mut().take();
                return;
            }
            if self.delegation.borrow().worker(&id).is_some() {
                open.panel.dialog().force_close();
            }
        }
        if self.open_worker(&id) {
            self.pending_inspect.borrow_mut().take();
        }
    }

    pub(super) fn open_worker(self: &Rc<Self>, id: &str) -> bool {
        if self.delegation.borrow().worker(id).is_none() {
            return false;
        }
        let inspector = Inspector::new(self, id);
        *self.worker_inspector.borrow_mut() = Some(inspector.clone());
        self.refresh_worker_inspector();
        let weak = Rc::downgrade(self);
        let own = Rc::downgrade(&inspector);
        adw::prelude::AdwDialogExt::connect_closed(inspector.panel.dialog(), move |_| {
            if let (Some(inner), Some(closed)) = (weak.upgrade(), own.upgrade()) {
                if inner
                    .worker_inspector
                    .borrow()
                    .as_ref()
                    .is_some_and(|open| Rc::ptr_eq(open, &closed))
                {
                    inner.worker_inspector.borrow_mut().take();
                    inner.delegation.borrow_mut().viewed = None;
                }
            }
        });
        self.present_dialog(inspector.panel.dialog());
        true
    }

    pub(super) fn refresh_worker_inspector(self: &Rc<Self>) {
        let Some(inspector) = self.worker_inspector.borrow().clone() else {
            return;
        };
        let workers = self.delegation.borrow();
        let Some(worker) = workers.worker(&inspector.worker) else {
            return;
        };
        let scopes: Vec<_> = worker
            .histories
            .iter()
            .map(|history| history.scope.clone())
            .collect();
        let live = worker.live_scope();
        let preferred = live
            .as_ref()
            .and_then(|live| {
                scopes
                    .iter()
                    .find(|scope| *scope == live && scope.run.is_some())
                    .cloned()
            })
            .or_else(|| {
                live.as_ref().and_then(|live| {
                    scopes
                        .iter()
                        .rev()
                        .find(|scope| scope.generation == live.generation && scope.run.is_some())
                        .cloned()
                })
            })
            .or_else(|| scopes.last().cloned());
        let previous = inspector.selected.borrow().clone();
        let selected = inspector
            .selected
            .borrow()
            .clone()
            .filter(|scope| !inspector.follow_latest.get() && scopes.contains(scope))
            .or_else(|| preferred.clone());
        if selected != previous {
            inspector.panel.reset_steps();
        }
        let again = selected != previous;
        drop(workers);
        self.read_dropped_run(&inspector.worker, selected.as_ref(), again);
        let workers = self.delegation.borrow();
        let Some(worker) = workers.worker(&inspector.worker) else {
            return;
        };
        if *inspector.scopes.borrow() != scopes {
            let labels: Vec<_> = scopes
                .iter()
                .map(|scope| {
                    format!(
                        "Process {} · {}",
                        scope.generation.0,
                        scope
                            .run
                            .as_ref()
                            .map(|run| format!("Run {}", run.as_str()))
                            .unwrap_or_else(|| "Startup and shutdown".to_owned())
                    )
                })
                .collect();
            let labels: Vec<_> = labels.iter().map(String::as_str).collect();
            inspector.updating.set(true);
            inspector
                .history
                .set_model(Some(&gtk4::StringList::new(&labels)));
            inspector.history.set_selected(
                selected
                    .as_ref()
                    .and_then(|selected| scopes.iter().position(|scope| scope == selected))
                    .map_or(gtk4::INVALID_LIST_POSITION, |index| index as u32),
            );
            inspector.updating.set(false);
            *inspector.scopes.borrow_mut() = scopes;
        }
        let selected_index = selected
            .as_ref()
            .and_then(|selected| {
                inspector
                    .scopes
                    .borrow()
                    .iter()
                    .position(|scope| scope == selected)
            })
            .map_or(gtk4::INVALID_LIST_POSITION, |index| index as u32);
        if inspector.history.selected() != selected_index {
            inspector.updating.set(true);
            inspector.history.set_selected(selected_index);
            inspector.updating.set(false);
        }
        *inspector.selected.borrow_mut() = selected.clone();
        let current = (inspector.scopes.borrow().is_empty() && live.is_some())
            || (selected.is_some()
                && selected == preferred
                && selected
                    .as_ref()
                    .zip(live.as_ref())
                    .is_some_and(|(selected, live)| selected.generation == live.generation));
        *inspector.action_scope.borrow_mut() = if current { live } else { None };
        inspector
            .send
            .set_sensitive(current && worker.summary.controls.send);
        inspector
            .cancel
            .set_sensitive(current && worker.summary.controls.cancel);
        inspector
            .close
            .set_sensitive(current && worker.summary.controls.close);
        let is_worktree = worker.summary.workspace.kind
            == agent_core::delegation::wire::WorkspaceKind::IsolatedWorktree;
        inspector.merge_branch.set_visible(is_worktree);
        inspector
            .merge_branch
            .set_sensitive(is_worktree && worker.summary.run_id.is_none());
        inspector
            .entry
            .set_sensitive(current && worker.summary.controls.send);
        let reading = worker
            .histories
            .iter()
            .find(|history| Some(&history.scope) == selected.as_ref())
            .and_then(|history| history.dropped.as_ref());
        inspector.state.set_text(&format!(
            "{}{}{}",
            worker
                .summary
                .delegation
                .reason
                .as_deref()
                .unwrap_or("Supervised worker"),
            if current {
                ""
            } else {
                " · historical run; controls unavailable"
            },
            match reading {
                Some(d) if d.failed => " · its history could not be read; choose it again to retry",
                Some(_) => " · reading its history…",
                None => "",
            }
        ));
        if let Some(history) = worker
            .histories
            .iter()
            .find(|history| Some(&history.scope) == selected.as_ref())
        {
            let changed = history.dirty.take();
            let mut summary = worker.summary();
            if !current {
                summary.lifecycle = Some(history.state);
                summary.steps = history.model.all_item_ids().len();
                if let (Some(delegation), Some(identity)) =
                    (&mut summary.delegation, &history.identity)
                {
                    delegation.driver = identity.driver;
                    delegation.profile_id = Some(identity.profile_id.clone());
                    delegation.model = identity.model.clone();
                    delegation.effort = identity.effort.clone();
                    summary.driver = Some(identity.driver);
                }
            }
            inspector
                .panel
                .refresh_scoped(&history.model, &summary, &changed);
        } else {
            inspector
                .panel
                .refresh_scoped(&Transcript::new(), &worker.summary(), &HashSet::new());
        }
    }

    /// Notes the run the inspector shows, and reads it from the store if its transcript was
    /// dropped. A failed read is tried again only when the run is chosen `again`.
    fn read_dropped_run(self: &Rc<Self>, worker: &str, scope: Option<&Scope>, again: bool) {
        let mut workers = self.delegation.borrow_mut();
        workers.viewed = scope.cloned();
        let Some(history) = workers
            .records
            .iter_mut()
            .find(|w| w.summary.worker_id.as_str() == worker)
            .and_then(|w| w.histories.iter_mut().find(|h| Some(&h.scope) == scope))
        else {
            return;
        };
        let scope = history.scope.clone();
        let Some(dropped) = history.dropped.as_mut() else {
            return;
        };
        if dropped.loading || (dropped.failed && !again) {
            return;
        }
        let read = self.backend.worker_history(&scope);
        dropped.failed = read.is_none();
        dropped.loading = read.is_some();
        drop(workers);
        let Some(read) = read else { return };
        let weak = Rc::downgrade(self);
        gtk4::glib::MainContext::default().spawn_local(async move {
            let events = read.await;
            let Some(inner) = weak.upgrade() else { return };
            inner.restore_run(&scope, events);
        });
    }

    fn restore_run(self: &Rc<Self>, scope: &Scope, events: Result<Vec<Envelope>, String>) {
        {
            let mut workers = self.delegation.borrow_mut();
            let Some(worker) = workers
                .records
                .iter_mut()
                .find(|w| w.summary.worker_id == scope.worker)
            else {
                return;
            };
            let driver = worker.summary.identity.as_ref().map(|i| i.driver);
            let Some(history) = worker.histories.iter_mut().find(|h| h.scope == *scope) else {
                return;
            };
            let driver = history.identity.as_ref().map(|i| i.driver).or(driver);
            match (events, driver) {
                (Ok(events), Some(driver)) => *history = history.restored(&events, driver),
                _ => {
                    if let Some(dropped) = history.dropped.as_mut() {
                        dropped.loading = false;
                        dropped.failed = true;
                    }
                }
            }
        }
        self.refresh_worker_inspector();
    }

    fn worker_row(self: &Rc<Self>, worker_id: &str, event: RowEvent) {
        let inspector = self.worker_inspector.borrow().clone();
        let Some(inspector) = inspector.filter(|inspector| inspector.worker == worker_id) else {
            return;
        };
        let selected = inspector.selected.borrow().clone();
        let Some(scope) = selected else { return };
        if let RowEvent::Toggle { id, expanded } = event {
            if let Some(worker) = self
                .delegation
                .borrow_mut()
                .records
                .iter_mut()
                .find(|worker| worker.summary.worker_id.as_str() == worker_id)
            {
                if let Some(history) = worker
                    .histories
                    .iter_mut()
                    .find(|history| history.scope == scope)
                {
                    history.model.set_expanded(&id, expanded);
                    history.dirty.get_mut().insert(id);
                }
            }
            self.refresh_worker_inspector();
            return;
        }
        if matches!(
            event,
            RowEvent::LoadDiff { .. }
                | RowEvent::OpenDiff { .. }
                | RowEvent::OpenEditor { .. }
                | RowEvent::OpenLocation { .. }
        ) {
            self.worker_diff(&inspector, &scope, event);
            return;
        }
        if let RowEvent::OpenImage { item, image } = &event {
            let native = self
                .delegation
                .borrow()
                .worker(worker_id)
                .and_then(|w| w.histories.iter().find(|h| h.scope == scope))
                .and_then(|h| h.native_items.get(item).cloned())
                .unwrap_or_default();
            let from = inspector.panel.dialog().clone().upcast();
            let run = image_run(&scope);
            let place = super::image_gallery::OpenedFrom {
                worker: Some(worker_id),
                run: Some(&run),
                item: &native,
            };
            self.open_image(&from, place, image);
            return;
        }
        self.worker_request(&scope, event);
    }

    /// The open worker inspector's dialog, if one is.
    pub(super) fn worker_dialog(&self) -> Option<adw::Dialog> {
        self.worker_inspector
            .borrow()
            .as_ref()
            .map(|inspector| inspector.panel.dialog().clone())
    }

    /// Opens `worker`'s inspector on `run`, whose item `native` (the worker's own id) holds
    /// image `image`, at that step. A worker's ids may come again in another run, so only that
    /// one is taken. False when it, or that part of it, is not loaded.
    pub(super) fn show_worker_image(
        self: &Rc<Self>,
        worker: &str,
        run: &agent_kit::store::ImageRun,
        native: &str,
        image: &str,
    ) -> bool {
        let found = {
            let mut workers = self.delegation.borrow_mut();
            let history = workers
                .records
                .iter_mut()
                .find(|w| w.summary.worker_id.as_str() == worker)
                .and_then(|w| {
                    w.histories.iter_mut().find(|h| {
                        image_run(&h.scope) == *run
                            && h.items
                                .get(native)
                                .is_some_and(|id| h.model.holds_image(id, image))
                    })
                });
            history.map(|h| {
                let id = h.items[native].clone();
                let owners = h.model.open_around(&id);
                h.dirty.get_mut().extend(owners.iter().cloned());
                (h.scope.clone(), id, owners)
            })
        };
        found.is_some_and(|(scope, id, owners)| self.show_worker_step(scope, &id, owners))
    }

    /// Opens the sub-agent [`Workers::nested`] named `id`: its worker's inspector, at that
    /// sub-agent's card. False when `id` is none of those.
    pub(super) fn open_nested(self: &Rc<Self>, id: &str) -> bool {
        let found = {
            let mut workers = self.delegation.borrow_mut();
            let mut histories = workers.records.iter_mut().flat_map(|w| &mut w.histories);
            histories.find_map(|h| {
                let item = id.strip_prefix(&nested_id(&h.scope, ""))?.to_owned();
                h.model.get(&item)?;
                let owners = h.model.open_around(&item);
                h.dirty.get_mut().extend(owners.iter().cloned());
                Some((h.scope.clone(), item, owners))
            })
        };
        found.is_some_and(|(scope, item, owners)| {
            self.show_worker_step(scope, &item, owners);
            true
        })
    }

    /// Opens the inspector of `scope`'s worker on that run, at its step `id`, whose capped lists
    /// are `owners`.
    fn show_worker_step(self: &Rc<Self>, scope: Scope, id: &str, mut owners: Vec<String>) -> bool {
        let worker = scope.worker.as_str();
        // The gallery's dialog gives way, and so does another worker's inspector.
        if let Some(dialog) = self.images_dialog() {
            adw::prelude::AdwDialogExt::close(&dialog);
        }
        let open = self.worker_inspector.borrow().clone();
        if open.as_ref().is_none_or(|i| i.worker != worker) {
            if let Some(other) = open {
                adw::prelude::AdwDialogExt::close(other.panel.dialog());
            }
            if !self.open_worker(worker) {
                return false;
            }
        }
        let Some(inspector) = self.worker_inspector.borrow().clone() else {
            return false;
        };
        inspector.follow_latest.set(false);
        // As when the user picks another run: its steps are built afresh.
        if inspector.selected.replace(Some(scope.clone())).as_ref() != Some(&scope) {
            inspector.panel.reset_steps();
        }
        owners.push(worker.to_owned());
        inspector.panel.uncap(owners);
        self.refresh_worker_inspector();
        inspector.panel.show_step(id)
    }

    fn worker_request(self: &Rc<Self>, scope: &Scope, event: RowEvent) {
        let worker_id = scope.worker.as_str();
        let native = |request: &str| {
            let workers = self.delegation.borrow();
            let worker = workers.worker(worker_id)?;
            let live = worker.live_scope();
            // The live run's history, or an earlier run's that still holds an open request.
            worker
                .histories
                .iter()
                .find(|history| &history.scope == scope && worker.keeps(history, live.as_ref()))
                .and_then(|history| history.native_requests.get(request).cloned())
        };
        let (request, action) = match event {
            RowEvent::Approve {
                request,
                decision,
                custom_rule,
            } => {
                let Some(native) = native(&request) else {
                    self.worker_notice("This approval belongs to a previous worker run.");
                    return;
                };
                (
                    request,
                    WorkerAction::Approve {
                        scope: scope.clone(),
                        request: native,
                        decision,
                        custom_rule,
                    },
                )
            }
            RowEvent::Answer {
                request,
                answers,
                annotations,
            } => {
                let Some(native) = native(&request) else {
                    self.worker_notice("This question belongs to a previous worker run.");
                    return;
                };
                (
                    request,
                    WorkerAction::Answer {
                        scope: scope.clone(),
                        request: native,
                        answers,
                        annotations,
                    },
                )
            }
            RowEvent::Form {
                request,
                action,
                content,
            } => {
                let Some(native) = native(&request) else {
                    self.worker_notice("This form belongs to a previous worker run.");
                    return;
                };
                (
                    request,
                    WorkerAction::Form {
                        scope: scope.clone(),
                        request: native,
                        action,
                        content,
                    },
                )
            }
            _ => return,
        };
        // Clone just the small local update discriminator before handing ownership away.
        let mark = match &action {
            WorkerAction::Approve { decision, .. } => Some(*decision),
            _ => None,
        };
        let is_form = matches!(&action, WorkerAction::Form { .. });
        if !self.backend.worker_action(action) {
            self.worker_notice("This worker request is no longer answerable.");
            return;
        }
        if let Some(worker) = self
            .delegation
            .borrow_mut()
            .records
            .iter_mut()
            .find(|worker| worker.summary.worker_id.as_str() == worker_id)
        {
            if let Some(history) = worker
                .histories
                .iter_mut()
                .find(|history| &history.scope == scope)
            {
                let changes = if let Some(decision) = mark {
                    history.model.mark_approval_sent(&request, decision)
                } else if is_form {
                    history.model.mark_form_sent(&request)
                } else {
                    history.model.mark_questions_sent(&request)
                };
                history.note(changes);
            }
        }
        self.refresh_worker_inspector();
        self.refresh_status();
    }

    fn worker_diff(self: &Rc<Self>, inspector: &Rc<Inspector>, scope: &Scope, event: RowEvent) {
        let parent: gtk4::Widget = self.transcript.widget().clone().upcast();
        let (id, how) = match event {
            RowEvent::LoadDiff { id } => (id, None),
            RowEvent::OpenDiff { id } => (id, Some(false)),
            RowEvent::OpenEditor { id } => (id, Some(true)),
            // A path the worker named is its own workspace's.
            RowEvent::OpenLocation { location } => {
                match self.backend.worker_diff_source(scope) {
                    Some(source) => source.open_location(location, parent),
                    None => self.worker_notice(NO_WORKER_FILES),
                }
                return;
            }
            _ => return,
        };
        let ask = {
            let workers = self.delegation.borrow();
            workers
                .worker(&inspector.worker)
                .and_then(|worker| {
                    worker
                        .histories
                        .iter()
                        .find(|history| history.scope == *scope)
                })
                .and_then(|history| {
                    let item = history.model.get(&id)?;
                    let super::model::Body::Tool(tool) = &item.body else {
                        return None;
                    };
                    Some(DiffAsk {
                        item: history.native_items.get(&id)?.clone(),
                        input: tool.input.clone().unwrap_or_else(|| {
                            serde_json::from_str(&tool.input_text)
                                .unwrap_or(serde_json::Value::Null)
                        }),
                    })
                })
        };
        let source = self.backend.worker_diff_source(scope);
        let (Some(ask), Some(source)) = (ask, source) else {
            inspector.panel.show_diff(
                &id,
                &Err("No diff is available for this worker's recorded turn.".to_owned()),
            );
            return;
        };
        match how {
            Some(false) => return source.open_external(ask),
            Some(true) => return source.open_in_editor(ask, parent),
            None => {}
        }
        let weak: Weak<Inspector> = Rc::downgrade(inspector);
        let scope = scope.clone();
        source.load(
            ask,
            Box::new(move |reply| {
                if let Some(inspector) = weak.upgrade() {
                    if inspector.selected.borrow().as_ref() == Some(&scope) {
                        inspector.panel.show_diff(&id, &reply);
                    }
                }
            }),
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use agent_core::delegation::identity::Identity;
    use agent_core::delegation::wire::{
        Controls, DelegationStatus, DelegationStatusCode, ThisRunSupport, WorkspaceInfo,
        WorkspaceKind,
    };
    use agent_core::delegation::{ProcessGeneration, ProfileId, RunId};
    use agent_core::event::{Decision, ItemKind, ResponseCapability, StreamKind, TurnState};
    use serde_json::json;

    fn scope(worker: &str, generation: u64, run: &str) -> Scope {
        Scope {
            root: WorkerId::parse("w_rootroot").expect("root"),
            worker: WorkerId::parse(worker).expect("worker"),
            generation: ProcessGeneration(generation),
            run: Some(RunId::parse(run).expect("run")),
        }
    }

    fn summary(worker: &str, run: &str) -> WorkerSummary {
        WorkerSummary {
            worker_id: WorkerId::parse(worker).expect("worker"),
            parent_id: Some(WorkerId::parse("w_rootroot").expect("root")),
            name: "Builder".into(),
            origin: WorkerOrigin::Supervised,
            state: WorkerState::Running,
            run_id: Some(RunId::parse(run).expect("run")),
            run_state: None,
            identity: Some(Identity::new(
                Driver::Codex,
                ProfileId::parse("test").expect("profile"),
            )),
            depth: 1,
            can_spawn: false,
            controls: Controls {
                send: true,
                this_run: ThisRunSupport::Strict,
                cancel: true,
                close: true,
            },
            task_mode: None,
            workspace: WorkspaceInfo {
                kind: WorkspaceKind::SharedReadOnly,
                path: None,
                base_commit: None,
            },
            delegation: DelegationStatus::new(DelegationStatusCode::Available),
            last_activity: None,
            waiting_on_user: false,
            usage: None,
            updated_at: "2026-10-15T00:00:00Z".into(),
        }
    }

    fn feed(workers: &mut Workers, scope: &Scope, envelope: Envelope) {
        workers.apply(
            &ScopedEnvelope {
                scope: scope.clone(),
                envelope,
            },
            false,
        );
    }

    fn a_run(run: &str) -> Vec<Envelope> {
        vec![
            Envelope::new(Event::TurnStarted { model: None }),
            Envelope::item_started("reply", ItemKind::AssistantMessage, "", None, None),
            Envelope::delta("reply", StreamKind::Assistant, format!("answer of {run}")),
            Envelope::turn_completed(TurnState::Completed, None),
        ]
    }

    #[test]
    fn only_a_workers_last_runs_keep_their_transcripts() {
        let mut workers = Workers::default();
        workers.registry(&[summary("w_workerAA", "r_runNumber7")]);
        let scopes: Vec<_> = (1..=7)
            .map(|n| scope("w_workerAA", n, &format!("r_runNumber{n}")))
            .collect();
        for (n, scope) in scopes.iter().enumerate() {
            for envelope in a_run(&n.to_string()) {
                feed(&mut workers, scope, envelope);
            }
        }
        workers.finish_replay();
        let histories = |workers: &Workers| {
            let worker = workers.worker("w_workerAA").expect("worker");
            worker
                .histories
                .iter()
                .map(|h| (h.dropped.is_none(), h.model.order().len()))
                .collect::<Vec<_>>()
        };
        let mut expected = vec![(false, 0); 3];
        expected.extend(vec![(true, 1); 4]);
        assert_eq!(histories(&workers), expected);
        let worker = workers.worker("w_workerAA").expect("worker");
        assert_eq!(worker.summary().steps, 7, "dropped steps still count");
        // Read back, it is the run it was; a later event for a dropped one waits in the store.
        let restored = worker.histories[0].restored(&a_run("0"), Driver::Codex);
        assert_eq!(restored.model.order().len(), 1);
        assert_eq!(restored.state, WorkerState::Completed);
        feed(&mut workers, &scopes[0], a_run("late").remove(2));
        assert_eq!(histories(&workers), expected);
    }

    #[test]
    fn child_turn_usage_and_identical_native_items_stay_inside_their_scope() {
        let mut root = Transcript::new();
        root.apply(
            &Envelope::new(Event::TurnStarted {
                model: Some("root-model".into()),
            }),
            Driver::Claude,
        );
        root.apply(
            &Envelope::new(Event::UsageUpdated {
                used: 42,
                max: Some(100),
                auto_compact_at: None,
                estimated: false,
            }),
            Driver::Claude,
        );
        let mut workers = Workers::default();
        workers.registry(&[
            summary("w_workerAA", "r_firstRun"),
            summary("w_workerBB", "r_secondRun"),
        ]);
        for (worker, run, text) in [
            ("w_workerAA", "r_firstRun", "first"),
            ("w_workerBB", "r_secondRun", "second"),
        ] {
            let scope = scope(worker, 1, run);
            feed(
                &mut workers,
                &scope,
                Envelope::item_started(
                    "same-native-item",
                    ItemKind::AssistantMessage,
                    "",
                    None,
                    None,
                ),
            );
            feed(
                &mut workers,
                &scope,
                Envelope::delta("same-native-item", StreamKind::Assistant, text),
            );
            feed(
                &mut workers,
                &scope,
                Envelope::new(Event::UsageUpdated {
                    used: 999,
                    max: Some(1000),
                    auto_compact_at: None,
                    estimated: false,
                }),
            );
            feed(
                &mut workers,
                &scope,
                Envelope::turn_completed(TurnState::Completed, None),
            );
        }
        assert!(
            root.running,
            "a child's completion never completes the root turn"
        );
        assert_eq!(root.gauge.as_ref().expect("gauge").used, 42);
        assert!(root.order().is_empty());
        for (worker, text) in [("w_workerAA", "first"), ("w_workerBB", "second")] {
            let history = &workers.worker(worker).expect("worker").histories[0];
            let item = history
                .model
                .get(history.items.get("same-native-item").expect("opaque item"))
                .expect("item");
            assert!(format!("{:?}", item.body).contains(text));
            assert_eq!(history.native_items[&item.id], "same-native-item");
        }
    }

    /// Codex's report of one sub-agent of its own.
    fn listed(id: &str) -> Envelope {
        Envelope::new(Event::WorkersUpdated {
            workers: vec![agent_core::event::WorkerSnapshot {
                id: id.into(),
                name: Some(id.into()),
                task: Some("Look".into()),
                state: WorkerState::Running,
                activity: None,
                delegation: None,
            }],
            waiting_for: Vec::new(),
        })
    }

    /// What a worker's own provider starts hangs from the worker, or from the sub-agent that
    /// started it, under ids no other run or worker has; a worker started by a worker names it.
    #[test]
    fn a_workers_own_sub_agents_hang_from_it() {
        let mut workers = Workers::default();
        let mut second = summary("w_childtwo", "r_runother");
        second.parent_id = Some(WorkerId::parse("w_childone").expect("worker"));
        let mut first = summary("w_childone", "r_runfirst");
        // Claude's are calls in its own steps; Codex's, calls it lists as workers of its own.
        first.identity = Some(Identity::new(
            Driver::Claude,
            ProfileId::parse("test").expect("profile"),
        ));
        workers.registry(&[first, second]);
        // Whichever of the two a message is between is the one whose line it runs along.
        let [root, one, two] = ["w_rootroot", "w_childone", "w_childtwo"]
            .map(|id| WorkerId::parse(id).expect("worker"));
        assert_eq!(
            workers.heard(&one, &two),
            vec![News::Told("w_childtwo".into())]
        );
        assert_eq!(
            workers.heard(&two, &one),
            vec![News::Said("w_childtwo".into())]
        );
        assert_eq!(
            workers.heard(&root, &one),
            vec![News::Told("w_childone".into())]
        );
        let parents: Vec<_> = workers.summaries().into_iter().map(|a| a.parent).collect();
        assert_eq!(
            parents,
            [Some("w_rootroot".to_owned()), Some("w_childone".to_owned())]
        );

        let start = |id: &str, parent: Option<&str>| {
            let input = json!({"subagent_type": id, "description": "Look"});
            Envelope::item_started(id, ItemKind::Subagent, "Task", Some(input), parent)
        };
        let run = scope("w_childone", 1, "r_runfirst");
        feed(&mut workers, &run, start("outer", None));
        feed(&mut workers, &run, start("inner", Some("outer")));
        feed(
            &mut workers,
            &scope("w_childtwo", 1, "r_runother"),
            listed("outer"),
        );
        let nested = workers.nested();
        let ids: Vec<String> = nested.iter().map(|a| a.id.clone()).collect();
        assert_eq!(workers.begun, ids, "each seen to start, by its card's id");
        let names: Vec<_> = nested.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["outer", "inner", "outer"]);
        assert_eq!(nested[0].parent.as_deref(), Some("w_childone"));
        assert_eq!(nested[1].parent.as_ref(), Some(&nested[0].id));
        assert_eq!(nested[2].parent.as_deref(), Some("w_childtwo"));
        assert_ne!(nested[0].id, nested[2].id);

        // A new run starts again with none.
        feed(
            &mut workers,
            &scope("w_childone", 1, "r_runsecond"),
            start("later", None),
        );
        let names: Vec<_> = workers.nested().into_iter().map(|a| a.name).collect();
        assert_eq!(names, ["later", "outer"]);
    }

    fn claude_worker(worker: &str, run: &str) -> WorkerSummary {
        let mut claude = summary(worker, run);
        let profile = ProfileId::parse("test").expect("profile");
        claude.identity = Some(Identity::new(Driver::Claude, profile));
        claude
    }

    fn in_background(kind: BackgroundTaskKind, call: Option<&str>) -> Envelope {
        Envelope::new(Event::BackgroundTasks {
            tasks: vec![BackgroundTask {
                id: "b1".into(),
                kind,
                description: Some("cargo test".into()),
                tool_use_id: call.map(Into::into),
            }],
        })
    }

    /// Two workers' tasks of one id are two, each under whichever of its worker's agents started
    /// it, readable only where the agent shares it; they outlive the run, never the process.
    #[test]
    fn a_workers_background_tasks_are_its_own_and_go_with_its_process() {
        let mut workers = Workers::default();
        workers.registry(&[
            claude_worker("w_childone", "r_runfirst"),
            summary("w_childtwo", "r_runother"),
        ]);
        let first = scope("w_childone", 1, "r_runfirst");
        let input = json!({"subagent_type": "Explore", "description": "Look"});
        let agent = Envelope::item_started("outer", ItemKind::Subagent, "Task", Some(input), None);
        let input = json!({"command": "cargo test"});
        let call = Envelope::item_started(
            "call",
            ItemKind::Command,
            "Bash",
            Some(input),
            Some("outer"),
        );
        let shell = BackgroundTaskKind::Shell;
        for envelope in [agent, call, in_background(shell, Some("call"))] {
            feed(&mut workers, &first, envelope);
        }
        feed(
            &mut workers,
            &scope("w_childtwo", 1, "r_runother"),
            in_background(shell, None),
        );
        let up = |generation| move |_: &WorkerId| Some(ProcessGeneration(generation));
        let tasks = workers.tasks(up(1));
        assert_eq!(tasks.len(), 2);
        assert_ne!(tasks[0].key(), tasks[1].key(), "one id, two tasks");
        assert_eq!(tasks[0].owner.as_ref(), Some(&workers.nested()[0].id));
        assert_eq!(tasks[1].owner.as_deref(), Some("w_childtwo"));
        assert!(tasks[0].openable);
        assert!(!tasks[1].openable, "Codex shares no output");

        assert!(workers.tasks(|_| None).is_empty(), "no process, no task");
        assert!(workers.tasks(up(2)).is_empty(), "nor another process's");

        // A sub-agent with a card of its own is not shown again as a task.
        let agent = BackgroundTaskKind::Agent;
        feed(&mut workers, &first, in_background(agent, Some("outer")));
        assert_eq!(workers.tasks(up(1)).len(), 1);
        feed(&mut workers, &first, in_background(shell, Some("call")));

        // Its next run has not the sub-agent: the task stays, under the worker.
        feed(
            &mut workers,
            &scope("w_childone", 1, "r_runsecond"),
            Envelope::new(Event::TurnStarted { model: None }),
        );
        let tasks = workers.tasks(up(1));
        assert_eq!(tasks[0].owner.as_deref(), Some("w_childone"));

        // An older process says nothing of the newer one.
        feed(
            &mut workers,
            &scope("w_childone", 2, "r_runthird"),
            in_background(shell, None),
        );
        feed(
            &mut workers,
            &first,
            Envelope::new(Event::BackgroundTasks { tasks: Vec::new() }),
        );
        assert_eq!(workers.tasks(up(2)).len(), 1);
    }

    /// A worker's background command has a card, and its output is read from that worker alone.
    /// When the worker is gone the dialog keeps what it read and says no more can be.
    #[test]
    #[ignore = "native GTK; run alone in an isolated display"]
    fn native_a_workers_background_output_is_read_from_it() {
        let ctx = crate::testutil::native_init();
        let backend = Rc::new(Backend {
            actions: RefCell::new(Vec::new()),
            diff_scopes: RefCell::new(Vec::new()),
            root_answers: Cell::new(0),
            mode: Cell::new(Mode::Ask),
            process: Cell::new(Some(ProcessGeneration(1))),
            reads: RefCell::default(),
        });
        let view = ChatView::new(backend.clone());
        let inner = view.inner().expect("inner");
        let window = adw::Window::new();
        window.set_default_size(700, 700);
        window.set_content(Some(&view));
        window.present();
        let subscriber = view.delegation_subscriber("root-thread");
        subscriber.registry("root-thread", &[claude_worker("w_workerAA", "r_firstRun")]);
        subscriber.scoped(&ScopedEnvelope {
            scope: scope("w_workerAA", 1, "r_firstRun"),
            envelope: in_background(BackgroundTaskKind::Shell, None),
        });
        let panel = inner.activity_panel.clone();
        let has_card = || panel.listed().iter().any(|(name, ..)| name == "cargo test");
        assert!(crate::testutil::pump_until(&ctx, 5, has_card));
        let key = inner.delegation.borrow().tasks(|_| backend.process.get())[0].key();
        let key = super::super::activity_panel::Key::Task(key);
        assert_eq!(panel.starter(&key).as_deref(), Some("Builder"));
        panel.set_expanded(true);
        crate::testutil::settle(&ctx);
        crate::testutil::capture_window(window.upcast_ref(), "activity-panel-worker-task");

        inner.open_card(&key);
        let dialog = inner.task_panel.borrow().clone().expect("the output");
        let (worker, task, reply) = backend.reads.borrow_mut().pop().expect("read at once");
        assert_eq!((worker.as_str(), task.as_str()), ("w_workerAA", "b1"));
        reply(Ok(
            json!({"output": "ok\n", "total_bytes": 3, "truncated": false}),
        ));
        assert_eq!(dialog.shown().0, "ok\n");
        let asked = || !backend.reads.borrow().is_empty();
        assert!(crate::testutil::pump_until(&ctx, 5, asked), "read again");

        backend.process.set(None);
        let lost = || dialog.shown().1.contains("no longer running");
        assert!(crate::testutil::pump_until(&ctx, 5, lost));
        let (_, _, late) = backend
            .reads
            .borrow_mut()
            .pop()
            .expect("the read still out");
        late(Err("the agent stopped".into()));
        assert!(lost(), "a late answer changes nothing");
        assert_eq!(dialog.shown().0, "ok\n", "what was read stays");
        crate::testutil::settle(&ctx);
        crate::testutil::capture_window(window.upcast_ref(), "activity-panel-worker-lost");
        assert!(backend.reads.borrow().is_empty(), "nothing more is asked");
        window.destroy();
    }

    #[test]
    fn generation_history_keeps_requests_opaque_and_old_cards_expire() {
        let mut workers = Workers::default();
        workers.registry(&[summary("w_workerAA", "r_firstRun")]);
        let approval = || {
            Envelope::new(Event::ApprovalRequested {
                tool: "shell".into(),
                title: None,
                input: json!({"command":"true"}),
                reason: None,
                options: vec![Decision::Allow, Decision::Deny],
                response: ResponseCapability::Live,
                remembers: None,
            })
            .request("native-request-never-a-root-request")
        };
        feed(
            &mut workers,
            &scope("w_workerAA", 1, "r_firstRun"),
            approval(),
        );
        workers.registry(&[summary("w_workerAA", "r_secondRun")]);
        feed(
            &mut workers,
            &scope("w_workerAA", 2, "r_secondRun"),
            approval(),
        );
        workers.registry(&[summary("w_workerAA", "r_secondRun")]);
        let worker = workers.worker("w_workerAA").expect("worker");
        assert_eq!(worker.histories.len(), 2, "rebind history is retained");
        assert_eq!(
            worker.live_scope(),
            Some(scope("w_workerAA", 2, "r_secondRun"))
        );
        for history in &worker.histories {
            let request = &history.requests["native-request-never-a-root-request"];
            assert!(request.starts_with("delegated-request-"));
            let item = history
                .model
                .get(&format!("approval:{request}"))
                .expect("approval");
            let super::super::model::Body::Approval(approval) = &item.body else {
                panic!("approval")
            };
            if history.scope.generation.0 == 1 {
                assert_eq!(approval.state, super::super::model::ApprovalState::Expired);
            } else {
                assert_eq!(approval.state, super::super::model::ApprovalState::Pending);
            }
        }
    }

    #[test]
    fn an_overflowing_backlog_gives_one_notice_until_the_registry_drains_it() {
        let mut workers = Workers::default();
        let scoped = scope("w_workerAA", 1, "r_firstRun");
        let mut notices = 0;
        for _ in 0..200 {
            feed(
                &mut workers,
                &scoped,
                Envelope::new(Event::TurnStarted { model: None }),
            );
            notices += usize::from(workers.take_overflow_notice());
        }
        assert_eq!(notices, 1);
        workers.registry(&[summary("w_workerAA", "r_firstRun")]);
        assert!(workers.pending.is_empty());
        assert!(!workers.take_overflow_notice());
        let other = scope("w_workerBB", 1, "r_firstRun");
        for _ in 0..65 {
            feed(
                &mut workers,
                &other,
                Envelope::new(Event::TurnStarted { model: None }),
            );
        }
        assert!(
            workers.take_overflow_notice(),
            "a new backlog is told again"
        );
    }

    #[test]
    fn out_of_order_registry_events_are_bounded_and_wrong_roots_are_refused() {
        let mut workers = Workers::default();
        let scoped = scope("w_workerAA", 1, "r_firstRun");
        for _ in 0..65 {
            feed(
                &mut workers,
                &scoped,
                Envelope::new(Event::TurnStarted { model: None }),
            );
        }
        assert_eq!(workers.pending.len(), 64);
        assert!(workers.overflowed);
        workers.registry(&[summary("w_workerAA", "r_firstRun")]);
        assert!(workers.pending.is_empty());
        let mut wrong = scoped.clone();
        wrong.root = WorkerId::parse("w_otherroo").expect("root");
        feed(
            &mut workers,
            &wrong,
            Envelope::turn_completed(TurnState::Completed, None),
        );
        assert!(
            workers.worker("w_workerAA").expect("worker").histories[0]
                .model
                .running
        );
    }

    /// A closed worker's history is replayed with its scope asked before every event, as the
    /// view does: what a later event adds is not lost to an early settling.
    #[test]
    fn a_closed_workers_replayed_history_is_settled_only_at_its_end() {
        let steps = vec![agent_core::event::PlanStep {
            text: "Read the code".into(),
            status: agent_core::event::StepStatus::InProgress,
        }];
        let started = Envelope::new(Event::TurnStarted { model: None });
        let planned = Envelope::new(Event::PlanUpdated {
            steps: steps.clone(),
        });
        let completed = Envelope::turn_completed(TurnState::Completed, None);
        // The second history lost its end: it is settled all the same. The third arrives before
        // its worker is listed.
        for (events, listed_first) in [
            (
                vec![started.clone(), planned.clone(), completed.clone()],
                true,
            ),
            (vec![started.clone(), planned.clone()], true),
            (vec![started, planned, completed], false),
        ] {
            let mut closed = summary("w_workerAA", "r_firstRun");
            closed.state = WorkerState::Closed;
            closed.run_id = None;
            let mut workers = Workers::default();
            if listed_first {
                workers.registry(std::slice::from_ref(&closed));
            }
            let run = scope("w_workerAA", 1, "r_firstRun");
            for envelope in events {
                workers.set_scope(&run.worker, None);
                workers.apply(
                    &ScopedEnvelope {
                        scope: run.clone(),
                        envelope,
                    },
                    true,
                );
            }
            if !listed_first {
                workers.registry(std::slice::from_ref(&closed));
            }
            workers.finish_replay();
            let model = &workers.worker("w_workerAA").expect("worker").histories[0].model;
            assert!(!model.running);
            assert!(model.order().iter().any(|id| matches!(
                &model.get(id).expect("item").body,
                super::super::model::Body::Plan { steps: shown, .. } if *shown == steps
            )));
        }
    }

    #[test]
    fn queued_worker_scope_comes_only_from_the_backend() {
        let mut workers = Workers::default();
        workers.registry(&[summary("w_workerAA", "r_firstRun")]);
        assert!(workers
            .worker("w_workerAA")
            .expect("worker")
            .live_scope()
            .is_none());
        let authoritative = scope("w_workerAA", 0, "r_firstRun");
        let worker = authoritative.worker.clone();
        workers.set_scope(&worker, Some(scope("w_workerBB", 0, "r_firstRun")));
        assert!(workers
            .worker("w_workerAA")
            .expect("worker")
            .live_scope()
            .is_none());
        workers.set_scope(&worker, Some(authoritative.clone()));
        assert_eq!(
            workers.worker("w_workerAA").expect("worker").live_scope(),
            Some(authoritative)
        );
        assert!(workers
            .worker("w_workerAA")
            .expect("worker")
            .histories
            .is_empty());
    }

    struct Backend {
        actions: RefCell<Vec<WorkerAction>>,
        diff_scopes: RefCell<Vec<Scope>>,
        root_answers: Cell<u32>,
        mode: Cell<Mode>,
        /// The generation of every worker's process, and what was asked of one.
        process: Cell<Option<ProcessGeneration>>,
        reads: RefCell<Vec<(String, String, crate::chat::ControlReply)>>,
    }

    impl crate::chat::ChatBackend for Backend {
        fn worker_action(&self, action: WorkerAction) -> bool {
            self.actions.borrow_mut().push(action);
            true
        }
        fn worker_process(&self, _: &WorkerId) -> Option<ProcessGeneration> {
            self.process.get()
        }
        fn worker_task_output(
            &self,
            worker: &WorkerId,
            generation: ProcessGeneration,
            task: &str,
            reply: crate::chat::ControlReply,
        ) -> bool {
            let up = self.process.get() == Some(generation);
            if up {
                let read = (worker.as_str().to_owned(), task.to_owned(), reply);
                self.reads.borrow_mut().push(read);
            }
            up
        }
        fn worker_diff_source(&self, scope: &Scope) -> Option<Rc<dyn crate::chat::DiffSource>> {
            self.diff_scopes.borrow_mut().push(scope.clone());
            None
        }
        fn send_prompt(&self, _: &str) {}
        fn interrupt(&self) {}
        fn respond_approval(&self, _: &str, _: Decision) {
            self.root_answers.set(self.root_answers.get() + 1);
        }
        fn answer_questions(&self, _: &str, _: serde_json::Value, _: Option<serde_json::Value>) {
            self.root_answers.set(self.root_answers.get() + 1);
        }
        fn switch(&self, _: Driver, _: Option<String>, _: Option<String>) {}
        fn reload_session(&self) {}
        fn set_mode(&self, _: agent_core::adapter::Mode) {}
        fn control(&self, _: agent_core::adapter::Control) -> String {
            String::new()
        }
        fn status(&self) -> crate::chat::SessionStatus {
            let mut status = super::super::tests::status_of(Driver::Claude);
            status.mode = self.mode.get();
            status
        }
    }

    /// Choosing a run whose transcript was dropped reads it back from the backend.
    #[test]
    #[ignore = "native GTK layout; run alone in an isolated display"]
    fn native_a_dropped_run_is_read_back_when_chosen() {
        struct Stored(RefCell<Vec<Scope>>);
        impl crate::chat::ChatBackend for Stored {
            fn worker_history(&self, scope: &Scope) -> Option<crate::chat::RunRead> {
                self.0.borrow_mut().push(scope.clone());
                Some(std::boxed::Box::pin(async { Ok(a_run("1")) }))
            }
            fn send_prompt(&self, _: &str) {}
            fn interrupt(&self) {}
            fn respond_approval(&self, _: &str, _: Decision) {}
            fn answer_questions(
                &self,
                _: &str,
                _: serde_json::Value,
                _: Option<serde_json::Value>,
            ) {
            }
            fn switch(&self, _: Driver, _: Option<String>, _: Option<String>) {}
            fn reload_session(&self) {}
            fn set_mode(&self, _: agent_core::adapter::Mode) {}
            fn control(&self, _: agent_core::adapter::Control) -> String {
                String::new()
            }
            fn status(&self) -> crate::chat::SessionStatus {
                super::super::tests::status_of(Driver::Claude)
            }
        }
        let ctx = crate::testutil::native_init();
        let backend = Rc::new(Stored(RefCell::default()));
        let view = ChatView::new(backend.clone());
        let window = adw::Window::new();
        window.set_default_size(700, 700);
        adw::prelude::AdwWindowExt::set_content(&window, Some(&view));
        window.present();
        let inner = view.inner().expect("inner");
        let first = scope("w_workerAA", 1, "r_runNumber1");
        {
            let mut workers = inner.delegation.borrow_mut();
            workers.registry(&[summary("w_workerAA", "r_runNumber7")]);
            for n in 1..=7 {
                let scope = scope("w_workerAA", n, &format!("r_runNumber{n}"));
                for envelope in a_run(&n.to_string()) {
                    feed(&mut workers, &scope, envelope);
                }
            }
        }
        assert!(inner.open_worker("w_workerAA"));
        assert!(backend.0.borrow().is_empty(), "the live run is held");
        let inspector = inner.worker_inspector.borrow().clone().expect("inspector");
        inspector.history.set_selected(0);
        let items = || {
            let workers = inner.delegation.borrow();
            let worker = workers.worker("w_workerAA").expect("worker");
            worker.histories[0].model.order().len()
        };
        assert!(crate::testutil::pump_until(&ctx, 10, || items() == 1));
        assert_eq!(*backend.0.borrow(), [first]);
        assert!(!inspector.state.text().contains("reading"));
        window.destroy();
    }

    /// Every image of the thread and its workers is listed from the store's answer, and its link
    /// goes to it: an earlier run's step, older than the steps the inspector first builds, is
    /// opened and brought into view, in its own run though a later one has the same id and
    /// image; a message of the thread closes what covers it; and one older than the loaded
    /// history opens the stored conversation around it.
    #[test]
    #[ignore = "native GTK layout; run alone in an isolated display"]
    fn native_an_images_link_goes_to_where_it_sits() {
        use agent_core::attachment::{user_message_input, AttachmentRef, Origin};
        use agent_kit::store::{ImagePlace, ImageRun, ImageWorker, StoredEvent, StoredImage};

        struct Source(Vec<StoredImage>, Cell<usize>, Vec<StoredEvent>);
        impl crate::chat::ImageSource for Source {
            fn read(&self) -> crate::chat::ImagesRead {
                self.1.set(self.1.get() + 1);
                let images = self.0.clone();
                std::boxed::Box::pin(async move { Ok(images) })
            }
            fn around(
                &self,
                place: &ImagePlace,
                run: Option<&ImageRun>,
            ) -> crate::chat::AroundRead {
                assert_eq!((place.seq, run.map(|r| r.generation)), (7, Some(1)));
                let events = self.2.clone();
                std::boxed::Box::pin(async move { Ok(events) })
            }
        }

        let ctx = crate::testutil::native_init();
        let backend = Rc::new(Backend {
            actions: RefCell::new(Vec::new()),
            diff_scopes: RefCell::new(Vec::new()),
            root_answers: Cell::new(0),
            mode: Cell::new(Mode::Ask),
            process: Cell::new(None),
            reads: RefCell::default(),
        });
        let view = ChatView::new(backend);
        let inner = view.inner().expect("inner");
        let gallery = view.image_gallery().expect("gallery");
        let page = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        view.set_hexpand(true);
        page.append(&view);
        page.append(&gallery);
        let window = adw::Window::new();
        window.set_default_size(1200, 800);
        window.set_content(Some(&page));

        // Real stored images (in the test's own data folder), so the tiles draw their thumbnails.
        let store = crate::attachments::blob_store().expect("a data folder");
        let image = |colour: [u8; 4], origin| -> AttachmentRef {
            let pixels = colour.repeat(640 * 480);
            store
                .ingest_rgba(640, 480, pixels, None, origin)
                .expect("stored")
                .meta
        };
        let (mine, theirs, gone) = (
            image([200, 80, 80, 255], Origin::User),
            image([80, 160, 90, 255], Origin::ToolResult),
            image([80, 100, 200, 255], Origin::ToolResult),
        );
        view.replay(&[Envelope::item_started(
            "u",
            ItemKind::UserMessage,
            "look at this",
            user_message_input(false, std::slice::from_ref(&mine)),
            None,
        )]);
        let subscriber = view.delegation_subscriber("root-thread");
        subscriber.registry("root-thread", &[summary("w_workerAA", "r_secondRun")]);
        let first = scope("w_workerAA", 1, "r_firstRun");
        let second = scope("w_workerAA", 2, "r_secondRun");
        for (scope, steps) in [(&first, 90), (&second, 3)] {
            for i in 0..steps {
                subscriber.replayed(&ScopedEnvelope {
                    scope: scope.clone(),
                    envelope: Envelope::item_started(
                        format!("step{i}"),
                        ItemKind::FileRead,
                        "Read a file",
                        None,
                        None,
                    ),
                });
            }
        }
        // The same native id holds the same image in both runs.
        for scope in [&first, &second] {
            subscriber.replayed(&ScopedEnvelope {
                scope: scope.clone(),
                envelope: Envelope::new(Event::Attachments {
                    refs: vec![theirs.clone()],
                })
                .item("step2"),
            });
        }
        let place = ImagePlace {
            thread: "kid".into(),
            seq: 7,
        };
        let worker = |item: &str, image: &AttachmentRef| StoredImage {
            worker: Some(ImageWorker {
                id: "w_workerAA".into(),
                name: "Reviewer".into(),
                run: Some(image_run(&first)),
            }),
            item: Some(item.into()),
            image: image.clone(),
            driver: Some("codex".into()),
            place: place.clone(),
        };
        let mut stored = vec![Envelope::item_started(
            "agent",
            ItemKind::Subagent,
            "Task",
            None,
            None,
        )];
        stored.extend((0..30).map(|i| {
            Envelope::item_started(
                format!("old{i}"),
                ItemKind::FileRead,
                "Read a file",
                None,
                None,
            )
        }));
        stored.push(Envelope::item_started(
            "before",
            ItemKind::FileRead,
            "Read a picture",
            None,
            Some("agent"),
        ));
        stored.push(
            Envelope::new(Event::Attachments {
                refs: vec![gone.clone()],
            })
            .item("before"),
        );
        let stored = (1..)
            .zip(stored)
            .map(|(seq, envelope)| StoredEvent {
                seq,
                driver: Some("codex".into()),
                envelope,
            })
            .collect();
        let source = Rc::new(Source(
            vec![
                worker("before", &gone),
                StoredImage {
                    worker: None,
                    item: Some("u".into()),
                    image: mine.clone(),
                    driver: None,
                    place: place.clone(),
                },
                worker("step2", &theirs),
            ],
            Cell::new(0),
            stored,
        ));
        view.set_image_source(source.clone());
        window.present();
        crate::testutil::settle(&ctx);
        let links = || -> Vec<gtk4::Button> {
            let mut links: Vec<_> = crate::testutil::descendants(&gallery)
                .into_iter()
                .filter(|w| w.has_css_class("gallery-context"))
                .filter_map(|w| w.downcast::<gtk4::Button>().ok())
                .collect();
            // The grid recycles its tiles, so their order in the widget tree is not the page's:
            // sort by where each is drawn, row by row.
            links.sort_by_key(|b| {
                b.compute_point(&gallery, &gtk4::graphene::Point::new(0.0, 0.0))
                    .map_or((i32::MAX, i32::MAX), |p| (p.y() as i32, p.x() as i32))
            });
            links
        };
        let shown = links();
        assert_eq!(shown.len(), 3, "the store's whole list, newest first");
        assert_eq!(source.1.get(), 1);
        assert!(crate::testutil::pump_until(&ctx, 5, || {
            !crate::testutil::descendants(&gallery)
                .iter()
                .any(|w| w.has_css_class("loading"))
        }));
        assert!(!crate::testutil::descendants(&gallery)
            .iter()
            .any(|w| w.has_css_class("image-unavailable")));
        crate::testutil::capture_window(window.upcast_ref(), "thread-images-gallery");

        shown[0].emit_clicked();
        let inspector = inner.worker_inspector.borrow().clone().expect("inspector");
        assert_eq!(*inspector.selected.borrow(), Some(first));
        let id = {
            let workers = inner.delegation.borrow();
            let worker = workers.worker("w_workerAA").expect("worker");
            worker.histories[0].items["step2"].clone()
        };
        assert!(crate::testutil::pump_until(&ctx, 5, || inspector
            .panel
            .step_in_view(&id)));
        crate::testutil::capture_window(window.upcast_ref(), "thread-images-context");
        // It stays there once everything settled, though the panel opened on its end.
        crate::testutil::settle(&ctx);
        assert!(inspector.panel.step_in_view(&id));

        shown[1].emit_clicked();
        assert!(crate::testutil::pump_until(&ctx, 5, || inner
            .worker_inspector
            .borrow()
            .is_none()));
        assert!(crate::testutil::pump_until(&ctx, 5, || view
            .item_in_view("u")
            .0));

        // Going on to another image drops the answer still on its way for the one before.
        shown[2].emit_clicked();
        shown[1].emit_clicked();
        crate::testutil::settle(&ctx);
        assert!(inner.stored_context().is_none());

        shown[2].emit_clicked();
        assert!(crate::testutil::pump_until(&ctx, 5, || inner
            .stored_context()
            .is_some_and(|panel| panel.step_in_view("before"))));
        assert!(inner.worker_inspector.borrow().is_none());
        crate::testutil::capture_window(window.upcast_ref(), "thread-images-earlier");
        adw::prelude::AdwDialogExt::close(inner.stored_context().expect("open").dialog());
        assert!(crate::testutil::pump_until(&ctx, 5, || inner
            .stored_context()
            .is_none()));

        // A new image of a worker has the shown gallery read again.
        subscriber.scoped(&ScopedEnvelope {
            scope: second,
            envelope: Envelope::new(Event::Attachments { refs: vec![gone] }).item("step1"),
        });
        assert!(crate::testutil::pump_until(&ctx, 5, || source.1.get() == 2));

        // A sub-agent the worker's own provider started opens the worker at that sub-agent.
        let run = scope("w_workerAA", 2, "r_nestedRun");
        subscriber.scoped(&ScopedEnvelope {
            scope: run.clone(),
            envelope: listed("own"),
        });
        crate::testutil::settle(&ctx);
        let nested = inner.delegation.borrow().nested();
        assert_eq!(nested.len(), 1);
        inner.open_subagent(&nested[0].id);
        let inspector = inner.worker_inspector.borrow().clone().expect("inspector");
        assert_eq!(*inspector.selected.borrow(), Some(run));
        assert!(!inner.open_nested("w_workerAA/2/r_nestedRun/none"));
        window.destroy();
    }

    /// Called by the existing construction smoke test on its private display.
    pub(crate) fn ui_checks() {
        worker_shelf_ui_checks();
        inspect_before_listed_ui_checks();
        bypass_allows_worker_requests_ui_checks();
        requests_across_runs_ui_checks();
        let backend = Rc::new(Backend {
            actions: RefCell::new(Vec::new()),
            diff_scopes: RefCell::new(Vec::new()),
            root_answers: Cell::new(0),
            mode: Cell::new(Mode::Ask),
            process: Cell::new(None),
            reads: RefCell::default(),
        });
        let view = ChatView::new(backend.clone());
        let subscriber = view.delegation_subscriber("root-thread");
        subscriber.registry("unrelated", &[summary("w_workerAA", "r_firstRun")]);
        let inner = view.inner().expect("inner");
        assert!(inner.delegation.borrow().summaries().is_empty());
        subscriber.registry("root-thread", &[summary("w_workerAA", "r_firstRun")]);
        let scope1 = scope("w_workerAA", 1, "r_firstRun");
        subscriber.scoped(&ScopedEnvelope {
            scope: scope1.clone(),
            envelope: Envelope::item_started(
                "native-edit",
                ItemKind::FileChange,
                "Edit child file",
                Some(json!({"file_path":"child.rs"})),
                None,
            ),
        });
        subscriber.scoped(&ScopedEnvelope {
            scope: scope1.clone(),
            envelope: Envelope::new(Event::ApprovalRequested {
                tool: "Edit".into(),
                title: None,
                input: json!({"file_path":"child.rs"}),
                reason: None,
                options: vec![Decision::Allow, Decision::Deny],
                response: ResponseCapability::Live,
                remembers: None,
            })
            .request("native-permission")
            .item("native-edit"),
        });
        inner.refresh_subagents(&[]);
        // A worker's request holds up its parent as the parent's own would, and the worker's
        // agent is lit beside the parent's.
        inner.refresh_status();
        assert_eq!(inner.thinking.shown().as_deref(), Some("Needs approval"));
        assert!(
            inner.interruption.revealer.reveals_child(),
            "a child's approval must reach the parent's pinned shelf"
        );
        assert_eq!(
            inner.thinking.dot_states(),
            ["lead", "dimmed", "working", "dimmed"]
        );
        assert!(inner.open_worker("w_workerAA"));
        let inspector = inner.worker_inspector.borrow().clone().expect("inspector");
        assert_eq!(
            inspector.panel.steps_shown(),
            2,
            "same file-change and approval cards"
        );
        assert_eq!(
            inner.subagent_button.state().2,
            ["w_workerAA"],
            "one canonical worker row"
        );
        let (request, item) = {
            let workers = inner.delegation.borrow();
            let history = &workers.worker("w_workerAA").expect("worker").histories[0];
            (
                history.requests["native-permission"].clone(),
                history.items["native-edit"].clone(),
            )
        };
        inner.worker_row(
            "w_workerAA",
            RowEvent::Approve {
                request,
                decision: Decision::Allow,
                custom_rule: None,
            },
        );
        assert!(
            matches!(backend.actions.borrow().last(),Some(WorkerAction::Approve{scope,request,..}) if scope==&scope1&&request=="native-permission")
        );
        assert_eq!(backend.root_answers.get(), 0);
        // A worker's edit is not the root's to review: its card in the inspector offers no
        // comment, though the root's own transcript cards do.
        assert_eq!(inspector.panel.takes_comments(&item), Some(false));
        let edit_item = item.clone();
        inner.worker_row("w_workerAA", RowEvent::LoadDiff { id: item });
        assert_eq!(
            backend.diff_scopes.borrow().as_slice(),
            std::slice::from_ref(&scope1)
        );
        // A worker's file link asks for that worker's files; with none reachable it says so.
        LAST_WORKER_NOTICE.with(|last| *last.borrow_mut() = None);
        inner.worker_row(
            "w_workerAA",
            RowEvent::OpenLocation {
                location: agent_kit::editor::Location {
                    path: "child.rs".into(),
                    line: Some(3),
                    column: None,
                },
            },
        );
        assert_eq!(
            backend.diff_scopes.borrow().as_slice(),
            [scope1.clone(), scope1.clone()]
        );
        assert_eq!(
            LAST_WORKER_NOTICE
                .with(|last| last.borrow().clone())
                .as_deref(),
            Some(NO_WORKER_FILES)
        );
        inner.refresh_worker_inspector();
        inspector.panel.updated.take();
        inner.refresh_worker_inspector();
        assert!(
            inspector.panel.updated.borrow().is_empty(),
            "a flush with nothing new updates no row"
        );
        subscriber.scoped(&ScopedEnvelope {
            scope: scope1.clone(),
            envelope: Envelope::delta("native-edit", StreamKind::ToolOutput, "more"),
        });
        inner.refresh_worker_inspector();
        assert_eq!(
            inspector.panel.updated.take(),
            std::slice::from_ref(&edit_item),
            "only the row the delta is for"
        );
        inspector.entry.set_text("Continue the child task");
        inspector.send.emit_clicked();
        assert!(
            matches!(backend.actions.borrow().last(),Some(WorkerAction::Send{scope,text}) if scope==&scope1&&text=="Continue the child task")
        );
        subscriber.registry("root-thread", &[summary("w_workerAA", "r_secondRun")]);
        let scope2 = scope("w_workerAA", 2, "r_secondRun");
        subscriber.scoped(&ScopedEnvelope {
            scope: scope2.clone(),
            envelope: Envelope::new(Event::TurnStarted { model: None }),
        });
        inner.refresh_worker_inspector();
        assert_eq!(*inspector.selected.borrow(), Some(scope2));
        assert_eq!(inspector.scopes.borrow().len(), 2);
        inspector.history.set_selected(0);
        assert_eq!(*inspector.selected.borrow(), Some(scope1));
        assert!(
            !inspector.send.is_sensitive(),
            "history cannot send into the replacement run"
        );
        assert!(inspector.action_scope.borrow().is_none());
        let count = backend.actions.borrow().len();
        inspector.send.emit_clicked();
        assert_eq!(
            backend.actions.borrow().len(),
            count,
            "even a queued click cannot retarget a historical inspector"
        );
        assert!(
            inner.model.borrow().order().is_empty(),
            "child rows never enter root transcript"
        );
        // The parent's own turn is not running, but its worker's is: the parent waits on it.
        inner.refresh_status();
        assert_eq!(
            inner.thinking.shown().as_deref(),
            Some("Waiting on 1 background task…")
        );
        assert_eq!(
            inner.thinking.dot_states(),
            ["lead", "dimmed", "working", "dimmed"]
        );
        // Between runs a worker is idle: its agent dims, and nothing holds the parent.
        let mut idle = summary("w_workerAA", "r_secondRun");
        idle.run_id = None;
        idle.state = WorkerState::Waiting;
        subscriber.registry("root-thread", &[idle]);
        inner.refresh_status();
        assert_eq!(inner.thinking.shown(), None);
    }

    /// A worker asked for before the registry lists it is inspected once it does, once.
    fn inspect_before_listed_ui_checks() {
        let view = ChatView::new(Rc::new(Backend {
            actions: RefCell::new(Vec::new()),
            diff_scopes: RefCell::new(Vec::new()),
            root_answers: Cell::new(0),
            mode: Cell::new(Mode::Ask),
            process: Cell::new(None),
            reads: RefCell::default(),
        }));
        let subscriber = view.delegation_subscriber("root-thread");
        let inner = view.inner().expect("inner");
        view.inspect_worker("w_workerAA");
        assert!(inner.worker_inspector.borrow().is_none());
        subscriber.registry("root-thread", &[summary("w_workerAA", "r_firstRun")]);
        let open = inner.worker_inspector.borrow().clone().expect("inspector");
        assert_eq!(open.worker, "w_workerAA");
        view.inspect_worker("w_workerAA");
        let again = inner.worker_inspector.borrow().clone().expect("inspector");
        assert!(Rc::ptr_eq(&open, &again));
        open.panel.dialog().force_close();
    }

    fn worker_shelf_ui_checks() {
        let backend = Rc::new(Backend {
            actions: RefCell::new(Vec::new()),
            diff_scopes: RefCell::new(Vec::new()),
            root_answers: Cell::new(0),
            mode: Cell::new(Mode::Ask),
            process: Cell::new(None),
            reads: RefCell::default(),
        });
        let view = ChatView::new(backend.clone());
        let subscriber = view.delegation_subscriber("root-thread");
        let inner = view.inner().expect("inner");
        let mut first = summary("w_workerAA", "r_firstRun");
        first.name = "First worker".into();
        let mut second = summary("w_workerBB", "r_firstRun");
        second.name = "Second worker".into();
        subscriber.registry("root-thread", &[first.clone(), second.clone()]);
        let first_scope = scope("w_workerAA", 1, "r_firstRun");
        let second_scope = scope("w_workerBB", 1, "r_firstRun");
        let approval = |request: &str| {
            Envelope::new(Event::ApprovalRequested {
                tool: "Bash".into(),
                title: None,
                input: json!({"command":"true"}),
                reason: None,
                options: vec![Decision::Allow, Decision::Deny],
                response: ResponseCapability::Live,
                remembers: None,
            })
            .request(request)
        };
        for (scope, request) in [
            (&first_scope, "same-id"),
            (&first_scope, "later"),
            (&second_scope, "same-id"),
        ] {
            subscriber.scoped(&ScopedEnvelope {
                scope: scope.clone(),
                envelope: approval(request),
            });
        }
        // Root and child request ids can collide. Root requests retain their existing route.
        view.apply(&approval("delegated-request-1"));
        assert!(inner.interruption_scope.borrow().is_none());
        assert_eq!(inner.interruption.shown().1, 4);
        inner.interruption.allow_btn.emit_clicked();
        assert_eq!(backend.root_answers.get(), 1);
        assert!(backend.actions.borrow().is_empty());
        assert_eq!(
            inner.interruption_scope.borrow().as_ref(),
            Some(&first_scope)
        );
        assert_eq!(
            inner.interruption.shown(),
            ("First worker: Approval required: Bash".into(), 3)
        );

        // The shelf answers without an inspector being open and advances to the next request.
        assert!(inner.worker_inspector.borrow().is_none());
        inner.interruption.allow_btn.emit_clicked();
        assert!(
            matches!(backend.actions.borrow().last(), Some(WorkerAction::Approve {scope, request, decision: Decision::Allow, ..}) if scope == &first_scope && request == "later")
        );
        assert_eq!(inner.interruption.shown().1, 2);
        inner.interruption.jump_btn.emit_clicked();
        let inspector = inner
            .worker_inspector
            .borrow()
            .clone()
            .expect("review opens worker");
        assert_eq!(*inspector.selected.borrow(), Some(first_scope.clone()));
        // Even another worker's open inspector cannot redirect the shelf's response.
        assert!(inner.open_worker("w_workerBB"));
        assert!(inner.interruption.answer(Decision::Deny));
        assert!(
            matches!(backend.actions.borrow().last(), Some(WorkerAction::Approve {scope, request, decision: Decision::Deny, ..}) if scope == &first_scope && request == "same-id")
        );
        assert_eq!(
            inner.interruption_scope.borrow().as_ref(),
            Some(&second_scope)
        );
        assert_eq!(
            inner.interruption.shown().0,
            "Second worker: Approval required: Bash"
        );

        // An event can invalidate the displayed scope before its queued repaint. Reject a
        // click in that interval even with a permissive backend, and never answer the root.
        second.run_id = Some(RunId::parse("r_secondRun").expect("run"));
        subscriber.registry("root-thread", &[first, second]);
        let actions = backend.actions.borrow().len();
        inner.interruption.allow_btn.emit_clicked();
        assert_eq!(backend.actions.borrow().len(), actions);
        assert_eq!(backend.root_answers.get(), 1);
        inner.refresh_status();
        assert!(!inner.interruption.revealer.reveals_child());

        let replacement = scope("w_workerBB", 2, "r_secondRun");
        subscriber.scoped(&ScopedEnvelope {
            scope: replacement.clone(),
            envelope: Envelope::new(Event::QuestionRequested {
                questions: vec![],
                source: agent_core::event::QuestionSource::Agent,
            })
            .request("question"),
        });
        inner.refresh_status();
        assert!(inner.interruption.revealer.reveals_child());
        assert!(!super::super::interruption::placed(
            &inner.interruption.allow_btn
        ));
        inner.interruption.jump_btn.emit_clicked();
        let inspector = inner
            .worker_inspector
            .borrow()
            .clone()
            .expect("question review");
        assert_eq!(*inspector.selected.borrow(), Some(replacement.clone()));
        subscriber.scoped(&ScopedEnvelope {
            scope: replacement.clone(),
            envelope: Envelope::new(Event::ApprovalExpired).request("question"),
        });
        subscriber.scoped(&ScopedEnvelope {
            scope: replacement.clone(),
            envelope: Envelope::new(Event::ApprovalRequested {
                tool: super::super::permission::TOOL.into(),
                title: None,
                input: json!({}),
                reason: None,
                options: vec![Decision::Allow, Decision::Deny],
                response: ResponseCapability::Live,
                remembers: None,
            })
            .request("permissions"),
        });
        inner.refresh_status();
        assert!(
            !inner.interruption.answer(Decision::Allow),
            "a cut permission list still needs full review"
        );
        assert!(!super::super::interruption::placed(
            &inner.interruption.allow_btn
        ));
        subscriber.scoped(&ScopedEnvelope {
            scope: replacement,
            envelope: Envelope::new(Event::ApprovalResolved {
                decision: Decision::Deny,
            })
            .request("permissions"),
        });
        inner.refresh_status();
        assert!(!inner.interruption.revealer.reveals_child());
        assert!(
            inner
                .model
                .borrow()
                .order()
                .iter()
                .all(|id| id == "approval:delegated-request-1"),
            "worker requests stay outside the root transcript"
        );
    }

    /// Dangerous permissive mode answers a live worker's approvals Allow, once each, and
    /// nothing else: not its questions, not a card without Allow, not the root's own requests.
    fn bypass_allows_worker_requests_ui_checks() {
        let backend = Rc::new(Backend {
            actions: RefCell::new(Vec::new()),
            diff_scopes: RefCell::new(Vec::new()),
            root_answers: Cell::new(0),
            mode: Cell::new(Mode::Ask),
            process: Cell::new(None),
            reads: RefCell::default(),
        });
        let view = ChatView::new(backend.clone());
        let subscriber = view.delegation_subscriber("root-thread");
        let inner = view.inner().expect("inner");
        subscriber.registry("root-thread", &[summary("w_workerAA", "r_firstRun")]);
        let live = scope("w_workerAA", 1, "r_firstRun");
        let approval = |request: &str, options: Vec<Decision>| {
            Envelope::new(Event::ApprovalRequested {
                tool: "Bash".into(),
                title: None,
                input: json!({"command":"true"}),
                reason: None,
                options,
                response: ResponseCapability::Live,
                remembers: None,
            })
            .request(request)
        };
        for envelope in [
            approval("run", vec![Decision::Allow, Decision::Deny]),
            approval("deny-only", vec![Decision::Deny, Decision::Cancel]),
            Envelope::new(Event::QuestionRequested {
                questions: vec![],
                source: agent_core::event::QuestionSource::Agent,
            })
            .request("question"),
        ] {
            subscriber.scoped(&ScopedEnvelope {
                scope: live.clone(),
                envelope,
            });
        }
        view.apply(&approval("root-own", vec![Decision::Allow, Decision::Deny]));

        // Outside Bypass every request waits for the user.
        inner.allow_worker_requests();
        assert!(backend.actions.borrow().is_empty());

        backend.mode.set(Mode::Bypass);
        inner.allow_worker_requests();
        let allowed: Vec<_> = backend
            .actions
            .borrow()
            .iter()
            .map(|action| match action {
                WorkerAction::Approve {
                    scope,
                    request,
                    decision,
                    custom_rule,
                } => {
                    assert_eq!(scope, &live);
                    assert!(custom_rule.is_none(), "an automatic answer keeps no rule");
                    (request.clone(), *decision)
                }
                _ => panic!("only approvals are answered"),
            })
            .collect();
        assert_eq!(allowed, [("run".to_owned(), Decision::Allow)]);
        assert_eq!(
            backend.root_answers.get(),
            0,
            "the root's own card is its own"
        );

        // Answered once: a later sweep does not send it again.
        inner.allow_worker_requests();
        assert_eq!(backend.actions.borrow().len(), 1);

        // A request arriving while in Bypass is answered too.
        subscriber.scoped(&ScopedEnvelope {
            scope: live,
            envelope: approval("later", vec![Decision::Allow, Decision::Deny]),
        });
        inner.allow_worker_requests();
        assert!(
            matches!(backend.actions.borrow().last(), Some(WorkerAction::Approve { request, decision: Decision::Allow, .. }) if request == "later")
        );
        assert_eq!(backend.actions.borrow().len(), 2);
    }

    /// Requests left open by run A of a process stay answerable once run B has started, by the
    /// user and by dangerous permissive mode, and a resolution reported in run B settles the
    /// card in run A's history.
    fn requests_across_runs_ui_checks() {
        requests_across_runs(true);
        requests_across_runs(false);
    }

    /// One view per answerer: the user's answer or dangerous permissive mode's.
    fn requests_across_runs(by_user: bool) {
        let backend = Rc::new(Backend {
            actions: RefCell::new(Vec::new()),
            diff_scopes: RefCell::new(Vec::new()),
            root_answers: Cell::new(0),
            mode: Cell::new(Mode::Ask),
            process: Cell::new(None),
            reads: RefCell::default(),
        });
        let view = ChatView::new(backend.clone());
        let subscriber = view.delegation_subscriber("root-thread");
        let inner = view.inner().expect("inner");
        subscriber.registry("root-thread", &[summary("w_workerAA", "r_firstRun")]);
        let run_a = scope("w_workerAA", 1, "r_firstRun");
        let approval = |request: &str| {
            Envelope::new(Event::ApprovalRequested {
                tool: "Bash".into(),
                title: None,
                input: json!({"command":"true"}),
                reason: None,
                options: vec![Decision::Allow, Decision::Deny],
                response: ResponseCapability::Live,
                remembers: None,
            })
            .request(request)
        };
        for request in ["a", "b"] {
            subscriber.scoped(&ScopedEnvelope {
                scope: run_a.clone(),
                envelope: approval(request),
            });
        }
        // Run B starts in the same process; both requests are still open.
        let mut next = summary("w_workerAA", "r_secondRun");
        next.waiting_on_user = true;
        next.state = WorkerState::Waiting;
        subscriber.registry("root-thread", &[next]);
        let run_b = scope("w_workerAA", 1, "r_secondRun");
        subscriber.scoped(&ScopedEnvelope {
            scope: run_b.clone(),
            envelope: Envelope::new(Event::TurnStarted { model: None }),
        });
        // The provider reports a answered in run B: only b stays pending, in run A's history.
        subscriber.scoped(&ScopedEnvelope {
            scope: run_b,
            envelope: Envelope::new(Event::ApprovalExpired).request("a"),
        });
        let (local_a, local_b) = {
            let workers = inner.delegation.borrow();
            let worker = workers.worker("w_workerAA").expect("worker");
            let history = worker
                .histories
                .iter()
                .find(|h| h.scope == run_a)
                .expect("run A history");
            assert_eq!(
                history.model.pending_approvals_offering(Decision::Allow),
                [history.requests["b"].clone()],
                "only the unsettled request stays pending"
            );
            (history.requests["a"].clone(), history.requests["b"].clone())
        };
        assert!(local_a != local_b);
        // The user answers b from run A's card, opened in the worker's inspector.
        if by_user {
            assert!(inner.open_worker("w_workerAA"));
            let inspector = inner.worker_inspector.borrow().clone().expect("inspector");
            *inspector.selected.borrow_mut() = Some(run_a.clone());
            inner.worker_row(
                "w_workerAA",
                RowEvent::Approve {
                    request: local_b,
                    decision: Decision::Allow,
                    custom_rule: None,
                },
            );
        } else {
            // Dangerous permissive mode answers it too, once.
            backend.mode.set(Mode::Bypass);
            inner.allow_worker_requests();
        }
        assert!(
            matches!(backend.actions.borrow().as_slice(), [WorkerAction::Approve { scope, request, .. }] if scope == &run_a && request == "b")
        );
    }

    #[test]
    fn a_request_stays_answerable_in_a_later_run_of_the_same_process() {
        let mut workers = Workers::default();
        workers.registry(&[summary("w_workerAA", "r_firstRun")]);
        feed(
            &mut workers,
            &scope("w_workerAA", 1, "r_firstRun"),
            Envelope::new(Event::ApprovalRequested {
                tool: "shell".into(),
                title: None,
                input: json!({"command":"true"}),
                reason: None,
                options: vec![Decision::Allow, Decision::Deny],
                response: ResponseCapability::Live,
                remembers: None,
            })
            .request("native-1"),
        );
        // The next run starts in the same process while the request is still open.
        let mut next = summary("w_workerAA", "r_secondRun");
        next.waiting_on_user = true;
        workers.registry(&[next]);
        assert_eq!(workers.needs_user(), Some(Activity::NeedsApproval));
        // Once the worker no longer waits on the user, the old run's card is stale.
        workers.registry(&[summary("w_workerAA", "r_secondRun")]);
        assert_eq!(workers.needs_user(), None);
    }

    #[test]
    fn a_worker_with_an_open_request_and_no_run_is_active_and_waiting() {
        let mut asking = summary("w_workerAA", "r_firstRun");
        asking.state = WorkerState::Waiting;
        asking.run_id = None;
        asking.waiting_on_user = true;
        let mut workers = Workers::default();
        workers.registry(&[asking]);
        let agents = workers.summaries();
        assert!(agents[0].running() && agents[0].active() && !agents[0].idle());
        assert_eq!(agents[0].state_label(), "waiting");
        assert_eq!(
            super::super::subagents::count_text(&agents),
            "1 active · 0 finished"
        );
    }

    #[test]
    fn a_cancelled_worker_is_idle_and_not_counted_as_active() {
        let mut idle = summary("w_workerAA", "r_firstRun");
        idle.state = WorkerState::Waiting;
        idle.run_id = None;
        let mut asking = summary("w_workerBB", "r_secondRun");
        asking.state = WorkerState::Waiting;
        asking.waiting_on_user = true;
        let mut working = summary("w_workerCC", "r_thirdRun");
        working.state = WorkerState::Running;
        let mut workers = Workers::default();
        workers.registry(&[idle, asking, working]);
        let agents = workers.summaries();
        let labels: Vec<_> = agents.iter().map(|a| a.state_label()).collect();
        assert_eq!(labels, ["idle", "waiting", "running"]);
        assert!(agents[0].idle() && !agents[0].running());
        assert!(agents[1].running() && agents[2].running());
        assert_eq!(
            super::super::subagents::count_text(&agents),
            "2 active · 1 finished"
        );
    }

    #[test]
    fn heard_maps_parent_child_and_peer_messages_to_card_pulses() {
        let root = WorkerId::parse("w_root0000").unwrap();
        let a = WorkerId::parse("w_workerAA").unwrap();
        let b = WorkerId::parse("w_workerBB").unwrap();
        let mut wa = summary(a.as_str(), "r_firstRun");
        wa.parent_id = Some(root.clone());
        let mut wb = summary(b.as_str(), "r_secondRun");
        wb.parent_id = Some(root.clone());
        let mut workers = Workers::default();
        workers.registry(&[wa, wb]);

        assert_eq!(workers.heard(&root, &a), vec![News::Told(a.to_string())]);
        assert_eq!(workers.heard(&a, &root), vec![News::Said(a.to_string())]);
        assert_eq!(
            workers.heard(&a, &b),
            vec![News::Said(a.to_string()), News::Told(b.to_string())]
        );
    }
}
