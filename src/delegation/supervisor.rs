use super::ipc::IpcServer;
use super::seam::{
    BindingRequest, ChildStop, ConnId, DelegationHooks, PreparedBinding, Role, RuntimeDir,
    WorkerSubscriber,
};
use super::services::AppServices;
use crate::agent_proc::ExitWatch;
use crate::chat::session::ChatSession;
use crate::config::Profile;
use agent_core::adapter::{Driver, Mode};
use agent_core::delegation::authority::{revocation, RevocationEvent, RevocationScope, TaskMode};
use agent_core::delegation::correlation::ObservedCalls;
use agent_core::delegation::route::{RouteQuery, RouteSpec};
use agent_core::delegation::wire::WorkerSummary;
use agent_core::delegation::{
    admit_route, AuthorityEpoch, CapabilityToken, ErrorCode, InstanceNonce, Limits, OperationId,
    ProcessGeneration, RunId, ToolError, WorkerId,
};
use agent_core::event::WorkerState;
use agent_core::serde_name::parse_lenient;
use agent_kit::store::delegation::{RootRow, WorkerRow};
use agent_kit::store::delegation_typed::NewRoot;
use gtk4::{gio, glib};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::time::Instant;

pub(crate) trait RouteTable {
    fn admit(&self, q: &RouteQuery) -> RouteSpec;
}

const PREPARE_REVOCATION_WAIT: std::time::Duration = std::time::Duration::from_secs(60);
pub(super) const HISTORY_EVENTS: usize = 4096;
pub(super) const HISTORY_BYTES: usize = 4 * 1024 * 1024;

/// Returns the stored events of one run of a worker, oldest first.
pub(crate) fn run_events(
    s: &agent_kit::store::Store,
    scope: &agent_core::delegation::scope::Scope,
) -> agent_kit::store::Result<Vec<agent_core::event::Envelope>> {
    let Some(worker) = s.delegation_worker(scope.worker.as_str())? else {
        return Ok(Vec::new());
    };
    let Some(thread) = worker.backing_thread_id.as_deref() else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut bytes = 0usize;
    let mut after = None;
    let mut run: Option<RunId> = None;
    let mut generation = ProcessGeneration(0);
    loop {
        let page = s.events(thread, after, 256)?;
        if page.is_empty() {
            return Ok(out);
        }
        for (seq, envelope) in page {
            after = Some(seq);
            let own = s
                .delegation_event_links(seq)?
                .into_iter()
                .rfind(|l| l.worker_id == worker.id)
                .map(|l| {
                    (
                        ProcessGeneration::from_stored(l.process_generation),
                        l.run_id.and_then(|r| RunId::parse(&r).ok()),
                    )
                });
            let (at_generation, at_run) = own.unwrap_or_else(|| (generation, run.clone()));
            if !matches!(envelope.event, agent_core::event::Event::Attachments { .. }) {
                generation = at_generation;
                run.clone_from(&at_run);
            }
            if at_generation != scope.generation || at_run != scope.run {
                continue;
            }
            bytes += serde_json::to_vec(&envelope)?.len();
            if bytes > HISTORY_BYTES || out.len() >= HISTORY_EVENTS {
                out.push(agent_core::event::Envelope::new(
                    agent_core::event::Event::Notice {
                        text: "This run is cut short here; the rest is available through \
                               paginated worker read."
                            .to_owned(),
                    },
                ));
                return Ok(out);
            }
            out.push(envelope);
        }
    }
}

/// Buffers committed live delivery while a history snapshot is read.
struct ReplayGate {
    subscriber: Weak<dyn WorkerSubscriber>,
    buffered: RefCell<Vec<(Option<i64>, agent_core::delegation::scope::ScopedEnvelope)>>,
    bytes: std::cell::Cell<usize>,
    overflow: std::cell::Cell<bool>,
}
impl WorkerSubscriber for ReplayGate {
    fn registry(&self, thread: &str, workers: &[WorkerSummary]) {
        if let Some(s) = self.subscriber.upgrade() {
            s.registry(thread, workers);
        }
    }
    fn spoke(&self, from: &WorkerId, to: &WorkerId) {
        if let Some(s) = self.subscriber.upgrade() {
            s.spoke(from, to);
        }
    }
    fn scoped(&self, env: &agent_core::delegation::scope::ScopedEnvelope) {
        self.hold(env, None);
    }
    fn committed(&self, env: &agent_core::delegation::scope::ScopedEnvelope, seq: i64) {
        self.hold(env, Some(seq));
    }
}
impl ReplayGate {
    fn hold(&self, env: &agent_core::delegation::scope::ScopedEnvelope, seq: Option<i64>) {
        let bytes = super::publish::encoded_len(&env.envelope);
        if self.buffered.borrow().len() >= HISTORY_EVENTS
            || self.bytes.get().saturating_add(bytes) > HISTORY_BYTES
        {
            self.overflow.set(true);
            return;
        }
        self.bytes.set(self.bytes.get() + bytes);
        self.buffered.borrow_mut().push((seq, env.clone()));
    }
}

#[cfg(test)]
mod tests;

const REVOKE_WRITE_WAIT: std::time::Duration = std::time::Duration::from_secs(60);
pub(crate) struct P1Routes;
impl RouteTable for P1Routes {
    fn admit(&self, q: &RouteQuery) -> RouteSpec {
        admit_route(q)
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RootTurnGate {
    Proceed,
    Deferred,
}
pub(super) struct RootRt {
    pub row: RootRow,
    pub revoking: bool,
    pub revision: u64,
    pub closed: bool,
    pub transferring: bool,
}
impl RootRt {
    /// Creates a root just registered.
    pub fn new(row: RootRow) -> Self {
        Self {
            row,
            revoking: false,
            revision: 0,
            closed: false,
            transferring: false,
        }
    }
}
pub(super) struct GenRt {
    pub watch: ExitWatch,
    pub overlay: Option<PathBuf>,
}
pub(super) struct TokenSlot {
    pub epoch: AuthorityEpoch,
    pub generation: ProcessGeneration,
    pub token: CapabilityToken,
    pub consumed_by: Option<u32>,
    pub live_conn: Option<ConnId>,
    pub pid: Option<u32>,
    pub issued: Instant,
}
impl TokenSlot {
    /// Creates a capability issued now.
    pub fn new(
        epoch: AuthorityEpoch,
        generation: ProcessGeneration,
        token: CapabilityToken,
        pid: Option<u32>,
    ) -> Self {
        Self {
            epoch,
            generation,
            token,
            consumed_by: None,
            live_conn: None,
            pid,
            issued: Instant::now(),
        }
    }
}
/// The requests a worker has put to the user that nobody has answered yet.
#[derive(Debug, Default)]
pub(super) struct OpenRequests {
    open: std::collections::BTreeSet<(ProcessGeneration, String)>,
    pub outcome: Option<String>,
}
impl OpenRequests {
    /// Follows one event of `generation`'s process.
    pub fn apply(&mut self, generation: ProcessGeneration, env: &agent_core::event::Envelope) {
        use agent_core::event::{Event, QuestionSource, TurnState};
        let key = || (generation, env.request.clone().unwrap_or_default());
        match &env.event {
            Event::ApprovalRequested { .. }
            | Event::FormRequested { .. }
            | Event::QuestionRequested {
                source: QuestionSource::Agent,
                ..
            } => {
                self.open.retain(|(g, _)| *g >= generation);
                self.open.insert(key());
            }
            Event::ApprovalResolved { .. }
            | Event::ApprovalExpired
            | Event::QuestionResolved { .. }
            | Event::FormResolved { .. } => {
                self.open.remove(&key());
            }
            Event::TurnCompleted {
                state: TurnState::Interrupted,
                ..
            }
            | Event::SessionExited { .. } => self.clear_generation(generation),
            _ => {}
        }
    }
    /// Forgets every request a generation's process made.
    pub fn clear_generation(&mut self, generation: ProcessGeneration) {
        self.open.retain(|(g, _)| *g != generation);
    }
    /// Whether `generation`'s process has a request open.
    pub fn any_in(&self, generation: ProcessGeneration) -> bool {
        self.open.iter().any(|(g, _)| *g == generation)
    }
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.open.is_empty()
    }
}
pub(super) struct WorkerRt {
    pub row: WorkerRow,
    pub root: WorkerId,
    pub driver: Driver,
    pub mode: Mode,
    pub generation: ProcessGeneration,
    pub rotating_generation: Option<ProcessGeneration>,
    pub preparing: bool,
    pub registration_off: bool,
    pub switch_revision: u64,
    pub switch_original: Option<(u64, Driver, String)>,
    pub switch_registration_off: bool,
    pub session: Option<Rc<ChatSession>>,
    pub root_session: Weak<ChatSession>,
    pub staged: Option<PreparedBinding>,
    pub pending_overlay: Option<PathBuf>,
    pub token: Option<TokenSlot>,
    pub generations: BTreeMap<ProcessGeneration, GenRt>,
    pub observed: ObservedCalls,
    pub seen_calls: std::collections::VecDeque<agent_core::delegation::correlation::InvocationKey>,
    pub run: Option<RunId>,
    pub last_run: Option<RunId>,
    pub pending: Option<super::seam::DelegatedInput>,
    pub dispatching: bool,
    pub readback: super::readback::Readback,
    pub opened_run: Option<RunId>,
    pub told_run: Option<RunId>,
    pub told_generation: Option<ProcessGeneration>,
    pub cwd: PathBuf,
    pub open_requests: OpenRequests,
    pub child_mcp: Rc<RefCell<agent_core::delegation::launch::ChildMcpGrants>>,
    pub bridge_notices: HashMap<String, Instant>,
    pub pending_notices: Vec<String>,
    pub startups: u64,
    pub project_instructions: Option<String>,
    pub real_folders: Vec<String>,
    pub parsed: RefCell<ParsedRow>,
}
/// A row's identity and workspace.
#[derive(Default)]
pub(super) struct ParsedRow {
    identity: Option<(String, Option<agent_core::delegation::identity::Identity>)>,
    workspace: Option<(String, Option<agent_core::delegation::wire::WorkspaceInfo>)>,
    #[cfg(test)]
    pub parses: usize,
}
impl ParsedRow {
    fn identity(&mut self, row: &WorkerRow) -> Option<agent_core::delegation::identity::Identity> {
        let json = row.identity_json.as_deref()?;
        if self.identity.as_ref().is_none_or(|(of, _)| of != json) {
            #[cfg(test)]
            {
                self.parses += 1;
            }
            self.identity = Some((json.to_owned(), serde_json::from_str(json).ok()));
        }
        self.identity.as_ref()?.1.clone()
    }
    fn workspace(
        &mut self,
        row: &WorkerRow,
    ) -> Option<agent_core::delegation::wire::WorkspaceInfo> {
        let json = row.workspace_json.as_str();
        if self.workspace.as_ref().is_none_or(|(of, _)| of != json) {
            #[cfg(test)]
            {
                self.parses += 1;
            }
            self.workspace = Some((json.to_owned(), serde_json::from_str(json).ok()));
        }
        self.workspace.as_ref()?.1.clone()
    }
}
impl WorkerRt {
    /// Returns whether the worker has a request open that only the user can answer.
    pub fn waiting_on_user(&self) -> bool {
        self.open_requests.any_in(self.generation)
    }
    pub fn session(&self) -> Option<Rc<ChatSession>> {
        self.session.clone().or_else(|| self.root_session.upgrade())
    }
}
#[derive(Default)]
pub(super) struct Runtime {
    #[cfg(test)]
    pub revoke_wait: Option<std::time::Duration>,
    pub pages: HashMap<(ConnId, u64), Option<super::ops::PageMarks>>,
    pub roots: HashMap<WorkerId, RootRt>,
    pub threads: HashMap<String, WorkerId>,
    pub workers: HashMap<WorkerId, WorkerRt>,
    pub run_started: HashMap<RunId, Instant>,
    pub connections: HashMap<ConnId, WorkerId>,
    pub dispatching: HashSet<OperationId>,
    pub waits: HashMap<(ConnId, u64), WorkerId>,
    pub subscribers: Vec<(String, Weak<dyn WorkerSubscriber>)>,
    pub registry_watchers: Vec<Weak<dyn Fn()>>,
    pub shutting_down: bool,
    pub revokes_in_flight: usize,
    pub deferred: HashMap<WorkerId, std::collections::VecDeque<super::deferred::Delivery>>,
    pub controls: HashMap<String, super::deferred::Delivery>,
    pub child_specs: HashMap<WorkerId, super::child::ChildSpec>,
    pub preparations: HashMap<String, u64>,
    pub task_start_deadline: Option<std::time::Duration>,
    pub startup_deadline: Option<std::time::Duration>,
    pub root_generations: HashMap<String, ProcessGeneration>,
    pub registry_dirty: bool,
    pub reports_dirty: bool,
    pub wakes: HashSet<WorkerId>,
    pub inbox_moves: HashMap<WorkerId, u64>,
    #[cfg(test)]
    pub registry_builds: usize,
    pub changes: HashMap<WorkerId, super::waits::Waiters>,
    pub fences: HashMap<WorkerId, AuthorityEpoch>,
    pub steer_settle: Option<std::time::Duration>,
    pub late_steers: std::collections::VecDeque<(String, super::deferred::Delivery)>,
    pub launch_slots: HashMap<u64, Option<WorkerId>>,
    pub next_launch_slot: u64,
    pub delivery_holds: HashMap<WorkerId, u32>,
    #[cfg(test)]
    pub hold_send_accept: Option<Rc<std::cell::Cell<bool>>>,
    #[cfg(test)]
    pub hold_cancel_accept: Option<Rc<std::cell::Cell<bool>>>,
    #[cfg(test)]
    pub hold_launch: Option<Rc<std::cell::Cell<bool>>>,
    #[cfg(test)]
    pub hold_checked_launch: Option<Rc<std::cell::Cell<bool>>>,
    #[cfg(test)]
    pub hold_wake: Option<Rc<std::cell::Cell<bool>>>,
    #[cfg(test)]
    pub hold_wake_delivery: Option<Rc<std::cell::Cell<bool>>>,
    #[cfg(test)]
    pub hold_before_insert: Option<Rc<std::cell::Cell<bool>>>,
}
impl Runtime {
    /// Returns whether a worker holds a capability issued under its root's current epoch.
    pub fn token_current(&self, w: &WorkerRt) -> bool {
        w.token.as_ref().is_some_and(|t| {
            self.roots
                .get(&w.root)
                .is_some_and(|r| t.epoch == r.row.epoch())
        })
    }
}
pub(crate) struct Supervisor {
    pub(super) services: AppServices,
    pub(super) limits: Limits,
    pub(super) routes: Rc<dyn RouteTable>,
    pub(super) state: RefCell<Runtime>,
    pub(super) ipc: RefCell<Option<Rc<IpcServer>>>,
    pub(super) rundir: RuntimeDir,
    pub(super) instance: InstanceNonce,
    pub(super) salt: [u8; 16],
    pub(super) weak: Weak<Supervisor>,
}
pub(super) fn error(code: ErrorCode, text: &str) -> ToolError {
    ToolError::new(code, text)
}
pub(super) fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}
/// Returns a value's serde name as the store spells it.
pub(super) fn enum_value<T: serde::Serialize>(v: &T) -> String {
    agent_core::serde_name::name_of(v).unwrap_or_else(|| "unknown".into())
}
pub(super) fn opted_in(p: &Profile) -> bool {
    p.available_for_delegation && !p.disabled
}

/// What [`Supervisor::prepare_root_switch`] made of a root's move to another profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RootSwitch {
    Ready,
    Unbound(String),
    Failed(String),
}

impl RootSwitch {
    pub(crate) fn is_ready(&self) -> bool {
        !matches!(self, Self::Failed(_))
    }
}

impl Supervisor {
    /// Marks `run` of a delegated worker as started now, for its end's journal record.
    pub(super) fn note_run_started(&self, run: &RunId) {
        self.state
            .borrow_mut()
            .run_started
            .insert(run.clone(), Instant::now());
    }

    /// Writes the journal record of a worker's run once.
    pub(super) fn log_run_end(
        &self,
        worker: &WorkerId,
        run: &RunId,
        outcome: agent_core::delegation::lifecycle::RunState,
        usage: Option<&agent_core::event::Usage>,
        result: Option<&str>,
    ) {
        let fields = {
            let mut state = self.state.borrow_mut();
            let Some(started) = state.run_started.remove(run) else {
                return;
            };
            let Some(w) = state
                .workers
                .get(worker)
                .filter(|w| w.row.parent_id.is_some())
            else {
                return;
            };
            super::run_log::fields(&w.row, outcome, Some(started.elapsed()), usage, result)
        };
        super::run_log::log(&fields);
    }

    pub(crate) fn root_transfer_stop(self: &Rc<Self>, thread: &str) -> Vec<ChildStop> {
        let children = self.root_closing(thread);
        let data = {
            let mut state = self.state.borrow_mut();
            state.threads.get(thread).cloned().and_then(|root| {
                state.roots.get_mut(&root)?.transferring = true;
                let session = state.workers.get(&root)?.session()?;
                Some((root, session))
            })
        };
        if let Some((root, session)) = data {
            self.rotate_before_stop(&root, session.process_generation());
            session.rebind_stop();
        }
        children
    }
    pub(crate) async fn root_transfer_resume(
        self: &Rc<Self>,
        thread: &str,
        profile: &Profile,
        driver: Driver,
        bind: bool,
    ) -> RootSwitch {
        let root = self.state.borrow().threads.get(thread).cloned();
        let Some(root) = root else {
            return RootSwitch::Ready;
        };
        {
            let mut state = self.state.borrow_mut();
            let Some(r) = state
                .roots
                .get_mut(&root)
                .filter(|r| r.closed && r.transferring)
            else {
                return RootSwitch::Failed("the thread is no longer being transferred".into());
            };
            r.transferring = false;
            r.closed = false;
        }
        self.prepare_root_switch(thread, profile, driver, bind)
            .await
    }
    /// Moves a thread's root to a profile.
    pub(crate) async fn prepare_root_switch(
        self: &Rc<Self>,
        thread: &str,
        profile: &Profile,
        driver: Driver,
        bind: bool,
    ) -> RootSwitch {
        const SUPERSEDED: &str = "the thread changed while switching";
        let data = {
            let state = self.state.borrow();
            state.threads.get(thread).and_then(|id| {
                state
                    .workers
                    .get(id)
                    .and_then(|w| w.session())
                    .map(|s| (id.clone(), s))
            })
        };
        let Some((worker, session)) = data else {
            return RootSwitch::Ready;
        };
        self.rollback_root_switch(&worker, None);
        let ticket = {
            let mut state = self.state.borrow_mut();
            let Some(w) = state.workers.get_mut(&worker) else {
                return RootSwitch::Failed(SUPERSEDED.into());
            };
            w.switch_revision = w.switch_revision.wrapping_add(1);
            w.switch_original = Some((w.switch_revision, w.driver, w.row.profile_id.clone()));
            w.switch_registration_off = w.registration_off;
            w.switch_revision
        };
        let same_policy = {
            let state = self.state.borrow();
            let w = &state.workers[&worker];
            w.driver == driver && w.row.profile_id == profile.id
        };
        if same_policy {
            self.rotate_before_stop(&worker, session.process_generation());
        }
        session.note_switch_interrupts_turn();
        if let Some(watch) = session.rebind_stop() {
            if !super::capacity::wait_exit(&watch).await {
                return RootSwitch::Failed("the previous agent process has not exited".into());
            }
        }
        let start = Instant::now();
        while self
            .state
            .borrow()
            .roots
            .get(&worker)
            .is_some_and(|r| r.revoking)
        {
            if start.elapsed() > std::time::Duration::from_secs(5) {
                return RootSwitch::Failed("its sub-agents did not stop in time".into());
            }
            glib::timeout_future(std::time::Duration::from_millis(10)).await;
        }
        if !self.root_session_current(&worker, &session)
            || self.state.borrow().workers[&worker].switch_revision != ticket
        {
            return RootSwitch::Failed(SUPERSEDED.into());
        }
        let id = worker.to_string();
        let profile_id = profile.id.clone();
        if self
            .services
            .durable("change root delegation profile", move |s| {
                s.set_delegation_worker_profile(&id, driver, &profile_id)
            })
            .await
            .is_err()
        {
            return RootSwitch::Failed("the delegation state could not be saved".into());
        }
        if self
            .state
            .borrow()
            .workers
            .get(&worker)
            .is_none_or(|w| w.switch_revision != ticket)
        {
            return RootSwitch::Failed(SUPERSEDED.into());
        }
        if let Some(w) = self.state.borrow_mut().workers.get_mut(&worker) {
            w.driver = driver;
            w.row.driver = enum_value(&driver);
            w.row.profile_id = profile.id.clone();
            w.registration_off = opted_in(profile) && !bind;
        }
        if !opted_in(profile) || !bind {
            if let Some(w) = self.state.borrow_mut().workers.get_mut(&worker) {
                w.switch_original = None;
            }
            return RootSwitch::Ready;
        }
        let staged = self
            .stage(&worker, session.process_generation().next(), profile)
            .await;
        let current = self.root_session_current(&worker, &session)
            && self
                .state
                .borrow()
                .workers
                .get(&worker)
                .is_some_and(|w| w.switch_revision == ticket);
        let outcome = match staged {
            _ if !current => RootSwitch::Failed(SUPERSEDED.into()),
            Ok(()) => RootSwitch::Ready,
            Err(e) if driver == Driver::Agy && e.code == ErrorCode::WorkspaceUntrusted => {
                if let Some(w) = self.state.borrow_mut().workers.get_mut(&worker) {
                    w.registration_off = true;
                }
                RootSwitch::Unbound(e.message)
            }
            Err(e) => RootSwitch::Failed(e.message),
        };
        if outcome.is_ready() {
            if let Some(w) = self.state.borrow_mut().workers.get_mut(&worker) {
                w.switch_original = None;
            }
        } else {
            self.rollback_root_switch(&worker, Some(ticket));
        }
        outcome
    }
    fn rollback_root_switch(&self, worker: &WorkerId, ticket: Option<u64>) {
        let restored = {
            let mut state = self.state.borrow_mut();
            let Some(w) = state.workers.get_mut(worker) else {
                return;
            };
            let Some((_, driver, profile)) = w
                .switch_original
                .clone()
                .filter(|(pending, _, _)| ticket.is_none_or(|expected| expected == *pending))
            else {
                return;
            };
            w.switch_original = None;
            w.driver = driver;
            w.row.driver = enum_value(&driver);
            w.row.profile_id = profile.clone();
            w.registration_off = w.switch_registration_off;
            w.row.identity_json = None;
            let overlay = w.staged.take().and_then(|b| b.overlay);
            (driver, profile, overlay)
        };
        let (driver, profile, overlay) = restored;
        let id = worker.to_string();
        self.services
            .write("restore cancelled root switch", None, true, move |s| {
                s.set_delegation_worker_profile(&id, driver, &profile)
            });
        if let Some(path) = overlay {
            gio::spawn_blocking(move || super::launch::unlink_overlay(&path));
        }
    }
    fn root_session_current(&self, worker: &WorkerId, session: &Rc<ChatSession>) -> bool {
        let state = self.state.borrow();
        !state.shutting_down
            && state.roots.get(worker).is_some_and(|r| !r.closed)
            && state
                .workers
                .get(worker)
                .and_then(WorkerRt::session)
                .is_some_and(|s| Rc::ptr_eq(&s, session))
    }
    pub(crate) fn worker_scope(
        &self,
        thread: &str,
        worker: &WorkerId,
    ) -> Option<agent_core::delegation::scope::Scope> {
        let scope = self.scope(worker)?;
        self.scope_belongs_to_thread(&scope, thread)
            .then_some(scope)
    }
    pub(crate) fn config_changed(self: &Rc<Self>, profile: &str) {
        let enabled = (self.services.profiles)()
            .iter()
            .any(|p| p.id == profile && opted_in(p));
        if enabled {
            return;
        }
        let affected = self
            .state
            .borrow()
            .workers
            .iter()
            .filter(|(_, w)| w.row.profile_id == profile)
            .map(|(id, w)| (id.clone(), w.root.clone(), w.row.parent_id.is_none()))
            .collect::<Vec<_>>();
        for (worker, root, is_root) in affected {
            if is_root {
                let conn = self
                    .state
                    .borrow_mut()
                    .workers
                    .get_mut(&worker)
                    .and_then(|w| w.token.take())
                    .and_then(|t| t.live_conn);
                if let (Some(conn), Some(ipc)) = (conn, self.ipc.borrow().as_ref()) {
                    ipc.revoke(
                        conn,
                        error(
                            ErrorCode::ProviderUnavailable,
                            "profile disabled for delegation",
                        ),
                    );
                }
                self.begin_revoke(&root, RevocationEvent::RootStop);
            } else {
                self.begin_revoke(&root, RevocationEvent::Close(worker));
            }
        }
    }
    pub(super) fn profile_available(&self, worker: &WorkerId) -> bool {
        let profile = self
            .state
            .borrow()
            .workers
            .get(worker)
            .filter(|w| !w.registration_off)
            .map(|w| w.row.profile_id.clone());
        profile.is_some_and(|id| {
            (self.services.profiles)()
                .iter()
                .any(|p| p.id == id && opted_in(p))
        })
    }
    pub(crate) fn root_generation_base(&self, thread: &str) -> ProcessGeneration {
        let state = self.state.borrow();
        state
            .threads
            .get(thread)
            .and_then(|id| state.workers.get(id))
            .map(|w| w.generation)
            .or_else(|| state.root_generations.get(thread).copied())
            .unwrap_or(ProcessGeneration(0))
    }
    pub(crate) async fn start(
        services: AppServices,
        limits: Limits,
        routes: Rc<dyn RouteTable>,
    ) -> Result<Rc<Self>, String> {
        super::reconcile::startup(&services)
            .await
            .map_err(|e| e.to_string())?;
        let (rundir, random) = gio::spawn_blocking(|| {
            use std::io::Read;
            let dir = super::rundir::verified()?;
            let mut random = [0; 32];
            std::fs::File::open("/dev/urandom")
                .and_then(|mut f| f.read_exact(&mut random))
                .map_err(|e| e.to_string())?;
            super::launch::sweep_overlays(&dir, &|pid| {
                std::fs::read_link(format!("/proc/{pid}/exe"))
                    .ok()
                    .is_some_and(|p| p.file_name().is_some_and(|n| n == "agent-terminal"))
            });
            Ok::<_, String>((dir, random))
        })
        .await
        .map_err(|_| "delegation startup worker failed".to_owned())??;
        let mut nonce = [0; 16];
        nonce.copy_from_slice(&random[..16]);
        let mut salt = [0; 16];
        salt.copy_from_slice(&random[16..]);
        let sup = Rc::new_cyclic(|weak| Self {
            services,
            limits,
            routes,
            state: RefCell::new(Runtime::default()),
            ipc: RefCell::new(None),
            rundir,
            instance: InstanceNonce::from_bytes(nonce),
            salt,
            weak: weak.clone(),
        });
        *sup.ipc.borrow_mut() = Some(IpcServer::bind(
            &sup.rundir,
            sup.services.app_pid,
            limits,
            sup.clone(),
        )?);
        Ok(sup)
    }
    pub(crate) async fn prepare_root(
        self: &Rc<Self>,
        thread: &str,
        profile: &Profile,
        driver: Driver,
    ) -> Option<Rc<dyn DelegationHooks>> {
        if !opted_in(profile) || self.state.borrow().shutting_down {
            return None;
        }
        let preparation = {
            let mut state = self.state.borrow_mut();
            let revision = state.preparations.entry(thread.into()).or_default();
            *revision = revision.wrapping_add(1);
            *revision
        };
        let earlier = self.state.borrow().threads.get(thread).cloned();
        if let Some(root) = earlier {
            self.state_changed(&root);
        }
        let known = self.state.borrow().threads.get(thread).cloned();
        if let Some(root) = known {
            let settled = self
                .wait_until(&root, PREPARE_REVOCATION_WAIT, |sup| {
                    !sup.preparation_current(thread, preparation)
                        || !sup
                            .state
                            .borrow()
                            .roots
                            .get(&root)
                            .is_some_and(|r| r.revoking)
                })
                .await;
            if !settled || !self.preparation_current(thread, preparation) {
                return None;
            }
        }
        let req = NewRoot {
            thread: thread.to_owned(),
            driver,
            profile_id: agent_core::delegation::ProfileId::parse(&profile.id).ok()?,
            name: profile.name.clone(),
            policy_json: "{}".into(),
        };
        let (row, worker, cwd, children) = self
            .services
            .durable("prepare delegation root", move |s| {
                let row = match s.delegation_root_of_thread(&req.thread)? {
                    Some(r) => {
                        let w = WorkerId::parse(&r.root_worker_id)
                            .map_err(|e| agent_kit::store::StoreError::Failed(e.to_string()))?;
                        s.resume_delegation_root(&w)?;
                        s.set_delegation_worker_profile(
                            w.as_str(),
                            req.driver,
                            req.profile_id.as_str(),
                        )?;
                        s.delegation_root(&r.id)?
                            .ok_or(agent_kit::store::StoreError::WriterGone)?
                    }
                    None => {
                        let h = s.create_delegation_root(&req)?;
                        s.delegation_root(&h.root)?
                            .ok_or(agent_kit::store::StoreError::WriterGone)?
                    }
                };
                let worker = s
                    .delegation_worker(&row.root_worker_id)?
                    .ok_or(agent_kit::store::StoreError::WriterGone)?;
                let cwd = s
                    .thread_summary(&req.thread)?
                    .map(|t| t.cwd)
                    .unwrap_or_default();
                let children = s.delegation_workers_of_root(&row.id)?;
                Ok((row, worker, cwd, children))
            })
            .await
            .ok()?;
        if !self.preparation_current(thread, preparation) {
            return None;
        }
        let id = WorkerId::parse(&worker.id).ok()?;
        let old = self
            .state
            .borrow()
            .workers
            .get(&id)
            .map(|w| {
                w.generations
                    .values()
                    .map(|g| g.watch.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for watch in old {
            if !super::capacity::wait_exit(&watch).await {
                return None;
            }
        }
        if !self.preparation_current(thread, preparation) {
            return None;
        }
        let generation = match self.state.borrow().workers.get(&id) {
            Some(w) => w.generation,
            None => self.root_generation_base(thread),
        }
        .next();
        {
            let mut state = self.state.borrow_mut();
            state.threads.insert(thread.into(), id.clone());
            state.roots.insert(id.clone(), RootRt::new(row));
            for child in children.into_iter().filter(|c| c.parent_id.is_some()) {
                if let Ok(cid) = WorkerId::parse(&child.id) {
                    state
                        .workers
                        .entry(cid)
                        .or_insert_with(|| self.worker_rt(child, id.clone(), PathBuf::new()));
                }
            }
            if let Some(w) = state.workers.get_mut(&id) {
                w.row = worker;
                w.driver = driver;
                w.cwd = PathBuf::from(cwd);
                w.registration_off = false;
            } else {
                state.workers.insert(
                    id.clone(),
                    self.worker_rt(worker, id.clone(), PathBuf::from(cwd)),
                );
            }
        }
        self.restore_children(&id).await;
        if !self.preparation_current(thread, preparation) {
            return None;
        }
        if let Err(e) = self.stage(&id, generation, profile).await {
            (self.services.report)(&e.to_string());
            return None;
        }
        if !self.preparation_current(thread, preparation) {
            return None;
        }
        Some(Rc::new(super::attest::Hooks {
            supervisor: self.weak.clone(),
            worker: id,
        }))
    }
    fn preparation_current(&self, thread: &str, revision: u64) -> bool {
        let state = self.state.borrow();
        !state.shutting_down && state.preparations.get(thread) == Some(&revision)
    }
    pub(super) fn no_observed_calls(&self) -> ObservedCalls {
        ObservedCalls::new(self.salt, self.limits.observed_calls as usize)
    }
    pub(super) fn worker_rt(&self, row: WorkerRow, root: WorkerId, cwd: PathBuf) -> WorkerRt {
        let driver = row.driver_kind().unwrap_or(Driver::Claude);
        let mode = row
            .task_mode_kind()
            .map(TaskMode::as_mode)
            .unwrap_or(Mode::Ask);
        WorkerRt {
            row,
            root,
            driver,
            mode,
            generation: ProcessGeneration(0),
            rotating_generation: None,
            preparing: false,
            registration_off: false,
            switch_revision: 0,
            switch_original: None,
            switch_registration_off: false,
            session: None,
            root_session: Weak::new(),
            staged: None,
            pending_overlay: None,
            token: None,
            generations: BTreeMap::new(),
            observed: self.no_observed_calls(),
            seen_calls: std::collections::VecDeque::new(),
            run: None,
            last_run: None,
            pending: None,
            dispatching: false,
            readback: super::readback::Readback::default(),
            opened_run: None,
            told_run: None,
            told_generation: None,
            cwd,
            open_requests: OpenRequests::default(),
            child_mcp: Rc::new(RefCell::new(
                agent_core::delegation::launch::ChildMcpGrants::default(),
            )),
            bridge_notices: HashMap::new(),
            pending_notices: Vec::new(),
            startups: 0,
            project_instructions: None,
            real_folders: Vec::new(),
            parsed: Default::default(),
        }
    }
    pub(super) async fn stage(
        self: &Rc<Self>,
        worker: &WorkerId,
        generation: ProcessGeneration,
        profile: &Profile,
    ) -> Result<(), ToolError> {
        self.stage_with_child_mcp(
            worker,
            generation,
            profile,
            agent_core::delegation::launch::ChildMcpGrants::default(),
        )
        .await
    }
    pub(super) async fn stage_with_child_mcp(
        self: &Rc<Self>,
        worker: &WorkerId,
        generation: ProcessGeneration,
        profile: &Profile,
        child_mcp: agent_core::delegation::launch::ChildMcpGrants,
    ) -> Result<(), ToolError> {
        let mut epoch = {
            let before = {
                let state = self.state.borrow();
                let w = state
                    .workers
                    .get(worker)
                    .ok_or_else(|| error(ErrorCode::NotFound, "unknown worker"))?;
                state
                    .roots
                    .get(&w.root)
                    .ok_or_else(|| error(ErrorCode::RuntimeUnavailable, "root unavailable"))?
                    .row
                    .epoch()
            };
            self.settled_epoch_for(worker, before).await?
        };
        let (driver, role, task_mode, sandboxed, files_only, worker_dir, repo_root) = {
            let state = self.state.borrow();
            let w = state
                .workers
                .get(worker)
                .ok_or_else(|| error(ErrorCode::NotFound, "unknown worker"))?;
            let spec = state.child_specs.get(worker);
            let worker_dir = spec.map(|s| s.cwd.clone()).unwrap_or_else(|| w.cwd.clone());
            let repo_root = spec.and_then(|s| match &s.scope {
                agent_core::delegation::authority::WorkspaceScope::Lease {
                    source_repo, ..
                } => Some(PathBuf::from(source_repo)),
                agent_core::delegation::authority::WorkspaceScope::Shared { .. } => None,
            });
            (
                w.driver,
                if w.row.parent_id.is_none() {
                    Role::Root
                } else {
                    Role::Child
                },
                w.row.task_mode_kind(),
                spec.and_then(|spec| spec.sandboxed),
                spec.is_some_and(|spec| spec.for_merge),
                worker_dir,
                repo_root,
            )
        };
        let inherits_mcp = task_mode.is_some_and(|mode| {
            let state = self.state.borrow();
            let declared = state
                .child_specs
                .get(worker)
                .and_then(|spec| spec.capabilities.as_deref());
            agent_core::delegation::authority::inherits_mcp(mode, declared)
        });
        let root_dir = self
            .state
            .borrow()
            .workers
            .get(worker)
            .map(|w| w.root.clone())
            .and_then(|root| self.root_folder(&root));
        let mcp_folder = root_dir.clone();
        let inherit_mcp = match root_dir {
            Some(root_dir)
                if role == Role::Child
                    && driver == Driver::Claude
                    && profile.share_mcp_with_workers
                    && !files_only
                    && inherits_mcp =>
            {
                let env = (self.services.resolve)(profile)
                    .map(|r| r.env)
                    .unwrap_or_default();
                Some(super::seam::InheritMcpSource {
                    claude_json: super::child::claude_json_path(&env),
                    worker_dir,
                    root_dir,
                    repo_root,
                })
            }
            _ => None,
        };
        let req = BindingRequest {
            driver,
            role,
            worker: worker.clone(),
            generation,
            task_mode,
            app_pid: self.services.app_pid,
            bridge_command: self.services.bridge_command.clone(),
            endpoint: super::ipc::socket_path(&self.rundir, self.services.app_pid),
            instance: self.instance.clone(),
            rundir: self.rundir.clone(),
            child_mcp: if role == Role::Child && driver == Driver::Claude {
                child_mcp
            } else {
                agent_core::delegation::launch::ChildMcpGrants::default()
            },
            inherit_mcp,
            mcp_folder,
            sandboxed: sandboxed.filter(|_| role == Role::Child && driver == Driver::Claude),
            files_only,
        };
        if !opted_in(profile) {
            return Err(error(
                ErrorCode::ProviderUnavailable,
                "profile unavailable for delegation",
            ));
        }
        if driver == Driver::Agy {
            self.recheck_agy(worker).await?;
        }
        let old = loop {
            let acquired = {
                let mut state = self.state.borrow_mut();
                let w = state.workers.get_mut(worker).ok_or_else(|| {
                    error(ErrorCode::NotFound, "worker closed during preparation")
                })?;
                if w.preparing {
                    None
                } else {
                    w.preparing = true;
                    Some(w.staged.take())
                }
            };
            if let Some(old) = acquired {
                break old;
            }
            glib::timeout_future(std::time::Duration::from_millis(10)).await;
            epoch = self.settled_epoch_for(worker, epoch).await?;
        };
        if let Some(path) = old.and_then(|b| b.overlay) {
            let _ = gio::spawn_blocking(move || super::launch::unlink_overlay(&path)).await;
        }
        let prepared = gio::spawn_blocking(move || super::launch::prepare_binding(&req)).await;
        if let Some(w) = self.state.borrow_mut().workers.get_mut(worker) {
            w.preparing = false;
        }
        let prep = prepared
            .map_err(|_| error(ErrorCode::InternalError, "launch preparation worker failed"))?
            .map_err(|_| {
                error(
                    ErrorCode::RuntimeUnavailable,
                    "cannot prepare delegation binding",
                )
            })?;
        let current = self.settled_epoch_for(worker, epoch).await;
        let valid = current.is_ok() && self.profile_available(worker) && {
            let state = self.state.borrow();
            state.workers.get(worker).is_some_and(|w| {
                w.row.state != "closed"
                    && (role != Role::Root || state.roots.get(&w.root).is_some_and(|r| !r.closed))
            })
        };
        if !valid {
            if let Some(path) = prep.overlay {
                gio::spawn_blocking(move || super::launch::unlink_overlay(&path));
            }
            return Err(error(
                ErrorCode::StaleEpoch,
                "authority changed during binding preparation",
            ));
        }
        let mut state = self.state.borrow_mut();
        let w = state
            .workers
            .get_mut(worker)
            .ok_or_else(|| error(ErrorCode::NotFound, "worker closed during preparation"))?;
        if role == Role::Child && driver == Driver::Claude {
            w.readback.set_child_mcp(prep.child_mcp.clone());
        }
        w.pending_notices = prep.notices.clone();
        w.staged = Some(prep);
        Ok(())
    }
    pub(crate) fn attach_root_session(self: &Rc<Self>, thread: &str, session: Weak<ChatSession>) {
        let mut state = self.state.borrow_mut();
        let Some(id) = state.threads.get(thread).cloned() else {
            return;
        };
        if let Some(w) = state.workers.get_mut(&id) {
            w.root_session = session;
            if let Some(s) = w.root_session.upgrade() {
                w.mode = s.effective_mode().delegation_safe();
            }
        }
        drop(state);
        self.schedule_wake(&id);
    }
    pub(crate) fn before_root_turn(self: &Rc<Self>, thread: &str) -> RootTurnGate {
        let needed = {
            let state = self.state.borrow();
            let Some(id) = state.threads.get(thread) else {
                return RootTurnGate::Proceed;
            };
            let Some(w) = state.workers.get(id) else {
                return RootTurnGate::Proceed;
            };
            if state.shutting_down || state.roots.get(id).is_some_and(|r| r.revoking) {
                return RootTurnGate::Deferred;
            }
            if (w.token.is_some() && w.row.delegation_status != "rebind_required")
                || w.staged.is_some()
                || w.registration_off
            {
                return RootTurnGate::Proceed;
            }
            (id.clone(), w.row.profile_id.clone(), w.session())
        };
        let Some(session) = needed.2 else {
            return RootTurnGate::Proceed;
        };
        let Some(profile) = (self.services.profiles)()
            .into_iter()
            .find(|p| p.id == needed.1 && opted_in(p))
        else {
            return RootTurnGate::Proceed;
        };
        let sup = self.clone();
        glib::spawn_future_local(async move {
            let next = session.process_generation().next();
            if let Err(e) = sup.stage(&needed.0, next, &profile).await {
                (sup.services.report)(&e.to_string());
                return;
            }
            sup.rotate_before_stop(&needed.0, session.process_generation());
            if let Some(watch) = session.rebind_stop() {
                if !super::capacity::wait_exit(&watch).await {
                    return;
                }
            }
            if sup.root_session_current(&needed.0, &session) && sup.epoch(&needed.0).is_ok() {
                session.note("Delegation was rebound; previous permission cards and session grants have expired.");
                session.rebind_start();
                sup.schedule_wake(&needed.0);
            }
        });
        RootTurnGate::Deferred
    }
    pub(crate) fn on_root_turn_end(self: &Rc<Self>, thread: &str) {
        let id = self.state.borrow().threads.get(thread).cloned();
        if let Some(id) = id {
            self.release_waits(&id);
        }
    }
    /// Stops a root and revokes its tree.
    pub(crate) fn root_stop(self: &Rc<Self>, thread: &str) {
        self.stop_root(thread);
    }
    /// Stops a root for a switch and revokes its tree.
    pub(crate) fn root_stop_for_switch(self: &Rc<Self>, thread: &str) {
        self.stop_root(thread);
    }
    fn stop_root(self: &Rc<Self>, thread: &str) {
        {
            let mut state = self.state.borrow_mut();
            let revision = state.preparations.entry(thread.into()).or_default();
            *revision = revision.wrapping_add(1);
        }
        let root = self.state.borrow().threads.get(thread).cloned();
        if let Some(root) = root {
            let session = self
                .state
                .borrow()
                .workers
                .get(&root)
                .and_then(WorkerRt::session);
            if let Some(session) = session {
                session.interrupt_run();
            }
            self.begin_revoke(&root, RevocationEvent::RootStop);
        }
    }
    pub(crate) fn root_closing(self: &Rc<Self>, thread: &str) -> Vec<ChildStop> {
        {
            let mut state = self.state.borrow_mut();
            if let Some(root) = state.threads.get(thread).cloned() {
                if let Some(r) = state.roots.get_mut(&root) {
                    r.closed = true;
                    r.transferring = false;
                }
            }
        }
        self.root_stop(thread);
        let stops = self.child_stops(thread);
        let root = self.state.borrow().threads.get(thread).cloned();
        if let Some(root) = root {
            self.release_closed(&root);
        }
        stops
    }
    /// The child processes of `thread`'s tree still to be seen exiting.
    fn child_stops(&self, thread: &str) -> Vec<ChildStop> {
        let state = self.state.borrow();
        let Some(root) = state.threads.get(thread) else {
            return Vec::new();
        };
        state
            .workers
            .values()
            .filter(|w| &w.root == root && w.row.parent_id.is_some())
            .flat_map(|w| {
                w.generations.values().map(|g| ChildStop {
                    agent: enum_value(&w.driver),
                    title: w.row.name.clone(),
                    watch: g.watch.clone(),
                })
            })
            .collect()
    }
    pub(crate) fn root_busy(&self, thread: &str) -> bool {
        let state = self.state.borrow();
        let Some(root) = state.threads.get(thread) else {
            return false;
        };
        state.workers.values().any(|w| {
            &w.root == root
                && w.row.parent_id.is_some()
                && (w.run.is_some() || w.pending.is_some() || w.preparing || w.dispatching)
        })
    }
    /// Returns every delegated sub-agent still alive, in any tree.
    pub(crate) fn live_workers(
        &self,
        own_thread: Option<&str>,
    ) -> Vec<(String, PathBuf, bool, bool)> {
        let state = self.state.borrow();
        let own_root = own_thread.and_then(|t| state.threads.get(t));
        state
            .workers
            .values()
            .filter(|w| {
                w.row.parent_id.is_some() && !matches!(w.row.state.as_str(), "closed" | "failed")
            })
            .filter_map(|w| {
                let working =
                    w.run.is_some() || w.pending.is_some() || w.preparing || w.dispatching;
                (working || !w.generations.is_empty()).then(|| {
                    (
                        w.row.name.clone(),
                        w.cwd.clone(),
                        working,
                        Some(&w.root) == own_root,
                    )
                })
            })
            .collect()
    }
    /// Returns whether the thread has a sub-agent still alive.
    pub(crate) fn root_has_live_children(&self, thread: &str) -> bool {
        let state = self.state.borrow();
        let Some(root) = state.threads.get(thread) else {
            return false;
        };
        state.workers.values().any(|w| {
            &w.root == root
                && w.row.parent_id.is_some()
                && !matches!(w.row.state.as_str(), "closed" | "failed")
                && (w.run.is_some()
                    || w.pending.is_some()
                    || w.preparing
                    || w.dispatching
                    || !w.generations.is_empty())
        })
    }
    pub(crate) fn subscribe(&self, thread: &str, sub: Weak<dyn WorkerSubscriber>) {
        let high_water = self.services.handle.writer().map(|w| {
            w.durable_receipt("capture inspector replay boundary", |s| {
                s.delegation_event_high_water()
            })
        });
        let inline_water = if high_water.is_none() {
            self.services
                .handle
                .reader()
                .delegation_event_high_water()
                .ok()
        } else {
            None
        };
        let gate = Rc::new(ReplayGate {
            subscriber: sub.clone(),
            buffered: RefCell::new(Vec::new()),
            bytes: std::cell::Cell::new(0),
            overflow: std::cell::Cell::new(false),
        });
        let erased: Rc<dyn WorkerSubscriber> = gate.clone();
        let gate_weak = Rc::downgrade(&erased);
        self.state
            .borrow_mut()
            .subscribers
            .push((thread.into(), gate_weak.clone()));
        if let Some(sub) = sub.upgrade() {
            sub.registry(thread, &self.summaries(thread));
        }
        let Some(sup) = self.weak.upgrade() else {
            return;
        };
        let thread = thread.to_owned();
        let registered_thread = thread.clone();
        glib::spawn_future_local(async move {
            let high_water = if let Some(receipt) = high_water {
                receipt.await.ok().and_then(Result::ok)
            } else {
                inline_water
            };
            let Some(high_water) = high_water else {
                (sup.services.report)(
                    "Cannot load worker history: replay boundary was not committed.",
                );
                let mut state = sup.state.borrow_mut();
                state
                    .subscribers
                    .retain(|(_, weak)| !weak.ptr_eq(&gate_weak));
                state.subscribers.push((registered_thread, sub));
                return;
            };
            let history = sup
                .services
                .read(move |s| {
                    let Some(root) = s.delegation_root_of_thread(&thread)? else {
                        return Ok::<_, agent_kit::store::StoreError>((None, Vec::new()));
                    };
                    let root_id = WorkerId::parse(&root.root_worker_id)
                        .map_err(|e| agent_kit::store::StoreError::Failed(e.to_string()))?;
                    let children = s
                        .delegation_workers_of_root(&root.id)?
                        .into_iter()
                        .filter(|w| w.parent_id.is_some())
                        .collect::<Vec<_>>();
                    let mut out = Vec::new();
                    let mut bytes = 0usize;
                    'workers: for w in &children {
                        let Some(thread) = w.backing_thread_id.as_deref() else {
                            continue;
                        };
                        let Ok(worker) = WorkerId::parse(&w.id) else {
                            continue;
                        };
                        let mut after = None;
                        let mut run = None;
                        let mut generation = ProcessGeneration(0);
                        let links = s.delegation_links_in(&w.id, thread, high_water)?;
                        'pages: loop {
                            let page = s.events(thread, after, 256)?;
                            if page.is_empty() {
                                break;
                            }
                            for (seq, envelope) in page {
                                if seq>high_water {break 'pages;}
                                after = Some(seq);
                                let own = links.get(&seq).map(|(stored, run)| {
                                    (
                                        ProcessGeneration::from_stored(*stored),
                                        run.as_deref().and_then(|r| RunId::parse(r).ok()),
                                    )
                                });
                                let (at_generation, at_run) =
                                    own.unwrap_or_else(|| (generation, run.clone()));
                                if !matches!(
                                    envelope.event,
                                    agent_core::event::Event::Attachments { .. }
                                ) {
                                    generation = at_generation;
                                    run.clone_from(&at_run);
                                }
                                bytes += serde_json::to_vec(&envelope)?.len();
                                if bytes > HISTORY_BYTES || out.len() >= HISTORY_EVENTS {
                                    out.push(agent_core::delegation::scope::ScopedEnvelope{scope:agent_core::delegation::scope::Scope{root:root_id.clone(),worker,generation,run},envelope:agent_core::event::Envelope::new(agent_core::event::Event::Notice{text:format!("Inspector replay truncated before event {seq}; older history remains available through paginated worker read.")})});
                                    break 'workers;
                                }
                                out.push(agent_core::delegation::scope::ScopedEnvelope {
                                    scope: agent_core::delegation::scope::Scope {
                                        root: root_id.clone(),
                                        worker: worker.clone(),
                                        generation: at_generation,
                                        run: at_run,
                                    },
                                    envelope,
                                });
                            }
                        }
                    }
                    Ok((Some((root_id, children)), out))
                })
                .await;
            if let (Some(sub), Some(Ok((stored, history)))) = (sub.upgrade(), history) {
                if let Some((root, children)) = stored {
                    let mut workers = sup.summaries(&registered_thread);
                    let missing = children
                        .into_iter()
                        .filter_map(|row| {
                            let id = WorkerId::parse(&row.id).ok()?;
                            if workers.iter().any(|w| w.worker_id == id) {
                                return None;
                            }
                            sup.summary(&id, &sup.worker_rt(row, root.clone(), PathBuf::new()))
                        })
                        .collect::<Vec<_>>();
                    if !missing.is_empty() {
                        workers.extend(missing);
                        sub.registry(&registered_thread, &workers);
                    }
                }
                for env in history {
                    sub.replayed(&env);
                }
                sub.replay_finished();
                loop {
                    let buffered = std::mem::take(&mut *gate.buffered.borrow_mut());
                    gate.bytes.set(0);
                    if buffered.is_empty() {
                        break;
                    }
                    for (seq, env) in buffered {
                        match seq {
                            Some(seq) if seq > high_water => sub.committed(&env, seq),
                            Some(_) => {}
                            None => sub.scoped(&env),
                        }
                    }
                }
                if gate.overflow.get() {
                    (sup.services.report)("Worker inspector live catch-up exceeded its buffer; reopen it or use paginated worker read to resynchronise.");
                }
                let mut state = sup.state.borrow_mut();
                state
                    .subscribers
                    .retain(|(_, weak)| !weak.ptr_eq(&gate_weak));
                state
                    .subscribers
                    .push((registered_thread, Rc::downgrade(&sub)));
            } else {
                (sup.services.report)("Cannot load worker history; live activity remains available. Reopen the inspector to retry history.");
                let mut state = sup.state.borrow_mut();
                state
                    .subscribers
                    .retain(|(_, weak)| !weak.ptr_eq(&gate_weak));
                state.subscribers.push((registered_thread, sub));
            }
        });
    }
    pub(crate) fn child_session(&self, worker: &WorkerId) -> Option<Rc<ChatSession>> {
        self.state.borrow().workers.get(worker)?.session.clone()
    }
    pub(crate) fn submit_human(self: &Rc<Self>, worker: &WorkerId, text: &str) {
        self.queue_human(worker, text);
    }
    pub(super) fn begin_revoke(self: &Rc<Self>, root: &WorkerId, event: RevocationEvent) {
        self.latch_revoke(root, &event);
        let revision = self
            .state
            .borrow()
            .roots
            .get(root)
            .map_or(0, |r| r.revision);
        let sup = self.clone();
        let root = root.clone();
        self.state.borrow_mut().revokes_in_flight += 1;
        glib::spawn_future_local(async move {
            let committed = sup.commit_revoke(&root, event, revision).await;
            sup.state.borrow_mut().revokes_in_flight -= 1;
            if let Err(e) = committed {
                (sup.services.report)(&e.to_string());
            }
        });
    }
    /// Iterates the main context until no revocation is being committed.
    pub(crate) fn settle_revokes(&self, wait: std::time::Duration) {
        let context = glib::MainContext::ref_thread_default();
        let deadline = Instant::now() + wait;
        while self.state.borrow().revokes_in_flight > 0 {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                tracing::warn!(
                    left = self.state.borrow().revokes_in_flight,
                    "shutdown: delegation revocations did not commit in time"
                );
                return;
            };
            let tick = glib::timeout_source_new(
                left.min(std::time::Duration::from_millis(50)),
                None,
                glib::Priority::DEFAULT,
                || glib::ControlFlow::Break,
            );
            tick.attach(Some(&context));
            context.iteration(true);
            tick.destroy();
        }
    }
    pub(super) fn latch_revoke(&self, root: &WorkerId, event: &RevocationEvent) {
        if event.is_root_wide() {
            self.rollback_root_switch(root, None);
        }
        let (sessions, conns, overlays, dropped) = {
            let mut state = self.state.borrow_mut();
            let tree = state
                .workers
                .iter()
                .filter(|(_, w)| &w.root == root)
                .map(|(id, w)| (id.clone(), w.row.parent(), w.row.task_mode_kind()))
                .collect::<Vec<_>>();
            let effect = revocation(event, &tree);
            let covered: HashSet<WorkerId> = match &effect.scope {
                RevocationScope::Root => tree.iter().map(|(id, _, _)| id.clone()).collect(),
                RevocationScope::Subtree(w) => {
                    let mut out = HashSet::from([w.clone()]);
                    loop {
                        let more: Vec<WorkerId> = tree
                            .iter()
                            .filter(|(id, parent, _)| {
                                !out.contains(id)
                                    && parent.as_ref().is_some_and(|p| out.contains(p))
                            })
                            .map(|(id, _, _)| id.clone())
                            .collect();
                        if more.is_empty() {
                            break out;
                        }
                        out.extend(more);
                    }
                }
                RevocationScope::None => HashSet::new(),
            };
            if effect.bump {
                if let Some(epoch) = state.roots.get(root).map(|r| r.row.epoch()) {
                    let live: HashSet<WorkerId> = state.workers.keys().cloned().collect();
                    state.fences.retain(|id, _| live.contains(id));
                    for id in &covered {
                        let fence = state.fences.entry(id.clone()).or_insert(epoch);
                        *fence = (*fence).max(epoch);
                    }
                }
            }
            if event.is_root_wide() {
                if let Some(thread) = state.roots.get(root).map(|r| r.row.root_thread_id.clone()) {
                    let revision = state.preparations.entry(thread).or_default();
                    *revision = revision.wrapping_add(1);
                }
                if let Some(w) = state.workers.get_mut(root) {
                    w.switch_revision = w.switch_revision.wrapping_add(1);
                }
            }
            if let Some(r) = state.roots.get_mut(root) {
                r.revoking |= effect.bump;
                if matches!(
                    event,
                    RevocationEvent::RootStop | RevocationEvent::AppShutdown
                ) {
                    r.transferring = false;
                }
                if effect.bump {
                    r.revision = r.revision.wrapping_add(1);
                }
            }
            let mut sessions = Vec::new();
            let mut conns = Vec::new();
            let mut overlays = Vec::new();
            if effect.bump {
                for (_, w) in state
                    .workers
                    .iter_mut()
                    .filter(|(id, w)| &w.root == root && covered.contains(*id))
                {
                    if let Some(path) = w.staged.take().and_then(|b| b.overlay) {
                        overlays.push(path);
                    }
                    if let Some(path) = w.pending_overlay.take() {
                        overlays.push(path);
                    }
                }
            }
            for id in &effect.kill_tokens {
                if let Some(w) = state.workers.get_mut(id) {
                    if let Some(t) = w.token.take() {
                        if let Some(c) = t.live_conn {
                            conns.push(c);
                        }
                    }
                    w.pending = None;
                }
            }
            for id in &effect.stop_processes {
                if let Some(w) = state.workers.get_mut(id) {
                    if let Some(s) = w.session() {
                        sessions.push((id.clone(), s));
                    }
                }
            }
            state.waits.retain(|_, w| !effect.kill_tokens.contains(w));
            let void = |id: &WorkerId| {
                effect.kill_tokens.contains(id) || (effect.bump && covered.contains(id))
            };
            let mut dropped = Vec::new();
            state.deferred.retain(|worker, q| {
                let (lost, kept) = std::mem::take(q)
                    .into_iter()
                    .partition::<std::collections::VecDeque<_>, _>(|entry| {
                        void(worker) || void(&entry.input.from)
                    });
                dropped.extend(lost);
                *q = kept;
                !void(worker)
            });
            state
                .controls
                .retain(|_, entry| !effect.kill_tokens.contains(&entry.worker));
            state
                .late_steers
                .retain(|(_, entry)| !effect.kill_tokens.contains(&entry.worker));
            (sessions, conns, overlays, dropped)
        };
        if let Some(sup) = self.weak.upgrade() {
            let e = match event {
                RevocationEvent::Close(_) => error(
                    ErrorCode::WorkerClosed,
                    "it or its sender was closed before the message's turn",
                ),
                RevocationEvent::GenerationExited(_) => error(
                    ErrorCode::StaleEpoch,
                    "it or its sender stopped before the message's turn",
                ),
                _ => error(
                    ErrorCode::StaleEpoch,
                    "the thread was stopped or its permissions changed",
                ),
            };
            for entry in &dropped {
                sup.give_up_undispatched(entry, &e, false);
            }
        }
        for path in overlays {
            gio::spawn_blocking(move || super::launch::unlink_overlay(&path));
        }
        for c in conns {
            if let Some(ipc) = self.ipc.borrow().as_ref() {
                ipc.revoke(
                    c,
                    error(ErrorCode::StaleEpoch, "delegation authority revoked"),
                );
            }
        }
        let mut stopped = Vec::with_capacity(sessions.len());
        for (id, s) in sessions {
            s.expire_approvals("Delegation authority revoked");
            s.interrupt_run();
            s.shutdown(true);
            stopped.push(id);
        }
        if let Some(sup) = self.weak.upgrade() {
            sup.interrupt_open_runs(&stopped);
        }
        self.state_changed(root);
    }
    pub(crate) async fn revoke(
        self: &Rc<Self>,
        root: &WorkerId,
        event: RevocationEvent,
    ) -> Result<(), ToolError> {
        self.latch_revoke(root, &event);
        let revision = self
            .state
            .borrow()
            .roots
            .get(root)
            .map_or(0, |r| r.revision);
        self.commit_revoke(root, event, revision).await
    }
    async fn commit_revoke(
        self: &Rc<Self>,
        root: &WorkerId,
        event: RevocationEvent,
        revision: u64,
    ) -> Result<(), ToolError> {
        let root_id = root.clone();
        let write = self.services.durable("revoke delegation", move |s| {
            s.revoke_delegation(&root_id, &event)
        });
        let mut write = std::pin::pin!(write);
        #[cfg(not(test))]
        let patience = REVOKE_WRITE_WAIT;
        #[cfg(test)]
        let patience = self.state.borrow().revoke_wait.unwrap_or(REVOKE_WRITE_WAIT);
        let revoked = match glib::future_with_timeout(patience, write.as_mut()).await {
            Ok(answer) => answer,
            Err(_) => {
                (self.services.report)(
                    "A delegation revocation is still not saved. Sub-agent access in this tree \
                     is withdrawn while it is waited for.",
                );
                self.drop_tree_tokens(root);
                write.await
            }
        };
        let revoked = match revoked {
            Ok(revoked) => revoked,
            Err(e) => {
                self.settle_failed_revoke(root, revision).await;
                return Err(e);
            }
        };
        let mut state = self.state.borrow_mut();
        let mut moved = None;
        if let Some(r) = state.roots.get_mut(root) {
            let before = r.row.epoch();
            r.row.authority_epoch = revoked.authority_epoch as i64;
            let after = r.row.epoch();
            if after > before {
                moved = Some((before, after));
            }
            if r.revision == revision {
                r.revoking = false;
            }
        }
        if let Some((before, after)) = moved {
            let Runtime {
                workers,
                deferred,
                fences,
                ..
            } = &mut *state;
            for (id, w) in workers.iter_mut() {
                if &w.root != root || revoked.effect.kill_tokens.contains(id) {
                    continue;
                }
                if let Some(token) = w.token.as_mut().filter(|t| t.epoch == before) {
                    token.epoch = after;
                }
                if fences.get(id).is_some_and(|f| *f >= before) {
                    continue;
                }
                if let Some(input) = w.pending.as_mut().filter(|i| i.epoch == before) {
                    input.epoch = after;
                }
                for entry in deferred.get_mut(id).into_iter().flatten() {
                    let sender_ok = !revoked.effect.kill_tokens.contains(&entry.input.from)
                        && !fences.get(&entry.input.from).is_some_and(|f| *f >= before);
                    if sender_ok && entry.input.epoch == before {
                        entry.input.epoch = after;
                    }
                }
            }
        }
        for id in revoked.effect.mark_restricted {
            if let Some(w) = state.workers.get_mut(&id) {
                w.row.delegation_status = "restricted".into();
            }
        }
        for id in revoked.closed {
            if let Some(w) = state.workers.get_mut(&id) {
                w.row.state = "closed".into();
            }
        }
        drop(state);
        self.state_changed(root);
        self.notify_registry();
        self.wake_tree(root);
        self.release_closed(root);
        Ok(())
    }
    /// Ends a revocation whose write failed.
    async fn settle_failed_revoke(&self, root: &WorkerId, revision: u64) {
        let root_id = root.clone();
        let stored = self
            .services
            .read(move |s| s.delegation_root_of_worker(&root_id))
            .await
            .and_then(Result::ok)
            .flatten()
            .map(|row| row.authority_epoch);
        let unknown = {
            let mut state = self.state.borrow_mut();
            let Some(r) = state.roots.get_mut(root) else {
                return;
            };
            let unknown = stored.is_none_or(|epoch| epoch > r.row.authority_epoch);
            if let Some(epoch) = stored {
                r.row.authority_epoch = r.row.authority_epoch.max(epoch);
            }
            if r.revision == revision {
                r.revoking = false;
            }
            unknown
        };
        if unknown {
            self.drop_tree_tokens(root);
        } else {
            self.notify_registry();
        }
        self.state_changed(root);
        self.wake_tree(root);
        self.release_closed(root);
    }
    /// Drops every capability of a root's tree and closes their connections.
    pub(super) fn drop_tree_tokens(&self, root: &WorkerId) {
        let conns: Vec<_> = self
            .state
            .borrow_mut()
            .workers
            .values_mut()
            .filter(|w| &w.root == root)
            .filter_map(|w| w.token.take().and_then(|t| t.live_conn))
            .collect();
        if let Some(ipc) = self.ipc.borrow().as_ref() {
            for c in conns {
                ipc.revoke(
                    c,
                    error(ErrorCode::StaleEpoch, "delegation authority revoked"),
                );
            }
        }
        self.notify_registry();
    }
    pub(super) fn epoch(&self, worker: &WorkerId) -> Result<AuthorityEpoch, ToolError> {
        let state = self.state.borrow();
        if state.shutting_down {
            return Err(error(
                ErrorCode::RuntimeUnavailable,
                "delegation is shutting down",
            ));
        }
        let w = state
            .workers
            .get(worker)
            .ok_or_else(|| error(ErrorCode::NotFound, "unknown worker"))?;
        let r = state
            .roots
            .get(&w.root)
            .ok_or_else(|| error(ErrorCode::RuntimeUnavailable, "root unavailable"))?;
        if r.revoking {
            return Err(error(
                ErrorCode::StaleEpoch,
                "delegation authority is changing",
            ));
        }
        Ok(r.row.epoch())
    }
    pub(super) fn principal_mode(&self, worker: &WorkerId) -> Mode {
        self.state
            .borrow()
            .workers
            .get(worker)
            .map(|w| {
                w.session()
                    .map_or(w.mode, |s| s.effective_mode())
                    .delegation_safe()
            })
            .unwrap_or(Mode::Plan)
    }
    /// Returns whether a worker's root thread is in dangerous permissive mode now.
    pub(super) fn root_bypass(&self, worker: &WorkerId) -> bool {
        let state = self.state.borrow();
        let root = state.workers.get(worker).map(|w| w.root.clone());
        root.and_then(|root| state.workers.get(&root))
            .and_then(|r| r.session())
            .is_some_and(|s| s.effective_mode() == Mode::Bypass)
    }
    /// Tells the thread's views that `from` sent `to` a task or a message.
    pub(super) fn notify_spoke(&self, from: &WorkerId, to: &WorkerId) {
        let hearing: Vec<_> = {
            let state = self.state.borrow();
            let root = state.workers.get(from).map(|w| &w.root);
            let thread = root.and_then(|root| state.roots.get(root));
            let Some(thread) = thread.map(|r| &r.row.root_thread_id) else {
                return;
            };
            let theirs = state.subscribers.iter().filter(|(t, _)| t == thread);
            theirs.filter_map(|(_, s)| s.upgrade()).collect()
        };
        for sub in hearing {
            sub.spoke(from, to);
        }
    }
    /// Marks that something a registry lists may have changed.
    pub(super) fn notify_registry(&self) {
        {
            let mut state = self.state.borrow_mut();
            for waiter in state.changes.drain().flat_map(|(_, waiters)| waiters) {
                let _ = waiter.send(());
            }
            if std::mem::replace(&mut state.registry_dirty, true) {
                return;
            }
        }
        let weak = self.weak.clone();
        glib::MainContext::ref_thread_default().spawn_local_with_priority(
            glib::Priority::HIGH_IDLE,
            async move {
                if let Some(sup) = weak.upgrade() {
                    sup.publish_registry();
                }
            },
        );
    }
    /// Calls `watcher` after the registry of any tree changes, for as long as it is held.
    pub(crate) fn watch_registry(&self, watcher: Weak<dyn Fn()>) {
        self.state.borrow_mut().registry_watchers.push(watcher);
    }
    /// Every delegated worker of every tree that is working or whose process is up.
    pub(crate) fn live_agents(&self) -> Vec<crate::window::LiveAgent> {
        use crate::window::{Agent, AgentState, LiveAgent};
        let state = self.state.borrow();
        state
            .workers
            .iter()
            .filter(|(_, w)| {
                w.row.parent_id.is_some()
                    && !matches!(w.row.state.as_str(), "closed" | "failed")
                    && (w.at_work() || !w.generations.is_empty())
            })
            .filter_map(|(id, w)| {
                let thread = state.roots.get(&w.root)?.row.root_thread_id.clone();
                let identity = w.parsed.borrow_mut().identity(&w.row);
                let model = identity.and_then(|i| i.model.effective.or(i.model.requested));
                let agent_state = if w.waiting_on_user() {
                    AgentState::Waiting
                } else if w.row.state == "stopping" {
                    AgentState::Stopping
                } else if w.run.is_some() && w.row.state != "starting" {
                    AgentState::Running
                } else if w.at_work() {
                    AgentState::Starting
                } else {
                    AgentState::Idle
                };
                Some(LiveAgent {
                    thread,
                    id: id.to_string(),
                    parent: w.row.parent_id.clone(),
                    agent: Agent {
                        name: w.row.name.clone(),
                        agent: w.driver.info().label.to_owned(),
                        model,
                        state: agent_state,
                        since: w
                            .run
                            .as_ref()
                            .and_then(|run| state.run_started.get(run).copied()),
                    },
                })
            })
            .collect()
    }
    /// Lists each subscribed thread's workers to its subscribers.
    fn publish_registry(&self) {
        let mut threads: BTreeMap<String, Vec<Rc<dyn WorkerSubscriber>>> = BTreeMap::new();
        {
            let mut state = self.state.borrow_mut();
            state.registry_dirty = false;
            state.subscribers.retain(|(_, s)| s.strong_count() > 0);
            for (thread, sub) in &state.subscribers {
                if let Some(sub) = sub.upgrade() {
                    threads.entry(thread.clone()).or_default().push(sub);
                }
            }
        }
        for (thread, subscribers) in threads {
            #[cfg(test)]
            {
                self.state.borrow_mut().registry_builds += 1;
            }
            let workers = self.summaries(&thread);
            for sub in subscribers {
                sub.registry(&thread, &workers);
            }
        }
        let watchers: Vec<_> = {
            let mut state = self.state.borrow_mut();
            state.registry_watchers.retain(|w| w.strong_count() > 0);
            state
                .registry_watchers
                .iter()
                .filter_map(Weak::upgrade)
                .collect()
        };
        for watcher in watchers {
            watcher();
        }
    }
    pub(super) fn summaries(&self, thread: &str) -> Vec<WorkerSummary> {
        let state = self.state.borrow();
        let Some(root) = state.threads.get(thread) else {
            return Vec::new();
        };
        state
            .workers
            .iter()
            .filter(|(_, w)| &w.root == root && w.row.parent_id.is_some())
            .filter_map(|(id, w)| self.summary(id, w))
            .collect()
    }
    pub(super) fn summary(&self, id: &WorkerId, w: &WorkerRt) -> Option<WorkerSummary> {
        use agent_core::delegation::wire::*;
        let (identity, workspace) = {
            let mut parsed = w.parsed.borrow_mut();
            (parsed.identity(&w.row), parsed.workspace(&w.row))
        };
        let mut summary = WorkerSummary {
            worker_id: id.clone(),
            parent_id: w.row.parent(),
            name: w.row.name.clone(),
            origin: parse_lenient(&w.row.origin)?,
            state: parse_lenient(&w.row.state).unwrap_or(WorkerState::Unknown),
            run_id: w.run.clone(),
            run_state: w
                .run
                .as_ref()
                .map(|_| agent_core::delegation::lifecycle::RunState::Running),
            identity,
            depth: w.row.depth as u8,
            can_spawn: w.row.depth < i64::from(u8::MAX),
            controls: Controls {
                send: w.row.state != "closed",
                this_run: agent_core::delegation::route::DelegationCaps::of(w.driver).this_run,
                cancel: w.run.is_some(),
                close: w.row.state != "closed",
            },
            task_mode: w.row.task_mode_kind(),
            workspace: workspace.unwrap_or(WorkspaceInfo {
                kind: WorkspaceKind::SharedReadOnly,
                path: None,
                base_commit: None,
            }),
            delegation: DelegationStatus {
                code: parse_lenient(&w.row.delegation_status)
                    .unwrap_or(DelegationStatusCode::Unavailable),
                reason: w.row.delegation_reason.clone(),
                paths: Vec::new(),
            },
            last_activity: w.row.last_activity.clone(),
            waiting_on_user: w.waiting_on_user(),
            usage: None,
            wake: w.row.parent_id.is_some().then(|| w.row.wake_policy()),
            updated_at: agent_core::quota::epoch_to_rfc3339(w.row.updated_at / 1000),
        };
        fit_summary(&mut summary);
        Some(summary)
    }
    pub(crate) fn shutdown(self: &Rc<Self>) -> Vec<ChildStop> {
        self.state.borrow_mut().shutting_down = true;
        let roots = self
            .state
            .borrow()
            .roots
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for root in roots {
            self.begin_revoke(&root, RevocationEvent::AppShutdown);
        }
        if let Some(ipc) = self.ipc.borrow().as_ref() {
            ipc.close_all(error(
                ErrorCode::RuntimeUnavailable,
                "application shutting down",
            ));
        }
        self.state
            .borrow()
            .workers
            .values()
            .filter(|w| w.row.parent_id.is_some())
            .flat_map(|w| {
                w.generations.values().map(|g| ChildStop {
                    agent: enum_value(&w.driver),
                    title: w.row.name.clone(),
                    watch: g.watch.clone(),
                })
            })
            .collect()
    }
}
