use std::rc::Rc;

use agent_core::event::{Envelope, Event};
use agent_core::handoff_budget::provider_message_with_handoff;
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

impl Inner {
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
