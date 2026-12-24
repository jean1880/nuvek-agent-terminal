use super::seam::ChildPublish;
use super::supervisor::{Supervisor, HISTORY_BYTES, HISTORY_EVENTS};
use agent_core::adapter::Driver;
use agent_core::delegation::mailbox::run_report;
use agent_core::delegation::scope::{Scope, ScopedEnvelope};
use agent_core::delegation::wire::EventCategory;
use agent_core::delegation::{ProcessGeneration, WorkerId};
use agent_core::event::{Envelope, Event, ItemKind, MessagePhase, StreamKind, TurnState};
use agent_core::redact::stream::{StreamKey, StreamSanitiser};
use agent_kit::store::delegation_typed::{Completion, DispatchFact, LinkSpec, PublishEvent};
use std::cell::{Cell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::rc::{Rc, Weak};

/// A publication's commit.
type Receipt = agent_kit::store_writer::Receipt<i64>;

/// The most result bytes one message carries.
fn result_cap(sup: &Supervisor) -> usize {
    (sup.limits.max_message_bytes as usize)
        .min(agent_kit::store::delegation_typed::MAX_RESULT_BYTES)
}

/// The most result bytes a publisher keeps.
pub(super) fn result_bound(sup: &Supervisor) -> usize {
    result_cap(sup).saturating_mul(agent_core::delegation::mailbox::MAX_RESULT_PARTS)
}

/// A run's result split for its parent's mailbox.
pub(super) fn result_messages(sup: &Supervisor, text: &str, already_cut: usize) -> Vec<String> {
    let redacted = agent_core::redact::redact(text);
    agent_core::delegation::mailbox::result_parts(&redacted, result_cap(sup), already_cut).parts
}
struct PendingPublication {
    scope: Scope,
    envelope: Envelope,
    receipt: Receipt,
    bytes: usize,
    bootstrap: bool,
    terminal: bool,
    told: bool,
    broken: bool,
}

pub(super) struct Publisher {
    pub supervisor: Weak<Supervisor>,
    pub worker: WorkerId,
    sanitiser: RefCell<StreamSanitiser>,
    keys: RefCell<Vec<(StreamId, StreamKey)>>,
    pending: Rc<RefCell<VecDeque<PendingPublication>>>,
    pending_bytes: Rc<Cell<usize>>,
    publishing: Rc<Cell<bool>>,
    result: RefCell<RunResult>,
    failed: Rc<Cell<bool>>,
    broken_ends: Rc<Cell<usize>>,
}

pub(super) const RESULT_LOOKAHEAD: usize = 256;

/// One stream of one item in one generation.
type StreamId = (u64, String, String);

const UNIDENTIFIED: &str = "unidentified";

/// One assistant item's share of a run's result.
#[derive(Clone)]
struct ResultItem {
    item: String,
    text: String,
    cut: usize,
}

/// What a run has said so far.
#[derive(Clone, Default)]
pub(super) struct RunResult {
    items: Vec<ResultItem>,
    finals: HashSet<String>,
    nested: HashSet<String>,
    error: Option<String>,
}

impl RunResult {
    /// Gives `item` its place if it has none yet, and returns it.
    pub(super) fn note_item(&mut self, item: Option<&str>) -> usize {
        let item = item.unwrap_or(UNIDENTIFIED);
        if let Some(at) = self.items.iter().position(|i| i.item == item) {
            return at;
        }
        self.items.push(ResultItem {
            item: item.to_owned(),
            text: String::new(),
            cut: 0,
        });
        self.items.len() - 1
    }

    /// Notes what an event says of the message it belongs to.
    pub(super) fn observe(&mut self, env: &Envelope) {
        let Some(item) = env.item.as_deref() else {
            return;
        };
        if env.phase == Some(MessagePhase::FinalAnswer) {
            self.finals.insert(item.to_owned());
        }
        if let Event::ItemStarted {
            kind: ItemKind::AssistantMessage,
            parent: Some(_),
            ..
        } = &env.event
        {
            self.nested.insert(item.to_owned());
        }
    }

    /// Adds `text` to `item`'s share, dropping the oldest text past twice `limit`.
    pub(super) fn accumulate(
        &mut self,
        item: Option<&str>,
        text: &str,
        replace: bool,
        limit: usize,
    ) {
        if item.is_some_and(|item| self.nested.contains(item)) {
            return;
        }
        let at = self.note_item(item);
        let entry = &mut self.items[at];
        if replace {
            entry.text.clear();
            entry.cut = 0;
        }
        entry.text.push_str(text);
        let used: usize = self.items.iter().map(|i| i.text.len()).sum();
        if used <= limit.saturating_mul(2) {
            return;
        }
        let mut over = used - limit;
        for entry in &mut self.items {
            if over == 0 {
                break;
            }
            let kept = whole_words(&entry.text, entry.text.len().saturating_sub(over));
            let dropped = entry.text.len() - kept.len();
            entry.text.drain(..dropped);
            entry.cut = entry.cut.saturating_add(dropped);
            over = over.saturating_sub(dropped);
        }
    }

    /// Takes the last message, one marked final before any other, and the bytes cut from it.
    pub(super) fn take(&mut self, driver: Driver) -> (String, usize) {
        let taken = std::mem::take(self);
        let said = |i: &&ResultItem| !i.text.trim().is_empty();
        let last = taken
            .items
            .iter()
            .filter(said)
            .rfind(|i| taken.finals.contains(&i.item))
            .or_else(|| taken.items.iter().rfind(said));
        let Some(message) = last.map(|i| driver.message_of(&i.item)) else {
            return (String::new(), 0);
        };
        let of_message = |i: &&ResultItem| driver.message_of(&i.item) == message;
        let blocks: Vec<_> = taken.items.iter().filter(said).filter(of_message).collect();
        let text = blocks
            .iter()
            .map(|i| i.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        (text, blocks.iter().map(|i| i.cut).sum())
    }
}

/// The end of `text`, at most `max` bytes, starting at a word when one starts soon.
fn whole_words(text: &str, max: usize) -> &str {
    let kept = agent_core::text::truncate_start_bytes(text, max);
    if kept.len() == text.len() {
        return kept;
    }
    match kept.find(char::is_whitespace) {
        Some(at) if at <= RESULT_LOOKAHEAD => &kept[at..],
        _ => kept,
    }
}

impl Publisher {
    pub(super) fn new(supervisor: Weak<Supervisor>, worker: WorkerId) -> Self {
        Self {
            supervisor,
            worker,
            sanitiser: RefCell::new(StreamSanitiser::new(Default::default())),
            keys: RefCell::new(Vec::new()),
            pending: Rc::new(RefCell::new(VecDeque::new())),
            pending_bytes: Rc::new(Cell::new(0)),
            publishing: Rc::new(Cell::new(false)),
            result: RefCell::default(),
            failed: Rc::new(Cell::new(false)),
            broken_ends: Rc::new(Cell::new(0)),
        }
    }
    /// How many streams the sanitiser is keyed for.
    #[cfg(test)]
    pub(super) fn open_streams(&self) -> usize {
        self.keys.borrow().len()
    }
    /// The run's result as it stands, for tests.
    #[cfg(test)]
    pub(super) fn result_so_far(&self) -> String {
        self.result.borrow().clone().take(self.driver()).0
    }
    /// The agent this worker runs.
    fn driver(&self) -> Driver {
        let sup = self.supervisor.upgrade();
        sup.and_then(|s| s.state.borrow().workers.get(&self.worker).map(|w| w.driver))
            .unwrap_or(Driver::Claude)
    }
    /// Stores and delivers `env` in the worker's current run, or in `origin`.
    fn enqueue(&self, env: Envelope, origin: Option<&Scope>) {
        if self.failed.get() {
            return;
        }
        let Some(sup) = self.supervisor.upgrade() else {
            return;
        };
        let Some(scope) = origin.cloned().or_else(|| sup.scope(&self.worker)) else {
            return;
        };
        let bootstrap = sup
            .state
            .borrow()
            .workers
            .get(&self.worker)
            .is_some_and(|w| w.pending.is_some() || w.readback.bootstrap);
        let category = category(&env.event).filter(|_| !(bootstrap && in_turn(&env.event)));
        let Some(mut event) = sup.publication(&self.worker, env.clone(), category) else {
            return;
        };
        if let Some(link) = event.links.iter_mut().find(|l| l.worker == self.worker) {
            link.run.clone_from(&scope.run);
            link.process_generation = scope.generation.0;
        }
        if matches!(env.event, Event::TurnStarted { .. }) {
            *self.result.borrow_mut() = RunResult::default();
        }
        if !bootstrap {
            let limit = result_bound(&sup).saturating_add(RESULT_LOOKAHEAD);
            let mut result = self.result.borrow_mut();
            match &env.event {
                Event::ContentDelta {
                    stream: StreamKind::Assistant,
                    text,
                } => result.accumulate(env.item.as_deref(), text, false, limit),
                Event::ContentSnapshot {
                    stream: StreamKind::Assistant,
                    text,
                } => result.accumulate(env.item.as_deref(), text, true, limit),
                Event::Error { message } => result.error = Some(message.clone()),
                _ => {}
            }
        }
        let completion = if !bootstrap {
            if let (
                Event::TurnCompleted {
                    state,
                    usage,
                    error,
                    ..
                },
                Some(run),
            ) = (&env.event, &scope.run)
            {
                let said = self.result.borrow().error.clone();
                let (text, cut) = self.result.borrow_mut().take(self.driver());
                sup.log_run_end(
                    &self.worker,
                    run,
                    agent_core::delegation::lifecycle::run_state_after(*state),
                    usage.as_ref(),
                    Some(&text),
                );
                let parts = if sup.claim_run_end(&self.worker, run) {
                    let report = run_report(*state, &text, error.as_deref().or(said.as_deref()));
                    result_messages(&sup, &report, cut)
                } else {
                    Vec::new()
                };
                Some(Completion {
                    run: run.clone(),
                    state: agent_core::delegation::lifecycle::run_state_after(*state),
                    worker_state: agent_core::delegation::lifecycle::worker_state_after(*state),
                    reason: None,
                    usage_json: usage.as_ref().and_then(|u| serde_json::to_string(u).ok()),
                    result: parts,
                    dispatch_failure: None,
                    event: event.clone(),
                })
            } else {
                None
            }
        } else {
            None
        };
        let broken = completion
            .as_ref()
            .is_some_and(|c| c.state != agent_core::delegation::lifecycle::RunState::Completed);
        let death = match &env.event {
            Event::SessionExited {
                code,
                expected: false,
            } => self.death_report(&sup, scope.run.as_ref(), *code),
            _ => None,
        };
        let told = completion.is_some() || death.is_some();
        let bytes = encoded_len(&event.envelope)
            .saturating_add(event.links.len() * 512)
            .saturating_add(
                completion
                    .as_ref()
                    .map_or(0, |c| c.result.iter().map(String::len).sum()),
            );
        if self.pending.borrow().len() >= HISTORY_EVENTS
            || self.pending_bytes.get().saturating_add(bytes) > HISTORY_BYTES
        {
            self.failed.set(true);
            sup.fail_worker(
                &self.worker,
                super::supervisor::error(
                    agent_core::delegation::ErrorCode::PersistenceFailed,
                    "delegated publication backlog exceeded its bound",
                ),
            );
            return;
        }
        let terminal = completion.is_some();
        let worker = self.worker.clone();
        let job = move |s: &agent_kit::store::Store| {
            if let Some(text) = &death {
                s.report_worker_trouble(&worker, text)?;
            }
            if let Some(mut completion) = completion {
                let stored = s.delegation_run(completion.run.as_str())?;
                if !stored.is_some_and(|r| r.settled()) {
                    if let Some(link) = completion.event.links.first() {
                        if s.delegation_worker(link.worker.as_str())?
                            .is_some_and(|w| w.state == "closed")
                        {
                            completion.worker_state = agent_core::event::WorkerState::Closed;
                        }
                    }
                    return s.complete_delegation_run(&completion).map(|c| c.event.seq);
                }
            }
            if event.links.is_empty() {
                s.append_event(
                    &event.thread,
                    event.provider_thread.as_deref(),
                    &event.envelope,
                )
            } else {
                s.publish_delegation_event(&event).map(|p| p.seq)
            }
        };
        let receipt = if let Some(writer) = sup.services.handle.writer() {
            if told {
                writer.durable_receipt_sized("complete delegated event", bytes, job)
            } else {
                writer.call_result_receipt("publish delegated event", bytes, job)
            }
        } else {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let _ = tx.send(sup.services.handle.reader().atomically(job));
            rx
        };
        self.pending_bytes.set(self.pending_bytes.get() + bytes);
        self.pending.borrow_mut().push_back(PendingPublication {
            scope,
            envelope: env,
            receipt,
            bytes,
            bootstrap,
            terminal,
            told,
            broken,
        });
        if broken {
            self.broken_ends.set(self.broken_ends.get() + 1);
        }
        if self.publishing.replace(true) {
            return;
        }
        let queue = self.pending.clone();
        let pending_bytes = self.pending_bytes.clone();
        let publishing = self.publishing.clone();
        let weak = self.supervisor.clone();
        let worker = self.worker.clone();
        let failed = self.failed.clone();
        let broken_ends = self.broken_ends.clone();
        gtk4::glib::spawn_future_local(async move {
            loop {
                let next = queue.borrow_mut().pop_front();
                let Some(next) = next else {
                    publishing.set(false);
                    return;
                };
                let result = next
                    .receipt
                    .await
                    .unwrap_or(Err(agent_kit::store::StoreError::WriterGone));
                pending_bytes.set(pending_bytes.get().saturating_sub(next.bytes));
                if next.broken {
                    broken_ends.set(broken_ends.get().saturating_sub(1));
                }
                let Some(sup) = weak.upgrade() else {
                    publishing.set(false);
                    return;
                };
                match result {
                    Ok(seq) => {
                        if next.told {
                            sup.notify_run_reports(&worker);
                        }
                        sup.on_child_envelope(
                            &worker,
                            next.scope,
                            next.envelope,
                            seq,
                            next.bootstrap,
                        );
                    }
                    Err(_) => {
                        if let (Some(run), true) = (&next.scope.run, next.terminal) {
                            if sup.adopt_stored_end(&worker, run).await {
                                continue;
                            }
                        }
                        failed.set(true);
                        queue.borrow_mut().clear();
                        pending_bytes.set(0);
                        publishing.set(false);
                        sup.fail_worker(
                            &worker,
                            super::supervisor::error(
                                agent_core::delegation::ErrorCode::PersistenceFailed,
                                "delegated event did not commit",
                            ),
                        );
                        return;
                    }
                }
            }
        });
    }
    /// What the parent is told of a process that died, unless its run's end says it.
    fn death_report(
        &self,
        sup: &Supervisor,
        run: Option<&agent_core::delegation::RunId>,
        code: Option<i32>,
    ) -> Option<String> {
        let open = {
            let state = sup.state.borrow();
            let w = state.workers.get(&self.worker)?;
            if matches!(w.row.state.as_str(), "closed" | "failed") || state.shutting_down {
                return None;
            }
            run.filter(|run| w.told_run.as_ref() != Some(*run))
        };
        if !sup.claim_failure(&self.worker, open) || self.broken_ends.get() > 0 {
            return None;
        }
        let code = code.map(|c| format!(" with code {c}")).unwrap_or_default();
        Some(format!(
            "[The worker's process exited unexpectedly{code}. A new message starts it again.]"
        ))
    }
    /// Forgets the streams of generations before `current`.
    fn drop_dead_streams(&self, current: ProcessGeneration) {
        let mut keys = self.keys.borrow_mut();
        let mut sanitiser = self.sanitiser.borrow_mut();
        keys.retain(|((generation, _, _), key)| {
            let live = *generation == current.0;
            if !live {
                sanitiser.cancel(key);
            }
            live
        });
    }

    fn flush(&self, generation: ProcessGeneration, item: Option<&str>, cancel: bool) {
        let keys = {
            let mut all = self.keys.borrow_mut();
            let (selected, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut *all)
                .into_iter()
                .partition(|((g, i, _), _)| *g == generation.0 && item.is_none_or(|x| x == i));
            *all = kept;
            selected.into_iter().map(|(_, key)| key).collect::<Vec<_>>()
        };
        for key in keys {
            let out = if cancel {
                self.sanitiser.borrow_mut().cancel(&key)
            } else {
                self.sanitiser.borrow_mut().finish(&key)
            };
            if out.text.is_empty() {
                continue;
            }
            let stream =
                agent_core::serde_name::parse_lenient(&key.stream).unwrap_or(StreamKind::Assistant);
            let env = Envelope::new(if out.replace {
                Event::ContentSnapshot {
                    stream,
                    text: out.text,
                }
            } else {
                Event::ContentDelta {
                    stream,
                    text: out.text,
                }
            })
            .item(key.item);
            if self
                .supervisor
                .upgrade()
                .and_then(|s| s.scope(&self.worker))
                .is_some_and(|scope| scope.generation == generation)
            {
                self.enqueue(env, None);
            }
        }
    }
}
impl ChildPublish for Publisher {
    fn publish(&self, generation: ProcessGeneration, mut env: Envelope) -> Option<Envelope> {
        let sup = self.supervisor.upgrade()?;
        let scope = sup.scope(&self.worker)?;
        if scope.generation != generation {
            return None;
        }
        env.raw = None;
        self.result.borrow_mut().observe(&env);
        if let Event::ContentDelta { stream, text } | Event::ContentSnapshot { stream, text } =
            &env.event
        {
            let stream = *stream;
            let key = scope.stream_key(env.item.as_deref().unwrap_or(UNIDENTIFIED), stream);
            self.drop_dead_streams(generation);
            {
                let id = (generation.0, key.item.clone(), key.stream.clone());
                let mut keys = self.keys.borrow_mut();
                if !keys.iter().any(|(k, _)| *k == id) {
                    keys.push((id, key.clone()));
                }
            }
            if stream == StreamKind::Assistant {
                self.result.borrow_mut().note_item(env.item.as_deref());
            }
            let out = if matches!(env.event, Event::ContentSnapshot { .. }) {
                self.sanitiser.borrow_mut().replace_snapshot(&key, text)
            } else {
                self.sanitiser.borrow_mut().push(&key, text)
            };
            if self.sanitiser.borrow().saturated() {
                let worker = self.worker.clone();
                let s = sup;
                gtk4::glib::spawn_future_local(async move {
                    s.fail_worker(
                        &worker,
                        super::supervisor::error(
                            agent_core::delegation::ErrorCode::InternalError,
                            "stream sanitiser capacity exceeded",
                        ),
                    );
                });
            }
            if out.text.is_empty() {
                return None;
            }
            env.event = if out.replace {
                Event::ContentSnapshot {
                    stream,
                    text: out.text,
                }
            } else {
                Event::ContentDelta {
                    stream,
                    text: out.text,
                }
            };
        } else if matches!(env.event, Event::ItemCompleted { .. }) {
            self.flush(generation, env.item.as_deref(), false);
        } else if matches!(env.event, Event::TurnCompleted { .. }) {
            self.flush(generation, None, false);
        }
        agent_kit::store::scrub_envelope(env).ok()
    }
    fn persist(&self, _thread: &str, _provider: Option<&str>, env: &Envelope) {
        self.enqueue(env.clone(), None);
    }
    fn scope(&self) -> Option<Scope> {
        self.supervisor.upgrade()?.scope(&self.worker)
    }
    fn persist_in(&self, scope: &Scope, _thread: &str, _provider: Option<&str>, env: &Envelope) {
        self.enqueue(env.clone(), Some(scope));
    }
    fn cancel_generation(&self, generation: ProcessGeneration) {
        self.flush(generation, None, true);
    }
}
/// Whether a control entry is a steer awaiting its run's answer.
fn is_steer(entry: &super::deferred::Delivery) -> bool {
    matches!(
        entry.input.plan,
        agent_core::delegation::mailbox::DeliveryPlan::SteerNow(_)
    )
}

const STREAM_OVERHEAD: usize = 256;

/// The bytes `env` takes encoded.
pub(super) fn encoded_len(env: &Envelope) -> usize {
    struct Counted(usize);
    impl std::io::Write for Counted {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    /// Returns the length `text` has as a JSON string.
    fn escaped(text: &str) -> usize {
        text.bytes()
            .map(|b| match b {
                b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => 2,
                0..=0x1f => 6,
                _ => 1,
            })
            .sum()
    }
    match &env.event {
        Event::ContentDelta { text, .. } | Event::ContentSnapshot { text, .. }
            if env.raw.is_none() =>
        {
            STREAM_OVERHEAD + escaped(text) + env.item.as_deref().map_or(0, escaped)
        }
        _ => {
            let mut counted = Counted(0);
            serde_json::to_writer(&mut counted, env).map_or(HISTORY_BYTES, |()| counted.0)
        }
    }
}

pub(super) fn category(event: &Event) -> Option<EventCategory> {
    Some(match event {
        Event::SessionStarted { .. }
        | Event::SessionExited { .. }
        | Event::TurnStarted { .. }
        | Event::TurnCompleted { .. }
        | Event::ModeChanged { .. } => EventCategory::Lifecycle,
        Event::ItemStarted { .. } | Event::ItemCompleted { .. } | Event::Attachments { .. } => {
            EventCategory::Activity
        }
        Event::ApprovalRequested { .. }
        | Event::ApprovalResolved { .. }
        | Event::ApprovalExpired
        | Event::QuestionRequested { .. }
        | Event::QuestionResolved { .. }
        | Event::FormRequested { .. }
        | Event::FormResolved { .. } => EventCategory::Approval,
        Event::DelegatedMessage { .. } => EventCategory::Message,
        Event::Error { .. } => EventCategory::Error,
        _ => return None,
    })
}
/// Returns whether `event` belongs to a turn.
fn in_turn(event: &Event) -> bool {
    matches!(
        event,
        Event::TurnStarted { .. }
            | Event::TurnCompleted { .. }
            | Event::ItemStarted { .. }
            | Event::ItemCompleted { .. }
            | Event::Attachments { .. }
    )
}
impl Supervisor {
    pub(super) fn scope(&self, worker: &WorkerId) -> Option<Scope> {
        let state = self.state.borrow();
        let w = state.workers.get(worker)?;
        Some(Scope {
            root: w.root.clone(),
            worker: worker.clone(),
            generation: w.generation,
            run: w.run.clone().or_else(|| w.last_run.clone()),
        })
    }
    pub(super) fn publication(
        &self,
        worker: &WorkerId,
        env: Envelope,
        category: Option<EventCategory>,
    ) -> Option<PublishEvent> {
        let state = self.state.borrow();
        let w = state.workers.get(worker)?;
        let mut links = Vec::new();
        let mut current = Some(worker.clone());
        while let Some(id) = current {
            let node = state.workers.get(&id)?;
            if let Some(category) = category {
                links.push(LinkSpec {
                    worker: id.clone(),
                    run: node.run.clone().or_else(|| node.last_run.clone()),
                    process_generation: node.generation.0,
                    category,
                    invocation: None,
                });
            }
            current = node.row.parent();
        }
        Some(PublishEvent {
            thread: w.row.backing_thread_id.clone()?,
            provider_thread: None,
            envelope: env,
            links,
            worker_states: Vec::new(),
            run_states: Vec::new(),
            aliases: Vec::new(),
        })
    }
    pub(super) fn on_child_envelope(
        self: &std::rc::Rc<Self>,
        worker: &WorkerId,
        scope: Scope,
        env: Envelope,
        seq: i64,
        bootstrap: bool,
    ) {
        (self.services.committed)(&env.event);
        let mut ended = false;
        {
            let mut state = self.state.borrow_mut();
            let Some(w) = state.workers.get_mut(worker) else {
                return;
            };
            let before = w.row.state.clone();
            let current = w.row.state != "closed" && w.generation == scope.generation;
            if current {
                w.open_requests.apply(scope.generation, &env);
                if matches!(
                    env.event,
                    Event::ApprovalRequested { .. }
                        | Event::QuestionRequested { .. }
                        | Event::FormRequested { .. }
                        | Event::ApprovalResolved { .. }
                        | Event::ApprovalExpired
                        | Event::QuestionResolved { .. }
                        | Event::FormResolved { .. }
                ) {
                    if w.waiting_on_user() {
                        w.row.state = "waiting".into();
                    } else if w.run.is_some() {
                        w.row.state = "running".into();
                    } else if let Some(outcome) = w.open_requests.outcome.clone() {
                        if w.row.state == "waiting" {
                            w.row.state = outcome;
                        }
                    }
                }
            }
            if current && w.run.as_ref().or(w.last_run.as_ref()) == scope.run.as_ref() {
                match &env.event {
                    Event::TurnStarted { .. }
                        if !bootstrap && !w.readback.failed && w.run == scope.run =>
                    {
                        w.row.state = "running".into();
                        w.opened_run = scope.run.clone();
                        if w.waiting_on_user() {
                            w.row.state = "waiting".into();
                        }
                    }
                    Event::TurnCompleted { state, usage, .. }
                        if !bootstrap
                            && !w.readback.failed
                            && w.run == scope.run
                            && w.run.is_some() =>
                    {
                        if let Some(mut identity) = w.row.identity_json.as_deref().and_then(|s| {
                            serde_json::from_str::<agent_core::delegation::identity::Identity>(s)
                                .ok()
                        }) {
                            if *state == TurnState::Completed {
                                agent_core::delegation::identity::observe(&mut identity,agent_core::delegation::identity::IdentityObservation::TurnSucceeded);
                            }
                            super::attest::sanitise_identity(&mut identity);
                            w.row.identity_json = serde_json::to_string(&identity).ok();
                            let id = worker.to_string();
                            self.services.write(
                                "delegated identity after turn",
                                None,
                                false,
                                move |s| s.set_delegation_worker_identity(&id, &identity),
                            );
                        }
                        ended = true;
                        if w.run.as_ref() == scope.run.as_ref() {
                            w.last_run = w.run.take();
                        }
                        w.row.state = super::supervisor::enum_value(
                            &agent_core::delegation::lifecycle::worker_state_after(*state),
                        );
                        w.open_requests.outcome = Some(w.row.state.clone());
                        if w.waiting_on_user() {
                            w.row.state = "waiting".into();
                        }
                    }
                    Event::ContentSnapshot {
                        stream: StreamKind::Assistant,
                        text,
                    }
                    | Event::ContentDelta {
                        stream: StreamKind::Assistant,
                        text,
                    } => {
                        let text = agent_core::redact::redact(text);
                        w.row.last_activity =
                            Some(agent_core::text::truncate_bytes(&text, 512).to_owned());
                    }
                    Event::SessionStarted { native_id, .. } => {
                        let worker = worker.clone();
                        let native = native_id.clone();
                        let driver = w.driver;
                        self.services.write(
                            "record delegated native session",
                            None,
                            true,
                            move |s| {
                                s.record_child_native_session(&worker, driver, "default", &native)?;
                                Ok(())
                            },
                        );
                    }
                    _ => {}
                }
            }
            if w.row.state != before {
                tracing::info!(
                    %worker,
                    from = %before,
                    to = %w.row.state,
                    "delegated worker state changed"
                );
            }
        }
        if ended {
            self.state
                .borrow_mut()
                .controls
                .retain(|_, entry| &entry.worker != worker || is_steer(entry));
            self.drain_deferred(worker);
            self.schedule_wake(worker);
        }
        let scoped = ScopedEnvelope {
            scope,
            envelope: env,
        };
        let subscribers = {
            let mut state = self.state.borrow_mut();
            state.subscribers.retain(|(_, s)| s.strong_count() > 0);
            let thread = state
                .roots
                .get(&scoped.scope.root)
                .map(|r| r.row.root_thread_id.clone());
            state
                .subscribers
                .iter()
                .filter(|(t, _)| Some(t) == thread.as_ref())
                .filter_map(|(_, s)| s.upgrade())
                .collect::<Vec<_>>()
        };
        for sub in subscribers {
            sub.committed(&scoped, seq);
        }
        self.notify_registry();
    }
    /// Ends `worker`'s current run as `state` in one transaction.
    pub(super) fn complete_run_with(
        self: &std::rc::Rc<Self>,
        worker: &WorkerId,
        state: TurnState,
        usage: Option<String>,
        end: RunEnd,
    ) {
        let (run, activity) = {
            let mut state = self.state.borrow_mut();
            let Some(w) = state.workers.get_mut(worker) else {
                return;
            };
            let Some(run) = w.run.clone() else {
                return;
            };
            (run, w.row.last_activity.clone())
        };
        let result = end.result.or(activity);
        self.log_run_end(
            worker,
            &run,
            agent_core::delegation::lifecycle::run_state_after(state),
            usage
                .as_deref()
                .and_then(|json| serde_json::from_str::<agent_core::event::Usage>(json).ok())
                .as_ref(),
            result.as_deref(),
        );
        self.state
            .borrow_mut()
            .controls
            .retain(|_, entry| &entry.worker != worker || is_steer(entry));
        let env = Envelope::new(Event::Notice {
            text: result
                .clone()
                .unwrap_or_else(|| "Delegated run ended".into()),
        });
        let Some(mut event) = self.publication(worker, env, Some(EventCategory::Result)) else {
            return;
        };
        for link in &mut event.links {
            if link.worker == *worker {
                link.run = Some(run.clone());
            }
        }
        let parts = if self.claim_run_end(worker, &run) {
            let said = result.as_deref().unwrap_or_default();
            result_messages(self, &run_report(state, said, end.reason.as_deref()), 0)
        } else {
            Vec::new()
        };
        let mut completion = Completion {
            run,
            state: agent_core::delegation::lifecycle::run_state_after(state),
            worker_state: agent_core::delegation::lifecycle::worker_state_after(state),
            reason: end.reason,
            usage_json: usage,
            result: parts,
            dispatch_failure: end.dispatch_failure,
            event,
        };
        let sup = self.clone();
        let worker = worker.clone();
        let stored_worker = worker.clone();
        let completed_run = completion.run.clone();
        let stop_after = end.stop_after;
        let job = move |s: &agent_kit::store::Store| {
            let stored = s.delegation_worker(stored_worker.as_str())?;
            if s.delegation_run(completion.run.as_str())?
                .is_some_and(|r| r.settled())
            {
                if let Some((op, e)) = completion.dispatch_failure {
                    let _ = s.record_delegation_dispatch_once(&op, &DispatchFact::Failed(e));
                }
                return Ok(Ended::Already(stored.map(|w| w.state)));
            }
            if stored.is_some_and(|w| w.state == "closed") {
                completion.worker_state = agent_core::event::WorkerState::Closed;
            }
            s.complete_delegation_run(&completion).map(|_| Ended::Here)
        };
        let receipt = if let Some(writer) = self.services.handle.writer() {
            writer.durable_receipt("complete delegated run", job)
        } else {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let _ = tx.send(self.services.handle.reader().atomically(job));
            rx
        };
        gtk4::glib::spawn_future_local(async move {
            let committed = receipt
                .await
                .unwrap_or(Err(agent_kit::store::StoreError::WriterGone));
            let worker_state = super::supervisor::enum_value(
                &agent_core::delegation::lifecycle::worker_state_after(state),
            );
            match committed {
                Ok(Ended::Here) => {
                    sup.run_ended(&worker, &completed_run, worker_state, stop_after);
                }
                Ok(Ended::Already(stored)) => sup.run_ended(
                    &worker,
                    &completed_run,
                    stored.unwrap_or(worker_state),
                    stop_after,
                ),
                Err(e) => {
                    (sup.services.report)(&format!("Cannot save delegation control state: {e}"));
                    if !sup.adopt_stored_end(&worker, &completed_run).await {
                        sup.fail_worker(
                            &worker,
                            super::supervisor::error(
                                agent_core::delegation::ErrorCode::PersistenceFailed,
                                "delegated completion did not commit",
                            ),
                        );
                    }
                }
            }
        });
    }
    /// After the write ending `run` failed.
    async fn adopt_stored_end(
        self: &std::rc::Rc<Self>,
        worker: &WorkerId,
        run: &agent_core::delegation::RunId,
    ) -> bool {
        let (run_id, worker_id) = (run.to_string(), worker.to_string());
        let stored = self
            .services
            .read(move |s| {
                Ok::<_, agent_kit::store::StoreError>((
                    s.delegation_run(&run_id)?,
                    s.delegation_worker(&worker_id)?,
                ))
            })
            .await;
        let Some(Ok(stored)) = stored else {
            let root = self
                .state
                .borrow()
                .workers
                .get(worker)
                .map(|w| w.root.clone());
            if let Some(root) = root {
                self.drop_tree_tokens(&root);
            }
            return false;
        };
        let (Some(stored_run), Some(stored_worker)) = stored else {
            return false;
        };
        if !stored_run.settled() {
            return false;
        }
        self.run_ended(worker, run, stored_worker.state, None);
        true
    }
    /// Records that `run` of `worker` has ended.
    fn run_ended(
        self: &std::rc::Rc<Self>,
        worker: &WorkerId,
        run: &agent_core::delegation::RunId,
        worker_state: String,
        stop_after: Option<agent_core::delegation::ProcessGeneration>,
    ) {
        if let Some(w) = self
            .state
            .borrow_mut()
            .workers
            .get_mut(worker)
            .filter(|w| w.run.as_ref() == Some(run))
        {
            w.last_run = w.run.take();
            if w.row.state != "closed" {
                w.row.state = worker_state;
            }
        }
        let stop = stop_after.and_then(|generation| {
            let state = self.state.borrow();
            let w = state.workers.get(worker)?;
            let idle = w.generation == generation
                && w.run.is_none()
                && state.deferred.get(worker).is_none_or(|q| q.is_empty());
            idle.then(|| w.session()).flatten()
        });
        if let Some(session) = stop {
            session.shutdown(true);
        }
        self.drain_deferred(worker);
        self.schedule_wake(worker);
        self.notify_registry();
        self.notify_run_reports(worker);
    }
}

/// What [`Supervisor::complete_run_with`]'s write did.
enum Ended {
    Here,
    Already(Option<String>),
}

/// How [`Supervisor::complete_run_with`] ends a run beyond its state.
#[derive(Default)]
pub(super) struct RunEnd {
    pub reason: Option<String>,
    pub result: Option<String>,
    pub dispatch_failure: Option<(
        agent_core::delegation::OperationId,
        agent_core::delegation::ToolError,
    )>,
    pub stop_after: Option<agent_core::delegation::ProcessGeneration>,
}
