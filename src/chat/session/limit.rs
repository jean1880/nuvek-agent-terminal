use std::rc::Rc;

use agent_core::event::{Envelope, Event};
use agent_core::handoff_budget::provider_message_with_handoff;
use agent_core::limit_wait::{limit_over, limit_refused, AgentSource, GRACE};
use tracing::info;

use super::delegated::TurnPurpose;
use super::{ChatSession, Inner};

pub(crate) const CONTINUE_PROMPT: &str =
    "[agent-terminal] Your usage limit has reset. Continue where you left off.";

const CONTINUE_NOTICE: &str = "Usage limit reset: the agent was asked to continue.";

/// What became of a turn the app asked for itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnTurnOutcome {
    Started,
    Busy,
    Refused,
}

/// A turn the agent refused over its usage limit.
pub(super) struct LimitHit {
    source: AgentSource,
    reset: Option<i64>,
}

impl ChatSession {
    /// Sends [`CONTINUE_PROMPT`] if nothing is in the way, restarting the agent's process.
    pub(crate) fn continue_after_limit(&self) -> OwnTurnOutcome {
        self.inner
            .start_own_turn(TurnPurpose::LimitContinue, CONTINUE_PROMPT, CONTINUE_NOTICE)
    }

    /// Sends the prompt that names a root's unread messages if nothing is in the way.
    pub(crate) fn wake_for_inbox(&self, prompt: &str, notice: &str) -> OwnTurnOutcome {
        self.inner
            .start_own_turn(TurnPurpose::InboxWake, prompt, notice)
    }

    /// Whether this session is a delegated worker.
    pub(crate) fn is_delegated_child(&self) -> bool {
        self.inner.child.is_some()
    }
}

/// Returns the time in epoch seconds.
pub(super) fn now() -> i64 {
    gtk4::glib::real_time() / 1_000_000
}

impl Inner {
    /// Notes what `event` says of the agent's usage limit.
    pub(super) fn observe_limit(&self, event: &Event) {
        match event {
            Event::TurnStarted { .. } => self.limit_reset_seen.set(None),
            Event::RateLimited { resets_at, .. } => {
                let reset = resets_at.as_deref();
                let reset = reset.and_then(crate::chat::view::model::reset_epoch);
                self.limit_reset_seen
                    .set(reset.or(self.limit_reset_seen.get()));
            }
            _ if limit_over(event) => *self.limit_hit.borrow_mut() = None,
            _ if limit_refused(event) => {
                *self.limit_hit.borrow_mut() = Some(LimitHit {
                    source: self.agent_source(),
                    reset: self.limit_reset_seen.take().filter(|r| *r > now()),
                });
            }
            _ => {}
        }
    }

    /// Returns whether the limit the agent last refused work over still holds at `now`.
    pub(super) fn limit_holds(&self, now: i64) -> bool {
        self.limit_hit.borrow().as_ref().is_some_and(|hit| {
            hit.source == self.agent_source()
                && hit
                    .reset
                    .is_none_or(|reset| now < reset.saturating_add(GRACE))
        })
    }

    /// Returns where the agent runs.
    fn agent_source(&self) -> AgentSource {
        AgentSource {
            driver: self.adapter.borrow().driver(),
            server: self.launched_server.borrow().clone(),
        }
    }

    /// Starts a turn with a prompt the app wrote, shown as a notice.
    fn start_own_turn(
        self: &Rc<Self>,
        purpose: TurnPurpose,
        prompt: &str,
        notice: &str,
    ) -> OwnTurnOutcome {
        if self.child.is_some() || self.stopped_by_user.get() || self.remote.is_some() {
            return OwnTurnOutcome::Refused;
        }
        if self.turn_blocker(purpose).is_some()
            || !self.root_prompt_allowed()
            || !self.apply_retired()
        {
            return OwnTurnOutcome::Busy;
        }
        info!(?purpose, "starting a turn the app asked for");
        let handoff = if self.handoff_in_flight.get() {
            None
        } else {
            self.pending_handoff.borrow().clone()
        };
        let sent = handoff.as_ref().map_or_else(
            || prompt.to_owned(),
            |h| provider_message_with_handoff(&h.summary, &h.fence, prompt),
        );
        let carried = handoff.is_some();
        let kept_before = self.pre_init_prompts.borrow().len();
        if !self.dispatch_in_flight(&sent, handoff, &[]) {
            return OwnTurnOutcome::Busy;
        }
        if !self.wrote_now() && self.starting.borrow().is_none() {
            self.prompt_in_flight.set(false);
            if carried {
                self.handoff_in_flight.set(false);
            }
            self.state.borrow_mut().running_turn = false;
            self.pre_init_prompts.borrow_mut().truncate(kept_before);
            return OwnTurnOutcome::Busy;
        }
        self.continue_on_switch_to.set(None);
        self.work_epoch.set(self.work_epoch.get().wrapping_add(1));
        self.emit(Envelope::new(Event::Notice {
            text: notice.to_owned(),
        }));
        OwnTurnOutcome::Started
    }
}
