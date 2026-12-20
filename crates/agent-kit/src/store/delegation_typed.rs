//! The typed delegation store API and its transactional write protocol.
//!
//! Every method here is **one transaction** ([`Store::atomically`]): all of it is stored, or none
//! of it. The control writes (accept, reserve, record, complete, revoke, ACK) are meant to run as
//! durable control writes on the one store writer (`StoreWriter::delegation_*`, which use
//! `durable_call`); publication and page reads run as ordinary writer calls (`call_result`).
//! Nothing here is ever fire-and-forget: a seq, a cursor or a receipt is returned only after the
//! transaction that holds it committed.
//!
//! Two error layers:
//! - `Err(StoreError)`: the store could not do it, and nothing of it is stored (the transaction
//!   rolled back). A durable write's `Durability` error whose text starts with "committed" is the
//!   exception: see [`DurableOutcome`].
//! - `Ok(Err(ToolError))` ([`Verdict`]): the request is refused under the contract. Whatever the
//!   refusal itself records (an operation invalidated by a stale epoch, say) is committed.
//!
//! Recovery never re-executes anything: [`Store::reconcile_delegation_after_restart`] turns every
//! reservation, submission and non-terminal run into `unknown`, and a replay of an `unknown`
//! operation is `delivery_unknown`, never a second dispatch.

use std::collections::{BTreeSet, HashSet};

use agent_core::adapter::Driver;
use agent_core::delegation::authority::{
    revocation, RevocationEffect, RevocationEvent, RevocationScope, TaskMode,
};
use agent_core::delegation::error::{truncate_bytes, ErrorCode, ToolError};
use agent_core::delegation::identity::Identity;
use agent_core::delegation::ids::{
    Cursor, IdempotencyKey, MessageId, OperationId, ProfileId, RunId, WorkerId,
};
use agent_core::delegation::lifecycle::RunState;
use agent_core::delegation::limits::Limits;
use agent_core::delegation::mailbox::{
    ack_eligible, delivery_step, kind_allowed, requeue_refused_steer, ContinuationBudget,
    DeliveryState, Direction, MessageKind, MAX_RESULT_PARTS,
};
use agent_core::delegation::operation::{
    canonical_request, idempotency, on_restart, operation_step, replay, CanonicalRequest,
    IdempotencyDecision, OperationKind, OperationState, ReplayOutcome, Resolution, StoredOperation,
};
use agent_core::delegation::page::{
    assemble, decode_cursor, encode_cursor, CursorPayload, PageFilter, PageParts, PageUnit,
    Reservation, UnitKind,
};
use agent_core::delegation::wire::{
    fit_summary, AckOutcome, AckRejection, CancelReceipt, CancelState, CloseReceipt, CloseState,
    DelegationStatusCode, Delivery, EventCategory, MutationReceipt, PageEvent, PageMessage,
    SendReceipt, SpawnAuthority, SpawnReceipt, SpawnState, StateRef, Target, ToolRequest, Warning,
    WorkerSummary, WorkspaceInfo, MAX_RECEIPT_BYTES, MAX_WARNINGS,
};
use agent_core::delegation::API_VERSION;
use agent_core::event::{Envelope, Event, ItemStatus, TurnState, WorkerState};
use agent_core::redact::redact;
use agent_core::text::json_len;
use rusqlite::{params, OptionalExtension};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

use super::delegation::{
    EventLinkRow, MessageRow, NativeAliasRow, OperationRow, RootRow, RunRow, WorkerRow,
};
use super::spend::turn_usage;
use super::{Result, Store, StoreError};

/// A contract refusal: committed as far as it records anything, and returned to the caller.
pub type Verdict<T> = std::result::Result<T, ToolError>;

/// Longest `PageEvent.summary`, in bytes.
pub const MAX_EVENT_SUMMARY_BYTES: usize = 2 * 1024;
/// Longest completion result carried into the parent's mailbox (a message's bound).
pub const MAX_RESULT_BYTES: usize = 16 * 1024;
/// [`Store::meta`] key set by a clean shutdown and consumed by the next reconciliation.
pub const CLEAN_SHUTDOWN_KEY: &str = "delegation_clean_shutdown";

// ---------------------------------------------------------------------------------------------
// Durable outcomes
// ---------------------------------------------------------------------------------------------

/// What a durable control write's answer means for dispatch.
#[derive(Debug)]
pub enum DurableOutcome<T> {
    /// Committed under `synchronous=FULL`: the caller may go on (dispatch, publish).
    Committed(T),
    /// Not committed: nothing of it is stored. The tool call gets `persistence_failed` (retryable
    /// with the same key) and nothing is dispatched.
    Refused(StoreError),
    /// The rows **are** stored, but the durable switch back failed (or the answer was lost): the
    /// operation is refused and is **never** dispatched by this call. Recovery and a same-key
    /// replay see it by its stored state; nothing re-dispatches it.
    CommittedUnconfirmed(StoreError),
}

impl<T> DurableOutcome<T> {
    /// Classifies a `durable_call` answer (the receiver's `recv()`).
    pub fn from_answer(answer: std::result::Result<Result<T>, std::sync::mpsc::RecvError>) -> Self {
        match answer {
            Ok(Ok(value)) => DurableOutcome::Committed(value),
            Ok(Err(StoreError::Durability(why))) if why.starts_with("committed") => {
                DurableOutcome::CommittedUnconfirmed(StoreError::Durability(why))
            }
            Ok(Err(e)) => DurableOutcome::Refused(e),
            // No answer at all: whether it committed cannot be known, so assume it did.
            Err(_) => DurableOutcome::CommittedUnconfirmed(StoreError::WriterGone),
        }
    }

    /// Whether the caller may dispatch on it.
    pub fn may_dispatch(&self) -> bool {
        matches!(self, DurableOutcome::Committed(_))
    }
}

// ---------------------------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------------------------

/// The serde (snake case) name of a unit enum value.
fn name_of<T: Serialize>(v: &T) -> String {
    agent_core::serde_name::name_of(v).unwrap_or_else(|| "unknown".to_owned())
}

/// A stored enum value read back; a value this build cannot read is an error, never a guess.
fn parse_name<T: DeserializeOwned>(what: &str, s: &str) -> Result<T> {
    agent_core::serde_name::parse_strict(s)
        .map_err(|_| StoreError::Failed(format!("stored {what} `{s}` is not one this build knows")))
}

fn parse_id<T>(
    what: &str,
    s: &str,
    parse: fn(&str) -> std::result::Result<T, agent_core::delegation::ids::IdError>,
) -> Result<T> {
    parse(s).map_err(|e| StoreError::Failed(format!("stored {what} `{s}` is not a handle: {e}")))
}

/// A stored worker id read back as a handle; a malformed one is an error, never a guess.
pub fn worker_id(s: &str) -> Result<WorkerId> {
    parse_id("worker", s, WorkerId::parse)
}

fn run_id(s: &str) -> Result<RunId> {
    parse_id("run", s, RunId::parse)
}

fn message_id(s: &str) -> Result<MessageId> {
    parse_id("message", s, MessageId::parse)
}

fn operation_id(s: &str) -> Result<OperationId> {
    parse_id("operation", s, OperationId::parse)
}

fn illegal(what: &str) -> StoreError {
    StoreError::Failed(format!("illegal delegation transition: {what}"))
}

fn rfc3339_ms(ms: i64) -> String {
    agent_core::quota::epoch_to_rfc3339(ms.div_euclid(1000))
}

/// The idempotency key and expected epoch of a mutating request: spawn, send, cancel, close,
/// and a read that acknowledges with a key. `None` for anything else.
pub fn key_and_epoch(req: &ToolRequest) -> Option<(&IdempotencyKey, Option<u64>)> {
    match req {
        ToolRequest::Spawn(r) => Some((&r.idempotency_key, r.expected_authority_epoch)),
        ToolRequest::Send(r) => Some((&r.idempotency_key, r.expected_authority_epoch)),
        ToolRequest::Cancel(r) => Some((&r.idempotency_key, r.expected_authority_epoch)),
        ToolRequest::Close(r) => Some((&r.idempotency_key, r.expected_authority_epoch)),
        ToolRequest::Read(r) if r.acknowledge.is_some() => r
            .idempotency_key
            .as_ref()
            .map(|k| (k, r.expected_authority_epoch)),
        _ => None,
    }
}

fn i64_of(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn u64_of(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

/// An operation row read back typed, for the idempotency check. A stored value this build cannot
/// read is an error, never a guess.
pub fn stored_operation(row: &OperationRow) -> Result<StoredOperation> {
    Ok(StoredOperation {
        id: operation_id(&row.id)?,
        kind: parse_name("operation kind", &row.kind)?,
        epoch: agent_core::delegation::ids::AuthorityEpoch(u64_of(row.authority_epoch)),
        canonical: CanonicalRequest::from_stored(row.canonical_request.clone()),
        resolution: serde_json::from_str(&row.resolution_json)?,
        receipt: Some(serde_json::from_str(&row.receipt_json)?),
        dispatch: parse_name("dispatch state", &row.dispatch_state)?,
        error: match &row.error_json {
            Some(e) => Some(serde_json::from_str(e)?),
            None => None,
        },
    })
}

// ---------------------------------------------------------------------------------------------
// Request and result types
// ---------------------------------------------------------------------------------------------

/// A new root: the user's own session, made a delegation root.
#[derive(Debug, Clone)]
pub struct NewRoot {
    /// The root's (visible) thread.
    pub thread: String,
    pub driver: Driver,
    pub profile_id: ProfileId,
    pub name: String,
    /// Sanitised policy JSON: never a capability.
    pub policy_json: String,
}

/// A created root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootHandle {
    /// `delegation_roots.id`.
    pub root: String,
    /// The root's own worker (the principal of the user's session).
    pub worker: WorkerId,
}

/// What a spawn creates, decided by the supervisor before acceptance.
#[derive(Debug, Clone)]
pub struct SpawnPlan {
    pub driver: Driver,
    /// The requested identity (model/effort `launch_configured` or `unknown`).
    pub identity: Identity,
    pub workspace: WorkspaceInfo,
    /// The safe launch snapshot (JSON): never tokens or an environment snapshot.
    pub launch_json: String,
    /// The hidden backing thread's directory.
    pub cwd: String,
    pub state: SpawnState,
    pub process_generation: u64,
}

/// What a send records at acceptance (the plan from `mailbox::plan_delivery`).
#[derive(Debug, Clone)]
pub struct SendPlan {
    /// `queued` or `queued_next_turn`.
    pub initial: DeliveryState,
    /// The run this delivery is aimed at, frozen in the receipt.
    pub target_run: Option<RunId>,
}

/// The per-tool part of an acceptance.
#[derive(Debug, Clone)]
pub enum AcceptPlan {
    Spawn(Box<SpawnPlan>),
    Send(SendPlan),
    /// `cancel`: the bound set is `Resolution::bound_runs`; an empty set is `idle` and is never
    /// dispatched.
    Cancel,
    Close,
}

/// One acceptance.
#[derive(Debug, Clone)]
pub struct Accept {
    /// The authenticated caller (never from arguments).
    pub principal: WorkerId,
    /// The parsed and validated request (`parse_request` + `validate`).
    pub request: ToolRequest,
    /// What the request resolved to, fixed now and never recomputed.
    pub resolution: Resolution,
    pub plan: AcceptPlan,
    pub warnings: Vec<Warning>,
    pub limits: Limits,
    /// Operations this app instance is dispatching right now (a replay of one waits).
    pub dispatching: HashSet<OperationId>,
}

/// An accepted operation.
#[derive(Debug, Clone, PartialEq)]
pub struct AcceptedOp {
    pub operation: OperationId,
    /// The receipt exactly as stored (`receipt_json` is its serialisation).
    pub receipt: Value,
    pub worker: Option<WorkerId>,
    pub run: Option<RunId>,
    pub message: Option<MessageId>,
    /// The audit event's seq (the message's unit for a send).
    pub seq: i64,
}

/// What an acceptance came to.
#[derive(Debug, Clone, PartialEq)]
pub enum Accepted {
    New(AcceptedOp),
    /// The key was already used for this very request: replay the stored outcome.
    Replay(ReplayOutcome),
}

/// A reserved dispatch: exactly what to dispatch, from the store.
#[derive(Debug, Clone, PartialEq)]
pub struct Reserved {
    pub operation: StoredOperation,
    pub target: Option<WorkerId>,
    pub run: Option<RunId>,
    pub message: Option<MessageId>,
}

/// An observed dispatch fact.
#[derive(Debug, Clone, PartialEq)]
pub enum DispatchFact {
    /// Written to the transport (never "consumed").
    Submitted,
    /// The provider confirmed it.
    Confirmed,
    /// It failed; the error is stored (scrubbed) and replayed.
    Failed(ToolError),
    /// The outcome cannot be known.
    Unknown,
}

/// One link of a published event: event `seq` concerns `worker`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSpec {
    pub worker: WorkerId,
    /// Canonical generation independently of `run`; 0 means unknown.
    pub process_generation: u64,
    pub run: Option<RunId>,
    pub category: EventCategory,
    /// An attested invocation id, when the event comes from one.
    pub invocation: Option<String>,
}

/// A native worker id resolved to an app worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAlias {
    pub provider_thread: String,
    pub process_generation: u64,
    pub native_worker_id: String,
    pub worker: WorkerId,
}

/// One authoritative event, published with its links and state in one transaction.
#[derive(Debug, Clone)]
pub struct PublishEvent {
    pub thread: String,
    pub provider_thread: Option<String>,
    pub envelope: Envelope,
    /// At least one; every worker of the same root.
    pub links: Vec<LinkSpec>,
    pub worker_states: Vec<(WorkerId, WorkerState, Option<String>)>,
    pub run_states: Vec<(RunId, RunState)>,
    pub aliases: Vec<NewAlias>,
}

/// A committed publication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    pub seq: i64,
    /// `delegation_roots.id`.
    pub root: String,
    pub root_worker: WorkerId,
    pub stream_epoch: u64,
}

/// A run's end.
#[derive(Debug, Clone)]
pub struct Completion {
    pub run: RunId,
    /// Terminal: `completed`, `interrupted` or `failed`.
    pub state: RunState,
    pub worker_state: WorkerState,
    pub reason: Option<String>,
    pub usage_json: Option<String>,
    /// The result for the parent's mailbox, as `mailbox::result_parts` split it: one `report`
    /// per part, in order (each scrubbed again and cut to [`MAX_RESULT_BYTES`]; at most
    /// `MAX_RESULT_PARTS`). Empty sends no notification.
    pub result: Vec<String>,
    /// A dispatch that failed with the run (a task cancelled before its turn opened): recorded
    /// in the same transaction, after the run's end, so it never ends the run itself.
    pub dispatch_failure: Option<(OperationId, ToolError)>,
    /// The terminal event and its links.
    pub event: PublishEvent,
}

/// A committed completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completed {
    pub event: Published,
    /// The first part of the result (the one a wake names), if any.
    pub notification: Option<(MessageId, i64)>,
    /// Every part of the result, in order: its message and that message's seq.
    pub parts: Vec<(MessageId, i64)>,
}

/// A committed revocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revoked {
    pub authority_epoch: u64,
    /// The tokens to kill, processes to stop and workers marked restricted.
    pub effect: RevocationEffect,
    /// Not-yet-reserved operations failed with `stale_epoch`.
    pub invalidated: Vec<OperationId>,
    /// Queued sends now `cancelled`.
    pub cancelled: Vec<MessageId>,
    /// Workers now `closed` (a close).
    pub closed: Vec<WorkerId>,
    /// The root's continuation reservation was released.
    pub continuation_released: bool,
}

/// One read or wait page query.
#[derive(Debug, Clone)]
pub struct PageQuery {
    pub root_worker: WorkerId,
    /// What the cursor binds to.
    pub filter: PageFilter,
    /// The workers whose events count (the caller resolves and authorises the subtree).
    pub scope: Vec<WorkerId>,
    pub after: Option<Cursor>,
    pub max_events: u32,
    pub max_bytes: u32,
    /// The serialised `WorkerSummary`, always included and counted first.
    pub snapshot: Option<Value>,
    /// The serialised ACK outcome (ACKs are applied before the page is built).
    pub ack: Option<Value>,
    pub budget: usize,
}

/// An assembled page.
#[derive(Debug, Clone, PartialEq)]
pub struct PageOut {
    pub page: Value,
    pub last_seq: Option<u64>,
    pub truncated: bool,
    /// Messages this page returns to their recipient for the first time (marked presented by
    /// [`Store::read_and_present_delegation_page`]; left for the caller to mark by
    /// [`Store::read_delegation_page`]).
    pub presented: Vec<MessageId>,
}

/// A mailbox ACK .
#[derive(Debug, Clone)]
pub struct AckRequest {
    pub principal: WorkerId,
    /// A `read` with `acknowledge`, its key and optional epoch.
    pub request: ToolRequest,
}

/// What an ACK came to.
#[derive(Debug, Clone, PartialEq)]
pub enum AckResult {
    /// The `AckOutcome` object, exactly as stored.
    New(Value),
    Replay(ReplayOutcome),
}

/// What startup reconciliation changed. Nothing in it is ever retried automatically.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reconciled {
    /// No clean-shutdown mark was found.
    pub abnormal: bool,
    pub runs: Vec<RunId>,
    pub workers: Vec<WorkerId>,
    pub operations: Vec<OperationId>,
    pub messages: Vec<MessageId>,
    /// Roots whose stream epoch was advanced (abnormal restarts only).
    pub roots: Vec<String>,
}

/// The result of the idempotency front of a mutation.
enum Front {
    New {
        kind: OperationKind,
        canonical: CanonicalRequest,
    },
    Done(Verdict<ReplayOutcome>),
}

/// One of an event's links as a page unit reads it: with its worker's depth.
struct UnitLink {
    worker_id: String,
    run_id: Option<String>,
    category: String,
    depth: i64,
}

// ---------------------------------------------------------------------------------------------
// The store API
// ---------------------------------------------------------------------------------------------

impl Store {
    /// The operation `principal_worker` stored under an idempotency key for `kind`, across all
    /// epochs, read back typed ([`stored_operation`]).
    pub fn delegation_stored_operation_by_key(
        &self,
        principal_worker: &str,
        kind: OperationKind,
        idempotency_key: &str,
    ) -> Result<Option<StoredOperation>> {
        self.delegation_operation_by_key(principal_worker, &name_of(&kind), idempotency_key)?
            .map(|row| stored_operation(&row))
            .transpose()
    }

    /// A fresh random handle suffix (24 hex digits): no table, no lock.
    fn handle_suffix(&self) -> Result<String> {
        Ok(self
            .conn
            .query_row("SELECT lower(hex(randomblob(12)))", [], |r| r.get(0))?)
    }

    fn new_worker_id(&self) -> Result<WorkerId> {
        let s = self.handle_suffix()?;
        WorkerId::from_suffix(&s).map_err(|e| StoreError::Failed(e.to_string()))
    }

    fn new_run_id(&self) -> Result<RunId> {
        let s = self.handle_suffix()?;
        RunId::from_suffix(&s).map_err(|e| StoreError::Failed(e.to_string()))
    }

    fn new_message_id(&self) -> Result<MessageId> {
        let s = self.handle_suffix()?;
        MessageId::from_suffix(&s).map_err(|e| StoreError::Failed(e.to_string()))
    }

    fn new_operation_id(&self) -> Result<OperationId> {
        let s = self.handle_suffix()?;
        OperationId::from_suffix(&s).map_err(|e| StoreError::Failed(e.to_string()))
    }

    fn worker_row(&self, w: &WorkerId) -> Result<WorkerRow> {
        self.delegation_worker(w.as_str())?
            .ok_or_else(|| StoreError::NotFound(w.to_string()))
    }

    fn root_row(&self, root: &str) -> Result<RootRow> {
        self.delegation_root(root)?
            .ok_or_else(|| StoreError::NotFound(root.to_owned()))
    }

    /// The root whose root worker is `w`.
    pub fn delegation_root_of_worker(&self, w: &WorkerId) -> Result<Option<RootRow>> {
        let Some(row) = self.delegation_worker(w.as_str())? else {
            return Ok(None);
        };
        self.delegation_root(&row.root_id)
    }

    /// The thread a worker's events are stored in: its hidden backing thread, else the root's.
    fn event_thread(&self, w: &WorkerRow) -> Result<String> {
        match &w.backing_thread_id {
            Some(t) => Ok(t.clone()),
            None => Ok(self.root_row(&w.root_id)?.root_thread_id),
        }
    }

    /// `w` and every descendant, `w` first, then breadth first by creation.
    pub fn delegation_subtree(&self, w: &WorkerId) -> Result<Vec<WorkerId>> {
        let row = self.worker_row(w)?;
        let all = self.delegation_workers_of_root(&row.root_id)?;
        let mut out = vec![row.id];
        let mut i = 0;
        while i < out.len() {
            let parent = out[i].clone();
            for c in &all {
                if c.parent_id.as_deref() == Some(parent.as_str()) && !out.contains(&c.id) {
                    out.push(c.id.clone());
                }
            }
            i += 1;
        }
        out.iter().map(|s| worker_id(s)).collect()
    }

    // ---- roots ----

    /// Creates a root and its root worker through the checked insert
    /// ([`Store::insert_delegation_root`]): the pair commits together or fails alone.
    pub fn create_delegation_root(&self, r: &NewRoot) -> Result<RootHandle> {
        // A supervised child's hidden thread belongs to another root: it is never a root itself.
        if self.is_hidden_child_thread(&r.thread)? {
            return Err(StoreError::Failed(
                "a child's hidden thread cannot be a delegation root".into(),
            ));
        }
        let now = self.now();
        let root = format!("dr_{}", self.handle_suffix()?);
        let worker = self.new_worker_id()?;
        let row = RootRow {
            id: root.clone(),
            root_thread_id: r.thread.clone(),
            root_worker_id: worker.to_string(),
            task_state: "active".into(),
            authority_epoch: 0,
            policy_revision: 0,
            stream_epoch: 0,
            policy_json: r.policy_json.clone(),
            continuation_budget: i64::from(ContinuationBudget::MAX),
            continuation_reserved: false,
            created_at: now,
            updated_at: now,
        };
        let w = WorkerRow {
            id: worker.to_string(),
            root_id: root.clone(),
            parent_id: None,
            origin: "root".into(),
            depth: 0,
            name: r.name.clone(),
            driver: name_of(&r.driver),
            profile_id: r.profile_id.to_string(),
            launch_json: "{}".into(),
            backing_thread_id: None,
            state: name_of(&WorkerState::Running),
            task_mode: None,
            workspace_json: "{}".into(),
            identity_json: None,
            delegation_status: name_of(&DelegationStatusCode::Available),
            delegation_reason: None,
            delegation_paths: "[]".into(),
            last_activity: None,
            created_at: now,
            updated_at: now,
        };
        self.insert_delegation_root(&row, &w)?;
        Ok(RootHandle { root, worker })
    }

    // ---- capacity ----

    // ---- the idempotency front ----

    fn idempotency_front(
        &self,
        principal: &WorkerRow,
        root: &RootRow,
        request: &ToolRequest,
        dispatching: &HashSet<OperationId>,
    ) -> Result<Front> {
        let Some(kind) = OperationKind::of(request) else {
            return Ok(Front::Done(Err(ToolError::new(
                ErrorCode::InvalidArgument,
                "not a mutating request",
            ))));
        };
        let Some((key, expected)) = key_and_epoch(request) else {
            return Ok(Front::Done(Err(ToolError::invalid(
                "idempotency_key",
                "required",
            ))));
        };
        let canonical = canonical_request(request, redact);
        let existing =
            self.delegation_stored_operation_by_key(&principal.id, kind, key.as_str())?;
        let current = agent_core::delegation::ids::AuthorityEpoch(u64_of(root.authority_epoch));
        let decision = idempotency(
            existing.as_ref(),
            kind,
            &canonical,
            expected.map(agent_core::delegation::ids::AuthorityEpoch),
            current,
        );
        let done = |e: ToolError| Ok(Front::Done(Err(e)));
        match decision {
            Err(code) => done(
                ToolError::new(code, "the authority epoch changed; read capabilities again")
                    .with_detail("authority_epoch", current.0),
            ),
            Ok(IdempotencyDecision::Conflict(op)) => done(
                ToolError::new(
                    ErrorCode::IdempotencyConflict,
                    "this key was used for a different request",
                )
                .with_detail("operation_id", op.as_str()),
            ),
            Ok(IdempotencyDecision::Replay(op)) => {
                let stored =
                    existing.ok_or_else(|| StoreError::Failed("replay without row".into()))?;
                Ok(Front::Done(Ok(replay(&stored, dispatching.contains(&op)))))
            }
            Ok(IdempotencyDecision::New) => Ok(Front::New { kind, canonical }),
        }
    }

    // ---- accept ----

    /// The persisted epoch, the capacity counters and
    /// idempotency are checked; then the operation (canonical scrubbed request, frozen
    /// resolution, the receipt stored as its serialised JSON exactly as returned), the worker,
    /// message or run reservation, and the audit event with its links are inserted together.
    ///
    /// A replay uses the stored dispatch state.
    pub fn accept_delegation(&self, a: &Accept) -> Result<Verdict<Accepted>> {
        self.atomically(|s| s.accept_in_txn(a))
    }

    fn accept_in_txn(&self, a: &Accept) -> Result<Verdict<Accepted>> {
        let Some(principal) = self.delegation_worker(a.principal.as_str())? else {
            return Ok(Err(ToolError::new(
                ErrorCode::NotFound,
                "unknown principal",
            )));
        };
        let root = self.root_row(&principal.root_id)?;
        let (kind, canonical) =
            match self.idempotency_front(&principal, &root, &a.request, &a.dispatching)? {
                Front::Done(Ok(outcome)) => return Ok(Ok(Accepted::Replay(outcome))),
                Front::Done(Err(e)) => return Ok(Err(e)),
                Front::New { kind, canonical } => (kind, canonical),
            };
        if kind == OperationKind::Ack {
            return Ok(Err(ToolError::new(
                ErrorCode::InvalidArgument,
                "an acknowledgement goes through acknowledge_delegation_messages",
            )));
        }
        if principal.state == name_of(&WorkerState::Closed) || root.task_state == "closed" {
            return Ok(Err(ToolError::new(
                ErrorCode::WorkerClosed,
                "the caller is closed",
            )));
        }
        let key = key_and_epoch(&a.request)
            .map(|(k, _)| k.to_string())
            .unwrap_or_default();
        let now = self.now();
        let op = self.new_operation_id()?;
        let receipt = MutationReceipt {
            api_version: API_VERSION,
            operation_id: op.clone(),
            authority_epoch: u64_of(root.authority_epoch),
            replayed: false,
            dispatch: OperationState::Accepted,
            warnings: a.warnings.iter().take(MAX_WARNINGS).cloned().collect(),
        };
        let effect = match (&a.request, &a.plan) {
            (ToolRequest::Spawn(req), AcceptPlan::Spawn(plan)) => {
                self.accept_spawn(a, &principal, &root, req, plan, receipt, now)?
            }
            (ToolRequest::Send(req), AcceptPlan::Send(plan)) => {
                self.accept_send(a, &principal, &root, req, plan, receipt, now)?
            }
            (ToolRequest::Cancel(req), AcceptPlan::Cancel) => self.accept_cancel(
                a,
                &principal,
                &root,
                &req.worker_id,
                req.expected_run_id.as_ref(),
                receipt,
                now,
            )?,
            (ToolRequest::Close(req), AcceptPlan::Close) => {
                self.accept_close(&principal, &root, &req.worker_id, receipt, now)?
            }
            _ => {
                return Ok(Err(ToolError::new(
                    ErrorCode::InternalError,
                    "the acceptance plan does not match the request",
                )))
            }
        };
        let effect = match effect {
            Ok(e) => e,
            Err(refused) => return Ok(Err(refused)),
        };
        let receipt_json = serde_json::to_string(&effect.receipt)?;
        if receipt_json.len() > MAX_RECEIPT_BYTES {
            // Returning Err rolls the whole acceptance back: nothing is half accepted.
            return Err(StoreError::Failed(
                "a delegation receipt exceeds its bound".into(),
            ));
        }
        self.insert_delegation_operation(&OperationRow {
            id: op.to_string(),
            root_id: root.id.clone(),
            principal_worker_id: principal.id,
            kind: name_of(&kind),
            idempotency_key: key,
            authority_epoch: root.authority_epoch,
            canonical_request: canonical.as_str().to_owned(),
            resolution_json: serde_json::to_string(&a.resolution)?,
            receipt_json,
            dispatch_state: name_of(&OperationState::Accepted),
            error_json: None,
            target_worker_id: effect.target.as_ref().map(ToString::to_string),
            run_id: effect.run.as_ref().map(ToString::to_string),
            created_at: now,
            updated_at: now,
        })?;
        // A message references its operation (an immediate key, and frozen once written): it is
        // inserted after the operation, with its event and links, in this same transaction.
        let mut seq = effect.seq;
        if let Some(pending) = &effect.message_row {
            let mut row = pending.row.clone();
            row.operation_id = Some(op.to_string());
            seq = self.insert_message_and_event(&row, pending.direction, pending.kind)?;
        }
        if effect.complete_now {
            // Nothing to dispatch (an idle cancel): the operation is done at acceptance.
            self.step_operation(&op, OperationState::DispatchReserved, None, now)?;
            self.step_operation(&op, OperationState::Confirmed, None, now)?;
        }
        Ok(Ok(Accepted::New(AcceptedOp {
            operation: op,
            receipt: effect.receipt,
            worker: effect.worker,
            run: effect.run,
            message: effect.message_row.map(|p| p.id),
            seq,
        })))
    }

    #[allow(clippy::too_many_arguments)]
    fn accept_spawn(
        &self,
        _a: &Accept,
        principal: &WorkerRow,
        root: &RootRow,
        req: &agent_core::delegation::wire::SpawnRequest,
        plan: &SpawnPlan,
        receipt: MutationReceipt,
        now: i64,
    ) -> Result<Verdict<Effect>> {
        // A tree goes as deep as its agents take it, as far as a depth can be counted.
        let depth = principal.depth + 1;
        if depth > i64::from(u8::MAX) {
            return Ok(Err(ToolError::new(
                ErrorCode::AuthorityDenied,
                "the caller is as deep as a tree can be counted",
            )
            .with_detail("reason", "depth")));
        }
        let worker = self.new_worker_id()?;
        let run = self.new_run_id()?;
        let thread = self.new_id()?;
        // The backing thread has no provider yet: one is added when its process is prepared.
        self.create_thread_record(&super::ThreadRecord {
            title: Some(&req.name),
            at_ms: Some(now),
            ..super::ThreadRecord::new(&thread, &plan.cwd)
        })?;
        self.insert_delegation_worker(&WorkerRow {
            id: worker.to_string(),
            root_id: root.id.clone(),
            parent_id: Some(principal.id.clone()),
            origin: "supervised".into(),
            depth,
            name: req.name.clone(),
            driver: name_of(&plan.driver),
            profile_id: req.profile_id.to_string(),
            launch_json: plan.launch_json.clone(),
            backing_thread_id: Some(thread.clone()),
            state: name_of(&WorkerState::Starting),
            task_mode: Some(name_of(&req.task_mode)),
            workspace_json: serde_json::to_string(&plan.workspace)?,
            identity_json: Some(serde_json::to_string(&plan.identity)?),
            delegation_status: name_of(&DelegationStatusCode::Available),
            delegation_reason: None,
            delegation_paths: "[]".into(),
            last_activity: None,
            created_at: now,
            updated_at: now,
        })?;
        self.insert_delegation_run(&RunRow {
            id: run.to_string(),
            worker_id: worker.to_string(),
            process_generation: i64_of(plan.process_generation),
            provider_thread_id: None,
            native_turn_id: None,
            authority_epoch: root.authority_epoch,
            state: name_of(&RunState::Reserved),
            terminal_reason: None,
            usage_json: None,
            created_at: now,
            updated_at: now,
        })?;
        let seq = self
            .publish_in_txn(&PublishEvent {
                thread,
                provider_thread: None,
                envelope: Envelope::new(Event::Notice {
                    text: format!("Delegated worker accepted: {}", redact(&req.name)),
                }),
                links: vec![
                    LinkSpec {
                        process_generation: 0,
                        worker: worker.clone(),
                        run: Some(run.clone()),
                        category: EventCategory::Lifecycle,
                        invocation: None,
                    },
                    LinkSpec {
                        process_generation: 0,
                        worker: worker_id(&principal.id)?,
                        run: None,
                        category: EventCategory::Lifecycle,
                        invocation: None,
                    },
                ],
                worker_states: Vec::new(),
                run_states: Vec::new(),
                aliases: Vec::new(),
            })?
            .seq;
        let depth = u8::try_from(depth).unwrap_or(u8::MAX);
        let full = SpawnReceipt {
            receipt,
            worker_id: worker.clone(),
            run_id: Some(run.clone()),
            state: plan.state,
            identity: plan.identity.clone(),
            authority: SpawnAuthority {
                task_mode: req.task_mode,
                workspace: plan.workspace.clone(),
                can_spawn: agent_core::delegation::authority::can_spawn(depth),
                depth,
            },
        };
        Ok(Ok(Effect {
            receipt: serde_json::to_value(&full)?,
            target: Some(worker.clone()),
            worker: Some(worker),
            run: Some(run),
            message_row: None,
            seq,
            complete_now: false,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn accept_send(
        &self,
        a: &Accept,
        principal: &WorkerRow,
        root: &RootRow,
        req: &agent_core::delegation::wire::SendRequest,
        plan: &SendPlan,
        receipt: MutationReceipt,
        now: i64,
    ) -> Result<Verdict<Effect>> {
        let target = match (&req.target, &a.resolution.target) {
            (_, Some(t)) => t.clone(),
            (Target::Worker(w), None) => w.clone(),
            (Target::Parent, None) => match &principal.parent_id {
                Some(p) => worker_id(p)?,
                None => {
                    return Ok(Err(ToolError::new(
                        ErrorCode::NotFound,
                        "a root has no parent",
                    )))
                }
            },
        };
        let recipient = match self.delegation_worker(target.as_str())? {
            Some(r) if r.root_id == root.id => r,
            _ => return Ok(Err(ToolError::new(ErrorCode::NotFound, "unknown worker"))),
        };
        let Some(direction) = agent_core::delegation::mailbox::resolve_direction(
            principal.id.as_str(),
            principal.parent_id.as_deref(),
            recipient.id.as_str(),
            recipient.parent_id.as_deref(),
        ) else {
            return Ok(Err(ToolError::new(ErrorCode::NotFound, "unknown worker")));
        };
        if !kind_allowed(direction, req.kind) {
            return Ok(Err(ToolError::invalid("kind", "direction")));
        }
        if recipient.state == name_of(&WorkerState::Closed) {
            return Ok(Err(ToolError::new(
                ErrorCode::WorkerClosed,
                "the worker is closed",
            )));
        }
        if direction != Direction::ChildToParent
            && recipient.delegation_status == name_of(&DelegationStatusCode::Restricted)
        {
            return Ok(Err(ToolError::new(
                ErrorCode::AuthorityDenied,
                "the worker is restricted",
            )
            .with_detail("reason", "restricted")));
        }
        if !matches!(
            plan.initial,
            DeliveryState::Queued | DeliveryState::QueuedNextTurn
        ) {
            return Ok(Err(ToolError::new(
                ErrorCode::InternalError,
                "a send is accepted queued",
            )));
        }
        if let Some(reply) = &req.reply_to {
            let ok = self.delegation_message(reply.as_str())?.is_some_and(|m| {
                m.root_id == root.id
                    && (m.recipient_worker_id == principal.id || m.sender_worker_id == principal.id)
            });
            if !ok {
                return Ok(Err(ToolError::new(ErrorCode::NotFound, "unknown reply_to")));
            }
        }
        let message = self.new_message_id()?;
        let row = MessageRow {
            id: message.to_string(),
            root_id: root.id.clone(),
            operation_id: None,
            sender_worker_id: principal.id.clone(),
            recipient_worker_id: recipient.id,
            kind: name_of(&req.kind),
            reply_to: req.reply_to.as_ref().map(ToString::to_string),
            body: redact(&req.text),
            delivery_policy: name_of(&req.delivery),
            target_run_id: plan.target_run.as_ref().map(ToString::to_string),
            delivery_state: name_of(&plan.initial),
            recipient_run_id: None,
            queued_at: now,
            submitted_at: None,
            confirmed_at: None,
            presented_at: None,
            acknowledged_at: None,
            updated_at: now,
            event_seq: None,
        };
        let full = SendReceipt {
            receipt,
            message_id: message.clone(),
            delivery: plan.initial,
            target_run_id: plan.target_run.clone(),
        };
        Ok(Ok(Effect {
            receipt: serde_json::to_value(&full)?,
            target: Some(target),
            worker: None,
            run: None,
            message_row: Some(PendingMessage {
                id: message,
                row,
                direction,
                kind: req.kind,
            }),
            seq: 0,
            // A child's send to its parent is mailbox data, delivered once stored: nothing
            // dispatches it, so its operation is done at acceptance (as an ACK is).
            complete_now: direction == Direction::ChildToParent,
        }))
    }

    /// `target` must be a strict descendant of `principal` in the same root.
    fn descendant_check(
        &self,
        principal: &WorkerRow,
        target: &WorkerId,
    ) -> Result<Verdict<WorkerRow>> {
        let row = match self.delegation_worker(target.as_str())? {
            Some(r) if r.root_id == principal.root_id => r,
            _ => return Ok(Err(ToolError::new(ErrorCode::NotFound, "unknown worker"))),
        };
        let subtree = self.delegation_subtree(&worker_id(&principal.id)?)?;
        if row.id == principal.id || !subtree.contains(target) {
            // The caller itself or one of its ancestors (or a sibling branch): never.
            let ancestor = self.is_ancestor(&row.id, &principal.id)?;
            if row.id == principal.id || ancestor {
                return Ok(Err(ToolError::new(
                    ErrorCode::AuthorityDenied,
                    "a worker cannot cancel or close itself or an ancestor",
                )
                .with_detail("reason", "ancestor")));
            }
            return Ok(Err(ToolError::new(ErrorCode::NotFound, "unknown worker")));
        }
        if row.state == name_of(&WorkerState::Closed) {
            return Ok(Err(ToolError::new(
                ErrorCode::WorkerClosed,
                "the worker is closed",
            )));
        }
        Ok(Ok(row))
    }

    /// Whether `ancestor` is above `of` in its tree.
    fn is_ancestor(&self, ancestor: &str, of: &str) -> Result<bool> {
        let mut cur = self.delegation_worker(of)?.and_then(|w| w.parent_id);
        while let Some(p) = cur {
            if p == ancestor {
                return Ok(true);
            }
            cur = self.delegation_worker(&p)?.and_then(|w| w.parent_id);
        }
        Ok(false)
    }

    fn audit_notice(&self, target: &WorkerRow, run: Option<RunId>, text: String) -> Result<i64> {
        let thread = self.event_thread(target)?;
        Ok(self
            .publish_in_txn(&PublishEvent {
                thread,
                provider_thread: None,
                envelope: Envelope::new(Event::Notice { text }),
                links: vec![LinkSpec {
                    process_generation: 0,
                    worker: worker_id(&target.id)?,
                    run,
                    category: EventCategory::Lifecycle,
                    invocation: None,
                }],
                worker_states: Vec::new(),
                run_states: Vec::new(),
                aliases: Vec::new(),
            })?
            .seq)
    }

    #[allow(clippy::too_many_arguments)]
    fn accept_cancel(
        &self,
        a: &Accept,
        principal: &WorkerRow,
        _root: &RootRow,
        target: &WorkerId,
        expected_run: Option<&RunId>,
        receipt: MutationReceipt,
        _now: i64,
    ) -> Result<Verdict<Effect>> {
        let row = match self.descendant_check(principal, target)? {
            Ok(r) => r,
            Err(e) => return Ok(Err(e)),
        };
        let active = self
            .active_delegation_run(&row.id)?
            .map(|r| run_id(&r.id))
            .transpose()?;
        if let Some(expected) = expected_run {
            if active.as_ref() != Some(expected) {
                return Ok(Err(ToolError::new(
                    ErrorCode::StaleRun,
                    "the expected run is not the worker's current run",
                )
                .with_detail("run_id", expected.as_str())));
            }
        }
        let bound = &a.resolution.bound_runs;
        // The bound set may only name runs of the target's own subtree (same root).
        let subtree = self.delegation_subtree(target)?;
        for r in bound {
            let owner = self
                .delegation_run(r.as_str())?
                .map(|row| row.worker_id)
                .unwrap_or_default();
            if !subtree.iter().any(|w| w.as_str() == owner) {
                return Ok(Err(ToolError::invalid(
                    "worker_id",
                    "bound_run_outside_subtree",
                )
                .with_detail("run_id", r.as_str())));
            }
        }
        let run = active.filter(|r| bound.contains(r));
        let state = if bound.is_empty() {
            CancelState::Idle
        } else {
            CancelState::Stopping
        };
        let seq = self.audit_notice(&row, run.clone(), "Cancel requested".to_owned())?;
        let full = CancelReceipt {
            receipt,
            worker_id: target.clone(),
            run_id: run,
            state,
        };
        Ok(Ok(Effect {
            receipt: serde_json::to_value(&full)?,
            target: Some(target.clone()),
            worker: None,
            run: None,
            message_row: None,
            seq,
            complete_now: bound.is_empty(),
        }))
    }

    fn accept_close(
        &self,
        principal: &WorkerRow,
        _root: &RootRow,
        target: &WorkerId,
        receipt: MutationReceipt,
        _now: i64,
    ) -> Result<Verdict<Effect>> {
        let row = match self.descendant_check(principal, target)? {
            Ok(r) => r,
            Err(e) => return Ok(Err(e)),
        };
        let seq = self.audit_notice(&row, None, "Close requested".to_owned())?;
        let full = CloseReceipt {
            receipt,
            worker_id: target.clone(),
            state: CloseState::Closing,
        };
        Ok(Ok(Effect {
            receipt: serde_json::to_value(&full)?,
            target: Some(target.clone()),
            worker: None,
            run: None,
            message_row: None,
            seq,
            complete_now: false,
        }))
    }

    /// Inserts a message and its `DelegatedMessage` event (in the child's thread), linked to the
    /// sender and the recipient, in the caller's transaction.
    fn insert_message_and_event(
        &self,
        row: &MessageRow,
        direction: Direction,
        kind: MessageKind,
    ) -> Result<i64> {
        // The event first: the message row records its seq (its page unit), frozen at insert.
        let sender = self.worker_row(&worker_id(&row.sender_worker_id)?)?;
        let recipient = self.worker_row(&worker_id(&row.recipient_worker_id)?)?;
        let child = match direction {
            Direction::ParentToChild | Direction::Peer => &recipient,
            Direction::ChildToParent => &sender,
        };
        let thread = self.event_thread(child)?;
        let env = Envelope::new(Event::DelegatedMessage {
            message_id: message_id(&row.id)?,
            direction,
            kind,
            from: worker_id(&row.sender_worker_id)?,
            to: worker_id(&row.recipient_worker_id)?,
            reply_to: row.reply_to.as_deref().map(message_id).transpose()?,
            text: row.body.clone(),
            delivery: parse_name("delivery state", &row.delivery_state)?,
        });
        let links = vec![
            LinkSpec {
                process_generation: 0,
                worker: worker_id(&sender.id)?,
                run: None,
                category: EventCategory::Message,
                invocation: None,
            },
            LinkSpec {
                process_generation: 0,
                worker: worker_id(&recipient.id)?,
                run: row.target_run_id.as_deref().map(run_id).transpose()?,
                category: EventCategory::Message,
                invocation: None,
            },
        ];
        let seq = self
            .publish_in_txn(&PublishEvent {
                thread,
                provider_thread: None,
                envelope: env,
                links,
                worker_states: Vec::new(),
                run_states: Vec::new(),
                aliases: Vec::new(),
            })?
            .seq;
        let mut row = row.clone();
        row.event_seq = Some(seq);
        self.insert_delegation_message(&row)?;
        Ok(seq)
    }

    // ---- operation state ----

    /// One operation transition, through `operation_step`.
    fn step_operation(
        &self,
        op: &OperationId,
        to: OperationState,
        error: Option<&ToolError>,
        now: i64,
    ) -> Result<()> {
        let row = self
            .delegation_operation(op.as_str())?
            .ok_or_else(|| StoreError::NotFound(op.to_string()))?;
        let from: OperationState = parse_name("dispatch state", &row.dispatch_state)?;
        operation_step(from, to).map_err(|_| illegal("operation"))?;
        // Every stored error is scrubbed whole (message and every string of its nested details):
        // it is replayed to callers verbatim.
        let error_json = error
            .map(scrub_tool_error)
            .transpose()?
            .map(|e| serde_json::to_string(&e))
            .transpose()?;
        self.set_delegation_dispatch_state(
            op.as_str(),
            &name_of(&to),
            error_json.as_deref(),
            None,
            now,
        )
    }

    /// One message transition, through `delivery_step`; `false` (and nothing changed) when it is
    /// not a legal step from the message's current state.
    fn try_step_message(
        &self,
        m: &str,
        to: DeliveryState,
        recipient_run: Option<&str>,
        now: i64,
    ) -> Result<bool> {
        let Some(row) = self.delegation_message(m)? else {
            return Ok(false);
        };
        let from: DeliveryState = parse_name("delivery state", &row.delivery_state)?;
        if delivery_step(from, to).is_err() {
            return Ok(false);
        }
        self.set_delegation_message_delivery(m, &name_of(&to), recipient_run, now)?;
        Ok(true)
    }

    /// Whether `m` is a delivery dispatched to a worker (parent→child or peer), as opposed to
    /// child→parent mailbox data.
    fn is_dispatched_delivery(&self, m: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM delegation_messages m
                 JOIN delegation_workers s ON s.id = m.sender_worker_id
                 WHERE m.id = ?1
                   AND (s.parent_id IS NULL OR s.parent_id != m.recipient_worker_id))",
            params![m],
            |r| r.get(0),
        )?)
    }

    /// The epoch an accepted operation holds now: the one a revocation that did not cover it
    /// carried it to, else the one it was accepted under.
    fn operation_epoch(&self, row: &OperationRow) -> Result<i64> {
        self.delegation_operation_epoch(&row.id)?
            .ok_or_else(|| StoreError::NotFound(row.id.clone()))
    }

    fn messages_of_operation(&self, op: &str) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM delegation_messages WHERE operation_id = ?1 ORDER BY rowid")?;
        let rows = stmt.query_map(params![op], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<String>>>()?)
    }

    /// Fails a not-yet-reserved operation with `error`: its queued message is cancelled, and a
    /// reserved run (and the starting worker of a spawn) fails with it.
    fn invalidate_operation(
        &self,
        row: &OperationRow,
        error: &ToolError,
        now: i64,
    ) -> Result<Vec<MessageId>> {
        self.end_undispatched(row, error, DeliveryState::Cancelled, now)
    }

    /// [`Self::invalidate_operation`], its queued parent→child message moving to `message`
    /// (`cancelled` by a revocation, `failed` when it was abandoned).
    fn end_undispatched(
        &self,
        row: &OperationRow,
        error: &ToolError,
        message: DeliveryState,
        now: i64,
    ) -> Result<Vec<MessageId>> {
        let op = operation_id(&row.id)?;
        let stored = error.clone().with_detail("operation_id", row.id.as_str());
        self.step_operation(&op, OperationState::Failed, Some(&stored), now)?;
        let mut cancelled = Vec::new();
        for m in self.messages_of_operation(&row.id)? {
            // Only a delivery that would drive a worker is cancelled; a child→parent entry is
            // mailbox data and stays as it is.
            if !self.is_dispatched_delivery(&m)? {
                continue;
            }
            if self.try_step_message(&m, message, None, now)? {
                cancelled.push(message_id(&m)?);
            }
        }
        if let Some(run) = &row.run_id {
            if let Some(r) = self.delegation_run(run)? {
                if r.state == name_of(&RunState::Reserved) {
                    self.set_delegation_run_state(
                        run,
                        &name_of(&RunState::Failed),
                        None,
                        Some(error.code.as_str()),
                        None,
                        now,
                    )?;
                    let w = self.worker_row(&worker_id(&r.worker_id)?)?;
                    if w.state == name_of(&WorkerState::Starting) {
                        self.set_delegation_worker_state(
                            &w.id,
                            &name_of(&WorkerState::Failed),
                            None,
                            now,
                        )?;
                    }
                }
            }
        }
        Ok(cancelled)
    }

    // ---- reserve dispatch ----

    /// Reserves the dispatch of an accepted operation, after rechecking
    /// the persisted epoch and the target. A stale epoch or a closed target fails the operation
    /// (committed) and is returned as the refusal. After this commits, recovery is conservative:
    /// a restart makes it `unknown`, never re-dispatched.
    pub fn reserve_delegation_dispatch(&self, op: &OperationId) -> Result<Verdict<Reserved>> {
        self.atomically(|s| s.reserve_in_txn(op))
    }

    fn reserve_in_txn(&self, op: &OperationId) -> Result<Verdict<Reserved>> {
        let Some(row) = self.delegation_operation(op.as_str())? else {
            return Ok(Err(ToolError::new(
                ErrorCode::NotFound,
                "unknown operation",
            )));
        };
        let stored = stored_operation(&row)?;
        if stored.dispatch != OperationState::Accepted {
            return Ok(Err(ToolError::invalid("operation", "not_accepted")
                .with_detail("operation_id", op.as_str())
                .with_detail("dispatch", stored.dispatch.as_str())));
        }
        let now = self.now();
        let root = self.root_row(&row.root_id)?;
        if root.authority_epoch != self.operation_epoch(&row)? {
            let e = ToolError::new(ErrorCode::StaleEpoch, "the authority epoch changed");
            self.invalidate_operation(&row, &e, now)?;
            return Ok(Err(e.with_detail("operation_id", op.as_str())));
        }
        let target_closed = match &row.target_worker_id {
            Some(t) => self
                .delegation_worker(t)?
                .is_some_and(|w| w.state == name_of(&WorkerState::Closed)),
            None => false,
        };
        // Every kind but an acknowledgement names its target at acceptance: one with none now
        // lost it to the worker's deletion (`ON DELETE SET NULL`), and is never dispatched.
        let target_gone = row.target_worker_id.is_none() && stored.kind != OperationKind::Ack;
        if target_gone || (target_closed && stored.kind != OperationKind::Close) {
            let e = ToolError::new(ErrorCode::WorkerClosed, "the worker is closed");
            self.invalidate_operation(&row, &e, now)?;
            return Ok(Err(e.with_detail("operation_id", op.as_str())));
        }
        self.step_operation(op, OperationState::DispatchReserved, None, now)?;
        let messages = self.messages_of_operation(&row.id)?;
        for m in &messages {
            if !self.try_step_message(m, DeliveryState::DispatchReserved, None, now)? {
                return Err(illegal("a reserved send whose message is not queued"));
            }
        }
        let mut operation = stored;
        operation.dispatch = OperationState::DispatchReserved;
        Ok(Ok(Reserved {
            operation,
            target: row.target_worker_id.as_deref().map(worker_id).transpose()?,
            run: row.run_id.as_deref().map(run_id).transpose()?,
            message: messages.first().map(|m| message_id(m)).transpose()?,
        }))
    }

    // ---- record facts ----

    /// [`Store::record_delegation_dispatch`], unless the operation's dispatch state already is
    /// the one `fact` leads to (`submitted`, `confirmed`, `unknown` or `failed`): a fact already
    /// recorded is not recorded again. Returns whether it recorded it. One unit, so it may run
    /// inside the caller's [`Store::atomically`].
    pub fn record_delegation_dispatch_once(
        &self,
        op: &OperationId,
        fact: &DispatchFact,
    ) -> Result<bool> {
        let target = match fact {
            DispatchFact::Submitted => "submitted",
            DispatchFact::Confirmed => "confirmed",
            DispatchFact::Unknown => "unknown",
            DispatchFact::Failed(_) => "failed",
        };
        self.atomically(|s| {
            if s.delegation_operation(op.as_str())?
                .is_some_and(|o| o.dispatch_state == target)
            {
                return Ok(false);
            }
            s.record_delegation_dispatch(op, fact)?;
            Ok(true)
        })
    }

    /// Records an observed dispatch fact. A send's message follows
    /// (`submitted`, `failed`, `unknown`) where `delivery_step` allows; a spawn's reserved run
    /// fails or becomes `unknown` with it. Never translates a pipe write into "consumed".
    pub fn record_delegation_dispatch(
        &self,
        op: &OperationId,
        fact: &DispatchFact,
    ) -> Result<OperationState> {
        self.atomically(|s| {
            let now = s.now();
            let row = s
                .delegation_operation(op.as_str())?
                .ok_or_else(|| StoreError::NotFound(op.to_string()))?;
            let (to, error, message) = match fact {
                DispatchFact::Submitted => (
                    OperationState::Submitted,
                    None,
                    Some(DeliveryState::Submitted),
                ),
                DispatchFact::Confirmed => (OperationState::Confirmed, None, None),
                DispatchFact::Failed(e) => {
                    // Scrubbed whole when stored (`step_operation`).
                    let scrubbed = e.clone().with_detail("operation_id", op.as_str());
                    (
                        OperationState::Failed,
                        Some(scrubbed),
                        Some(DeliveryState::Failed),
                    )
                }
                DispatchFact::Unknown => {
                    (OperationState::Unknown, None, Some(DeliveryState::Unknown))
                }
            };
            s.step_operation(op, to, error.as_ref(), now)?;
            if let Some(m) = message {
                for id in s.messages_of_operation(&row.id)? {
                    s.try_step_message(&id, m, None, now)?;
                }
            }
            if let Some(run) = &row.run_id {
                let r = s.delegation_run(run)?;
                let pending = r.as_ref().is_some_and(|r| {
                    r.state == name_of(&RunState::Reserved)
                        || r.state == name_of(&RunState::Starting)
                });
                match fact {
                    DispatchFact::Failed(e) if pending => s.set_delegation_run_state(
                        run,
                        &name_of(&RunState::Failed),
                        None,
                        Some(e.code.as_str()),
                        None,
                        now,
                    )?,
                    DispatchFact::Unknown if pending => s.set_delegation_run_state(
                        run,
                        &name_of(&RunState::Unknown),
                        None,
                        None,
                        None,
                        now,
                    )?,
                    _ => {}
                }
            }
            Ok(to)
        })
    }

    /// Records a delivery fact for a message through `delivery_step`. `misdelivered` needs the
    /// run it was observed in, which must differ from the run it targeted; `provider_confirmed`
    /// of a targeted message must be in that run (else it is `misdelivered`).
    pub fn record_delegation_delivery(
        &self,
        m: &MessageId,
        to: DeliveryState,
        recipient_run: Option<&RunId>,
    ) -> Result<DeliveryState> {
        self.atomically(|s| {
            let row = s
                .delegation_message(m.as_str())?
                .ok_or_else(|| StoreError::NotFound(m.to_string()))?;
            let from: DeliveryState = parse_name("delivery state", &row.delivery_state)?;
            delivery_step(from, to).map_err(|_| illegal("delivery"))?;
            // The observed run is a run of the message's recipient (hence of its root).
            if let Some(r) = recipient_run {
                let root = s.root_row(&row.root_id)?;
                s.check_run_of(r, Some(&worker_id(&row.recipient_worker_id)?), &root)?;
            }
            let observed = recipient_run.map(RunId::as_str);
            match to {
                DeliveryState::Misdelivered => {
                    if observed.is_none() || observed == row.target_run_id.as_deref() {
                        return Err(illegal("misdelivered needs another run"));
                    }
                }
                DeliveryState::ProviderConfirmed => {
                    // An `auto` message promised no run: one its refused steer aimed at and
                    // that it then reached on the next turn is delivered, not misdelivered.
                    let auto = row.delivery_policy == name_of(&Delivery::Auto);
                    match (row.target_run_id.as_deref(), observed) {
                        (Some(t), Some(o)) if t != o && !auto => {
                            return Err(illegal("confirmed in another run is misdelivered"));
                        }
                        // A message pinned to a run is confirmed only in a run it names.
                        (Some(_), None) if !auto => {
                            return Err(illegal("a targeted message is confirmed in a run"));
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
            let now = s.now();
            s.set_delegation_message_delivery(m.as_str(), &name_of(&to), observed, now)?;
            Ok(to)
        })
    }

    /// An `auto` parent→child message whose steer the recipient's run refused after it was
    /// written (`submitted`), or that was reserved for a run that ended before it could be
    /// written (`dispatch_reserved`), waits for the recipient's next turn again
    /// (`queued_next_turn`), and its operation is `accepted` again, in the same transaction: from
    /// here it is any accepted send, so its next dispatch is reserved with every check (the
    /// epoch, a closed target), and a revocation or a restart fails it like any other. Its epoch
    /// is the root's current one (it was current, being in flight). The only way back from
    /// `submitted` or `dispatch_reserved`, for either
    /// (`mailbox::requeue_refused_steer`, `operation::requeue_refused_steer`); any other message,
    /// or one in any other state, is refused and nothing changes. The run it was aimed at stays
    /// recorded as accepted (a frozen fact), and a confirmation in a later run is its delivery
    /// ([`Store::record_delegation_delivery`]).
    pub fn requeue_refused_delegation_steer(&self, m: &MessageId) -> Result<DeliveryState> {
        self.atomically(|s| {
            let row = s
                .delegation_message(m.as_str())?
                .ok_or_else(|| StoreError::NotFound(m.to_string()))?;
            if !s.is_dispatched_delivery(m.as_str())? {
                return Err(illegal("only a delivery to a worker is requeued"));
            }
            let from: DeliveryState = parse_name("delivery state", &row.delivery_state)?;
            let policy: Delivery = parse_name("delivery policy", &row.delivery_policy)?;
            let to = requeue_refused_steer(from, policy).map_err(|_| illegal("requeue"))?;
            let op = row
                .operation_id
                .as_deref()
                .and_then(|id| s.delegation_operation(id).transpose())
                .transpose()?
                .ok_or_else(|| illegal("a requeued steer needs its operation"))?;
            let op_from: OperationState = parse_name("dispatch state", &op.dispatch_state)?;
            let op_to = agent_core::delegation::operation::requeue_refused_steer(op_from)
                .map_err(|_| illegal("requeue"))?;
            let now = s.now();
            s.set_delegation_message_delivery(m.as_str(), &name_of(&to), None, now)?;
            s.set_delegation_dispatch_state(&op.id, &name_of(&op_to), None, None, now)?;
            let root = s.root_row(&op.root_id)?;
            if root.authority_epoch != op.authority_epoch {
                s.set_delegation_carried_epoch(&op.id, root.authority_epoch)?;
            }
            Ok(to)
        })
    }

    /// A steer whose answer was overdue (its operation and message `unknown`) was accepted
    /// after all: the message is delivered, in `run` (a run of its recipient) when named, and
    /// the operation confirmed, together. Anything not in that state is refused unchanged.
    pub fn confirm_late_delegation_steer(&self, m: &MessageId, run: Option<&RunId>) -> Result<()> {
        self.atomically(|s| {
            let row = s
                .delegation_message(m.as_str())?
                .ok_or_else(|| StoreError::NotFound(m.to_string()))?;
            let from: DeliveryState = parse_name("delivery state", &row.delivery_state)?;
            let to = agent_core::delegation::mailbox::confirm_late_steer(from)
                .map_err(|_| illegal("late confirmation"))?;
            let op = row
                .operation_id
                .as_deref()
                .and_then(|id| s.delegation_operation(id).transpose())
                .transpose()?
                .ok_or_else(|| illegal("a late confirmation needs its operation"))?;
            let op_from: OperationState = parse_name("dispatch state", &op.dispatch_state)?;
            let op_to = agent_core::delegation::operation::confirm_late_steer(op_from)
                .map_err(|_| illegal("late confirmation"))?;
            if let Some(r) = run {
                let root = s.root_row(&row.root_id)?;
                s.check_run_of(r, Some(&worker_id(&row.recipient_worker_id)?), &root)?;
            }
            let now = s.now();
            s.set_delegation_message_delivery(
                m.as_str(),
                &name_of(&to),
                run.map(RunId::as_str),
                now,
            )?;
            s.set_delegation_dispatch_state(&op.id, &name_of(&op_to), None, None, now)?;
            Ok(())
        })
    }

    /// Moves a run on (never out of a terminal state, never back to `reserved`).
    pub fn advance_delegation_run(
        &self,
        run: &RunId,
        to: RunState,
        native_turn: Option<&str>,
    ) -> Result<()> {
        self.atomically(|s| {
            let row = s
                .delegation_run(run.as_str())?
                .ok_or_else(|| StoreError::NotFound(run.to_string()))?;
            let from: RunState = parse_name("run state", &row.state)?;
            if from.is_terminal() || to == RunState::Reserved {
                return Err(illegal("run"));
            }
            let now = s.now();
            s.set_delegation_run_state(run.as_str(), &name_of(&to), native_turn, None, None, now)
        })
    }

    // ---- complete ----

    /// The run's terminal state, the worker's state,
    /// the terminal event with its links, and the parent's mailbox notification (a `report`
    /// carrying the bounded, scrubbed result) with its own event and links.
    pub fn complete_delegation_run(&self, c: &Completion) -> Result<Completed> {
        self.atomically(|s| {
            if !c.state.is_terminal() {
                return Err(illegal("a completion needs a terminal run state"));
            }
            let run = s
                .delegation_run(c.run.as_str())?
                .ok_or_else(|| StoreError::NotFound(c.run.to_string()))?;
            let from: RunState = parse_name("run state", &run.state)?;
            if from.is_terminal() {
                return Err(illegal("the run already ended"));
            }
            // Bind the run and its worker to the event's root before anything is written: the
            // terminal event must be linked to the run's own worker.
            let worker = s.worker_row(&worker_id(&run.worker_id)?)?;
            let linked = c.event.links.iter().any(|l| l.worker.as_str() == worker.id);
            let same_root = match c.event.links.first() {
                Some(l) => s.worker_row(&l.worker)?.root_id == worker.root_id,
                None => false,
            };
            if !linked || !same_root {
                return Err(StoreError::Failed(
                    "a completion's event must belong to its run's worker and root".into(),
                ));
            }
            // The event (fully validated before it writes) goes first, then the run's end.
            let event = s.publish_in_txn(&c.event)?;
            let now = s.now();
            s.set_delegation_run_state(
                c.run.as_str(),
                &name_of(&c.state),
                None,
                c.reason.as_deref(),
                c.usage_json.as_deref(),
                now,
            )?;
            s.set_delegation_worker_state(&worker.id, &name_of(&c.worker_state), None, now)?;
            // After the run's end: a failed dispatch recorded first would end the run itself.
            // A dispatch that already settled another way (confirmed, say) is left as it is.
            if let Some((op, e)) = &c.dispatch_failure {
                let settled = match s.delegation_operation(op.as_str())? {
                    Some(row) => {
                        let from: OperationState =
                            parse_name("dispatch state", &row.dispatch_state)?;
                        operation_step(from, OperationState::Failed).is_err()
                    }
                    None => true,
                };
                if !settled {
                    s.record_delegation_dispatch(op, &DispatchFact::Failed(e.clone()))?;
                }
            }
            let mut parts = Vec::new();
            if let Some(parent) = &worker.parent_id {
                for part in c.result.iter().take(MAX_RESULT_PARTS) {
                    let message = s.new_message_id()?;
                    let row = MessageRow {
                        id: message.to_string(),
                        root_id: worker.root_id.clone(),
                        operation_id: None,
                        sender_worker_id: worker.id.clone(),
                        recipient_worker_id: parent.clone(),
                        kind: name_of(&MessageKind::Report),
                        reply_to: None,
                        body: truncate_bytes(&redact(part), MAX_RESULT_BYTES).to_owned(),
                        delivery_policy: name_of(&Delivery::Auto),
                        target_run_id: None,
                        delivery_state: name_of(&DeliveryState::Queued),
                        recipient_run_id: None,
                        queued_at: now,
                        submitted_at: None,
                        confirmed_at: None,
                        presented_at: None,
                        acknowledged_at: None,
                        updated_at: now,
                        event_seq: None,
                    };
                    let seq = s.insert_message_and_event(
                        &row,
                        Direction::ChildToParent,
                        MessageKind::Report,
                    )?;
                    parts.push((message, seq));
                }
            }
            Ok(Completed {
                event,
                notification: parts.first().cloned(),
                parts,
            })
        })
    }

    // ---- revoke ----

    /// Bumps the root's authority epoch when the event revokes, releases the continuation
    /// reservation, marks out-of-ceiling workers `restricted` and closes a closed subtree. Within
    /// the event's scope (`RevocationEffect::scope`: the whole tree for a stop, a restriction or
    /// a shutdown; the named worker's subtree for a close or an exit) every not-yet-reserved
    /// operation fails with a reason and every queued parent→child send is cancelled. Outside
    /// it, accepted operations are carried to the new epoch and queued sends stay queued: closing
    /// or losing one worker never cancels its siblings' work. The returned effect names the tokens
    /// to kill and the processes to stop (the caller does that, in memory).
    pub fn revoke_delegation(
        &self,
        root_worker: &WorkerId,
        event: &RevocationEvent,
    ) -> Result<Revoked> {
        self.atomically(|s| s.revoke_in_txn(root_worker, event))
    }

    fn revoke_in_txn(&self, root_worker: &WorkerId, event: &RevocationEvent) -> Result<Revoked> {
        let root = self
            .delegation_root_of_worker(root_worker)?
            .filter(|r| r.root_worker_id == root_worker.as_str())
            .ok_or_else(|| StoreError::NotFound(root_worker.to_string()))?;
        let workers = self.delegation_workers_of_root(&root.id)?;
        // Every target the event names must belong to this root, checked before any mutation:
        // a foreign worker would otherwise be closed under another root's epoch bump.
        if let RevocationEvent::Close(w) | RevocationEvent::GenerationExited(w) = event {
            if !workers.iter().any(|r| r.id == w.as_str()) {
                return Err(StoreError::Failed(format!(
                    "worker {w} does not belong to root {}",
                    root.id
                )));
            }
        }
        let mut tree = Vec::with_capacity(workers.len());
        for w in &workers {
            tree.push((
                worker_id(&w.id)?,
                w.parent_id.as_deref().map(worker_id).transpose()?,
                w.task_mode
                    .as_deref()
                    .map(|m| parse_name::<TaskMode>("task mode", m))
                    .transpose()?,
            ));
        }
        let effect = revocation(event, &tree);
        let now = self.now();
        let mut out = Revoked {
            authority_epoch: u64_of(root.authority_epoch),
            effect: effect.clone(),
            invalidated: Vec::new(),
            cancelled: Vec::new(),
            closed: Vec::new(),
            continuation_released: false,
        };
        if effect.bump {
            let revision = i64::from(matches!(event, RevocationEvent::RootRestriction { .. }));
            self.conn.execute(
                "UPDATE delegation_roots SET authority_epoch = authority_epoch + 1,
                     policy_revision = policy_revision + ?2, continuation_reserved = 0,
                     updated_at = ?3
                 WHERE id = ?1",
                params![root.id, revision, now],
            )?;
            out.authority_epoch += 1;
            out.continuation_released = root.continuation_reserved;
            // What the event covers: the whole tree, or one worker's subtree. Work aimed
            // outside a subtree is carried to the new epoch; work inside it fails with a reason.
            let covered: Option<Vec<String>> = match &effect.scope {
                RevocationScope::Root => None,
                RevocationScope::Subtree(w) => Some(
                    self.delegation_subtree(w)?
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                ),
                RevocationScope::None => Some(Vec::new()),
            };
            let in_scope = |w: Option<&str>| match (&covered, w) {
                (None, _) => true,
                (Some(c), Some(w)) => c.iter().any(|x| x == w),
                (Some(_), None) => false,
            };
            let accepted: Vec<OperationRow> = {
                let mut stmt = self.conn.prepare(
                    "SELECT id FROM delegation_operations WHERE root_id = ?1
                     AND dispatch_state = 'accepted' ORDER BY rowid",
                )?;
                let ids = stmt
                    .query_map(params![root.id], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let mut rows = Vec::new();
                for id in ids {
                    if let Some(r) = self.delegation_operation(&id)? {
                        rows.push(r);
                    }
                }
                rows
            };
            let e = match event {
                RevocationEvent::Close(_) => {
                    ToolError::new(ErrorCode::WorkerClosed, "its worker was closed")
                }
                RevocationEvent::GenerationExited(_) => {
                    ToolError::new(ErrorCode::StaleEpoch, "its worker stopped")
                }
                _ => ToolError::new(ErrorCode::StaleEpoch, "the authority epoch changed"),
            };
            for row in &accepted {
                let covered = in_scope(row.target_worker_id.as_deref())
                    || in_scope(Some(row.principal_worker_id.as_str()));
                if covered {
                    out.cancelled
                        .extend(self.invalidate_operation(row, &e, now)?);
                    out.invalidated.push(operation_id(&row.id)?);
                } else if (row.kind == name_of(&OperationKind::Spawn)
                    || row.kind == name_of(&OperationKind::Send))
                    && self.operation_epoch(row)? == root.authority_epoch
                {
                    // Current work for a child the event did not cover moves to the new epoch.
                    // Its row's epoch is frozen at acceptance (a schema trigger): the epoch it now
                    // holds is its carried epoch, and reserving its dispatch checks that one.
                    // Work already stale stays stale; cancels and closes are reserved at
                    // acceptance and never wait here.
                    self.set_delegation_carried_epoch(&row.id, i64_of(out.authority_epoch))?;
                }
            }
            // Queued deliveries to workers (parent→child or peer) of no operation go too, when
            // the event covers either side; child→parent mailbox entries are data and stay as
            // they are.
            let queued: Vec<(String, String, String)> = {
                let mut stmt = self.conn.prepare(
                    "SELECT m.id, m.sender_worker_id, m.recipient_worker_id
                     FROM delegation_messages m
                     JOIN delegation_workers s ON s.id = m.sender_worker_id
                     WHERE m.root_id = ?1 AND m.delivery_state IN ('queued', 'queued_next_turn')
                       AND (s.parent_id IS NULL OR s.parent_id != m.recipient_worker_id)
                     ORDER BY m.rowid",
                )?;
                let ids = stmt
                    .query_map(params![root.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                ids
            };
            for (m, sender, recipient) in queued {
                if !in_scope(Some(recipient.as_str())) && !in_scope(Some(sender.as_str())) {
                    continue;
                }
                if self.try_step_message(&m, DeliveryState::Cancelled, None, now)? {
                    out.cancelled.push(message_id(&m)?);
                }
            }
        }
        for w in &effect.mark_restricted {
            self.set_delegation_worker_status(
                w.as_str(),
                &name_of(&DelegationStatusCode::Restricted),
                Some("outside the root's new mode ceiling"),
                "[]",
                now,
            )?;
        }
        if let RevocationEvent::Close(w) = event {
            for id in self.delegation_subtree(w)? {
                let row = self.worker_row(&id)?;
                if row.state != name_of(&WorkerState::Closed) {
                    self.set_delegation_worker_state(
                        &row.id,
                        &name_of(&WorkerState::Closed),
                        None,
                        now,
                    )?;
                    out.closed.push(id);
                }
            }
        }
        if matches!(event, RevocationEvent::RootStop) {
            self.conn.execute(
                "UPDATE delegation_roots SET task_state = 'stopped', updated_at = ?2
                 WHERE id = ?1 AND task_state = 'active'",
                params![root.id, now],
            )?;
        }
        Ok(out)
    }

    /// The user's next turn after a Stop: the root task is active again.
    pub fn resume_delegation_root(&self, root_worker: &WorkerId) -> Result<()> {
        let now = self.now();
        self.conn.execute(
            "UPDATE delegation_roots SET task_state = 'active', updated_at = ?2
             WHERE root_worker_id = ?1 AND task_state = 'stopped'",
            params![root_worker.as_str(), now],
        )?;
        Ok(())
    }

    // ---- atomic event + link publication ----

    /// Appends one authoritative event with **all** of its links, worker and run state updates
    /// and native aliases in one transaction, and returns its seq only after that commits. A
    /// root reader can therefore never advance past an event whose membership appears later.
    pub fn publish_delegation_event(&self, e: &PublishEvent) -> Result<Published> {
        self.atomically(|s| s.publish_in_txn(e))
    }

    /// Whether `thread` is this root's thread or the backing thread of one of its workers.
    fn thread_in_root(&self, thread: &str, root: &RootRow) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT ?2 = ?3 OR EXISTS (SELECT 1 FROM delegation_workers
                 WHERE root_id = ?1 AND backing_thread_id = ?2)",
            params![root.id, thread, root.root_thread_id],
            |r| r.get(0),
        )?)
    }

    fn provider_thread_in_root(&self, pt: &str, root: &RootRow) -> Result<bool> {
        let thread: Option<String> = self
            .conn
            .query_row(
                "SELECT thread_id FROM provider_threads WHERE id = ?1",
                params![pt],
                |r| r.get(0),
            )
            .optional()?;
        match thread {
            Some(t) => self.thread_in_root(&t, root),
            None => Ok(false),
        }
    }

    fn event_in_root(&self, seq: i64, root: &RootRow) -> Result<bool> {
        let thread: Option<String> = self
            .conn
            .query_row(
                "SELECT thread_id FROM events WHERE seq = ?1",
                params![seq],
                |r| r.get(0),
            )
            .optional()?;
        match thread {
            Some(t) => self.thread_in_root(&t, root),
            None => Ok(false),
        }
    }

    /// `run` exists, belongs to a worker of `root`, and (when given) to `worker` itself.
    fn check_run_of(&self, run: &RunId, worker: Option<&WorkerId>, root: &RootRow) -> Result<()> {
        let Some(row) = self.delegation_run(run.as_str())? else {
            return Err(StoreError::NotFound(run.to_string()));
        };
        let owner = self.worker_row(&worker_id(&row.worker_id)?)?;
        if owner.root_id != root.id {
            return Err(StoreError::Failed(format!(
                "run {run} does not belong to root {}",
                root.id
            )));
        }
        if let Some(w) = worker {
            if owner.id != w.as_str() {
                return Err(StoreError::Failed(format!(
                    "run {run} does not belong to worker {w}"
                )));
            }
        }
        Ok(())
    }

    /// An alias's worker and provider thread both belong to `root`.
    fn check_alias(&self, a: &NewAlias, root: &RootRow) -> Result<()> {
        if self.worker_row(&a.worker)?.root_id != root.id {
            return Err(StoreError::Failed(format!(
                "alias worker {} does not belong to root {}",
                a.worker, root.id
            )));
        }
        if !self.provider_thread_in_root(&a.provider_thread, root)? {
            return Err(StoreError::Failed(
                "an alias's provider thread is not this root's".into(),
            ));
        }
        Ok(())
    }

    fn publish_in_txn(&self, e: &PublishEvent) -> Result<Published> {
        let Some(first) = e.links.first() else {
            return Err(StoreError::Failed("a delegation event needs a link".into()));
        };
        let root_id = self.worker_row(&first.worker)?.root_id;
        let root = self.root_row(&root_id)?;
        let mut seen = HashSet::new();
        for l in &e.links {
            if self.worker_row(&l.worker)?.root_id != root.id {
                return Err(StoreError::Failed("an event's links span two roots".into()));
            }
            if !seen.insert(l.worker.clone()) {
                return Err(StoreError::Failed(
                    "a worker is linked twice to one event".into(),
                ));
            }
        }
        if !self.thread_in_root(&e.thread, &root)? {
            return Err(StoreError::Failed(
                "the event's thread is not this root's".into(),
            ));
        }
        // Ownership, not just existence (foreign keys prove only that): everything the event
        // names belongs to this root, checked before anything is written.
        if let Some(pt) = &e.provider_thread {
            if !self.provider_thread_in_root(pt, &root)? {
                return Err(StoreError::Failed(
                    "the event's provider thread is not this root's".into(),
                ));
            }
        }
        for l in &e.links {
            if let Some(r) = &l.run {
                self.check_run_of(r, Some(&l.worker), &root)?;
            }
        }
        for (w, _, _) in &e.worker_states {
            if self.worker_row(w)?.root_id != root.id {
                return Err(StoreError::Failed("a state update for another root".into()));
            }
        }
        for (r, _) in &e.run_states {
            self.check_run_of(r, None, &root)?;
        }
        for a in &e.aliases {
            self.check_alias(a, &root)?;
        }
        let seq = self.append_event(&e.thread, e.provider_thread.as_deref(), &e.envelope)?;
        #[cfg(test)]
        if let Some(hook) = BEFORE_LINKS.with(|h| h.borrow_mut().take()) {
            hook();
        }
        for l in &e.links {
            self.insert_delegation_event_link(&EventLinkRow {
                event_seq: seq,
                worker_id: l.worker.to_string(),
                root_id: root.id.clone(),
                run_id: l.run.as_ref().map(ToString::to_string),
                category: name_of(&l.category),
                invocation_id: l.invocation.clone(),
                process_generation: i64_of(l.process_generation),
            })?;
        }
        let now = self.now();
        for (w, state, activity) in &e.worker_states {
            self.set_delegation_worker_state(
                w.as_str(),
                &name_of(state),
                activity.as_deref(),
                now,
            )?;
        }
        for (r, state) in &e.run_states {
            self.set_delegation_run_state(r.as_str(), &name_of(state), None, None, None, now)?;
        }
        for a in &e.aliases {
            self.insert_delegation_native_alias(&NativeAliasRow {
                provider_thread_id: a.provider_thread.clone(),
                process_generation: i64_of(a.process_generation),
                native_worker_id: a.native_worker_id.clone(),
                worker_id: a.worker.to_string(),
                created_at: now,
            })?;
        }
        Ok(Published {
            seq,
            root: root.id.clone(),
            root_worker: worker_id(&root.root_worker_id)?,
            stream_epoch: u64_of(root.stream_epoch),
        })
    }

    /// Historical relinking: the backfilled links and aliases and a
    /// stream-epoch bump in one transaction, so every cursor issued before it expires
    /// (`cursor_expired`) instead of silently missing membership behind it. Returns the new
    /// stream epoch.
    pub fn relink_delegation_history(
        &self,
        root_worker: &WorkerId,
        links: &[(i64, LinkSpec)],
        aliases: &[NewAlias],
    ) -> Result<u64> {
        self.atomically(|s| {
            let root = s
                .delegation_root_of_worker(root_worker)?
                .filter(|r| r.root_worker_id == root_worker.as_str())
                .ok_or_else(|| StoreError::NotFound(root_worker.to_string()))?;
            let now = s.now();
            // Every link, event, run and alias is checked before anything is written.
            for (seq, l) in links {
                if s.worker_row(&l.worker)?.root_id != root.id {
                    return Err(StoreError::Failed("a relink for another root".into()));
                }
                if let Some(r) = &l.run {
                    s.check_run_of(r, Some(&l.worker), &root)?;
                }
                if !s.event_in_root(*seq, &root)? {
                    return Err(StoreError::Failed(
                        "a relinked event is not in this root's threads".into(),
                    ));
                }
            }
            for a in aliases {
                s.check_alias(a, &root)?;
            }
            for (seq, l) in links {
                s.conn.execute(
                    "INSERT OR IGNORE INTO delegation_event_links
                         (event_seq, worker_id, root_id, run_id, category, invocation_id, process_generation)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        seq,
                        l.worker.as_str(),
                        root.id,
                        l.run.as_ref().map(RunId::as_str),
                        name_of(&l.category),
                        l.invocation,
                        i64_of(l.process_generation)
                    ],
                )?;
            }
            for a in aliases {
                s.insert_delegation_native_alias(&NativeAliasRow {
                    provider_thread_id: a.provider_thread.clone(),
                    process_generation: i64_of(a.process_generation),
                    native_worker_id: a.native_worker_id.clone(),
                    worker_id: a.worker.to_string(),
                    created_at: now,
                })?;
            }
            s.conn.execute(
                "UPDATE delegation_roots SET stream_epoch = stream_epoch + 1, updated_at = ?2
                 WHERE id = ?1",
                params![root.id, now],
            )?;
            Ok(u64_of(root.stream_epoch) + 1)
        })
    }

    // ---- pages ----

    /// One read or wait page: units in committed seq order, one per seq (a
    /// message's seq is a message only), selected by agent_core's reservation and measured by its
    /// settle step, cursor bound to the filter and the stream epoch. Read-only, in one read
    /// snapshot, so it runs on any connection and never waits on the writer.
    ///
    /// `PageOut::presented` lists the messages this page returns to their recipient that were
    /// never presented before; ACK eligibility needs them marked
    /// ([`Store::mark_delegation_presented`]), or use
    /// [`Store::read_and_present_delegation_page`] on the writer to do both at once.
    pub fn read_delegation_page(&self, q: &PageQuery) -> Result<Verdict<PageOut>> {
        let tx = self.scope(rusqlite::TransactionBehavior::Deferred)?;
        let out = self.page_in_txn(q)?;
        tx.commit()?;
        Ok(out)
    }

    /// [`Store::read_delegation_page`] and the presentation marks of its messages, in one
    /// transaction: what the writer runs for a real read or wait.
    pub fn read_and_present_delegation_page(&self, q: &PageQuery) -> Result<Verdict<PageOut>> {
        self.atomically(|s| {
            let mut out = match s.page_in_txn(q)? {
                Ok(out) => out,
                Err(e) => return Ok(Err(e)),
            };
            out.presented = s.present_in_txn(&q.filter.caller, &out.presented)?;
            Ok(Ok(out))
        })
    }

    /// Marks messages presented to `caller` (only those it is the recipient of, the first time
    /// only); returns the ones this call marked.
    pub fn mark_delegation_presented(
        &self,
        caller: &WorkerId,
        ids: &[MessageId],
    ) -> Result<Vec<MessageId>> {
        self.atomically(|s| s.present_in_txn(caller, ids))
    }

    fn present_in_txn(&self, caller: &WorkerId, ids: &[MessageId]) -> Result<Vec<MessageId>> {
        let now = self.now();
        let mut out = Vec::new();
        for id in ids {
            let mine = self
                .delegation_message(id.as_str())?
                .is_some_and(|m| m.recipient_worker_id == caller.as_str());
            if mine && self.mark_delegation_message_presented(id.as_str(), now)? {
                out.push(id.clone());
            }
        }
        Ok(out)
    }

    fn page_in_txn(&self, q: &PageQuery) -> Result<Verdict<PageOut>> {
        let Some(root) = self
            .delegation_root_of_worker(&q.root_worker)?
            .filter(|r| r.root_worker_id == q.root_worker.as_str())
        else {
            return Ok(Err(ToolError::new(ErrorCode::NotFound, "unknown root")));
        };
        let stream_epoch = u64_of(root.stream_epoch);
        let last = match &q.after {
            None => 0,
            Some(c) => match decode_cursor(c, &q.filter, stream_epoch) {
                Ok(p) if p.root == q.root_worker => p.last_seq,
                Ok(_) => return Ok(Err(ToolError::invalid("after", "root"))),
                Err(ErrorCode::CursorExpired) => {
                    return Ok(Err(ToolError::new(
                        ErrorCode::CursorExpired,
                        "the stream was reset; read again with no cursor",
                    )))
                }
                Err(_) => return Ok(Err(ToolError::invalid("after", "filter"))),
            },
        };
        let scope: Vec<&str> = q.scope.iter().map(WorkerId::as_str).collect();
        let scope_set: HashSet<&str> = scope.iter().copied().collect();
        let caller = q.filter.caller.as_str();
        let cost_from = self.spend_cost_from()?;
        let snapshot = q
            .snapshot
            .as_ref()
            .map(|s| self.snapshot_with_usage(s))
            .transpose()?;
        let mut units: Vec<PageUnit> = Vec::new();
        let mut json_sum = snapshot.as_ref().map_or(0, json_len);
        let mut transport_sum = 0usize;
        {
            // Membership is decided in SQL, so every seq returned is a unit: the scope's links,
            // plus (mailbox) the caller's incoming messages (`page_seqs`).
            let limit = i64::from(q.max_events).saturating_add(1);
            let seqs = self.page_seqs(
                &root.id,
                i64_of(last),
                &scope,
                q.filter.mailbox.then_some(caller),
                limit,
            )?;
            for seq in seqs {
                #[cfg(test)]
                PAGE_ROWS.with(|c| c.set(c.get() + 1));
                let Some(unit) =
                    self.page_unit(seq, &scope_set, caller, q.filter.mailbox, cost_from)?
                else {
                    continue;
                };
                let res = Reservation::unit(&unit.value);
                json_sum = json_sum.saturating_add(res.json);
                transport_sum = transport_sum.saturating_add(res.transport);
                units.push(unit);
                // One unit past what the page can take is enough to know it is truncated.
                if units.len() > q.max_events as usize
                    || json_sum > q.max_bytes as usize
                    || transport_sum > q.budget
                {
                    break;
                }
            }
        }
        let digest = agent_core::delegation::page::filter_digest(&q.filter);
        let cursor_at = |seq: u64| {
            encode_cursor(&CursorPayload {
                root: q.root_worker.clone(),
                stream_epoch,
                last_seq: seq,
                filter_digest: digest,
            })
        };
        let render = |parts: &PageParts<'_>| {
            json!({
                "api_version": API_VERSION,
                "snapshot": parts.snapshot,
                "events": parts.events,
                "messages": parts.messages,
                "next_cursor": cursor_at(parts.last_seq.unwrap_or(last)),
                "truncated": parts.truncated,
                "epoch_changed": false,
                "ack": q.ack,
            })
        };
        let envelope = Reservation::max_envelope(&json!({
            "api_version": API_VERSION,
            "snapshot": snapshot,
            "events": [],
            "messages": [],
            "next_cursor": "A".repeat(agent_core::delegation::ids::MAX_CURSOR_BYTES),
            "truncated": true,
            "epoch_changed": true,
            "ack": q.ack,
        }));
        let assembled = match assemble(
            envelope,
            snapshot.as_ref(),
            &units,
            q.max_events,
            q.max_bytes,
            q.budget,
            render,
        ) {
            Ok(a) => a,
            Err(e) => return Ok(Err(e)),
        };
        let mut presented = Vec::new();
        for u in units.iter().take(assembled.taken) {
            if u.kind != UnitKind::Message {
                continue;
            }
            let to = u.value.get("to").and_then(Value::as_str);
            let id = u.value.get("message_id").and_then(Value::as_str);
            if let (Some(to), Some(id)) = (to, id) {
                let fresh = self
                    .delegation_message(id)?
                    .is_some_and(|m| m.presented_at.is_none());
                if to == caller && fresh {
                    presented.push(message_id(id)?);
                }
            }
        }
        Ok(Ok(PageOut {
            page: assembled.page,
            last_seq: assembled.last_seq,
            truncated: assembled.truncated,
            presented,
        }))
    }

    /// The page's worker summary with its usage, read in the page's own transaction so it
    /// counts every turn the page can show.
    fn snapshot_with_usage(&self, snapshot: &Value) -> Result<Value> {
        let Ok(mut summary) = serde_json::from_value::<WorkerSummary>(snapshot.clone()) else {
            return Ok(snapshot.clone());
        };
        summary.usage = self.delegation_worker_usage(summary.worker_id.as_str())?;
        fit_summary(&mut summary);
        Ok(serde_json::to_value(&summary)?)
    }

    /// The page unit of one seq for this filter, or `None` if it is not in it.
    fn page_unit(
        &self,
        seq: i64,
        scope: &HashSet<&str>,
        caller: &str,
        mailbox: bool,
        cost_from: i64,
    ) -> Result<Option<PageUnit>> {
        let (at, json): (i64, String) = self
            .conn
            .prepare_cached("SELECT at, envelope_json FROM events WHERE seq = ?1")?
            .query_row(params![seq], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let env: Envelope = serde_json::from_str(&json)?;
        // The event's links with each worker's depth, in one query.
        let links = self
            .conn
            .prepare_cached(
                "SELECT l.worker_id, l.run_id, l.category, COALESCE(w.depth, 0)
                 FROM delegation_event_links l
                 LEFT JOIN delegation_workers w ON w.id = l.worker_id
                 WHERE l.event_seq = ?1 ORDER BY l.worker_id",
            )?
            .query_map(params![seq], |r| {
                Ok(UnitLink {
                    worker_id: r.get(0)?,
                    run_id: r.get(1)?,
                    category: r.get(2)?,
                    depth: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        // An event is linked to its worker and every ancestor; the page names the deepest
        // in scope (the worker it came from), never whichever ancestor id sorts first.
        let mut in_scope = None;
        let mut deepest = -1;
        for l in links
            .iter()
            .filter(|l| scope.contains(l.worker_id.as_str()))
        {
            if l.depth > deepest {
                deepest = l.depth;
                in_scope = Some(l);
            }
        }
        if let Event::DelegatedMessage { message_id: m, .. } = &env.event {
            let Some(row) = self.delegation_message(m.as_str())? else {
                return Ok(None);
            };
            if in_scope.is_none() && !(mailbox && row.recipient_worker_id == caller) {
                return Ok(None);
            }
            let msg = PageMessage {
                seq: u64_of(seq),
                message_id: m.clone(),
                from: worker_id(&row.sender_worker_id)?,
                to: worker_id(&row.recipient_worker_id)?,
                kind: parse_name("message kind", &row.kind)?,
                reply_to: row.reply_to.as_deref().map(message_id).transpose()?,
                text: row.body.clone(),
                delivery: parse_name("delivery state", &row.delivery_state)?,
                recipient_run_id: row.recipient_run_id.as_deref().map(run_id).transpose()?,
                acknowledged: row.acknowledged_at.is_some(),
                at: rfc3339_ms(row.queued_at),
            };
            return Ok(Some(PageUnit {
                seq: u64_of(seq),
                kind: UnitKind::Message,
                value: serde_json::to_value(&msg)?,
            }));
        }
        let Some(link) = in_scope else {
            return Ok(None);
        };
        let (summary, state) = event_summary(&env);
        let usage = match &env.event {
            Event::TurnCompleted {
                usage,
                cost_usd,
                billing,
                ..
            } => Some(turn_usage(
                seq,
                usage.as_ref(),
                *cost_usd,
                *billing,
                cost_from,
            )),
            _ => None,
        };
        let event = PageEvent {
            seq: u64_of(seq),
            worker_id: worker_id(&link.worker_id)?,
            run_id: link.run_id.as_deref().map(run_id).transpose()?,
            at: rfc3339_ms(at),
            category: parse_name("event category", &link.category)?,
            state,
            summary,
            usage,
        };
        Ok(Some(PageUnit {
            seq: u64_of(seq),
            kind: UnitKind::Event,
            value: serde_json::to_value(&event)?,
        }))
    }

    // ---- mailbox ACK ----

    /// A durable ACK: idempotent on its key (a retry replays the stored outcome and
    /// never consumes newer messages). Each id is judged alone by `ack_eligible`: an invisible or
    /// unknown id is `not_found`, one not yet presented is `invalid_argument`
    /// (`not_presented`), and a rejected id consumes nothing else.
    pub fn acknowledge_delegation_messages(&self, a: &AckRequest) -> Result<Verdict<AckResult>> {
        self.atomically(|s| s.ack_in_txn(a))
    }

    fn ack_in_txn(&self, a: &AckRequest) -> Result<Verdict<AckResult>> {
        let Some(principal) = self.delegation_worker(a.principal.as_str())? else {
            return Ok(Err(ToolError::new(
                ErrorCode::NotFound,
                "unknown principal",
            )));
        };
        let root = self.root_row(&principal.root_id)?;
        let (kind, canonical) =
            match self.idempotency_front(&principal, &root, &a.request, &HashSet::new())? {
                Front::Done(Ok(outcome)) => return Ok(Ok(AckResult::Replay(outcome))),
                Front::Done(Err(e)) => return Ok(Err(e)),
                Front::New { kind, canonical } => (kind, canonical),
            };
        let ToolRequest::Read(read) = &a.request else {
            return Ok(Err(ToolError::new(
                ErrorCode::InvalidArgument,
                "not an acknowledgement",
            )));
        };
        if kind != OperationKind::Ack {
            return Ok(Err(ToolError::new(
                ErrorCode::InvalidArgument,
                "not an acknowledgement",
            )));
        }
        let ids = read.acknowledge.clone().unwrap_or_default();
        let now = self.now();
        let caller = worker_id(&principal.id)?;
        let mut acknowledged = Vec::new();
        let mut rejected = Vec::new();
        let mut done = BTreeSet::new();
        for id in ids {
            if !done.insert(id.clone()) {
                continue;
            }
            let row = self
                .delegation_message(id.as_str())?
                .filter(|m| m.root_id == root.id);
            let verdict = match &row {
                None => Err(ErrorCode::NotFound),
                Some(m) => ack_eligible(
                    &worker_id(&m.recipient_worker_id)?,
                    &caller,
                    m.presented_at.is_some(),
                    m.acknowledged_at.is_some(),
                ),
            };
            match verdict {
                Ok(true) => {
                    self.conn.execute(
                        "UPDATE delegation_messages SET acknowledged_at = ?2, updated_at = ?2
                         WHERE id = ?1 AND acknowledged_at IS NULL",
                        params![id.as_str(), now],
                    )?;
                    acknowledged.push(id);
                }
                Ok(false) => acknowledged.push(id),
                Err(code) => rejected.push(AckRejection {
                    message_id: id,
                    code,
                }),
            }
        }
        let op = self.new_operation_id()?;
        let outcome = AckOutcome {
            receipt: MutationReceipt {
                api_version: API_VERSION,
                operation_id: op.clone(),
                authority_epoch: u64_of(root.authority_epoch),
                replayed: false,
                dispatch: OperationState::Accepted,
                warnings: Vec::new(),
            },
            acknowledged,
            rejected,
        };
        let receipt = serde_json::to_value(&outcome)?;
        let key = read
            .idempotency_key
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        self.insert_delegation_operation(&OperationRow {
            id: op.to_string(),
            root_id: root.id.clone(),
            principal_worker_id: principal.id,
            kind: name_of(&kind),
            idempotency_key: key,
            authority_epoch: root.authority_epoch,
            canonical_request: canonical.as_str().to_owned(),
            resolution_json: serde_json::to_string(&Resolution::default())?,
            receipt_json: serde_json::to_string(&receipt)?,
            dispatch_state: name_of(&OperationState::Accepted),
            error_json: None,
            target_worker_id: None,
            run_id: None,
            created_at: now,
            updated_at: now,
        })?;
        // Applied in this transaction: nothing is dispatched, so it is confirmed at once (and a
        // later revocation never turns it into a failure).
        self.step_operation(&op, OperationState::DispatchReserved, None, now)?;
        self.step_operation(&op, OperationState::Confirmed, None, now)?;
        Ok(Ok(AckResult::New(receipt)))
    }

    // ---- startup reconciliation ----

    /// Marks a clean shutdown (the last delegation write of a closing app).
    pub fn mark_delegation_clean_shutdown(&self) -> Result<()> {
        self.set_meta(CLEAN_SHUTDOWN_KEY, "1")
    }

    /// Startup reconciliation, in one transaction, before any delegation work: every
    /// non-terminal run and every live worker state becomes `unknown`, every reserved or
    /// submitted operation (`on_restart`) and message becomes `unknown`, continuation
    /// reservations are released, and after an abnormal restart (no clean-shutdown mark) every
    /// root gets a new stream epoch, so no old cursor skips a rolled-back tail. Nothing is ever
    /// retried.
    pub fn reconcile_delegation_after_restart(&self) -> Result<Reconciled> {
        self.atomically(|s| {
            let abnormal = s.meta(CLEAN_SHUTDOWN_KEY)?.is_none();
            s.delete_meta(CLEAN_SHUTDOWN_KEY)?;
            let now = s.now();
            let mut out = Reconciled {
                abnormal,
                ..Reconciled::default()
            };
            // Work for a child that was accepted but never reserved died with the app that
            // would have dispatched it: it fails, saying so, with its queued message and its
            // reserved run. Nothing replays it. A child's send to its parent is complete once
            // accepted (it is mailbox data) and stays as it is.
            let abandoned = ToolError::new(
                ErrorCode::RuntimeUnavailable,
                "the app restarted before this was delivered; it was not sent",
            );
            for id in s.ids(
                "SELECT id FROM delegation_operations
                 WHERE dispatch_state = 'accepted' AND kind IN ('spawn', 'send') ORDER BY rowid",
            )? {
                let row = s
                    .delegation_operation(&id)?
                    .ok_or_else(|| StoreError::NotFound(id.clone()))?;
                if row.kind == name_of(&OperationKind::Send) {
                    let mut to_child = false;
                    for m in s.messages_of_operation(&row.id)? {
                        to_child |= s.is_dispatched_delivery(&m)?;
                    }
                    if !to_child {
                        continue;
                    }
                }
                let failed = s.end_undispatched(&row, &abandoned, DeliveryState::Failed, now)?;
                out.messages.extend(failed);
                out.operations.push(operation_id(&id)?);
            }
            for id in s.ids(
                "SELECT id FROM delegation_runs
                 WHERE state IN ('reserved', 'starting', 'running', 'stopping') ORDER BY rowid",
            )? {
                s.set_delegation_run_state(&id, &name_of(&RunState::Unknown), None, Some("restart"), None, now)?;
                out.runs.push(run_id(&id)?);
            }
            for id in s.ids(
                "SELECT id FROM delegation_workers WHERE origin <> 'root'
                 AND state IN ('starting', 'running', 'waiting', 'stopping') ORDER BY rowid",
            )? {
                s.set_delegation_worker_state(&id, &name_of(&WorkerState::Unknown), None, now)?;
                out.workers.push(worker_id(&id)?);
            }
            for id in s.ids(
                "SELECT id FROM delegation_operations
                 WHERE dispatch_state IN ('dispatch_reserved', 'submitted') ORDER BY rowid",
            )? {
                let row = s
                    .delegation_operation(&id)?
                    .ok_or_else(|| StoreError::NotFound(id.clone()))?;
                let from: OperationState = parse_name("dispatch state", &row.dispatch_state)?;
                let to = on_restart(from);
                s.step_operation(&operation_id(&id)?, to, None, now)?;
                out.operations.push(operation_id(&id)?);
            }
            for id in s.ids(
                "SELECT id FROM delegation_messages
                 WHERE delivery_state IN ('dispatch_reserved', 'submitted') ORDER BY rowid",
            )? {
                if s.try_step_message(&id, DeliveryState::Unknown, None, now)? {
                    out.messages.push(message_id(&id)?);
                }
            }
            s.conn.execute(
                "UPDATE delegation_roots SET continuation_reserved = 0 WHERE continuation_reserved = 1",
                [],
            )?;
            if abnormal {
                for id in s.ids("SELECT id FROM delegation_roots ORDER BY rowid")? {
                    s.conn.execute(
                        "UPDATE delegation_roots SET stream_epoch = stream_epoch + 1, updated_at = ?2
                         WHERE id = ?1",
                        params![id, now],
                    )?;
                    out.roots.push(id);
                }
            }
            Ok(out)
        })
    }

    fn ids(&self, sql: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<String>>>()?)
    }

    fn ids_with(&self, sql: &str, p: &[&dyn rusqlite::ToSql]) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(p, |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<String>>>()?)
    }

    // ---- a child's native session ----

    /// Records a supervised child's native session id on its hidden backing thread's provider
    /// thread, so the native import (which skips a session some thread already holds) never
    /// lists the child's session as a visible thread. Returns the provider thread.
    pub fn record_child_native_session(
        &self,
        worker: &WorkerId,
        driver: Driver,
        model: &str,
        native_id: &str,
    ) -> Result<String> {
        self.atomically(|s| {
            let w = s.worker_row(worker)?;
            let Some(thread) = w.backing_thread_id else {
                return Err(StoreError::Failed(
                    "only a supervised child has a backing thread".into(),
                ));
            };
            let driver = name_of(&driver);
            let pts = s.provider_threads(&thread)?;
            if let Some(pt) = pts
                .iter()
                .find(|p| p.driver == driver && p.native_id.as_deref() == Some(native_id))
            {
                return Ok(pt.id.clone());
            }
            let pt = match pts
                .iter()
                .find(|p| p.driver == driver && p.native_id.is_none())
            {
                Some(p) => p.id.clone(),
                None => s.add_provider_thread(&thread, &driver, model)?,
            };
            s.set_native_id(&pt, native_id)?;
            s.set_active_provider_thread(&thread, &pt)?;
            Ok(pt)
        })
    }

    // ---- deletion ----

    /// Closes and revokes what deleting `thread` would take away, so the delete can proceed:
    /// for a root thread a Root Stop (epoch bump) and every descendant closed; for a child's
    /// backing thread a Close of its subtree. Active runs of those workers end `interrupted`.
    /// The caller stops their processes first (an observed exit); the store cannot.
    /// `None` when the thread has no delegation rows.
    pub fn close_and_revoke_for_delete(&self, thread: &str) -> Result<Option<Revoked>> {
        self.atomically(|s| {
            let now = s.now();
            let (mut revoked, workers) = if let Some(root) = s.delegation_root_of_thread(thread)? {
                let rw = worker_id(&root.root_worker_id)?;
                let mut r = s.revoke_in_txn(&rw, &RevocationEvent::RootStop)?;
                let all = s.delegation_subtree(&rw)?;
                for w in all.iter().skip(1) {
                    let row = s.worker_row(w)?;
                    if row.state != name_of(&WorkerState::Closed) {
                        s.set_delegation_worker_state(
                            &row.id,
                            &name_of(&WorkerState::Closed),
                            None,
                            now,
                        )?;
                        r.closed.push(w.clone());
                    }
                }
                (r, all.into_iter().skip(1).collect::<Vec<_>>())
            } else if let Some(w) = s.worker_of_backing_thread(thread)? {
                let root = s.root_row(&w.root_id)?;
                let id = worker_id(&w.id)?;
                let r = s.revoke_in_txn(
                    &worker_id(&root.root_worker_id)?,
                    &RevocationEvent::Close(id.clone()),
                )?;
                (r, s.delegation_subtree(&id)?)
            } else {
                return Ok(None);
            };
            for w in &workers {
                if let Some(run) = s.active_delegation_run(w.as_str())? {
                    s.set_delegation_run_state(
                        &run.id,
                        &name_of(&RunState::Interrupted),
                        None,
                        Some("closed for deletion"),
                        None,
                        now,
                    )?;
                }
            }
            revoked.closed.sort();
            revoked.closed.dedup();
            Ok(Some(revoked))
        })
    }

    /// A page's candidate seqs after `last`, ascending, at most `limit`: each scope worker's links
    /// and (with `mailbox_of`) that caller's incoming messages, merged without duplicates. Each
    /// source is read through its own index in seq order and stops at `limit`, so the work is
    /// bounded by the scope's size and the limit, never by the history before `last`.
    fn page_seqs(
        &self,
        root: &str,
        last: i64,
        scope: &[&str],
        mailbox_of: Option<&str>,
        limit: i64,
    ) -> Result<Vec<i64>> {
        let mut seqs = BTreeSet::new();
        let sources = scope
            .iter()
            .map(|w| (PAGE_SCOPE_SQL, *w))
            .chain(mailbox_of.map(|c| (PAGE_MAILBOX_SQL, c)));
        for (sql, who) in sources {
            let mut stmt = self.conn.prepare_cached(sql)?;
            let rows = stmt.query_map(params![who, last, root, limit], |r| r.get::<_, i64>(0))?;
            for seq in rows {
                seqs.insert(seq?);
            }
            #[cfg(test)]
            PAGE_COST.with(|c| {
                let (vm, scans) = c.get();
                c.set((
                    vm + stmt.reset_status(rusqlite::StatementStatus::VmStep),
                    scans + stmt.reset_status(rusqlite::StatementStatus::FullscanStep),
                ));
            });
        }
        Ok(seqs
            .into_iter()
            .take(usize::try_from(limit).unwrap_or(usize::MAX))
            .collect())
    }

    fn worker_of_backing_thread(&self, thread: &str) -> Result<Option<WorkerRow>> {
        let id: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM delegation_workers WHERE backing_thread_id = ?1",
                params![thread],
                |r| r.get(0),
            )
            .optional()?;
        id.map(|id| self.worker_row(&worker_id(&id)?)).transpose()
    }

    /// Called by `delete_thread` inside its transaction: refuses while any delegated worker the
    /// delete would take is live (not closed, or with an active run), else removes that subtree's
    /// workers (for a root, its root row). Their messages and every reply chained to them go
    /// first, in one statement; the schema's cascades take the rest they own: runs, their own
    /// operations, links and aliases, and the links and aliases of the deleted threads' events
    /// and provider threads with those. An operation of a principal outside the subtree (the
    /// parent's spawn of it) stays, without its target and run, so its key still replays.
    /// Returns the other hidden backing threads that go with it, for the caller to delete too (so
    /// none is left to surface in the sidebar).
    pub(crate) fn release_delegation_for_delete(&self, thread: &str) -> Result<Vec<String>> {
        let (workers, root_case, root) =
            if let Some(root) = self.delegation_root_of_thread(thread)? {
                let all = self.delegation_subtree(&worker_id(&root.root_worker_id)?)?;
                (all, true, root)
            } else if let Some(w) = self.worker_of_backing_thread(thread)? {
                let root = self.root_row(&w.root_id)?;
                (self.delegation_subtree(&worker_id(&w.id)?)?, false, root)
            } else {
                return Ok(Vec::new());
            };
        // A lookup that fails refuses the delete: it never counts a worker as closed.
        let mut live: Vec<&WorkerId> = Vec::new();
        for w in workers
            .iter()
            .filter(|w| !root_case || w.as_str() != root.root_worker_id)
        {
            let open = self
                .delegation_worker(w.as_str())?
                .is_none_or(|r| r.state != "closed");
            if open || self.active_delegation_run(w.as_str())?.is_some() {
                live.push(w);
            }
        }
        if !live.is_empty() {
            return Err(StoreError::Failed(format!(
                "the thread has {} live delegated worker(s); close and revoke them first",
                live.len()
            )));
        }
        let ws: Vec<&str> = workers.iter().map(WorkerId::as_str).collect();
        let w_json = serde_json::to_string(&ws)?;
        let mut threads = vec![thread.to_owned()];
        for w in &workers {
            if let Some(t) = self
                .delegation_worker(w.as_str())?
                .and_then(|r| r.backing_thread_id)
            {
                if !threads.contains(&t) {
                    threads.push(t);
                }
            }
        }
        let ops = self.ids_with(
            "SELECT id FROM delegation_operations
             WHERE principal_worker_id IN (SELECT value FROM json_each(?1))
                OR target_worker_id IN (SELECT value FROM json_each(?1))
                OR run_id IN (SELECT r.id FROM delegation_runs r
                              WHERE r.worker_id IN (SELECT value FROM json_each(?1)))",
            &[&w_json],
        )?;
        // Messages go first, in one statement, with every reply that chains to them: `reply_to`
        // does not cascade (a long chain would nest past SQLite's limit on foreign-key actions),
        // and a reply left behind would refuse the delete.
        let o_json = serde_json::to_string(&ops)?;
        let mut messages: BTreeSet<String> = self
            .ids_with(
                "SELECT id FROM delegation_messages
                 WHERE sender_worker_id IN (SELECT value FROM json_each(?1))
                    OR recipient_worker_id IN (SELECT value FROM json_each(?1))
                    OR operation_id IN (SELECT value FROM json_each(?2))",
                &[&w_json, &o_json],
            )?
            .into_iter()
            .collect();
        let mut frontier: Vec<String> = messages.iter().cloned().collect();
        while !frontier.is_empty() {
            let f_json = serde_json::to_string(&frontier)?;
            frontier = self
                .ids_with(
                    "SELECT id FROM delegation_messages
                     WHERE reply_to IN (SELECT value FROM json_each(?1))",
                    &[&f_json],
                )?
                .into_iter()
                .filter(|id| messages.insert(id.clone()))
                .collect();
        }
        let m_json = serde_json::to_string(&messages)?;
        self.conn.execute(
            "DELETE FROM delegation_messages WHERE id IN (SELECT value FROM json_each(?1))",
            params![m_json],
        )?;
        let now = self.now();
        if root_case {
            self.conn.execute(
                "DELETE FROM delegation_roots WHERE id = ?1",
                params![root.id],
            )?;
        } else {
            self.conn.execute(
                "DELETE FROM delegation_workers WHERE id IN (SELECT value FROM json_each(?1))",
                params![w_json],
            )?;
            // Membership left the stream: older cursors must resynchronise.
            self.conn.execute(
                "UPDATE delegation_roots SET stream_epoch = stream_epoch + 1, updated_at = ?2
                 WHERE id = ?1",
                params![root.id, now],
            )?;
        }
        threads.remove(0);
        Ok(threads)
    }
}

/// A message waiting for its operation row.
#[derive(Debug, Clone)]
struct PendingMessage {
    id: MessageId,
    row: MessageRow,
    direction: Direction,
    kind: MessageKind,
}

/// What a per-tool acceptance produced.
struct Effect {
    receipt: Value,
    target: Option<WorkerId>,
    worker: Option<WorkerId>,
    run: Option<RunId>,
    /// A send's message, inserted once its operation exists.
    message_row: Option<PendingMessage>,
    /// The audit event's seq (a send's is its message event's).
    seq: i64,
    /// Nothing to dispatch: the operation completes at acceptance.
    complete_now: bool,
}

/// One scope worker's next link seqs: `?1` worker, `?2` last seq, `?3` root, `?4` the row limit.
/// Walks `(worker_id, event_seq)` in order and stops at the limit, so its work never grows with
/// the worker's older history.
pub(super) const PAGE_SCOPE_SQL: &str = "SELECT event_seq FROM delegation_event_links
     INDEXED BY delegation_event_links_worker
     WHERE worker_id = ?1 AND event_seq > ?2 AND root_id = ?3
     ORDER BY event_seq
     LIMIT ?4";

/// The caller's next incoming message seqs, by the same parameters: walks
/// `delegation_messages_mailbox` (recipient, event_seq), so outgoing or unrelated history is never
/// visited.
const PAGE_MAILBOX_SQL: &str = "SELECT event_seq FROM delegation_messages
     INDEXED BY delegation_messages_mailbox
     WHERE recipient_worker_id = ?1 AND event_seq > ?2 AND root_id = ?3
     ORDER BY event_seq
     LIMIT ?4";

/// A `ToolError` with every string in it scrubbed, recursively (message and nested details,
/// sensitive keys masked whole), the way stored envelopes are.
fn scrub_tool_error(e: &ToolError) -> Result<ToolError> {
    let v = serde_json::to_value(e)?;
    let mut scrubbed: ToolError = serde_json::from_value(super::scrub_value(None, v))?;
    // The code and retryable flag are ours, never secret: kept exactly.
    scrubbed.code = e.code;
    scrubbed.retryable = e.retryable;
    Ok(scrubbed)
}

/// A page event's summary and state: scrubbed, at most [`MAX_EVENT_SUMMARY_BYTES`], never a
/// token stream.
fn event_summary(env: &Envelope) -> (String, Option<StateRef>) {
    // Activity, questions and forms are one line a reader skims; their detail (a command's
    // whole output, say) is in the worker's own transcript, not on the page.
    let one_line = matches!(
        env.event,
        Event::ItemStarted { .. }
            | Event::ItemCompleted { .. }
            | Event::QuestionRequested { .. }
            | Event::FormRequested { .. }
    );
    let (text, state) = match &env.event {
        Event::Notice { text } => (text.clone(), None),
        Event::SessionStarted { .. } => (
            "session started".to_owned(),
            Some(StateRef::Worker(WorkerState::Running)),
        ),
        Event::SessionExited { code, expected } => (
            format!(
                "session exited{}{}",
                code.map(|c| format!(" with code {c}")).unwrap_or_default(),
                if *expected { "" } else { " unexpectedly" }
            ),
            Some(StateRef::Worker(WorkerState::Stopped)),
        ),
        Event::TurnStarted { .. } => (
            "turn started".to_owned(),
            Some(StateRef::Run(RunState::Running)),
        ),
        Event::TurnCompleted { state, error, .. } => {
            let run = match state {
                TurnState::Completed => RunState::Completed,
                TurnState::Interrupted => RunState::Interrupted,
                TurnState::Failed => RunState::Failed,
            };
            let text = match error {
                Some(e) => format!("turn {}: {e}", name_of(&run)),
                None => format!("turn {}", name_of(&run)),
            };
            (text, Some(StateRef::Run(run)))
        }
        Event::ItemStarted { title, .. } => (title.clone(), None),
        Event::ItemCompleted {
            status,
            output,
            error,
        } => {
            let status = match status {
                ItemStatus::Completed => "completed",
                ItemStatus::Failed => "failed",
                ItemStatus::Declined => "declined",
                ItemStatus::Interrupted => "interrupted",
            };
            match error
                .as_deref()
                .or(output.as_deref())
                .filter(|d| !d.is_empty())
            {
                Some(detail) => (format!("item {status}: {detail}"), None),
                None => (format!("item {status}"), None),
            }
        }
        Event::ApprovalRequested { tool, title, .. } => (
            format!("approval requested: {}", title.as_deref().unwrap_or(tool)),
            None,
        ),
        Event::QuestionRequested { questions, .. } => (
            match questions.first() {
                Some(q) => format!("question: {}", q.question),
                None => "question".to_owned(),
            },
            None,
        ),
        Event::FormRequested {
            server, message, ..
        } => (
            format!(
                "form: {}",
                if message.trim().is_empty() {
                    server
                } else {
                    message
                }
            ),
            None,
        ),
        Event::DelegatedMessage { text, .. } => (text.clone(), None),
        Event::Attachments { refs } => match refs.len() {
            1 => ("showed an image".to_owned(), None),
            n => (format!("showed {n} images"), None),
        },
        // Never a token stream: content is summarised by its item, not its deltas.
        Event::ContentDelta { .. } | Event::ContentSnapshot { .. } => ("activity".to_owned(), None),
        other => (super::event_kind(other), None),
    };
    let text = redact(&text);
    let summary = if one_line {
        first_line(&text, MAX_ACTIVITY_SUMMARY_BYTES)
    } else {
        truncate_whole_marker(&text, MAX_EVENT_SUMMARY_BYTES).to_owned()
    };
    (summary, state)
}

/// The longest an activity, question or form summary on a page may be.
const MAX_ACTIVITY_SUMMARY_BYTES: usize = 240;

/// `text`'s first non-empty line, cut on a character boundary to `max` bytes with the cut (or
/// any dropped lines) marked by `…`.
fn first_line(text: &str, max: usize) -> String {
    const MARK: &str = "…";
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next().unwrap_or_default();
    let more = lines.next().is_some();
    if first.len() <= max && !more {
        return first.to_owned();
    }
    let room = truncate_whole_marker(first, max.saturating_sub(MARK.len()));
    format!("{room}{MARK}")
}

/// `text` cut to at most `max` bytes on a character boundary, and never inside a redaction
/// marker (`****` and up to four characters after it): a cut that would split one drops the
/// whole marker, so no half of a mask is left to read as something else.
fn truncate_whole_marker(text: &str, max: usize) -> &str {
    const OPEN: &str = "****";
    let cut = truncate_bytes(text, max);
    let end = cut.len();
    let mut from = 0;
    while let Some(at) = text[from..].find(OPEN) {
        let start = from + at;
        if start >= end {
            break;
        }
        let tail_len: usize = text[start + OPEN.len()..]
            .chars()
            .take(4)
            .take_while(|c| !c.is_whitespace())
            .map(char::len_utf8)
            .sum();
        if end < start + OPEN.len() + tail_len {
            return &text[..start];
        }
        from = start + OPEN.len();
    }
    cut
}

#[cfg(test)]
thread_local! {
    /// Test hook: runs inside a publication, after its event row and before its links.
    static BEFORE_LINKS: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// Test counter: candidate rows a page read examined.
    static PAGE_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Test counter: VM steps and full-scan steps of the page queries `page_seqs` ran.
    static PAGE_COST: std::cell::Cell<(i32, i32)> = const { std::cell::Cell::new((0, 0)) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::delegation::identity::{Provenance, ValueProvenance};
    use agent_core::delegation::page::filter_digest;
    use agent_core::delegation::tools::ToolName;
    use agent_core::delegation::wire::{
        parse_request, transport_cost, WorkspaceKind, OUTPUT_BUDGET,
    };
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    mod delivery_tests;

    struct Fx {
        _dir: tempfile::TempDir,
        path: PathBuf,
        s: Store,
        root: RootHandle,
        root_thread: String,
    }

    fn open(path: &Path) -> Store {
        Store::open(path).expect("open")
    }

    fn fx() -> Fx {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("threads.db");
        let s = open(&path);
        let root_thread = s.create_thread("/w", Some("root")).expect("thread");
        let root = s
            .create_delegation_root(&NewRoot {
                thread: root_thread.clone(),
                driver: Driver::Claude,
                profile_id: ProfileId::parse("claude-default").expect("profile"),
                name: "root".into(),
                policy_json: "{}".into(),
            })
            .expect("root");
        Fx {
            _dir: dir,
            path,
            s,
            root,
            root_thread,
        }
    }

    fn req(tool: ToolName, v: Value) -> ToolRequest {
        parse_request(tool, &v, &Limits::default()).expect("valid request")
    }

    fn spawn_req(key: &str, task: &str) -> ToolRequest {
        req(
            ToolName::CrossAgentSpawn,
            json!({"profile_id": "codex-default", "name": "reviewer", "task": task,
                   "task_mode": "plan", "workspace": {"kind": "shared_read_only"},
                   "idempotency_key": key}),
        )
    }

    fn unknown_value() -> ValueProvenance {
        ValueProvenance {
            requested: None,
            effective: None,
            source: Provenance::Unknown,
        }
    }

    fn spawn_plan() -> Box<SpawnPlan> {
        Box::new(SpawnPlan {
            driver: Driver::Codex,
            identity: Identity {
                driver: Driver::Codex,
                profile_id: ProfileId::parse("codex-default").expect("profile"),
                model: unknown_value(),
                effort: unknown_value(),
            },
            workspace: WorkspaceInfo {
                kind: WorkspaceKind::SharedReadOnly,
                path: None,
                base_commit: None,
            },
            launch_json: "{}".into(),
            cwd: "/w".into(),
            state: SpawnState::Accepted,
            process_generation: 1,
        })
    }

    fn accept(
        s: &Store,
        principal: &WorkerId,
        request: ToolRequest,
        resolution: Resolution,
        plan: AcceptPlan,
    ) -> Verdict<Accepted> {
        s.accept_delegation(&Accept {
            principal: principal.clone(),
            request,
            resolution,
            plan,
            warnings: Vec::new(),
            limits: Limits::default(),
            dispatching: HashSet::new(),
        })
        .expect("store")
    }

    fn new_op(v: Verdict<Accepted>) -> AcceptedOp {
        match v {
            Ok(Accepted::New(op)) => op,
            other => panic!("not a new operation: {other:?}"),
        }
    }

    /// A spawned child of `principal` (accepted only).
    fn spawn(s: &Store, principal: &WorkerId, key: &str) -> AcceptedOp {
        new_op(accept(
            s,
            principal,
            spawn_req(key, "review the parser"),
            Resolution::default(),
            AcceptPlan::Spawn(spawn_plan()),
        ))
    }

    fn send(
        s: &Store,
        principal: &WorkerId,
        target: &str,
        kind: &str,
        text: &str,
        key: &str,
    ) -> Verdict<Accepted> {
        accept(
            s,
            principal,
            req(
                ToolName::CrossAgentSend,
                json!({"target": target, "text": text, "kind": kind, "delivery": "next_turn",
                       "idempotency_key": key}),
            ),
            Resolution::default(),
            AcceptPlan::Send(SendPlan {
                initial: DeliveryState::Queued,
                target_run: None,
            }),
        )
    }

    fn ack_req(ids: &[&MessageId], key: &str) -> ToolRequest {
        let ids: Vec<&str> = ids.iter().map(|m| m.as_str()).collect();
        req(
            ToolName::CrossAgentRead,
            json!({"acknowledge": ids, "idempotency_key": key}),
        )
    }

    fn filter(caller: &WorkerId) -> PageFilter {
        PageFilter {
            caller: caller.clone(),
            target: None,
            workers: Vec::new(),
            mailbox: true,
        }
    }

    fn query(
        root: &WorkerId,
        caller: &WorkerId,
        scope: Vec<WorkerId>,
        after: Option<Cursor>,
    ) -> PageQuery {
        PageQuery {
            root_worker: root.clone(),
            filter: filter(caller),
            scope,
            after,
            max_events: 100,
            max_bytes: 64 * 1024,
            snapshot: None,
            ack: None,
            budget: OUTPUT_BUDGET,
        }
    }

    /// Every unit seq of a page, events and messages merged, ascending.
    fn seqs(page: &Value) -> Vec<u64> {
        let mut out: Vec<u64> = ["events", "messages"]
            .iter()
            .flat_map(|k| page[*k].as_array().cloned().unwrap_or_default())
            .filter_map(|u| u["seq"].as_u64())
            .collect();
        out.sort_unstable();
        out
    }

    fn next_cursor(page: &Value) -> Cursor {
        Cursor::parse(page["next_cursor"].as_str().expect("cursor")).expect("cursor")
    }

    fn op_state(s: &Store, op: &OperationId) -> String {
        s.delegation_operation(op.as_str())
            .expect("q")
            .expect("row")
            .dispatch_state
    }

    // ---- idempotency ----

    #[test]
    fn the_same_key_and_request_replays_the_frozen_receipt_byte_for_byte() {
        let f = fx();
        let first = spawn(&f.s, &f.root.worker, "k1");
        let stored =
            f.s.delegation_operation(first.operation.as_str())
                .expect("q")
                .expect("row");
        assert_eq!(
            stored.receipt_json,
            serde_json::to_string(&first.receipt).expect("json")
        );
        assert_eq!(first.receipt["replayed"], json!(false));
        // A retry: no second worker, the same receipt with only replayed/dispatch refreshed.
        let again = accept(
            &f.s,
            &f.root.worker,
            spawn_req("k1", "review the parser"),
            Resolution::default(),
            AcceptPlan::Spawn(spawn_plan()),
        );
        let Ok(Accepted::Replay(ReplayOutcome::Receipt(replayed))) = again else {
            panic!("{again:?}")
        };
        let mut expected = first.receipt.clone();
        expected["replayed"] = json!(true);
        assert_eq!(replayed, expected);
        assert_eq!(
            f.s.delegation_workers_of_root(&f.root.root)
                .expect("q")
                .len(),
            2
        );
        // The replay follows the stored dispatch state.
        let reserved =
            f.s.reserve_delegation_dispatch(&first.operation)
                .expect("s")
                .expect("ok");
        assert_eq!(
            reserved.operation.dispatch,
            OperationState::DispatchReserved
        );
        f.s.record_delegation_dispatch(&first.operation, &DispatchFact::Submitted)
            .expect("submitted");
        let again = accept(
            &f.s,
            &f.root.worker,
            spawn_req("k1", "review the parser"),
            Resolution::default(),
            AcceptPlan::Spawn(spawn_plan()),
        );
        let Ok(Accepted::Replay(ReplayOutcome::Receipt(r))) = again else {
            panic!("{again:?}")
        };
        assert_eq!(r["dispatch"], json!("submitted"));
        // A failed operation replays its stored error.
        f.s.record_delegation_dispatch(
            &first.operation,
            &DispatchFact::Failed(ToolError::new(ErrorCode::ProviderUnavailable, "no codex")),
        )
        .expect("failed");
        let again = accept(
            &f.s,
            &f.root.worker,
            spawn_req("k1", "review the parser"),
            Resolution::default(),
            AcceptPlan::Spawn(spawn_plan()),
        );
        let Ok(Accepted::Replay(ReplayOutcome::Error(e))) = again else {
            panic!("{again:?}")
        };
        assert_eq!(e.code, ErrorCode::ProviderUnavailable);
        assert_eq!(
            e.details.as_ref().expect("details")["replayed"],
            json!(true)
        );
    }

    #[test]
    fn a_dispatch_fact_is_recorded_once_and_the_operation_reads_back_by_key() {
        let f = fx();
        let first = spawn(&f.s, &f.root.worker, "k1");
        let by_key = |key: &str| {
            f.s.delegation_stored_operation_by_key(
                f.root.worker.as_str(),
                OperationKind::Spawn,
                key,
            )
            .expect("q")
        };
        assert_eq!(by_key("k1").expect("stored").id, first.operation);
        assert!(by_key("k2").is_none());
        f.s.reserve_delegation_dispatch(&first.operation)
            .expect("s")
            .expect("ok");
        // Inside the caller's own unit, as the app runs it.
        let recorded = f.s.atomically(|s| {
            s.record_delegation_dispatch_once(&first.operation, &DispatchFact::Submitted)
        });
        assert!(recorded.expect("first"));
        assert!(!f
            .s
            .record_delegation_dispatch_once(&first.operation, &DispatchFact::Submitted)
            .expect("again"));
        assert_eq!(
            by_key("k1").expect("stored").dispatch,
            OperationState::Submitted
        );
        assert!(f
            .s
            .record_delegation_dispatch_once(&first.operation, &DispatchFact::Confirmed)
            .expect("confirmed"));
        assert_eq!(
            by_key("k1").expect("stored").dispatch,
            OperationState::Confirmed
        );
    }

    #[test]
    fn the_same_key_with_a_changed_request_is_a_conflict_and_changes_nothing() {
        let f = fx();
        let first = spawn(&f.s, &f.root.worker, "k1");
        let changed = accept(
            &f.s,
            &f.root.worker,
            spawn_req("k1", "review the lexer instead"),
            Resolution::default(),
            AcceptPlan::Spawn(spawn_plan()),
        );
        let Err(e) = changed else {
            panic!("{changed:?}")
        };
        assert_eq!(e.code, ErrorCode::IdempotencyConflict);
        assert_eq!(
            e.details.as_ref().expect("details")["operation_id"],
            json!(first.operation.as_str())
        );
        assert_eq!(
            f.s.delegation_workers_of_root(&f.root.root)
                .expect("q")
                .len(),
            2
        );
        // Two secrets that scrub alike are the same request.
        // (The mask keeps the last 4 characters, so these share them.)
        let a = format!("use ghp_{}zzzz", "a".repeat(32));
        let b = format!("use ghp_{}zzzz", "b".repeat(32));
        let one = new_op(accept(
            &f.s,
            &f.root.worker,
            spawn_req("k2", &a),
            Resolution::default(),
            AcceptPlan::Spawn(spawn_plan()),
        ));
        let two = accept(
            &f.s,
            &f.root.worker,
            spawn_req("k2", &b),
            Resolution::default(),
            AcceptPlan::Spawn(spawn_plan()),
        );
        assert!(matches!(two, Ok(Accepted::Replay(_))), "{two:?}");
        let canonical =
            f.s.delegation_operation(one.operation.as_str())
                .expect("q")
                .expect("row")
                .canonical_request;
        assert!(!canonical.contains("aaaaaaaa"), "{canonical}");
    }

    #[test]
    fn a_stale_epoch_is_refused_before_the_lookup_and_an_old_key_is_never_rerun() {
        let f = fx();
        let first = spawn(&f.s, &f.root.worker, "k1");
        // A fence that is not current is refused before anything is looked up.
        let fenced = req(
            ToolName::CrossAgentSpawn,
            json!({"profile_id": "codex-default", "name": "x", "task": "t", "task_mode": "plan",
                   "workspace": {"kind": "shared_read_only"}, "expected_authority_epoch": 3,
                   "idempotency_key": "k9"}),
        );
        let refused = accept(
            &f.s,
            &f.root.worker,
            fenced,
            Resolution::default(),
            AcceptPlan::Spawn(spawn_plan()),
        );
        assert_eq!(
            refused.as_ref().err().map(|e| e.code),
            Some(ErrorCode::StaleEpoch),
            "{refused:?}"
        );
        // A revocation bumps the epoch; the not-yet-reserved spawn is invalidated.
        let revoked =
            f.s.revoke_delegation(&f.root.worker, &RevocationEvent::RootStop)
                .expect("revoke");
        assert_eq!(revoked.authority_epoch, 1);
        assert_eq!(revoked.invalidated, vec![first.operation.clone()]);
        assert_eq!(op_state(&f.s, &first.operation), "failed");
        // The same identical request under the new epoch replays the failure the bump gave
        // it, never a new run.
        let again = accept(
            &f.s,
            &f.root.worker,
            spawn_req("k1", "review the parser"),
            Resolution::default(),
            AcceptPlan::Spawn(spawn_plan()),
        );
        let Ok(Accepted::Replay(ReplayOutcome::Error(e))) = again else {
            panic!("{again:?}")
        };
        assert_eq!(e.code, ErrorCode::StaleEpoch);
        assert_eq!(
            e.details.as_ref().expect("d")["operation_id"],
            json!(first.operation.as_str())
        );
        // Reserving the invalidated operation is refused: it is not accepted any more.
        let reserve =
            f.s.reserve_delegation_dispatch(&first.operation)
                .expect("s");
        assert!(reserve.is_err());
    }

    #[test]
    fn reserving_after_a_revocation_fails_the_operation_with_stale_epoch() {
        let f = fx();
        let child = spawn(&f.s, &f.root.worker, "k1");
        let child_id = child.worker.expect("worker");
        let sent = new_op(send(
            &f.s,
            &f.root.worker,
            child_id.as_str(),
            "instruction",
            "go",
            "s1",
        ));
        // Bump the epoch behind the operation's back (as a racing revocation would).
        f.s.conn
            .execute(
                "UPDATE delegation_roots SET authority_epoch = authority_epoch + 1 WHERE id = ?1",
                params![f.root.root],
            )
            .expect("bump");
        let r = f.s.reserve_delegation_dispatch(&sent.operation).expect("s");
        assert_eq!(r.err().map(|e| e.code), Some(ErrorCode::StaleEpoch));
        assert_eq!(op_state(&f.s, &sent.operation), "failed");
        let m =
            f.s.delegation_message(sent.message.as_ref().expect("m").as_str())
                .expect("q")
                .expect("row");
        assert_eq!(m.delivery_state, "cancelled");
    }

    #[test]
    fn operation_kinds_and_delivery_policies_are_checked_on_write() {
        let f = fx();
        let mut row = OperationRow {
            id: "op_aaaaaaaa".into(),
            root_id: f.root.root.clone(),
            principal_worker_id: f.root.worker.to_string(),
            kind: "launch_missiles".into(),
            idempotency_key: "k".into(),
            authority_epoch: 0,
            canonical_request: "{}".into(),
            resolution_json: "{}".into(),
            receipt_json: "{}".into(),
            dispatch_state: "accepted".into(),
            error_json: None,
            target_worker_id: None,
            run_id: None,
            created_at: 1,
            updated_at: 1,
        };
        assert!(f.s.insert_delegation_operation(&row).is_err());
        row.kind = "spawn".into();
        f.s.insert_delegation_operation(&row).expect("a known kind");
        let child = spawn(&f.s, &f.root.worker, "k1").worker.expect("w");
        let mut m = MessageRow {
            id: "m_aaaaaaaa".into(),
            root_id: f.root.root.clone(),
            operation_id: None,
            sender_worker_id: f.root.worker.to_string(),
            recipient_worker_id: child.to_string(),
            kind: "instruction".into(),
            reply_to: None,
            body: "x".into(),
            delivery_policy: "whenever".into(),
            target_run_id: None,
            delivery_state: "queued".into(),
            recipient_run_id: None,
            queued_at: 1,
            submitted_at: None,
            confirmed_at: None,
            presented_at: None,
            acknowledged_at: None,
            updated_at: 1,
            event_seq: None,
        };
        assert!(f.s.insert_delegation_message(&m).is_err());
        m.delivery_policy = "next_turn".into();
        f.s.insert_delegation_message(&m).expect("a known policy");
    }

    // ---- crashes: drop the store, reopen, reconcile ----

    #[test]
    fn a_crash_before_the_intent_commits_leaves_nothing_and_the_key_is_free() {
        let f = fx();
        let Fx {
            _dir,
            path,
            s,
            root,
            ..
        } = f;
        s.conn.execute_batch("BEGIN IMMEDIATE").expect("begin");
        let _ = spawn(&s, &root.worker, "k1");
        drop(s); // the process dies before COMMIT
        let s = open(&path);
        let rec = s.reconcile_delegation_after_restart().expect("reconcile");
        assert!(rec.abnormal);
        assert_eq!(
            s.delegation_workers_of_root(&root.root).expect("q").len(),
            1
        );
        assert!(s
            .delegation_operation_by_key(root.worker.as_str(), "spawn", "k1")
            .expect("q")
            .is_none());
        // Nothing was dispatched, so the same key is simply new.
        let again = spawn(&s, &root.worker, "k1");
        assert_eq!(op_state(&s, &again.operation), "accepted");
    }

    #[test]
    fn a_crash_after_the_reservation_is_unknown_and_never_dispatched_again() {
        let f = fx();
        let Fx {
            _dir,
            path,
            s,
            root,
            ..
        } = f;
        let op = spawn(&s, &root.worker, "k1");
        s.reserve_delegation_dispatch(&op.operation)
            .expect("s")
            .expect("reserved");
        drop(s);
        let s = open(&path);
        let rec = s.reconcile_delegation_after_restart().expect("reconcile");
        assert_eq!(rec.operations, vec![op.operation.clone()]);
        assert_eq!(rec.runs, vec![op.run.clone().expect("run")]);
        assert_eq!(op_state(&s, &op.operation), "unknown");
        // A retry with the same key is delivery_unknown carrying the original receipt.
        let again = accept(
            &s,
            &root.worker,
            spawn_req("k1", "review the parser"),
            Resolution::default(),
            AcceptPlan::Spawn(spawn_plan()),
        );
        let Ok(Accepted::Replay(ReplayOutcome::DeliveryUnknown(e))) = again else {
            panic!("{again:?}")
        };
        assert_eq!(e.code, ErrorCode::DeliveryUnknown);
        assert!(!e.retryable);
        assert_eq!(e.details.as_ref().expect("d")["receipt"], op.receipt);
        // It can never be reserved (dispatched) again.
        assert!(s
            .reserve_delegation_dispatch(&op.operation)
            .expect("s")
            .is_err());
        let run = s
            .delegation_run(op.run.expect("run").as_str())
            .expect("q")
            .expect("row");
        assert_eq!(run.state, "unknown");
    }

    #[test]
    fn a_crash_after_the_submission_is_unknown_and_never_dispatched_again() {
        let f = fx();
        let Fx {
            _dir,
            path,
            s,
            root,
            ..
        } = f;
        let child = spawn(&s, &root.worker, "k1").worker.expect("w");
        let sent = new_op(send(
            &s,
            &root.worker,
            child.as_str(),
            "instruction",
            "go",
            "s1",
        ));
        s.reserve_delegation_dispatch(&sent.operation)
            .expect("s")
            .expect("reserved");
        s.record_delegation_dispatch(&sent.operation, &DispatchFact::Submitted)
            .expect("submitted");
        drop(s);
        let s = open(&path);
        let rec = s.reconcile_delegation_after_restart().expect("reconcile");
        assert!(rec.operations.contains(&sent.operation));
        let message = sent.message.clone().expect("m");
        assert_eq!(rec.messages, vec![message.clone()]);
        let m = s
            .delegation_message(message.as_str())
            .expect("q")
            .expect("row");
        assert_eq!(m.delivery_state, "unknown");
        let again = send(&s, &root.worker, child.as_str(), "instruction", "go", "s1");
        assert!(
            matches!(
                again,
                Ok(Accepted::Replay(ReplayOutcome::DeliveryUnknown(_)))
            ),
            "{again:?}"
        );
        assert!(s
            .reserve_delegation_dispatch(&sent.operation)
            .expect("s")
            .is_err());
        // No second message was ever written.
        let n: i64 = s
            .conn
            .query_row("SELECT COUNT(*) FROM delegation_messages", [], |r| r.get(0))
            .expect("count");
        assert_eq!(n, 1);
    }

    #[test]
    fn a_crash_before_the_ack_keeps_the_presentation_and_a_retried_ack_replays() {
        let f = fx();
        let Fx {
            _dir,
            path,
            s,
            root,
            ..
        } = f;
        let child = spawn(&s, &root.worker, "k1").worker.expect("w");
        let report = new_op(send(&s, &child, "parent", "report", "done", "r1"))
            .message
            .expect("m");
        let page = s
            .read_and_present_delegation_page(&query(
                &root.worker,
                &root.worker,
                vec![root.worker.clone()],
                None,
            ))
            .expect("s")
            .expect("page");
        assert_eq!(page.presented, vec![report.clone()]);
        drop(s); // dies before the ACK
        let s = open(&path);
        s.reconcile_delegation_after_restart().expect("reconcile");
        let first = s
            .acknowledge_delegation_messages(&AckRequest {
                principal: root.worker.clone(),
                request: ack_req(&[&report], "a1"),
            })
            .expect("s")
            .expect("ack");
        let AckResult::New(outcome) = first else {
            panic!("{first:?}")
        };
        assert_eq!(outcome["acknowledged"], json!([report.as_str()]));
        // A newer report arrives and is presented; the lost-answer retry consumes nothing new.
        let newer = new_op(send(&s, &child, "parent", "report", "more", "r2"))
            .message
            .expect("m");
        s.read_and_present_delegation_page(&query(
            &root.worker,
            &root.worker,
            vec![root.worker.clone()],
            None,
        ))
        .expect("s")
        .expect("page");
        drop(s);
        let s = open(&path);
        let retry = s
            .acknowledge_delegation_messages(&AckRequest {
                principal: root.worker,
                request: ack_req(&[&report], "a1"),
            })
            .expect("s")
            .expect("replay");
        let AckResult::Replay(ReplayOutcome::Receipt(r)) = retry else {
            panic!("{retry:?}")
        };
        assert_eq!(r["acknowledged"], json!([report.as_str()]));
        assert_eq!(r["replayed"], json!(true));
        let m = s
            .delegation_message(newer.as_str())
            .expect("q")
            .expect("row");
        assert!(
            m.acknowledged_at.is_none(),
            "the retry never consumed the newer report"
        );
    }

    #[test]
    fn a_crash_before_the_result_notification_leaves_the_run_unknown_and_no_report() {
        let f = fx();
        let Fx {
            _dir,
            path,
            s,
            root,
            ..
        } = f;
        let op = spawn(&s, &root.worker, "k1");
        let run = op.run.clone().expect("run");
        s.reserve_delegation_dispatch(&op.operation)
            .expect("s")
            .expect("reserved");
        s.record_delegation_dispatch(&op.operation, &DispatchFact::Submitted)
            .expect("sub");
        s.advance_delegation_run(&run, RunState::Running, Some("turn-1"))
            .expect("running");
        // The run ends in the provider, but the app dies before step 5 commits.
        s.conn.execute_batch("BEGIN IMMEDIATE").expect("begin");
        let child = op.worker.expect("w");
        let thread = s
            .delegation_worker(child.as_str())
            .expect("q")
            .expect("row")
            .backing_thread_id
            .expect("t");
        s.complete_delegation_run(&Completion {
            run: run.clone(),
            state: RunState::Completed,
            worker_state: WorkerState::Waiting,
            reason: None,
            usage_json: None,
            result: vec!["all good".into()],
            dispatch_failure: None,
            event: PublishEvent {
                thread,
                provider_thread: None,
                envelope: Envelope::new(Event::TurnCompleted {
                    state: TurnState::Completed,
                    usage: None,
                    cost_usd: None,
                    error: None,
                    model: None,
                    billing: None,
                }),
                links: vec![LinkSpec {
                    process_generation: 0,
                    worker: child.clone(),
                    run: Some(run.clone()),
                    category: EventCategory::Result,
                    invocation: None,
                }],
                worker_states: Vec::new(),
                run_states: Vec::new(),
                aliases: Vec::new(),
            },
        })
        .expect("complete in the open transaction");
        drop(s);
        let s = open(&path);
        let rec = s.reconcile_delegation_after_restart().expect("reconcile");
        assert_eq!(rec.runs, vec![run.clone()]);
        assert_eq!(rec.workers, vec![child]);
        let r = s.delegation_run(run.as_str()).expect("q").expect("row");
        assert_eq!(r.state, "unknown", "never re-run, never guessed completed");
        let n: i64 = s
            .conn
            .query_row("SELECT COUNT(*) FROM delegation_messages", [], |r| r.get(0))
            .expect("count");
        assert_eq!(n, 0, "no half-written notification");
        let again = accept(
            &s,
            &root.worker,
            spawn_req("k1", "review the parser"),
            Resolution::default(),
            AcceptPlan::Spawn(spawn_plan()),
        );
        assert!(
            matches!(
                again,
                Ok(Accepted::Replay(ReplayOutcome::DeliveryUnknown(_)))
            ),
            "{again:?}"
        );
    }

    #[test]
    fn canonical_event_generation_is_independent_of_the_linked_last_run() {
        let f = fx();
        let op = spawn(&f.s, &f.root.worker, "generation-scope");
        let child = op.worker.expect("worker");
        let run = op.run.expect("run");
        let thread =
            f.s.delegation_worker(child.as_str())
                .expect("read")
                .expect("row")
                .backing_thread_id
                .expect("thread");
        let link = LinkSpec {
            worker: child,
            process_generation: 7,
            run: Some(run.clone()),
            category: EventCategory::Lifecycle,
            invocation: None,
        };
        let event = PublishEvent {
            thread: thread.clone(),
            provider_thread: None,
            envelope: Envelope::new(Event::Notice {
                text: "new process, last run".into(),
            }),
            links: vec![link.clone()],
            worker_states: Vec::new(),
            run_states: Vec::new(),
            aliases: Vec::new(),
        };
        let published = f.s.publish_delegation_event(&event).expect("publish");
        let stored = f.s.delegation_event_links(published.seq).expect("links");
        assert_eq!(stored[0].process_generation, 7);
        assert_eq!(stored[0].run_id.as_deref(), Some(run.as_str()));
        assert_eq!(
            f.s.delegation_run(run.as_str())
                .expect("run")
                .expect("row")
                .process_generation,
            1
        );
        let seq =
            f.s.append_event(&thread, None, &event.envelope)
                .expect("unlinked history");
        f.s.relink_delegation_history(&f.root.worker, &[(seq, link)], &[])
            .expect("relink");
        assert_eq!(
            f.s.delegation_event_links(seq).expect("relinked")[0].process_generation,
            7
        );
    }

    #[test]
    fn a_completion_commits_the_run_the_event_and_the_notification_together() {
        let f = fx();
        let op = spawn(&f.s, &f.root.worker, "k1");
        let (child, run) = (op.worker.expect("w"), op.run.expect("r"));
        f.s.advance_delegation_run(&run, RunState::Running, None)
            .expect("running");
        let thread =
            f.s.delegation_worker(child.as_str())
                .expect("q")
                .expect("row")
                .backing_thread_id
                .expect("t");
        let secret = format!("ghp_{}", "z".repeat(36));
        let done =
            f.s.complete_delegation_run(&Completion {
                run: run.clone(),
                state: RunState::Completed,
                worker_state: WorkerState::Waiting,
                reason: None,
                usage_json: None,
                result: vec![format!("found it; token {secret} {}", "x".repeat(40_000))],
                dispatch_failure: None,
                event: PublishEvent {
                    thread,
                    provider_thread: None,
                    envelope: Envelope::new(Event::Notice {
                        text: "finished".into(),
                    }),
                    links: vec![LinkSpec {
                        process_generation: 0,
                        worker: child.clone(),
                        run: Some(run.clone()),
                        category: EventCategory::Result,
                        invocation: None,
                    }],
                    worker_states: Vec::new(),
                    run_states: Vec::new(),
                    aliases: Vec::new(),
                },
            })
            .expect("complete");
        let (m, seq) = done.notification.expect("notified");
        assert!(seq > done.event.seq);
        let row = f.s.delegation_message(m.as_str()).expect("q").expect("row");
        assert_eq!(row.recipient_worker_id, f.root.worker.as_str());
        assert_eq!(row.kind, "report");
        assert!(row.body.len() <= MAX_RESULT_BYTES);
        assert!(!row.body.contains(&secret));
        assert_eq!(
            f.s.delegation_run(run.as_str())
                .expect("q")
                .expect("r")
                .state,
            "completed"
        );
        // A second completion of the same run is refused and changes nothing.
        let c2 = f.s.complete_delegation_run(&Completion {
            run,
            state: RunState::Failed,
            worker_state: WorkerState::Failed,
            reason: None,
            usage_json: None,
            result: Vec::new(),
            dispatch_failure: None,
            event: PublishEvent {
                thread: f.root_thread.clone(),
                provider_thread: None,
                envelope: Envelope::new(Event::Notice { text: "x".into() }),
                links: vec![LinkSpec {
                    process_generation: 0,
                    worker: child,
                    run: None,
                    category: EventCategory::Result,
                    invocation: None,
                }],
                worker_states: Vec::new(),
                run_states: Vec::new(),
                aliases: Vec::new(),
            },
        });
        assert!(c2.is_err());
    }

    // ---- atomic visibility ----

    fn child_event(thread: &str, worker: &WorkerId, text: &str) -> PublishEvent {
        PublishEvent {
            thread: thread.to_owned(),
            provider_thread: None,
            envelope: Envelope::new(Event::Notice { text: text.into() }),
            links: vec![LinkSpec {
                process_generation: 0,
                worker: worker.clone(),
                run: None,
                category: EventCategory::Activity,
                invocation: None,
            }],
            worker_states: Vec::new(),
            run_states: Vec::new(),
            aliases: Vec::new(),
        }
    }

    #[test]
    fn a_delayed_child_link_never_appears_behind_a_readers_cursor() {
        let f = fx();
        let child = spawn(&f.s, &f.root.worker, "k1").worker.expect("w");
        let child_thread =
            f.s.delegation_worker(child.as_str())
                .expect("q")
                .expect("row")
                .backing_thread_id
                .expect("t");
        let scope = vec![f.root.worker.clone(), child.clone()];
        let reader = open(&f.path);
        let other_writer = open(&f.path);
        let mid_reader = open(&f.path);
        // The reader is up to date before the child event starts.
        let p0 = reader
            .read_delegation_page(&query(&f.root.worker, &f.root.worker, scope.clone(), None))
            .expect("s")
            .expect("page");
        let c0 = next_cursor(&p0.page);
        let before = seqs(&p0.page);

        // The child's event row is written, and its link is delayed (the hook runs in between).
        // Meanwhile another writer tries to publish a root event, and the reader reads.
        let (root_worker, root_thread, scope2, c0b) = (
            f.root.worker.clone(),
            f.root_thread.clone(),
            scope.clone(),
            c0.clone(),
        );
        let (tx, rx) = std::sync::mpsc::channel();
        BEFORE_LINKS.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                let rw = root_worker.clone();
                let rt = root_thread.clone();
                let racer = std::thread::spawn(move || {
                    other_writer
                        .publish_delegation_event(&child_event(&rt, &rw, "root event"))
                        .expect("the racing event commits after the child's")
                });
                std::thread::sleep(Duration::from_millis(300));
                let mid = mid_reader
                    .read_delegation_page(&query(&root_worker, &root_worker, scope2, Some(c0b)))
                    .expect("s")
                    .expect("page");
                let _ = tx.send((mid.page, racer));
            }))
        });
        let e1 =
            f.s.publish_delegation_event(&child_event(&child_thread, &child, "child event"))
                .expect("publish");
        let (mid, racer) = rx.recv().expect("hook ran");
        let e2 = racer.join().expect("racer");
        assert!(
            seqs(&mid).is_empty(),
            "nothing uncommitted is visible: {mid}"
        );
        assert_eq!(next_cursor(&mid), c0, "the reader did not advance");
        assert!(e2.seq > e1.seq, "commit order is seq order");

        // After both commits, the reader sees the child's event before the racing one, from the
        // cursor it already held: nothing appeared behind it.
        let p1 = reader
            .read_delegation_page(&query(
                &f.root.worker,
                &f.root.worker,
                scope.clone(),
                Some(c0),
            ))
            .expect("s")
            .expect("page");
        assert_eq!(seqs(&p1.page), vec![u64_of(e1.seq), u64_of(e2.seq)]);
        let c1 = next_cursor(&p1.page);
        assert!(before.iter().all(|s| *s < u64_of(e1.seq)));

        // A historical relink (a late alias of an old event) never inserts silently behind c1:
        // it bumps the stream epoch, and c1 is expired.
        let epoch =
            f.s.relink_delegation_history(
                &f.root.worker,
                &[(
                    e2.seq,
                    LinkSpec {
                        process_generation: 0,
                        worker: child,
                        run: None,
                        category: EventCategory::Activity,
                        invocation: None,
                    },
                )],
                &[],
            )
            .expect("relink");
        assert_eq!(epoch, 1);
        let expired = reader
            .read_delegation_page(&query(
                &f.root.worker,
                &f.root.worker,
                scope.clone(),
                Some(c1),
            ))
            .expect("s");
        assert_eq!(
            expired.err().map(|e| e.code),
            Some(ErrorCode::CursorExpired)
        );
        // Re-read with no cursor: the backfilled membership is there, once per seq.
        let fresh = reader
            .read_delegation_page(&query(&f.root.worker, &f.root.worker, scope, None))
            .expect("s")
            .expect("page");
        let all = seqs(&fresh.page);
        assert_eq!(all.iter().filter(|s| **s == u64_of(e2.seq)).count(), 1);
    }

    #[test]
    fn cursors_are_bound_to_their_filter_and_expire_after_an_abnormal_restart() {
        let f = fx();
        let Fx {
            _dir,
            path,
            s,
            root,
            root_thread,
        } = f;
        let e = s
            .publish_delegation_event(&child_event(&root_thread, &root.worker, "hello"))
            .expect("publish");
        let q = query(&root.worker, &root.worker, vec![root.worker.clone()], None);
        let page = s.read_delegation_page(&q).expect("s").expect("page");
        assert_eq!(seqs(&page.page), vec![u64_of(e.seq)]);
        let cursor = next_cursor(&page.page);
        // Another filter: invalid_argument on `after`.
        let mut other = query(
            &root.worker,
            &root.worker,
            vec![root.worker.clone()],
            Some(cursor.clone()),
        );
        other.filter.mailbox = false;
        let r = s.read_delegation_page(&other).expect("s");
        let err = r.expect_err("refused");
        assert_eq!(err.code, ErrorCode::InvalidArgument);
        assert_eq!(err.details.expect("d")["field"], json!("after"));
        // A clean restart keeps the stream epoch; an abnormal one expires every cursor.
        s.mark_delegation_clean_shutdown().expect("mark");
        drop(s);
        let s = open(&path);
        assert!(!s.reconcile_delegation_after_restart().expect("r").abnormal);
        let q2 = query(
            &root.worker,
            &root.worker,
            vec![root.worker.clone()],
            Some(cursor),
        );
        assert!(s.read_delegation_page(&q2).expect("s").is_ok());
        drop(s);
        let s = open(&path);
        let rec = s.reconcile_delegation_after_restart().expect("r");
        assert!(rec.abnormal);
        assert_eq!(rec.roots, vec![root.root.clone()]);
        let r = s.read_delegation_page(&q2).expect("s");
        assert_eq!(r.err().map(|e| e.code), Some(ErrorCode::CursorExpired));
        let digest = filter_digest(&filter(&root.worker));
        assert_ne!(digest, [0; 16]);
    }

    // ---- mailbox ----

    /// The root thread's unread count, as the sidebar's summary query reads it.
    fn unread_reports(s: &Store, thread: &str) -> u32 {
        s.list_threads(true)
            .expect("list")
            .into_iter()
            .find(|t| t.id == thread)
            .expect("the root thread is listed")
            .unread_reports
    }

    #[test]
    fn a_root_counts_its_workers_messages_it_was_not_shown_and_no_others() {
        let f = fx();
        let first = spawn(&f.s, &f.root.worker, "k1").worker.expect("w");
        let second = spawn(&f.s, &f.root.worker, "k2").worker.expect("w");
        assert_eq!(unread_reports(&f.s, &f.root_thread), 0);
        // Each report raises the count by one, with no read by the root.
        let one = new_op(send(&f.s, &first, "parent", "report", "one", "r1"))
            .message
            .expect("m");
        assert_eq!(unread_reports(&f.s, &f.root_thread), 1);
        let two = new_op(send(&f.s, &second, "parent", "question", "two?", "r2"))
            .message
            .expect("m");
        assert_eq!(unread_reports(&f.s, &f.root_thread), 2);
        // The root's own message to a child, and a worker's to a peer, are not the root's.
        let _ = send(
            &f.s,
            &f.root.worker,
            first.as_str(),
            "instruction",
            "go",
            "s1",
        );
        let _ = send(&f.s, &first, second.as_str(), "question", "ready?", "p1");
        assert_eq!(unread_reports(&f.s, &f.root_thread), 2);
        // A worker reading its own mailbox shows the root nothing.
        f.s.read_and_present_delegation_page(&query(
            &f.root.worker,
            &first,
            vec![first.clone()],
            None,
        ))
        .expect("s")
        .expect("page");
        assert_eq!(unread_reports(&f.s, &f.root_thread), 2);
        // A page that shows the root its messages lowers the count to match.
        let page =
            f.s.read_and_present_delegation_page(&query(
                &f.root.worker,
                &f.root.worker,
                vec![f.root.worker.clone()],
                None,
            ))
            .expect("s")
            .expect("page");
        assert!(page.presented.contains(&one) && page.presented.contains(&two));
        assert_eq!(unread_reports(&f.s, &f.root_thread), 0);
        // Acknowledging what was shown changes nothing more; a new report raises it again.
        f.s.acknowledge_delegation_messages(&AckRequest {
            principal: f.root.worker.clone(),
            request: ack_req(&[&one, &two], "a1"),
        })
        .expect("s")
        .expect("ack");
        assert_eq!(unread_reports(&f.s, &f.root_thread), 0);
        let _ = new_op(send(&f.s, &first, "parent", "report", "three", "r3"));
        assert_eq!(unread_reports(&f.s, &f.root_thread), 1);
    }

    #[test]
    fn the_unread_count_is_read_from_stored_state_after_a_restart() {
        let f = fx();
        let Fx {
            _dir,
            path,
            s,
            root,
            root_thread,
        } = f;
        let child = spawn(&s, &root.worker, "k1").worker.expect("w");
        let _ = new_op(send(&s, &child, "parent", "report", "one", "r1"));
        s.read_and_present_delegation_page(&query(
            &root.worker,
            &root.worker,
            vec![root.worker.clone()],
            None,
        ))
        .expect("s")
        .expect("page");
        let _ = new_op(send(&s, &child, "parent", "report", "two", "r2"));
        assert_eq!(unread_reports(&s, &root_thread), 1);
        drop(s);
        let s = open(&path);
        assert_eq!(unread_reports(&s, &root_thread), 1);
    }

    #[test]
    fn a_thread_that_is_no_root_has_no_unread_count() {
        let f = fx();
        let other = f.s.create_thread("/w", Some("plain")).expect("thread");
        let child = spawn(&f.s, &f.root.worker, "k1").worker.expect("w");
        let _ = new_op(send(&f.s, &child, "parent", "report", "done", "r1"));
        // Counted on the root's own row, and on no other.
        assert_eq!(unread_reports(&f.s, &f.root_thread), 1);
        assert_eq!(unread_reports(&f.s, &other), 0);
    }

    #[test]
    fn an_ack_rejects_bad_entries_alone_and_consumes_the_rest() {
        let f = fx();
        let child = spawn(&f.s, &f.root.worker, "k1").worker.expect("w");
        let shown = new_op(send(&f.s, &child, "parent", "report", "one", "r1"))
            .message
            .expect("m");
        let page =
            f.s.read_and_present_delegation_page(&query(
                &f.root.worker,
                &f.root.worker,
                vec![f.root.worker.clone()],
                None,
            ))
            .expect("s")
            .expect("page");
        assert_eq!(page.presented, vec![shown.clone()]);
        // Sent after the page: not presented yet.
        let unseen = new_op(send(&f.s, &child, "parent", "question", "two?", "r2"))
            .message
            .expect("m");
        // A message to the child is not the root's to acknowledge.
        let to_child = new_op(send(
            &f.s,
            &f.root.worker,
            child.as_str(),
            "instruction",
            "go",
            "s1",
        ))
        .message
        .expect("m");
        let missing = MessageId::parse("m_doesnotexist").expect("m");
        let r =
            f.s.acknowledge_delegation_messages(&AckRequest {
                principal: f.root.worker.clone(),
                request: ack_req(&[&unseen, &shown, &to_child, &missing], "a1"),
            })
            .expect("s")
            .expect("ack");
        let AckResult::New(outcome) = r else {
            panic!("{r:?}")
        };
        assert_eq!(outcome["acknowledged"], json!([shown.as_str()]));
        let rejected: Vec<(String, String)> = outcome["rejected"]
            .as_array()
            .expect("array")
            .iter()
            .map(|r| {
                (
                    r["message_id"].as_str().unwrap_or("").to_owned(),
                    r["code"].as_str().unwrap_or("").to_owned(),
                )
            })
            .collect();
        assert_eq!(
            rejected,
            vec![
                (unseen.to_string(), "invalid_argument".to_owned()),
                (to_child.to_string(), "not_found".to_owned()),
                (missing.to_string(), "not_found".to_owned()),
            ]
        );
        for (id, acked) in [(&shown, true), (&unseen, false), (&to_child, false)] {
            let m =
                f.s.delegation_message(id.as_str())
                    .expect("q")
                    .expect("row");
            assert_eq!(m.acknowledged_at.is_some(), acked, "{id}");
        }
        // Acknowledging again (new key) is idempotent: listed as acknowledged.
        let again =
            f.s.acknowledge_delegation_messages(&AckRequest {
                principal: f.root.worker.clone(),
                request: ack_req(&[&shown], "a2"),
            })
            .expect("s")
            .expect("ack");
        let AckResult::New(o) = again else {
            panic!("{again:?}")
        };
        assert_eq!(o["acknowledged"], json!([shown.as_str()]));
        // A done ACK is confirmed at once, so a revocation never turns it into a failure.
        let ack_op = OperationId::parse(o["operation_id"].as_str().expect("id")).expect("op");
        assert_eq!(op_state(&f.s, &ack_op), "confirmed");
        f.s.revoke_delegation(&f.root.worker, &RevocationEvent::RootStop)
            .expect("revoke");
        assert_eq!(op_state(&f.s, &ack_op), "confirmed");
        // Its key is not re-run under the new epoch: the retry gets the stored outcome.
        let replay =
            f.s.acknowledge_delegation_messages(&AckRequest {
                principal: f.root.worker.clone(),
                request: ack_req(&[&shown], "a2"),
            })
            .expect("s");
        let Ok(AckResult::Replay(ReplayOutcome::Receipt(r))) = &replay else {
            panic!("{replay:?}")
        };
        assert_eq!(r["operation_id"], json!(ack_op.as_str()));
        assert_eq!(r["replayed"], json!(true));
    }

    #[test]
    fn delivery_facts_follow_delivery_step_including_misdelivered() {
        let f = fx();
        let op = spawn(&f.s, &f.root.worker, "k1");
        let (child, run) = (op.worker.expect("w"), op.run.expect("r"));
        let sent = accept(
            &f.s,
            &f.root.worker,
            req(
                ToolName::CrossAgentSend,
                json!({"target": child.as_str(), "text": "steer", "kind": "instruction",
                       "delivery": "this_run", "idempotency_key": "s1"}),
            ),
            Resolution::default(),
            AcceptPlan::Send(SendPlan {
                initial: DeliveryState::Queued,
                target_run: Some(run.clone()),
            }),
        );
        let sent = new_op(sent);
        assert_eq!(sent.receipt["target_run_id"], json!(run.as_str()));
        let m = sent.message.clone().expect("m");
        // Out of order: submitted before reserved is refused.
        assert!(f
            .s
            .record_delegation_delivery(&m, DeliveryState::Submitted, None)
            .is_err());
        f.s.reserve_delegation_dispatch(&sent.operation)
            .expect("s")
            .expect("reserved");
        f.s.record_delegation_dispatch(&sent.operation, &DispatchFact::Submitted)
            .expect("sub");
        // Confirmed in another run is misdelivered, not confirmed.
        f.s.advance_delegation_run(&run, RunState::Running, None)
            .expect("running");
        let later = f.s.new_run_id().expect("id");
        assert!(f
            .s
            .record_delegation_delivery(&m, DeliveryState::ProviderConfirmed, Some(&later))
            .is_err());
        assert!(f
            .s
            .record_delegation_delivery(&m, DeliveryState::Misdelivered, Some(&run))
            .is_err());
        let later_row = |id: &RunId, worker: &WorkerId| RunRow {
            id: id.to_string(),
            worker_id: worker.to_string(),
            process_generation: 1,
            provider_thread_id: None,
            native_turn_id: None,
            authority_epoch: 0,
            state: "running".into(),
            terminal_reason: None,
            usage_json: None,
            created_at: 1,
            updated_at: 1,
        };
        // A run of another worker (the sender's) is never the recipient's run, and nothing moves.
        let senders = f.s.new_run_id().expect("id");
        f.s.insert_delegation_run(&later_row(&senders, &f.root.worker))
            .expect("the root's run");
        assert!(f
            .s
            .record_delegation_delivery(&m, DeliveryState::Misdelivered, Some(&senders))
            .is_err());
        assert_eq!(
            f.s.delegation_message(m.as_str())
                .expect("q")
                .expect("row")
                .delivery_state,
            "submitted"
        );
        // The child's next turn.
        f.s.advance_delegation_run(&run, RunState::Completed, None)
            .expect("the turn ended");
        f.s.insert_delegation_run(&later_row(&later, &child))
            .expect("another run");
        f.s.record_delegation_delivery(&m, DeliveryState::Misdelivered, Some(&later))
            .expect("misdelivered");
        let row = f.s.delegation_message(m.as_str()).expect("q").expect("row");
        assert_eq!(row.delivery_state, "misdelivered");
        assert_eq!(row.recipient_run_id.as_deref(), Some(later.as_str()));
        // Terminal: nothing moves it again. The receipt stays frozen.
        assert!(f
            .s
            .record_delegation_delivery(&m, DeliveryState::Failed, None)
            .is_err());
        let replay = accept(
            &f.s,
            &f.root.worker,
            req(
                ToolName::CrossAgentSend,
                json!({"target": child.as_str(), "text": "steer", "kind": "instruction", "delivery": "this_run", "idempotency_key": "s1"}),
            ),
            Resolution::default(),
            AcceptPlan::Send(SendPlan {
                initial: DeliveryState::Queued,
                target_run: Some(run.clone()),
            }),
        );
        let Ok(Accepted::Replay(ReplayOutcome::Receipt(r))) = replay else {
            panic!("{replay:?}")
        };
        assert_eq!(r["delivery"], json!("queued"));
        assert_eq!(r["target_run_id"], json!(run.as_str()));
    }

    // ---- pages ----

    #[test]
    fn a_worst_case_page_stays_within_the_budget_and_never_skips_a_seq() {
        let f = fx();
        let child = spawn(&f.s, &f.root.worker, "k1").worker.expect("w");
        // 16 KiB messages of characters JSON escapes six-fold.
        let text = "\u{1}".repeat(16 * 1024);
        let mut sent = Vec::new();
        for i in 0..40 {
            let op = new_op(send(
                &f.s,
                &child,
                "parent",
                "report",
                &text,
                &format!("r{i}"),
            ));
            sent.push(u64_of(op.seq));
        }
        let snapshot = json!({"blob": "\u{1}".repeat(8 * 1024)});
        let ack = json!({"blob": "\u{1}".repeat(10 * 1024)});
        let mut q = query(
            &f.root.worker,
            &f.root.worker,
            vec![f.root.worker.clone(), child],
            None,
        );
        q.max_events = 500;
        q.max_bytes = 256 * 1024;
        q.snapshot = Some(snapshot.clone());
        q.ack = Some(ack);
        let mut seen = Vec::new();
        let mut pages = 0;
        loop {
            let out = f.s.read_delegation_page(&q).expect("s").expect("page");
            pages += 1;
            assert!(
                transport_cost(&out.page) <= OUTPUT_BUDGET,
                "page {pages} is over budget"
            );
            assert_eq!(out.page["snapshot"], snapshot, "the snapshot is always in");
            let got = seqs(&out.page);
            assert!(!got.is_empty() || !out.truncated);
            seen.extend(got);
            if !out.truncated {
                break;
            }
            q.after = Some(next_cursor(&out.page));
            assert!(pages < 100);
        }
        assert!(pages > 1, "the budget cut the stream into pages");
        // Every message seq, once, in order (the spawn's audit event is an event unit).
        let messages: Vec<u64> = seen.iter().copied().filter(|s| sent.contains(s)).collect();
        assert_eq!(messages, sent);
        let mut sorted = seen.clone();
        sorted.dedup();
        assert_eq!(sorted, seen, "no seq twice");
    }

    #[test]
    fn a_message_seq_is_one_message_unit_never_also_an_event() {
        let f = fx();
        let child = spawn(&f.s, &f.root.worker, "k1").worker.expect("w");
        let op = new_op(send(
            &f.s,
            &f.root.worker,
            child.as_str(),
            "instruction",
            "go",
            "s1",
        ));
        let page =
            f.s.read_delegation_page(&query(
                &f.root.worker,
                &f.root.worker,
                vec![f.root.worker.clone(), child],
                None,
            ))
            .expect("s")
            .expect("page")
            .page;
        let events: Vec<u64> = page["events"]
            .as_array()
            .expect("e")
            .iter()
            .filter_map(|e| e["seq"].as_u64())
            .collect();
        let messages: Vec<u64> = page["messages"]
            .as_array()
            .expect("m")
            .iter()
            .filter_map(|e| e["seq"].as_u64())
            .collect();
        assert_eq!(messages, vec![u64_of(op.seq)]);
        assert!(!events.contains(&u64_of(op.seq)));
        assert_eq!(page["messages"][0]["text"], json!("go"));
    }

    // ---- revocation, deletion, native import ----

    #[test]
    fn a_close_revokes_the_subtree_and_cancels_queued_sends() {
        let f = fx();
        let child = spawn(&f.s, &f.root.worker, "k1").worker.expect("w");
        let grandchild = spawn(&f.s, &child, "k2").worker.expect("w");
        let queued = new_op(send(
            &f.s,
            &f.root.worker,
            child.as_str(),
            "instruction",
            "later",
            "s1",
        ));
        let report = new_op(send(&f.s, &child, "parent", "report", "data", "r1"));
        let r =
            f.s.revoke_delegation(&f.root.worker, &RevocationEvent::Close(child.clone()))
                .expect("revoke");
        assert_eq!(r.authority_epoch, 1);
        assert_eq!(r.closed, vec![child.clone(), grandchild.clone()]);
        assert!(r.cancelled.contains(&queued.message.expect("m")));
        assert!(
            !r.cancelled.contains(&report.message.expect("m")),
            "child→parent data stays"
        );
        assert!(r.effect.kill_tokens.contains(&child));
        // Closed workers refuse sends; closing again is worker_closed.
        let s2 = send(
            &f.s,
            &f.root.worker,
            child.as_str(),
            "instruction",
            "x",
            "s2",
        );
        assert_eq!(s2.err().map(|e| e.code), Some(ErrorCode::WorkerClosed));
        // A child cannot close its ancestor.
        let up = accept(
            &f.s,
            &grandchild,
            req(
                ToolName::CrossAgentClose,
                json!({"worker_id": f.root.worker.as_str(), "idempotency_key": "c1"}),
            ),
            Resolution::default(),
            AcceptPlan::Close,
        );
        assert!(up.is_err());
    }

    #[test]
    fn deleting_a_thread_with_live_descendants_is_refused_until_closed_and_revoked() {
        let f = fx();
        let op = spawn(&f.s, &f.root.worker, "k1");
        let child = op.worker.clone().expect("w");
        f.s.reserve_delegation_dispatch(&op.operation)
            .expect("s")
            .expect("reserved");
        f.s.advance_delegation_run(op.run.as_ref().expect("r"), RunState::Running, None)
            .expect("running");
        let grandchild = spawn(&f.s, &child, "k2").worker.expect("w");
        new_op(send(&f.s, &child, "parent", "report", "data", "r1"));
        let child_thread =
            f.s.delegation_worker(child.as_str())
                .expect("q")
                .expect("row")
                .backing_thread_id
                .expect("t");
        let grand_thread =
            f.s.delegation_worker(grandchild.as_str())
                .expect("q")
                .expect("row")
                .backing_thread_id
                .expect("t");
        f.s.record_child_native_session(&grandchild, Driver::Codex, "gpt", "native-grand")
            .expect("native");
        // Live descendants: both deletions are refused and nothing changes.
        assert!(f.s.delete_thread(&f.root_thread).is_err());
        assert!(f.s.delete_thread(&child_thread).is_err());
        assert_eq!(
            f.s.delegation_workers_of_root(&f.root.root)
                .expect("q")
                .len(),
            3
        );
        // Delete the child's subtree first.
        let r =
            f.s.close_and_revoke_for_delete(&child_thread)
                .expect("s")
                .expect("revoked");
        assert_eq!(r.closed, {
            let mut v = vec![child, grandchild];
            v.sort();
            v
        });
        let run =
            f.s.delegation_run(op.run.expect("r").as_str())
                .expect("q")
                .expect("row");
        assert_eq!(run.state, "interrupted");
        f.s.delete_thread(&child_thread).expect("deleted");
        assert!(f.s.thread_summary(&child_thread).expect("q").is_none());
        assert!(
            f.s.thread_summary(&grand_thread).expect("q").is_none(),
            "its hidden subtree goes too"
        );
        assert!(
            f.s.native_dismissed("codex", "native-grand").expect("q"),
            "never imported back"
        );
        assert_eq!(
            f.s.delegation_workers_of_root(&f.root.root)
                .expect("q")
                .len(),
            1
        );
        // The root: no live descendant is left, so it deletes, with its root row.
        let other = spawn(&f.s, &f.root.worker, "k3").worker.expect("w");
        assert!(f.s.delete_thread(&f.root_thread).is_err());
        f.s.close_and_revoke_for_delete(&f.root_thread)
            .expect("s")
            .expect("revoked");
        let _ = other;
        f.s.delete_thread(&f.root_thread).expect("deleted");
        assert!(f.s.delegation_root(&f.root.root).expect("q").is_none());
        assert!(
            f.s.list_threads(true).expect("list").is_empty(),
            "no hidden thread surfaced"
        );
        let fk: i64 =
            f.s.conn
                .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
                    r.get(0)
                })
                .expect("fk check");
        assert_eq!(fk, 0);
    }

    #[test]
    fn the_native_import_skips_a_childs_session() {
        let f = fx();
        let child = spawn(&f.s, &f.root.worker, "k1").worker.expect("w");
        let thread =
            f.s.delegation_worker(child.as_str())
                .expect("q")
                .expect("row")
                .backing_thread_id
                .expect("t");
        let pt =
            f.s.record_child_native_session(&child, Driver::Codex, "gpt", "child-native")
                .expect("native");
        // Idempotent.
        assert_eq!(
            f.s.record_child_native_session(&child, Driver::Codex, "gpt", "child-native")
                .expect("again"),
            pt
        );
        // The import's own test: a session some thread holds is skipped (link_recent_sessions).
        assert_eq!(
            f.s.thread_with_native_id("codex", "child-native")
                .expect("q"),
            Some(thread.clone())
        );
        assert_eq!(f.s.active_provider_thread(&thread).expect("q"), Some(pt));
        let ids: Vec<String> =
            f.s.list_threads(true)
                .expect("l")
                .into_iter()
                .map(|t| t.id)
                .collect();
        assert_eq!(ids, vec![f.root_thread.clone()]);
        // A root worker has no backing thread to hold one.
        assert!(f
            .s
            .record_child_native_session(&f.root.worker, Driver::Claude, "opus", "x")
            .is_err());
    }

    /// A resume of a child's native session never surfaces its hidden backing thread: it is
    /// refused, and no visible duplicate is made.
    #[test]
    fn resuming_a_childs_native_session_is_refused() {
        let f = fx();
        let child = spawn(&f.s, &f.root.worker, "k1").worker.expect("w");
        let backing =
            f.s.delegation_worker(child.as_str())
                .expect("q")
                .expect("row")
                .backing_thread_id
                .expect("t");
        // Created through the one creation helper, without a provider: none until prepared.
        assert!(f.s.provider_threads(&backing).expect("q").is_empty());
        f.s.record_child_native_session(&child, Driver::Codex, "default", "child-native")
            .expect("native");
        let id = f.s.new_id().expect("id");
        let record = super::super::ThreadRecord {
            provider: Some(super::super::ProviderRecord {
                id: None,
                driver: "codex",
                model: None,
                native_id: Some("child-native"),
            }),
            ..super::super::ThreadRecord::new(&id, "/w")
        };
        assert_eq!(
            f.s.create_native_thread(&record, "codex", "child-native")
                .expect("checked"),
            super::super::NativeThread::Supervised
        );
        assert!(
            f.s.thread_summary(&id).expect("q").is_none(),
            "nothing made"
        );
    }

    /// A deleted root takes its descendants' per-thread metadata with their hidden threads.
    #[test]
    fn deleting_a_root_removes_its_descendants_thread_metadata() {
        let f = fx();
        let child = spawn(&f.s, &f.root.worker, "k1").worker.expect("w");
        let backing =
            f.s.delegation_worker(child.as_str())
                .expect("q")
                .expect("row")
                .backing_thread_id
                .expect("t");
        for t in [&f.root_thread, &backing] {
            f.s.set_thread_profile(t, Some("profile-1"))
                .expect("profile");
            f.s.set_meta(&super::super::thread_worktree_key(t), "{}")
                .expect("worktree");
            f.s.set_pending_prompt(t, "unsent").expect("prompt");
        }
        f.s.close_and_revoke_for_delete(&f.root_thread)
            .expect("s")
            .expect("revoked");
        f.s.delete_thread(&f.root_thread).expect("deleted");
        for t in [&f.root_thread, &backing] {
            for key in super::super::thread_meta_keys(t) {
                assert_eq!(f.s.meta(&key).expect("q"), None, "{key} left behind");
            }
        }
    }

    /// A reply chain between the root and `child`, longer than SQLite's limit on nested
    /// foreign-key actions (1000): deleting it must never depend on a cascade per link.
    fn long_reply_chain(f: &Fx, child: &WorkerId) {
        let mut prev: Option<String> = None;
        for i in 0..1100 {
            let id = format!("m_chain{i:06}");
            let (from, to) = if i % 2 == 0 {
                (f.root.worker.as_str(), child.as_str())
            } else {
                (child.as_str(), f.root.worker.as_str())
            };
            f.s.conn
                .execute(
                    "INSERT INTO delegation_messages (id, root_id, sender_worker_id,
                         recipient_worker_id, kind, reply_to, body, delivery_policy,
                         delivery_state, queued_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 'reply', ?5, 'r', 'next_turn', 'queued', 1, 1)",
                    params![id, f.root.root, from, to, prev],
                )
                .expect("reply");
            prev = Some(id);
        }
    }

    #[test]
    fn a_root_with_a_reply_chain_past_the_cascade_limit_is_deleted() {
        let f = fx();
        let child = spawn(&f.s, &f.root.worker, "k1").worker.expect("w");
        long_reply_chain(&f, &child);
        f.s.close_and_revoke_for_delete(&f.root_thread)
            .expect("s")
            .expect("revoked");
        f.s.delete_thread(&f.root_thread).expect("deleted");
        let left: i64 =
            f.s.conn
                .query_row("SELECT COUNT(*) FROM delegation_messages", [], |r| r.get(0))
                .expect("count");
        assert_eq!(left, 0);
    }

    /// Deleting a delegation root folds its own turns and its workers' (their hidden threads go
    /// with it) into the spending ledger: the workers' under the root's folder, marked delegated,
    /// with their own profile.
    #[test]
    fn a_deleted_root_keeps_its_workers_cost_under_its_folder() {
        use agent_core::event::{Envelope, Event, TurnState};
        let f = fx();
        // No writer starts on this store: mark where trusted costs begin, as one would.
        f.s.ensure_spend_cost_marker().expect("marker");
        let child = spawn(&f.s, &f.root.worker, "k1").worker.expect("w");
        let backing =
            f.s.delegation_worker(child.as_str())
                .expect("q")
                .expect("row")
                .backing_thread_id
                .expect("t");
        f.s.conn
            .execute(
                "UPDATE threads SET cwd = '/elsewhere' WHERE id = ?1",
                rusqlite::params![backing],
            )
            .expect("the worker in a folder of its own");
        let turn = |thread: &str, driver: &str, cost: f64| {
            let pt = f.s.add_provider_thread(thread, driver, "m").expect("pt");
            let env = Envelope::new(Event::TurnCompleted {
                state: TurnState::Completed,
                usage: None,
                cost_usd: Some(cost),
                error: None,
                model: None,
                billing: None,
            });
            f.s.append_event(thread, Some(&pt), &env).expect("turn");
        };
        turn(&f.root_thread, "claude", 1.0);
        turn(&backing, "codex", 0.25);
        let day = crate::store::local_day;
        let before = f.s.spend_rows(0, &day).expect("rows");
        f.s.close_and_revoke_for_delete(&f.root_thread)
            .expect("s")
            .expect("revoked");
        f.s.delete_thread(&f.root_thread).expect("deleted");
        let after = f.s.spend_rows(0, &day).expect("rows");
        let costs = |d: &crate::store::SpendData| {
            let mut c: Vec<(String, String, bool, f64)> = d
                .rows
                .iter()
                .map(|r| {
                    (
                        r.folder.clone(),
                        r.profile_id.clone(),
                        r.delegated,
                        r.cost_usd,
                    )
                })
                .collect();
            c.sort_by(|a, b| a.3.total_cmp(&b.3));
            c
        };
        let expected = vec![
            ("/w".to_owned(), "codex-default".to_owned(), true, 0.25),
            ("/w".to_owned(), String::new(), false, 1.0),
        ];
        assert_eq!(
            costs(&before),
            expected,
            "live, the worker counts under its root"
        );
        assert_eq!(costs(&after), expected, "and still does once deleted");
        let live: i64 =
            f.s.conn
                .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
                .expect("count");
        assert_eq!(live, 0, "no turn is counted twice");
    }

    #[test]
    fn a_child_with_a_reply_chain_past_the_cascade_limit_is_deleted() {
        let f = fx();
        let child = spawn(&f.s, &f.root.worker, "k1").worker.expect("w");
        let backing =
            f.s.delegation_worker(child.as_str())
                .expect("q")
                .expect("row")
                .backing_thread_id
                .expect("t");
        long_reply_chain(&f, &child);
        f.s.close_and_revoke_for_delete(&backing)
            .expect("s")
            .expect("revoked");
        f.s.delete_thread(&backing).expect("deleted");
        let left: i64 =
            f.s.conn
                .query_row("SELECT COUNT(*) FROM delegation_messages", [], |r| r.get(0))
                .expect("count");
        assert_eq!(left, 0, "every message of the chain names the child");
        assert!(f
            .s
            .delegation_worker(f.root.worker.as_str())
            .expect("q")
            .is_some());
    }

    #[test]
    fn spawns_are_never_refused_for_their_number_or_depth() {
        let f = fx();
        let try_spawn = |key: &str, principal: &WorkerId| {
            f.s.accept_delegation(&Accept {
                principal: principal.clone(),
                request: spawn_req(key, "t"),
                resolution: Resolution::default(),
                plan: AcceptPlan::Spawn(spawn_plan()),
                warnings: Vec::new(),
                limits: Limits::default(),
                dispatching: HashSet::new(),
            })
            .expect("store")
        };
        // Many open runs under one root, every one still reserved.
        for i in 0..40 {
            new_op(try_spawn(&format!("wide{i}"), &f.root.worker))
                .worker
                .expect("spawned");
        }
        // A chain deeper than any earlier cap.
        let mut parent = f.root.worker.clone();
        for depth in 1..=6 {
            parent = new_op(try_spawn(&format!("deep{depth}"), &parent))
                .worker
                .expect("spawned");
            let row =
                f.s.delegation_worker(parent.as_str())
                    .expect("q")
                    .expect("row");
            assert_eq!(row.depth, depth);
        }
    }

    #[test]
    fn a_committed_but_unconfirmed_durable_accept_is_never_dispatched() {
        let f = fx();
        let Fx {
            _dir,
            path,
            s,
            root,
            ..
        } = f;
        drop(s);
        let writer = crate::store_writer::StoreWriter::spawn(&path).expect("writer");
        writer
            .call("inject", |s| s.fail_sync_switch_after(1))
            .recv()
            .expect("armed");
        let answer = writer
            .delegation_accept(Accept {
                principal: root.worker.clone(),
                request: spawn_req("k1", "t"),
                resolution: Resolution::default(),
                plan: AcceptPlan::Spawn(spawn_plan()),
                warnings: Vec::new(),
                limits: Limits::default(),
                dispatching: HashSet::new(),
            })
            .recv();
        let outcome = DurableOutcome::from_answer(answer);
        assert!(
            matches!(outcome, DurableOutcome::CommittedUnconfirmed(_)),
            "{outcome:?}"
        );
        assert!(!outcome.may_dispatch());
        // The rows are stored; a same-key retry replays it, and the operation is still only
        // accepted (nothing dispatched it).
        let reader = open(&path);
        let row = reader
            .delegation_operation_by_key(root.worker.as_str(), "spawn", "k1")
            .expect("q")
            .expect("stored");
        assert_eq!(row.dispatch_state, "accepted");
        let replay = writer
            .delegation_accept(Accept {
                principal: root.worker.clone(),
                request: spawn_req("k1", "t"),
                resolution: Resolution::default(),
                plan: AcceptPlan::Spawn(spawn_plan()),
                warnings: Vec::new(),
                limits: Limits::default(),
                dispatching: HashSet::new(),
            })
            .recv();
        assert!(matches!(
            DurableOutcome::from_answer(replay),
            DurableOutcome::Committed(Ok(Accepted::Replay(_)))
        ));
        // A refused switch to FULL: nothing stored.
        writer
            .call("inject", |s| s.fail_sync_switch_after(0))
            .recv()
            .expect("armed");
        let refused = writer
            .delegation_accept(Accept {
                principal: root.worker.clone(),
                request: spawn_req("k2", "t"),
                resolution: Resolution::default(),
                plan: AcceptPlan::Spawn(spawn_plan()),
                warnings: Vec::new(),
                limits: Limits::default(),
                dispatching: HashSet::new(),
            })
            .recv();
        assert!(matches!(
            DurableOutcome::from_answer(refused),
            DurableOutcome::Refused(_)
        ));
        assert!(reader
            .delegation_operation_by_key(root.worker.as_str(), "spawn", "k2")
            .expect("q")
            .is_none());
        let _ = writer.shutdown(Duration::from_secs(10));
    }

    // ---- review round 1: cross-root ownership, scrubbed errors, bounded mailbox reads ----

    /// A second root in the same store, with one spawned child.
    fn second_root(s: &Store) -> (RootHandle, String, AcceptedOp) {
        let thread = s.create_thread("/v", Some("other root")).expect("thread");
        let root = s
            .create_delegation_root(&NewRoot {
                thread: thread.clone(),
                driver: Driver::Codex,
                profile_id: ProfileId::parse("codex-default").expect("profile"),
                name: "other".into(),
                policy_json: "{}".into(),
            })
            .expect("root");
        let child = spawn(s, &root.worker, "other-k1");
        (root, thread, child)
    }

    fn epochs(s: &Store, root: &str) -> (i64, i64) {
        let r = s.delegation_root(root).expect("q").expect("row");
        (r.authority_epoch, r.stream_epoch)
    }

    #[test]
    fn a_revocation_never_touches_a_worker_of_another_root() {
        let f = fx();
        spawn(&f.s, &f.root.worker, "k1");
        let (b, _, b_child) = second_root(&f.s);
        let foreign = b_child.worker.clone().expect("w");
        for event in [
            RevocationEvent::Close(foreign.clone()),
            RevocationEvent::GenerationExited(foreign.clone()),
        ] {
            let r = f.s.revoke_delegation(&f.root.worker, &event);
            assert!(r.is_err(), "{event:?}: {r:?}");
        }
        // Nothing moved in either root.
        assert_eq!(epochs(&f.s, &f.root.root), (0, 0));
        assert_eq!(epochs(&f.s, &b.root), (0, 0));
        let w =
            f.s.delegation_worker(foreign.as_str())
                .expect("q")
                .expect("row");
        assert_eq!(w.state, "starting");
        assert_eq!(op_state(&f.s, &b_child.operation), "accepted");
        // Its own root may close it.
        let r =
            f.s.revoke_delegation(&b.worker, &RevocationEvent::Close(foreign.clone()))
                .expect("own root");
        assert_eq!(r.closed, vec![foreign]);
    }

    #[test]
    fn a_publication_or_relink_never_reaches_another_roots_runs_workers_or_threads() {
        let f = fx();
        let a_child = spawn(&f.s, &f.root.worker, "k1");
        let a_worker = a_child.worker.clone().expect("w");
        let a_run = a_child.run.expect("r");
        let (b, b_thread, b_child) = second_root(&f.s);
        let b_worker = b_child.worker.clone().expect("w");
        let b_run = b_child.run.expect("r");
        let b_pt =
            f.s.add_provider_thread(&b_thread, "codex", "gpt")
                .expect("pt");
        let a_pt =
            f.s.add_provider_thread(&f.root_thread, "claude", "opus")
                .expect("pt");
        let events_before: i64 =
            f.s.conn
                .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
                .expect("count");
        let base = || child_event(&f.root_thread, &f.root.worker, "x");
        let alias = |pt: &str, worker: &WorkerId| NewAlias {
            provider_thread: pt.to_owned(),
            process_generation: 1,
            native_worker_id: "agent-1".into(),
            worker: worker.clone(),
        };
        let mut cases: Vec<(&str, PublishEvent)> = Vec::new();
        let mut e = base();
        e.run_states = vec![(b_run.clone(), RunState::Running)];
        cases.push(("a run of another root", e));
        let mut e = base();
        e.aliases = vec![alias(&a_pt, &b_worker)];
        cases.push(("an alias to another root's worker", e));
        let mut e = base();
        e.aliases = vec![alias(&b_pt, &a_worker)];
        cases.push(("an alias on another root's provider thread", e));
        let mut e = base();
        e.links[0].run = Some(b_run.clone());
        cases.push(("a link to another root's run", e));
        let mut e = base();
        e.links[0].run = Some(a_run.clone());
        cases.push(("a link to another worker's run", e));
        let mut e = base();
        e.provider_thread = Some(b_pt.clone());
        cases.push(("another root's provider thread", e));
        let mut e = base();
        e.worker_states = vec![(b_worker.clone(), WorkerState::Closed, None)];
        cases.push(("another root's worker state", e));
        for (what, e) in cases {
            assert!(f.s.publish_delegation_event(&e).is_err(), "{what}");
        }
        let events_after: i64 =
            f.s.conn
                .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
                .expect("count");
        assert_eq!(events_after, events_before, "no refused event was stored");
        let run = f.s.delegation_run(b_run.as_str()).expect("q").expect("row");
        assert_eq!(run.state, "reserved");
        assert_eq!(
            f.s.delegation_native_alias(&b_pt, 1, "agent-1").expect("q"),
            None
        );
        assert_eq!(
            f.s.delegation_native_alias(&a_pt, 1, "agent-1").expect("q"),
            None
        );

        // Relink: a foreign alias, a foreign run or another root's event is refused, and the
        // stream epoch does not move.
        let b_event =
            f.s.publish_delegation_event(&child_event(&b_thread, &b.worker, "b"))
                .expect("b event");
        let link = |run: Option<RunId>| LinkSpec {
            process_generation: 0,
            worker: a_worker.clone(),
            run,
            category: EventCategory::Activity,
            invocation: None,
        };
        let a_event =
            f.s.publish_delegation_event(&child_event(&f.root_thread, &f.root.worker, "a"))
                .expect("a event");
        let refused = [
            f.s.relink_delegation_history(&f.root.worker, &[], &[alias(&a_pt, &b_worker)]),
            f.s.relink_delegation_history(&f.root.worker, &[], &[alias(&b_pt, &a_worker)]),
            f.s.relink_delegation_history(&f.root.worker, &[(a_event.seq, link(Some(b_run)))], &[]),
            f.s.relink_delegation_history(&f.root.worker, &[(b_event.seq, link(None))], &[]),
        ];
        for (i, r) in refused.iter().enumerate() {
            assert!(r.is_err(), "relink case {i}: {r:?}");
        }
        assert_eq!(epochs(&f.s, &f.root.root).1, 0);
        assert!(f.s.delegation_event_links(b_event.seq).expect("q").len() == 1);
        // The legitimate relink still works.
        f.s.relink_delegation_history(
            &f.root.worker,
            &[(a_event.seq, link(Some(a_run)))],
            &[alias(&a_pt, &a_worker)],
        )
        .expect("own relink");
    }

    #[test]
    fn a_stored_failure_is_scrubbed_through_its_nested_details() {
        let f = fx();
        let op = spawn(&f.s, &f.root.worker, "k1");
        f.s.reserve_delegation_dispatch(&op.operation)
            .expect("s")
            .expect("reserved");
        let token = format!("ghp_{}", "q".repeat(36));
        let failure = ToolError::new(
            ErrorCode::ProviderUnavailable,
            format!("refused with {token}"),
        )
        .with_detail(
            "nested",
            json!({"deep": [format!("Bearer {token}"), {"password": "hunter2-hunter2"}],
                   "note": format!("key={token}")}),
        );
        f.s.record_delegation_dispatch(&op.operation, &DispatchFact::Failed(failure))
            .expect("failed");
        let stored =
            f.s.delegation_operation(op.operation.as_str())
                .expect("q")
                .expect("row")
                .error_json
                .expect("error");
        for secret in [token.as_str(), "qqqqqqqqqqqq", "hunter2-hunter2"] {
            assert!(!stored.contains(secret), "{secret} in {stored}");
        }
        let again = accept(
            &f.s,
            &f.root.worker,
            spawn_req("k1", "review the parser"),
            Resolution::default(),
            AcceptPlan::Spawn(spawn_plan()),
        );
        let Ok(Accepted::Replay(ReplayOutcome::Error(e))) = again else {
            panic!("{again:?}")
        };
        assert_eq!(
            e.code,
            ErrorCode::ProviderUnavailable,
            "the code is kept exactly"
        );
        let replayed = serde_json::to_string(&e).expect("json");
        assert!(!replayed.contains(&token), "{replayed}");
        assert!(!replayed.contains("hunter2-hunter2"), "{replayed}");
    }

    #[test]
    fn a_mailbox_read_never_scans_unrelated_message_history() {
        let f = fx();
        let a = spawn(&f.s, &f.root.worker, "k1").worker.expect("w");
        let b = spawn(&f.s, &f.root.worker, "k2").worker.expect("w");
        // A long history between the root and B that is none of A's business.
        for i in 0..300 {
            new_op(send(
                &f.s,
                &f.root.worker,
                b.as_str(),
                "instruction",
                "work",
                &format!("s{i}"),
            ));
            new_op(send(&f.s, &b, "parent", "report", "done", &format!("r{i}")));
        }
        let mut q = query(&f.root.worker, &a, vec![a.clone()], None);
        q.max_events = 10;
        PAGE_ROWS.with(|c| c.set(0));
        let page = f.s.read_delegation_page(&q).expect("s").expect("page");
        let rows = PAGE_ROWS.with(std::cell::Cell::get);
        assert!(rows <= 11, "examined {rows} rows");
        assert!(seqs(&page.page).len() <= 1, "only A's own spawn event");
        // The root's own mailbox is still bounded by the page, not the history.
        let mut q = query(&f.root.worker, &f.root.worker, vec![], None);
        q.max_events = 10;
        PAGE_ROWS.with(|c| c.set(0));
        let page = f.s.read_delegation_page(&q).expect("s").expect("page");
        assert_eq!(PAGE_ROWS.with(std::cell::Cell::get), 11);
        assert!(page.truncated);
        assert_eq!(page.page["messages"].as_array().expect("m").len(), 10);
        assert!(page.page["messages"]
            .as_array()
            .expect("m")
            .iter()
            .all(|m| m["to"] == json!(f.root.worker.as_str())));
        // Each source walks its index in seq order: no full scan, and no sort before the limit.
        for sql in [PAGE_SCOPE_SQL, PAGE_MAILBOX_SQL] {
            let mut stmt =
                f.s.conn
                    .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                    .expect("plan");
            let plan: Vec<String> = stmt
                .query_map(params![a.as_str(), 0, f.root.root, 11], |r| {
                    r.get::<_, String>(3)
                })
                .expect("q")
                .collect::<rusqlite::Result<_>>()
                .expect("rows");
            assert!(
                plan.iter()
                    .any(|l| l.starts_with("SEARCH") && l.contains("INDEX")),
                "{plan:?}"
            );
            assert!(
                !plan.iter().any(|l| l.contains("TEMP B-TREE")),
                "sorted before the limit: {plan:?}"
            );
        }
    }

    // ---- review round 2: completion and delivery ownership, recipient-selective mailbox ----

    #[test]
    fn a_completion_never_ends_another_roots_run() {
        let f = fx();
        let a = spawn(&f.s, &f.root.worker, "k1");
        let a_worker = a.worker.clone().expect("w");
        let (_b, _b_thread, b_child) = second_root(&f.s);
        let (b_worker, b_run) = (b_child.worker.clone().expect("w"), b_child.run.expect("r"));
        let count =
            |sql: &str| -> i64 { f.s.conn.query_row(sql, [], |r| r.get(0)).expect("count") };
        let events = count("SELECT COUNT(*) FROM events");
        let messages = count("SELECT COUNT(*) FROM delegation_messages");
        // B's run with an otherwise valid event of A (linked to A's child, in A's root thread).
        let completion = |run: RunId, links: Vec<LinkSpec>| Completion {
            run,
            state: RunState::Completed,
            worker_state: WorkerState::Waiting,
            reason: None,
            usage_json: None,
            result: vec!["done".into()],
            dispatch_failure: None,
            event: PublishEvent {
                thread: f.root_thread.clone(),
                provider_thread: None,
                envelope: Envelope::new(Event::Notice { text: "end".into() }),
                links,
                worker_states: Vec::new(),
                run_states: Vec::new(),
                aliases: Vec::new(),
            },
        };
        let a_link = LinkSpec {
            process_generation: 0,
            worker: a_worker.clone(),
            run: None,
            category: EventCategory::Result,
            invocation: None,
        };
        assert!(f
            .s
            .complete_delegation_run(&completion(b_run.clone(), vec![a_link]))
            .is_err());
        // A's own run with an event that does not name A's worker is refused too.
        let root_link = LinkSpec {
            process_generation: 0,
            worker: f.root.worker.clone(),
            run: None,
            category: EventCategory::Result,
            invocation: None,
        };
        assert!(f
            .s
            .complete_delegation_run(&completion(a.run.clone().expect("r"), vec![root_link]))
            .is_err());
        // Both roots are left exactly as they were.
        assert_eq!(count("SELECT COUNT(*) FROM events"), events);
        assert_eq!(count("SELECT COUNT(*) FROM delegation_messages"), messages);
        assert_eq!(
            f.s.delegation_run(b_run.as_str())
                .expect("q")
                .expect("r")
                .state,
            "reserved"
        );
        assert_eq!(
            f.s.delegation_worker(b_worker.as_str())
                .expect("q")
                .expect("w")
                .state,
            "starting"
        );
        let a_run =
            f.s.delegation_run(a.run.expect("r").as_str())
                .expect("q")
                .expect("r");
        assert_eq!(a_run.state, "reserved");
        assert_eq!(
            f.s.delegation_worker(a_worker.as_str())
                .expect("q")
                .expect("w")
                .state,
            "starting"
        );
    }

    #[test]
    fn a_delivery_fact_only_names_a_run_of_the_messages_recipient() {
        let f = fx();
        let a = spawn(&f.s, &f.root.worker, "k1");
        let a_worker = a.worker.clone().expect("w");
        let sibling = spawn(&f.s, &f.root.worker, "k2");
        let (_b, _bt, b_child) = second_root(&f.s);
        let sent = new_op(send(
            &f.s,
            &f.root.worker,
            a_worker.as_str(),
            "instruction",
            "go",
            "s1",
        ));
        let m = sent.message.clone().expect("m");
        f.s.reserve_delegation_dispatch(&sent.operation)
            .expect("s")
            .expect("reserved");
        f.s.record_delegation_dispatch(&sent.operation, &DispatchFact::Submitted)
            .expect("sub");
        for (what, run, to) in [
            (
                "another root's run",
                b_child.run.clone().expect("r"),
                DeliveryState::Misdelivered,
            ),
            (
                "another root's run",
                b_child.run.expect("r"),
                DeliveryState::ProviderConfirmed,
            ),
            (
                "a sibling's run",
                sibling.run.clone().expect("r"),
                DeliveryState::Misdelivered,
            ),
            (
                "a sibling's run",
                sibling.run.expect("r"),
                DeliveryState::ProviderConfirmed,
            ),
        ] {
            assert!(
                f.s.record_delegation_delivery(&m, to, Some(&run)).is_err(),
                "{what} {to:?}"
            );
        }
        let row = f.s.delegation_message(m.as_str()).expect("q").expect("row");
        assert_eq!(
            (row.delivery_state.as_str(), row.recipient_run_id),
            ("submitted", None)
        );
        // The recipient's own run is accepted.
        f.s.record_delegation_delivery(&m, DeliveryState::ProviderConfirmed, a.run.as_ref())
            .expect("its own run");
    }

    /// VM steps (SQLITE_STMTSTATUS_VM_STEP, the counter `sqlite3_progress_handler` ticks on)
    /// and full-scan steps of one page's candidate read (`page_seqs`), run to completion.
    fn page_cost(
        s: &Store,
        root: &str,
        caller: &WorkerId,
        scope: &[&str],
        mailbox: bool,
        limit: i64,
    ) -> (i32, i32) {
        PAGE_COST.with(|c| c.set((0, 0)));
        s.page_seqs(root, 0, scope, mailbox.then_some(caller.as_str()), limit)
            .expect("page seqs");
        PAGE_COST.with(std::cell::Cell::get)
    }

    #[test]
    fn a_scoped_read_does_work_independent_of_the_workers_history() {
        let f = fx();
        let a = spawn(&f.s, &f.root.worker, "k1").worker.expect("w");
        let links = |w: &WorkerId| -> i64 {
            f.s.conn
                .query_row(
                    "SELECT COUNT(*) FROM delegation_event_links WHERE worker_id = ?1",
                    params![w.as_str()],
                    |r| r.get(0),
                )
                .expect("count")
        };
        for i in 0..10 {
            new_op(send(&f.s, &a, "parent", "report", "r", &format!("r{i}")));
        }
        let before = links(&a);
        let scope = [a.as_str()];
        let (small, small_scans) = page_cost(&f.s, &f.root.root, &a, &scope, false, 5);
        for i in 10..1010 {
            new_op(send(&f.s, &a, "parent", "report", "r", &format!("r{i}")));
        }
        assert!(links(&a) >= before + 1000, "the history grew");
        let (large, large_scans) = page_cost(&f.s, &f.root.root, &a, &scope, false, 5);
        assert_eq!((small_scans, large_scans), (0, 0), "no full scan");
        assert!(
            large <= small + 8,
            "VM steps grew with the worker's history: {small} -> {large}"
        );
    }

    #[test]
    fn a_mailbox_read_does_work_independent_of_outgoing_history() {
        let f = fx();
        let a = spawn(&f.s, &f.root.worker, "k1").worker.expect("w");
        // A's history is outgoing only: it has sent reports, never received anything.
        for i in 0..10 {
            new_op(send(&f.s, &a, "parent", "report", "r", &format!("r{i}")));
        }
        let (small, small_scans) = page_cost(&f.s, &f.root.root, &a, &[], true, 101);
        for i in 10..1010 {
            new_op(send(&f.s, &a, "parent", "report", "r", &format!("r{i}")));
        }
        let (large, large_scans) = page_cost(&f.s, &f.root.root, &a, &[], true, 101);
        assert_eq!((small_scans, large_scans), (0, 0), "no full scan");
        assert!(
            large <= small + 8,
            "VM steps grew with outgoing history: {small} -> {large}"
        );
        // The page itself is empty and cheap.
        let mut q = query(&f.root.worker, &a, vec![], None);
        q.max_events = 10;
        let page = f.s.read_delegation_page(&q).expect("s").expect("page");
        assert!(seqs(&page.page).is_empty());
        // The root, the recipient of all 1010, still gets them through the same index.
        let (_, root_scans) = page_cost(&f.s, &f.root.root, &f.root.worker, &[], true, 101);
        assert_eq!(root_scans, 0);
        let mut q = query(&f.root.worker, &f.root.worker, vec![], None);
        q.max_events = 10;
        let page = f.s.read_delegation_page(&q).expect("s").expect("page");
        assert_eq!(page.page["messages"].as_array().expect("m").len(), 10);
        assert!(page.truncated);
    }

    #[test]
    fn a_cancel_binds_only_runs_of_its_targets_subtree_and_a_hidden_thread_is_never_a_root() {
        let f = fx();
        let a = spawn(&f.s, &f.root.worker, "k1");
        let a_worker = a.worker.clone().expect("w");
        let sibling = spawn(&f.s, &f.root.worker, "k2");
        let (_b, _bt, b_child) = second_root(&f.s);
        let cancel = |key: &str, bound: Vec<RunId>| {
            accept(
                &f.s,
                &f.root.worker,
                req(
                    ToolName::CrossAgentCancel,
                    json!({"worker_id": a_worker.as_str(), "idempotency_key": key}),
                ),
                Resolution {
                    target: Some(a_worker.clone()),
                    bound_runs: bound,
                    base_commit: None,
                },
                AcceptPlan::Cancel,
            )
        };
        for (key, run) in [("c1", b_child.run), ("c2", sibling.run)] {
            let r = cancel(key, vec![run.expect("r")]);
            assert!(r.is_err(), "{key}: {r:?}");
        }
        let ok = new_op(cancel("c3", vec![a.run.expect("r")]));
        assert_eq!(ok.receipt["state"], json!("stopping"));
        // A child's hidden thread cannot be made a root.
        let hidden =
            f.s.delegation_worker(a_worker.as_str())
                .expect("q")
                .expect("row")
                .backing_thread_id
                .expect("t");
        let r = f.s.create_delegation_root(&NewRoot {
            thread: hidden,
            driver: Driver::Codex,
            profile_id: ProfileId::parse("codex-default").expect("p"),
            name: "x".into(),
            policy_json: "{}".into(),
        });
        assert!(r.is_err());
    }

    /// What a parent reads of a worker's activity, questions and forms.
    mod awareness_tests;
}
