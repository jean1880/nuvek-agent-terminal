//! One sanitisation boundary feeds persistence, inspection and subscribers.
use super::seam::ChildPublish;
use super::supervisor::{Supervisor, HISTORY_BYTES, HISTORY_EVENTS};
use agent_core::delegation::scope::{Scope, ScopedEnvelope};
use agent_core::delegation::wire::EventCategory;
use agent_core::delegation::{ProcessGeneration, WorkerId};
use agent_core::event::{Envelope, Event, StreamKind, TurnState};
use agent_core::redact::stream::{StreamKey, StreamSanitiser};
use agent_kit::store::delegation_typed::{Completion, DispatchFact, LinkSpec, PublishEvent};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::{Rc, Weak};

/// The event's sequence number and, for a run's completion, the parent's report message: the
/// row that carries the result, so the parent's wake is skipped exactly when a page showed it.
/// How a page could have shown a run's end to the parent: by its report message, the row with
/// the result (a page showing only the "turn completed" event has not shown it), else by the
/// event.
fn shown_by(
    seq: i64,
    report: Option<agent_core::delegation::MessageId>,
) -> agent_core::delegation::wake::Shown {
    use agent_core::delegation::wake::Shown;
    report.map_or(Shown::Event(seq), Shown::Message)
}

/// A publication's commit: its event's seq; for a run's completion, the first part of the
/// result (the message a wake names; the rest follow it in the mailbox); and whether it is
/// this publication that ends the run for its parent, which a run another completion already
/// ended is not.
type Receipt =
    agent_kit::store_writer::Receipt<(i64, Option<agent_core::delegation::MessageId>, bool)>;

/// The most result bytes one message carries: the send cap, never above the store's bound.
fn result_cap(sup: &Supervisor) -> usize {
    (sup.limits.max_message_bytes as usize)
        .min(agent_kit::store::delegation_typed::MAX_RESULT_BYTES)
}

/// The most result bytes a publisher keeps while a run goes on: every part's worth.
pub(super) fn result_bound(sup: &Supervisor) -> usize {
    result_cap(sup).saturating_mul(agent_core::delegation::mailbox::MAX_RESULT_PARTS)
}

/// A run's result split for its parent's mailbox (`mailbox::result_parts`), redacted whole
/// first, and the text its parent's wake carries: the first part, led by where the others are
/// when there are several (so cutting the wake to fit never loses that).
pub(super) fn result_messages(
    sup: &Supervisor,
    text: &str,
    already_cut: usize,
) -> (Vec<String>, String) {
    let redacted = agent_core::redact::redact(text);
    let split =
        agent_core::delegation::mailbox::result_parts(&redacted, result_cap(sup), already_cut);
    let first = split.parts.first().cloned().unwrap_or_default();
    let wake = match split.parts.len() {
        0 | 1 => first,
        n => format!("[result in {n} parts; read them with cross_agent_read]\n{first}"),
    };
    (split.parts, wake)
}
struct PendingPublication {
    scope: Scope,
    envelope: Envelope,
    receipt: Receipt,
    bytes: usize,
    bootstrap: bool,
    /// A run's terminal event: the result it carries, for the parent's wake.
    result: Option<String>,
}

pub(super) struct Publisher {
    pub supervisor: Weak<Supervisor>,
    pub worker: WorkerId,
    sanitiser: RefCell<StreamSanitiser>,
    /// Streams the sanitiser may hold text for, in the order each was first seen: a flush
    /// releases them in that order.
    keys: RefCell<Vec<(StreamId, StreamKey)>>,
    pending: Rc<RefCell<VecDeque<PendingPublication>>>,
    pending_bytes: Rc<Cell<usize>>,
    publishing: Rc<Cell<bool>>,
    /// The run's result so far: each assistant item's text, in the order the items began, at
    /// most [`result_bound`] + [`RESULT_LOOKAHEAD`] bytes in all.
    result: RefCell<Vec<ResultItem>>,
    failed: Rc<Cell<bool>>,
}

/// Bytes kept past [`result_bound`] so the whole text is redacted before it is cut: a secret
/// that straddles the bound is masked whole, never left half visible.
pub(super) const RESULT_LOOKAHEAD: usize = 256;

/// One assistant item's share of a run's result.
pub(super) struct ResultItem {
    item: Option<String>,
    text: String,
    /// Bytes of it past the bound, cut as they arrived.
    cut: usize,
}

/// Adds `text` to `item`'s share of `items` (replacing it for a snapshot), within `limit`
/// bytes in all.
/// One sanitiser stream: its generation, item and stream kind.
type StreamId = (u64, String, String);

/// The item name a stream with none goes under (the sanitiser's key and the flush use it).
const UNIDENTIFIED: &str = "unidentified";

/// Gives `item` its place in `items` if it has none yet.
pub(super) fn note_item(items: &mut Vec<ResultItem>, item: Option<&str>) {
    let item = item.unwrap_or(UNIDENTIFIED);
    if !items.iter().any(|i| i.item.as_deref() == Some(item)) {
        items.push(ResultItem {
            item: Some(item.to_owned()),
            text: String::new(),
            cut: 0,
        });
    }
}

pub(super) fn accumulate(
    items: &mut Vec<ResultItem>,
    item: Option<&str>,
    text: &str,
    replace: bool,
    limit: usize,
) {
    let item = item.unwrap_or(UNIDENTIFIED);
    note_item(items, Some(item));
    let Some(at) = items.iter().position(|i| i.item.as_deref() == Some(item)) else {
        return;
    };
    if replace {
        items[at].text.clear();
        items[at].cut = 0;
    }
    let used: usize = items.iter().map(|i| i.text.len()).sum();
    let kept = agent_core::text::truncate_bytes(text, limit.saturating_sub(used));
    let entry = &mut items[at];
    entry.text.push_str(kept);
    entry.cut = entry.cut.saturating_add(text.len() - kept.len());
}

/// The run's whole result, its items in order, and the bytes cut from it as it arrived.
pub(super) fn take_result(items: &mut Vec<ResultItem>) -> (String, usize) {
    let items = std::mem::take(items);
    let cut = items.iter().map(|i| i.cut).sum();
    let text = items
        .iter()
        .map(|i| i.text.as_str())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    (text, cut)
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
            result: RefCell::new(Vec::new()),
            failed: Rc::new(Cell::new(false)),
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
        let items = self
            .result
            .borrow()
            .iter()
            .map(|i| ResultItem {
                item: i.item.clone(),
                text: i.text.clone(),
                cut: i.cut,
            })
            .collect::<Vec<_>>();
        take_result(&mut { items }).0
    }
    /// Stores and delivers `env` in the worker's current run, or in `origin`, the one it came in.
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
        // Its task not yet handed over, or a new process's startup check still running (that
        // check ends only once its turn's end is published): any turn is the check, never a
        // run's.
        let bootstrap = sup
            .state
            .borrow()
            .workers
            .get(&self.worker)
            .is_some_and(|w| w.pending.is_some() || w.readback.bootstrap);
        // The startup check's turn stays in the worker's own transcript: a page showing its end
        // would tell the parent a run completed, with no result, before its input was even sent.
        let category = category(&env.event).filter(|_| !(bootstrap && in_turn(&env.event)));
        let Some(mut event) = sup.publication(&self.worker, env.clone(), category) else {
            return;
        };
        if let Some(link) = event.links.iter_mut().find(|l| l.worker == self.worker) {
            link.run.clone_from(&scope.run);
            link.process_generation = scope.generation.0;
        }
        // Each run's result starts with its turn: nothing of a run that ended another way (a
        // cancel) is carried into the next.
        if matches!(env.event, Event::TurnStarted { .. }) {
            self.result.borrow_mut().clear();
        }
        if !bootstrap {
            let limit = result_bound(&sup).saturating_add(RESULT_LOOKAHEAD);
            let mut result = self.result.borrow_mut();
            match &env.event {
                Event::ContentDelta {
                    stream: StreamKind::Assistant,
                    text,
                } => accumulate(&mut result, env.item.as_deref(), text, false, limit),
                // A snapshot replaces its own item's text only (a heal of a split secret
                // included), never another item's of the same turn.
                Event::ContentSnapshot {
                    stream: StreamKind::Assistant,
                    text,
                } => accumulate(&mut result, env.item.as_deref(), text, true, limit),
                _ => {}
            }
        }
        let mut wake_text = None;
        let completion = if !bootstrap {
            if let (Event::TurnCompleted { state, usage, .. }, Some(run)) = (&env.event, &scope.run)
            {
                let (text, cut) = take_result(&mut self.result.borrow_mut());
                sup.log_run_end(
                    &self.worker,
                    run,
                    agent_core::delegation::lifecycle::run_state_after(*state),
                    usage.as_ref(),
                    Some(&text),
                );
                let (parts, wake) = result_messages(&sup, &text, cut);
                wake_text = Some(wake);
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
        let result = wake_text;
        let job = move |s: &agent_kit::store::Store| {
            let mut unreported = false;
            if let Some(mut completion) = completion {
                let stored = s.delegation_run(completion.run.as_str())?;
                // A run whose dispatch could not be known ended with nothing told of it.
                unreported = stored.as_ref().is_some_and(|r| r.state == "unknown");
                if !stored.is_some_and(|r| r.settled()) {
                    if let Some(link) = completion.event.links.first() {
                        if s.delegation_worker(link.worker.as_str())?
                            .is_some_and(|w| w.state == "closed")
                        {
                            completion.worker_state = agent_core::event::WorkerState::Closed;
                        }
                    }
                    return s
                        .complete_delegation_run(&completion)
                        .map(|c| (c.event.seq, c.notification.map(|(id, _)| id), true));
                }
            }
            if event.links.is_empty() {
                s.append_event(
                    &event.thread,
                    event.provider_thread.as_deref(),
                    &event.envelope,
                )
                .map(|seq| (seq, None, unreported))
            } else {
                s.publish_delegation_event(&event)
                    .map(|p| (p.seq, None, unreported))
            }
        };
        let receipt = if let Some(writer) = sup.services.handle.writer() {
            if terminal {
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
            result,
        });
        if self.publishing.replace(true) {
            return;
        }
        let queue = self.pending.clone();
        let pending_bytes = self.pending_bytes.clone();
        let publishing = self.publishing.clone();
        let weak = self.supervisor.clone();
        let worker = self.worker.clone();
        let failed = self.failed.clone();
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
                let Some(sup) = weak.upgrade() else {
                    publishing.set(false);
                    return;
                };
                match result {
                    Ok((seq, report, ends_run)) => sup.on_child_envelope(
                        &worker,
                        next.scope,
                        next.envelope,
                        (seq, report),
                        next.bootstrap,
                        next.result.as_deref().filter(|_| ends_run),
                    ),
                    Err(_) => {
                        // A run's end the store holds all the same is no failure of it.
                        if let (Some(run), Some(report)) = (&next.scope.run, &next.result) {
                            if sup.adopt_stored_end(&worker, run, report).await {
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
    /// Forgets the streams of generations before `current`: their process is gone, and what
    /// the sanitiser still held for them could only be published under a scope no longer theirs.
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
        env.raw = None; // Raw provider frames may carry capabilities; they never leave this boundary.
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
            // The item's place in the result is where it first appeared, before the sanitiser
            // holds any of its text back.
            if stream == StreamKind::Assistant {
                note_item(&mut self.result.borrow_mut(), env.item.as_deref());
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
            // What a stream still holds is released before the turn's end, even when no item
            // completed it, so the result carries all of it.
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
/// Whether a control entry is a steer awaiting its run's answer, rather than a write awaiting
/// its echo.
fn is_steer(entry: &super::deferred::Delivery) -> bool {
    matches!(
        entry.input.plan,
        agent_core::delegation::mailbox::DeliveryPlan::SteerNow(_)
    )
}

/// Room for what surrounds a streamed event's text and item when it is encoded.
const STREAM_OVERHEAD: usize = 256;

/// The bytes `env` takes encoded, without building the encoding: what the backlog and history
/// bounds count. A streamed text is measured from the text alone.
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
    /// `text` as a JSON string holds it.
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

/// A run's end, as its parent's wake says it.
fn wake_outcome(state: TurnState) -> agent_core::delegation::wake::Outcome {
    use agent_core::delegation::wake::Outcome;
    match state {
        TurnState::Completed => Outcome::Completed,
        TurnState::Interrupted => Outcome::Interrupted,
        TurnState::Failed => Outcome::Failed,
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
/// A turn's own events: its start and end and the work it did, as against its session's
/// lifecycle, the requests it put and its errors.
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
        // Every publication needs a link; token deltas have no public-page category and use
        // the ordinary backing transcript append below instead.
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
        // The event's sequence number, and a completion's report message (see `Receipt`).
        (seq, report): (i64, Option<agent_core::delegation::MessageId>),
        bootstrap: bool,
        // For the publication that ended its run, what the parent is woken with.
        result: Option<&str>,
    ) {
        // Committed: the window may act on it (a metered turn's cost) as it does for a thread's.
        (self.services.committed)(&env.event);
        let mut ended = false;
        let report_end;
        {
            let mut state = self.state.borrow_mut();
            let Some(w) = state.workers.get_mut(worker) else {
                return;
            };
            let before = w.row.state.clone();
            // The run this publication ended is told to the parent however late its commit
            // is, even once the worker moved on.
            report_end = result.filter(|_| {
                matches!(env.event, Event::TurnCompleted { .. })
                    && !bootstrap
                    && !w.readback.failed
                    && w.row.state != "closed"
            });
            let current = w.row.state != "closed" && w.generation == scope.generation;
            // Requests belong to a process generation, not to a run: a resolution captured
            // under an earlier run still settles its request once a later run is current.
            if current {
                // Anything its process says is activity: a run's end and a settled request
                // included, which leave nothing at work to stamp it later.
                w.last_active = std::time::Instant::now();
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
                    // Waiting while anything is still put to the user; back to running only
                    // once the last request is settled and a run is open.
                    if w.waiting_on_user() {
                        w.row.state = "waiting".into();
                    } else if w.run.is_some() {
                        w.row.state = "running".into();
                    } else if let Some(outcome) = w.open_requests.outcome.clone() {
                        // No run is open: back to how the last run ended.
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
                        // A background request still open keeps the worker waiting.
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
                        // What the worker returns to once its last request settles.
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
        if let (Some(text), Event::TurnCompleted { state, .. }, Some(run)) =
            (report_end, &env.event, &scope.run)
        {
            self.queue_wake(
                worker,
                Some(run),
                wake_outcome(*state),
                text,
                shown_by(seq, report),
            );
        }
        if ended {
            // A steer's answer may still come after its turn ended: its correlation stays
            // until that answer or its settle deadline (`arm_steer_settle`).
            self.state
                .borrow_mut()
                .controls
                .retain(|_, entry| &entry.worker != worker || is_steer(entry));
            self.drain_deferred(worker);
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
    /// Ends `worker`'s current run as `state` in one transaction: the run's end, the worker's
    /// state, the terminal event with its links, the dispatch that failed with it (recorded
    /// after the run's end, so it never ends the run itself) and its parent's report. Only once
    /// that committed are the parent woken, the worker's memory moved on, its queued work
    /// drained and, with `end.stop_after`, its session stopped.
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
        let (parts, reported) = match &result {
            Some(text) => result_messages(self, text, 0),
            None => (Vec::new(), String::new()),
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
            // A turn that ended in flight got there first: its end stands, and only the
            // dispatch that failed is still recorded.
            if s.delegation_run(completion.run.as_str())?
                .is_some_and(|r| r.settled())
            {
                if let Some((op, e)) = completion.dispatch_failure {
                    // Refused for a dispatch that already settled another way.
                    let _ = s.record_delegation_dispatch_once(&op, &DispatchFact::Failed(e));
                }
                return Ok(Ended::Already(stored.map(|w| w.state)));
            }
            if stored.is_some_and(|w| w.state == "closed") {
                completion.worker_state = agent_core::event::WorkerState::Closed;
            }
            s.complete_delegation_run(&completion).map(Ended::Here)
        };
        // Queued on the store writer now, not when a future first runs: anything the session
        // publishes from here on (a turn ending in flight) is written after this end, and finds
        // the run already settled rather than ending it first.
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
                Ok(Ended::Here(completed)) => {
                    sup.queue_wake(
                        &worker,
                        Some(&completed_run),
                        wake_outcome(state),
                        &reported,
                        shown_by(
                            completed.event.seq,
                            completed.notification.map(|(id, _)| id),
                        ),
                    );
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
                    if !sup
                        .adopt_stored_end(&worker, &completed_run, &reported)
                        .await
                    {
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
    /// After the write ending `run` failed: whether the store holds its end all the same (read
    /// back, never assumed). If so the worker's memory follows it and its parent hears of it.
    /// When it cannot be read, every capability of the tree is dropped.
    async fn adopt_stored_end(
        self: &std::rc::Rc<Self>,
        worker: &WorkerId,
        run: &agent_core::delegation::RunId,
        report: &str,
    ) -> bool {
        use agent_core::delegation::wake::{Outcome, Shown};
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
            // Not read, so not known: fail closed.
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
        let outcome = match stored_run.state.as_str() {
            "completed" => Outcome::Completed,
            "interrupted" => Outcome::Interrupted,
            _ => Outcome::Failed,
        };
        // Which event showed it is unknown: no page counts as having shown it.
        self.queue_wake(worker, Some(run), outcome, report, Shown::Event(i64::MAX));
        self.run_ended(worker, run, stored_worker.state, None);
        true
    }
    /// `run`'s end is stored: the worker's memory moves on (unless it already did), its
    /// session is stopped when `stop_after` asks, and its queued work drains.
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
            w.last_active = std::time::Instant::now();
            if w.row.state != "closed" {
                w.row.state = worker_state;
            }
        }
        // Only the generation the ended run was on is stopped, and only while it has moved on
        // to nothing else: no newer run, and no queued work, which its next delivery starts on
        // a fresh generation of its own instead.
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
        self.notify_registry();
    }
}

/// What [`Supervisor::complete_run_with`]'s write did.
enum Ended {
    /// This write ended the run.
    Here(agent_kit::store::delegation_typed::Completed),
    /// The run had ended already; the worker's stored state.
    Already(Option<String>),
}

/// How [`Supervisor::complete_run_with`] ends a run beyond its state.
#[derive(Default)]
pub(super) struct RunEnd {
    /// The run's terminal reason.
    pub reason: Option<String>,
    /// The parent's report; `None` reports the worker's last activity, if any.
    pub result: Option<String>,
    /// The dispatch that failed with the run.
    pub dispatch_failure: Option<(
        agent_core::delegation::OperationId,
        agent_core::delegation::ToolError,
    )>,
    /// Stop the worker's session once the end committed, if it is still on this generation
    /// with nothing newer to do: a child that never got its task.
    pub stop_after: Option<agent_core::delegation::ProcessGeneration>,
}
