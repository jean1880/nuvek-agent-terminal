use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use super::error::ErrorCode;
use super::ids::{MessageId, RunId, WorkerId};
use super::lifecycle::LifecycleError;
use super::route::DelegationCaps;
use super::wire::{Delivery, ThisRunSupport};
use crate::adapter::Driver;
use crate::event::{TurnState, WorkerState};

/// A message's kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    Instruction,
    Report,
    Question,
    Reply,
    Blocked,
    Failure,
}

impl MessageKind {
    pub const ALL: [MessageKind; 6] = [
        MessageKind::Instruction,
        MessageKind::Report,
        MessageKind::Question,
        MessageKind::Reply,
        MessageKind::Blocked,
        MessageKind::Failure,
    ];
}

/// Which way a message travels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    ParentToChild,
    ChildToParent,
    Peer,
}

/// Resolves the message direction between a sender and a recipient.
pub fn resolve_direction(
    sender: &str,
    sender_parent: Option<&str>,
    recipient: &str,
    recipient_parent: Option<&str>,
) -> Option<Direction> {
    if sender == recipient {
        return None;
    }
    if recipient_parent == Some(sender) || (sender_parent.is_none() && recipient_parent.is_some()) {
        Some(Direction::ParentToChild)
    } else if sender_parent == Some(recipient) {
        Some(Direction::ChildToParent)
    } else if recipient_parent.is_some() {
        Some(Direction::Peer)
    } else {
        None
    }
}

/// Returns whether a message kind is allowed in a direction.
pub fn kind_allowed(dir: Direction, kind: MessageKind) -> bool {
    match (dir, kind) {
        (_, MessageKind::Failure) => false,
        (Direction::ParentToChild, MessageKind::Instruction | MessageKind::Reply) => true,
        (
            Direction::ParentToChild,
            MessageKind::Report | MessageKind::Question | MessageKind::Blocked,
        ) => false,
        (
            Direction::ChildToParent,
            MessageKind::Report | MessageKind::Question | MessageKind::Reply | MessageKind::Blocked,
        ) => true,
        (Direction::ChildToParent, MessageKind::Instruction) => false,
        (
            Direction::Peer,
            MessageKind::Instruction
            | MessageKind::Report
            | MessageKind::Question
            | MessageKind::Reply,
        ) => true,
        (Direction::Peer, MessageKind::Blocked) => false,
    }
}

/// A message's delivery state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    Queued,
    QueuedNextTurn,
    DispatchReserved,
    Submitted,
    ProviderConfirmed,
    Misdelivered,
    Failed,
    Cancelled,
    #[serde(other)]
    Unknown,
}

impl DeliveryState {
    pub const ALL: [DeliveryState; 9] = [
        DeliveryState::Queued,
        DeliveryState::QueuedNextTurn,
        DeliveryState::DispatchReserved,
        DeliveryState::Submitted,
        DeliveryState::ProviderConfirmed,
        DeliveryState::Misdelivered,
        DeliveryState::Failed,
        DeliveryState::Cancelled,
        DeliveryState::Unknown,
    ];

    pub fn is_terminal(self) -> bool {
        match self {
            DeliveryState::ProviderConfirmed
            | DeliveryState::Misdelivered
            | DeliveryState::Failed
            | DeliveryState::Cancelled => true,
            DeliveryState::Queued
            | DeliveryState::QueuedNextTurn
            | DeliveryState::DispatchReserved
            | DeliveryState::Submitted
            | DeliveryState::Unknown => false,
        }
    }
}

/// One delivery transition. Nothing leaves a terminal state.
pub fn delivery_step(
    from: DeliveryState,
    to: DeliveryState,
) -> Result<DeliveryState, LifecycleError> {
    use DeliveryState as D;
    let ok = match from {
        D::Queued => matches!(
            to,
            D::QueuedNextTurn | D::DispatchReserved | D::Cancelled | D::Failed
        ),
        D::QueuedNextTurn => matches!(to, D::DispatchReserved | D::Cancelled | D::Failed),
        D::DispatchReserved => matches!(
            to,
            D::Submitted | D::ProviderConfirmed | D::QueuedNextTurn | D::Failed | D::Unknown
        ),
        D::Submitted => matches!(
            to,
            D::ProviderConfirmed | D::Misdelivered | D::Failed | D::Unknown
        ),
        D::ProviderConfirmed | D::Misdelivered | D::Failed | D::Cancelled | D::Unknown => false,
    };
    if ok {
        Ok(to)
    } else {
        Err(LifecycleError::Illegal {
            from: WorkerState::Unknown,
            input: "delivery_step",
        })
    }
}

/// What the supervisor knows about a send's recipient.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetRuntime {
    pub driver: Driver,
    pub live_input: bool,
    pub active_run: Option<RunId>,
    pub process_alive: bool,
    pub closed: bool,
    pub awaiting_result: bool,
}

/// How a send is delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryPlan {
    SteerNow(RunId),
    WriteLive { target: Option<RunId> },
    StartTurn,
    QueueNextTurn,
}

/// Plans how a message is delivered to a target run.
pub fn plan_delivery(
    t: &TargetRuntime,
    d: Delivery,
    expected: Option<&RunId>,
) -> Result<DeliveryPlan, ErrorCode> {
    if t.closed {
        return Err(ErrorCode::WorkerClosed);
    }
    let live = t.active_run.as_ref().filter(|_| t.process_alive);
    if let Some(e) = expected {
        if live != Some(e) {
            return Err(ErrorCode::StaleRun);
        }
    }
    let this_run = DelegationCaps::of(t.driver).this_run;
    match d {
        Delivery::ThisRun => {
            if this_run == ThisRunSupport::Unsupported {
                return Err(ErrorCode::UnsupportedDelivery);
            }
            let Some(run) = live else {
                return Err(ErrorCode::StaleRun);
            };
            match this_run {
                ThisRunSupport::Strict => Ok(DeliveryPlan::SteerNow(run.clone())),
                ThisRunSupport::BestEffort => Ok(DeliveryPlan::WriteLive {
                    target: Some(run.clone()),
                }),
                ThisRunSupport::Unsupported => Err(ErrorCode::UnsupportedDelivery),
            }
        }
        Delivery::NextTurn => Ok(idle_or_queue(t, live)),
        Delivery::Auto => match live {
            Some(run) if t.live_input => match this_run {
                ThisRunSupport::Strict => Ok(DeliveryPlan::SteerNow(run.clone())),
                ThisRunSupport::BestEffort => Ok(DeliveryPlan::WriteLive { target: None }),
                ThisRunSupport::Unsupported => Ok(DeliveryPlan::QueueNextTurn),
            },
            _ => Ok(idle_or_queue(t, live)),
        },
    }
}

fn idle_or_queue(t: &TargetRuntime, live: Option<&RunId>) -> DeliveryPlan {
    if live.is_some() || t.awaiting_result {
        DeliveryPlan::QueueNextTurn
    } else {
        DeliveryPlan::StartTurn
    }
}

/// Returns the delivery state after a refused steer.
pub fn on_steer_refused(d: Delivery) -> Result<DeliveryState, ErrorCode> {
    match d {
        Delivery::Auto | Delivery::NextTurn => Ok(DeliveryState::QueuedNextTurn),
        Delivery::ThisRun => Err(ErrorCode::StaleRun),
    }
}

/// Moves a refused steer's message back to wait for the next turn.
pub fn requeue_refused_steer(
    from: DeliveryState,
    policy: Delivery,
) -> Result<DeliveryState, LifecycleError> {
    match (from, on_steer_refused(policy)) {
        (
            DeliveryState::Submitted | DeliveryState::Unknown | DeliveryState::DispatchReserved,
            Ok(to),
        ) if policy == Delivery::Auto => Ok(to),
        _ => Err(LifecycleError::Illegal {
            from: WorkerState::Unknown,
            input: "requeue_refused_steer",
        }),
    }
}

/// Marks a steer as delivered when its answer comes late.
pub fn confirm_late_steer(from: DeliveryState) -> Result<DeliveryState, LifecycleError> {
    match from {
        DeliveryState::Unknown => Ok(DeliveryState::ProviderConfirmed),
        _ => Err(LifecycleError::Illegal {
            from: WorkerState::Unknown,
            input: "confirm_late_steer",
        }),
    }
}

pub const MAX_RESULT_PARTS: usize = 8;

/// A run's result split into the messages of its parent's mailbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultParts {
    pub parts: Vec<String>,
    pub omitted: usize,
}

/// Builds the header of part `i` of `n`.
fn part_header(i: usize, n: usize) -> String {
    format!("[part {i}/{n}]\n")
}

/// Builds the note the first part begins with.
fn omission_note(bytes: usize) -> String {
    format!("[… {bytes} earlier bytes of the result were cut; read the worker's transcript]\n")
}

/// Splits a run's result into mailbox messages, keeping its end.
pub fn result_parts(text: &str, cap: usize, already_cut: usize) -> ResultParts {
    if text.len() <= cap && already_cut == 0 {
        return ResultParts {
            parts: vec![text.to_owned()],
            omitted: 0,
        };
    }
    let room = cap.saturating_sub(part_header(MAX_RESULT_PARTS, MAX_RESULT_PARTS).len());
    let note = omission_note(text.len().saturating_add(already_cut)).len();
    let mut chunks: VecDeque<&str> = VecDeque::new();
    let mut rest = text;
    while !rest.is_empty() && chunks.len() < MAX_RESULT_PARTS {
        let take = crate::text::truncate_bytes(rest, room);
        if take.is_empty() {
            break;
        }
        chunks.push_back(take);
        rest = &rest[take.len()..];
    }
    let mut omitted = already_cut;
    if omitted > 0 || !rest.is_empty() {
        chunks.clear();
        rest = text;
        while !rest.is_empty() && chunks.len() < MAX_RESULT_PARTS {
            let take = crate::text::truncate_start_bytes(rest, room);
            if take.is_empty() {
                break;
            }
            chunks.push_front(take);
            rest = &rest[..rest.len() - take.len()];
        }
        omitted = omitted.saturating_add(rest.len());
        while let Some(first) = chunks.pop_front() {
            let keep = crate::text::truncate_start_bytes(first, room.saturating_sub(note));
            omitted += first.len() - keep.len();
            if !keep.is_empty() {
                chunks.push_front(keep);
                break;
            }
        }
    }
    let n = chunks.len().max(1);
    let note = if omitted > 0 {
        omission_note(omitted)
    } else {
        String::new()
    };
    let mut parts: Vec<String> = chunks
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let note = if i == 0 { note.as_str() } else { "" };
            format!("{}{note}{c}", part_header(i + 1, n))
        })
        .collect();
    if parts.is_empty() {
        parts.push(format!("{}{note}", part_header(1, 1)));
    }
    for part in &mut parts {
        let end = crate::text::truncate_bytes(part, cap).len();
        part.truncate(end);
    }
    ResultParts { parts, omitted }
}

const MAX_REPORT_REASON: usize = 1024;

/// Writes the report of a run's end: what it said last, and how it ended unless it completed.
pub fn run_report(state: TurnState, text: &str, reason: Option<&str>) -> String {
    let reason = reason.map(crate::redact::redact);
    let reason = reason
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(|r| crate::text::truncate_bytes(r, MAX_REPORT_REASON));
    let ended = match state {
        TurnState::Completed if !text.trim().is_empty() => return text.to_owned(),
        TurnState::Completed => "The run completed without a closing message",
        TurnState::Interrupted => "The run was interrupted before it finished",
        TurnState::Failed if reason.is_some_and(crate::quota::is_quota_exhausted) => {
            "The run stopped because its agent reached its usage limit"
        }
        TurnState::Failed => "The run failed",
    };
    let ended = match reason {
        Some(reason) => format!("[{ended}: {reason}]"),
        None => format!("[{ended}.]"),
    };
    if text.trim().is_empty() {
        ended
    } else {
        format!("{text}\n\n{ended}")
    }
}

pub const ECHO_QUEUE_CAP: usize = 256;

/// Hashes bytes with 128-bit FNV-1a.
pub(crate) fn fnv1a_128(bytes: &[u8]) -> u128 {
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut h = OFFSET;
    for &b in bytes {
        h ^= u128::from(b);
        h = h.wrapping_mul(PRIME);
    }
    h
}

/// A queue of written Claude lines waiting for their echoes.
#[derive(Debug, Clone, Default)]
pub struct EchoQueue {
    pending: VecDeque<(MessageId, Option<RunId>, u128, usize)>,
}

/// What an echo means for the front of the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EchoMatch {
    Confirmed {
        message: MessageId,
        run: RunId,
    },
    Misdelivered {
        message: MessageId,
        target: RunId,
        actual: RunId,
    },
    Mismatch {
        message: MessageId,
    },
    Unexpected,
}

impl EchoQueue {
    pub fn written(&mut self, m: MessageId, target: Option<RunId>, text: &str) {
        if self.pending.len() >= ECHO_QUEUE_CAP {
            self.pending.pop_front();
        }
        self.pending
            .push_back((m, target, fnv1a_128(text.as_bytes()), text.len()));
    }

    pub fn echoed(&mut self, text: &str, run: &RunId) -> EchoMatch {
        let Some((message, target, digest, len)) = self.pending.pop_front() else {
            return EchoMatch::Unexpected;
        };
        if len != text.len() || digest != fnv1a_128(text.as_bytes()) {
            return EchoMatch::Mismatch { message };
        }
        match target {
            Some(t) if &t != run => EchoMatch::Misdelivered {
                message,
                target: t,
                actual: run.clone(),
            },
            _ => EchoMatch::Confirmed {
                message,
                run: run.clone(),
            },
        }
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

/// Returns whether the caller may acknowledge a message for the recipient.
pub fn ack_eligible(
    recipient: &WorkerId,
    caller: &WorkerId,
    presented: bool,
    acknowledged: bool,
) -> Result<bool, ErrorCode> {
    if recipient != caller {
        return Err(ErrorCode::NotFound);
    }
    if acknowledged {
        return Ok(false);
    }
    if !presented {
        return Err(ErrorCode::InvalidArgument);
    }
    Ok(true)
}

/// The budget of automatic root continuations for a task.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContinuationBudget {
    pub used: u8,
    pub reserved: bool,
}

impl ContinuationBudget {
    pub const MAX: u8 = 3;

    pub fn reserve(&mut self) -> bool {
        if self.reserved || self.used >= Self::MAX {
            return false;
        }
        self.reserved = true;
        true
    }

    /// The reserved continuation was dispatched: it counts.
    pub fn commit(&mut self) {
        if self.reserved {
            self.reserved = false;
            self.used = self.used.saturating_add(1);
        }
    }

    /// The reservation was dropped: nothing is consumed.
    pub fn release(&mut self) {
        self.reserved = false;
    }
}

#[cfg(test)]
mod result_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn r(s: &str) -> RunId {
        RunId::parse(&format!("r_{s}")).expect("valid")
    }

    fn m(s: &str) -> MessageId {
        MessageId::parse(&format!("m_{s}")).expect("valid")
    }

    fn target(driver: Driver, run: Option<RunId>) -> TargetRuntime {
        TargetRuntime {
            driver,
            live_input: !matches!(driver, Driver::Agy | Driver::Local),
            active_run: run,
            process_alive: true,
            closed: false,
            awaiting_result: false,
        }
    }

    #[test]
    fn plan_delivery_covers_each_provider_and_case() {
        let run = r("aaaaaaaa");
        let codex = target(Driver::Codex, Some(run.clone()));
        let claude = target(Driver::Claude, Some(run.clone()));
        let agy = target(Driver::Agy, Some(run.clone()));
        assert_eq!(
            plan_delivery(&codex, Delivery::ThisRun, None),
            Ok(DeliveryPlan::SteerNow(run.clone()))
        );
        assert_eq!(
            plan_delivery(&claude, Delivery::ThisRun, Some(&run)),
            Ok(DeliveryPlan::WriteLive {
                target: Some(run.clone())
            })
        );
        assert_eq!(
            plan_delivery(&claude, Delivery::Auto, None),
            Ok(DeliveryPlan::WriteLive { target: None })
        );
        assert_eq!(
            plan_delivery(&codex, Delivery::Auto, None),
            Ok(DeliveryPlan::SteerNow(run.clone()))
        );
        assert_eq!(
            plan_delivery(&agy, Delivery::ThisRun, None),
            Err(ErrorCode::UnsupportedDelivery)
        );
        assert_eq!(
            plan_delivery(&agy, Delivery::Auto, None),
            Ok(DeliveryPlan::QueueNextTurn)
        );
        assert_eq!(
            plan_delivery(&codex, Delivery::NextTurn, None),
            Ok(DeliveryPlan::QueueNextTurn)
        );
        let local = target(Driver::Local, Some(run));
        assert_eq!(
            plan_delivery(&local, Delivery::ThisRun, None),
            Err(ErrorCode::UnsupportedDelivery)
        );
        assert_eq!(
            plan_delivery(&local, Delivery::Auto, None),
            Ok(DeliveryPlan::QueueNextTurn)
        );
        assert_eq!(
            plan_delivery(&target(Driver::Local, None), Delivery::Auto, None),
            Ok(DeliveryPlan::StartTurn)
        );
        let idle = target(Driver::Codex, None);
        assert_eq!(
            plan_delivery(&idle, Delivery::ThisRun, None),
            Err(ErrorCode::StaleRun)
        );
        assert_eq!(
            plan_delivery(&idle, Delivery::Auto, None),
            Ok(DeliveryPlan::StartTurn)
        );
        assert_eq!(
            plan_delivery(&idle, Delivery::NextTurn, None),
            Ok(DeliveryPlan::StartTurn)
        );
        let mut dead = claude;
        dead.process_alive = false;
        assert_eq!(
            plan_delivery(&dead, Delivery::ThisRun, None),
            Err(ErrorCode::StaleRun)
        );
        assert_eq!(
            plan_delivery(&codex, Delivery::ThisRun, Some(&r("bbbbbbbb"))),
            Err(ErrorCode::StaleRun)
        );
        let mut closed = codex;
        closed.closed = true;
        assert_eq!(
            plan_delivery(&closed, Delivery::Auto, None),
            Err(ErrorCode::WorkerClosed)
        );
        let mut waiting = target(Driver::Agy, None);
        waiting.awaiting_result = true;
        assert_eq!(
            plan_delivery(&waiting, Delivery::Auto, None),
            Ok(DeliveryPlan::QueueNextTurn)
        );
        assert_eq!(
            plan_delivery(&waiting, Delivery::NextTurn, None),
            Ok(DeliveryPlan::QueueNextTurn)
        );
    }

    #[test]
    fn steer_refusals_fall_back_only_for_auto() {
        assert_eq!(
            on_steer_refused(Delivery::Auto),
            Ok(DeliveryState::QueuedNextTurn)
        );
        assert_eq!(
            on_steer_refused(Delivery::ThisRun),
            Err(ErrorCode::StaleRun)
        );
    }

    #[test]
    fn delivery_state_all_is_exhaustive_and_misdelivered_is_terminal() {
        use DeliveryState::*;
        fn next(s: DeliveryState) -> Option<DeliveryState> {
            match s {
                Queued => Some(QueuedNextTurn),
                QueuedNextTurn => Some(DispatchReserved),
                DispatchReserved => Some(Submitted),
                Submitted => Some(ProviderConfirmed),
                ProviderConfirmed => Some(Misdelivered),
                Misdelivered => Some(Failed),
                Failed => Some(Cancelled),
                Cancelled => Some(Unknown),
                Unknown => None,
            }
        }
        let mut walked = vec![Queued];
        while let Some(s) = next(*walked.last().expect("non-empty")) {
            walked.push(s);
        }
        assert_eq!(walked, DeliveryState::ALL);
        assert_eq!(DeliveryState::ALL.len(), 9);
        let json = serde_json::to_value(Misdelivered).expect("ser");
        assert_eq!(json, serde_json::json!("misdelivered"));
        assert_eq!(
            serde_json::from_value::<DeliveryState>(json).expect("de"),
            Misdelivered
        );
        assert!(Misdelivered.is_terminal());
        assert_eq!(delivery_step(Submitted, Misdelivered), Ok(Misdelivered));
        for from in DeliveryState::ALL.into_iter().filter(|s| s.is_terminal()) {
            for to in DeliveryState::ALL {
                assert!(delivery_step(from, to).is_err(), "{from:?} -> {to:?}");
            }
        }
        assert!(delivery_step(Queued, Submitted).is_err());
    }

    #[test]
    fn echo_queue_correlates_by_order_and_text() {
        let a = r("aaaaaaaa");
        let b = r("bbbbbbbb");
        let mut q = EchoQueue::default();
        q.written(m("11111111"), Some(a.clone()), "hello");
        q.written(m("22222222"), Some(a.clone()), "second");
        q.written(m("33333333"), None, "auto");
        assert_eq!(
            q.echoed("hello", &a),
            EchoMatch::Confirmed {
                message: m("11111111"),
                run: a.clone()
            }
        );
        assert_eq!(
            q.echoed("second", &b),
            EchoMatch::Misdelivered {
                message: m("22222222"),
                target: a.clone(),
                actual: b.clone()
            }
        );
        assert_eq!(
            q.echoed("auto", &b),
            EchoMatch::Confirmed {
                message: m("33333333"),
                run: b.clone()
            }
        );
        assert_eq!(q.echoed("anything", &b), EchoMatch::Unexpected);
        q.written(m("44444444"), None, "first");
        q.written(m("55555555"), None, "then");
        assert_eq!(
            q.echoed("then", &a),
            EchoMatch::Mismatch {
                message: m("44444444")
            }
        );
        q.written(m("66666666"), None, "text");
        assert_eq!(
            q.echoed("text!", &a),
            EchoMatch::Mismatch {
                message: m("55555555")
            }
        );
    }

    #[test]
    fn ack_eligibility() {
        let me = WorkerId::parse("w_meeeeeee").expect("valid");
        let other = WorkerId::parse("w_otherrrr").expect("valid");
        assert_eq!(
            ack_eligible(&me, &other, true, false),
            Err(ErrorCode::NotFound)
        );
        assert_eq!(
            ack_eligible(&me, &me, false, false),
            Err(ErrorCode::InvalidArgument)
        );
        assert_eq!(ack_eligible(&me, &me, true, true), Ok(false));
        assert_eq!(ack_eligible(&me, &me, true, false), Ok(true));
    }

    #[test]
    fn continuation_budget_reserves_one_at_a_time_up_to_three() {
        let mut b = ContinuationBudget::default();
        assert!(b.reserve());
        assert!(!b.reserve());
        b.release();
        assert_eq!(b.used, 0);
        for _ in 0..3 {
            assert!(b.reserve());
            b.commit();
        }
        assert_eq!(b.used, 3);
        assert!(!b.reserve());
    }

    /// Checks that `MessageKind::ALL` lists every kind once, in order.
    #[test]
    fn message_kind_all_lists_every_kind_once_in_order() {
        use MessageKind::*;
        fn next(k: MessageKind) -> Option<MessageKind> {
            match k {
                Instruction => Some(Report),
                Report => Some(Question),
                Question => Some(Reply),
                Reply => Some(Blocked),
                Blocked => Some(Failure),
                Failure => None,
            }
        }
        let mut walked = vec![Instruction];
        while let Some(k) = next(*walked.last().expect("non-empty")) {
            walked.push(k);
        }
        assert_eq!(walked, MessageKind::ALL);
    }

    #[test]
    fn kinds_follow_the_direction_rules() {
        let allowed: Vec<(Direction, MessageKind)> = [
            Direction::ParentToChild,
            Direction::ChildToParent,
            Direction::Peer,
        ]
        .into_iter()
        .flat_map(|d| MessageKind::ALL.into_iter().map(move |k| (d, k)))
        .filter(|(d, k)| kind_allowed(*d, *k))
        .collect();
        assert_eq!(
            allowed,
            vec![
                (Direction::ParentToChild, MessageKind::Instruction),
                (Direction::ParentToChild, MessageKind::Reply),
                (Direction::ChildToParent, MessageKind::Report),
                (Direction::ChildToParent, MessageKind::Question),
                (Direction::ChildToParent, MessageKind::Reply),
                (Direction::ChildToParent, MessageKind::Blocked),
                (Direction::Peer, MessageKind::Instruction),
                (Direction::Peer, MessageKind::Report),
                (Direction::Peer, MessageKind::Question),
                (Direction::Peer, MessageKind::Reply),
            ]
        );
    }

    #[test]
    fn resolve_direction_classifies_tree_relationships() {
        assert_eq!(
            resolve_direction("w_root", None, "w_child", Some("w_root")),
            Some(Direction::ParentToChild)
        );
        assert_eq!(
            resolve_direction("w_root", None, "w_grand", Some("w_child")),
            Some(Direction::ParentToChild)
        );
        assert_eq!(
            resolve_direction("w_child", Some("w_root"), "w_root", None),
            Some(Direction::ChildToParent)
        );
        assert_eq!(
            resolve_direction("w_grand", Some("w_child"), "w_child", Some("w_root")),
            Some(Direction::ChildToParent)
        );
        assert_eq!(
            resolve_direction("w_a", Some("w_root"), "w_b", Some("w_root")),
            Some(Direction::Peer)
        );
        assert_eq!(
            resolve_direction("w_a1", Some("w_a"), "w_b1", Some("w_b")),
            Some(Direction::Peer)
        );
        assert_eq!(
            resolve_direction("w_g", Some("w_p"), "w_gp", Some("w_root")),
            Some(Direction::Peer)
        );
        assert_eq!(
            resolve_direction("w_a", Some("w_root"), "w_a", Some("w_root")),
            None
        );
        assert_eq!(
            resolve_direction("w_grand", Some("w_child"), "w_root", None),
            None
        );
    }
}
