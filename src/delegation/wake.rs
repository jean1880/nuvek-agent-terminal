use super::deferred::Delivery;
use super::seam::{DelegatedInput, InputSource};
use super::supervisor::{error, Supervisor};
use crate::chat::session::{ChatSession, OwnTurnOutcome};
use crate::chat::ChatBackend;
use agent_core::delegation::mailbox::DeliveryPlan;
use agent_core::delegation::wake::{inbox_summary, wake_point, wake_prompt};
use agent_core::delegation::wire::Delivery as DeliveryPolicy;
use agent_core::delegation::{ErrorCode, OperationId, ToolError, WorkerId};
use gtk4::glib;
use std::collections::HashSet;
use std::rc::Rc;
use tracing::{info, warn};

/// A parent that a wake may start a turn in now.
enum Sleeper {
    Root(Rc<ChatSession>),
    Worker,
}

impl Supervisor {
    /// Looks at a parent's unread messages once the main loop is idle, and wakes it if one asks.
    pub(super) fn schedule_wake(&self, parent: &WorkerId) {
        {
            let mut state = self.state.borrow_mut();
            if state.shutting_down || !state.wakes.insert(parent.clone()) {
                return;
            }
        }
        let weak = self.weak.clone();
        let parent = parent.clone();
        glib::MainContext::ref_thread_default().spawn_local_with_priority(
            glib::Priority::DEFAULT_IDLE,
            async move {
                if let Some(sup) = weak.upgrade() {
                    sup.state.borrow_mut().wakes.remove(&parent);
                    sup.wake_if_due(&parent).await;
                }
            },
        );
    }

    /// Looks again at every parent with messages that may still wait.
    pub(crate) fn wake_parents(&self) {
        let parents: HashSet<WorkerId> = {
            let state = self.state.borrow();
            let roots = state.roots.keys().cloned();
            let parents = state.workers.values().filter_map(|w| w.row.parent());
            roots.chain(parents).collect()
        };
        for parent in parents {
            self.schedule_wake(&parent);
        }
    }

    /// Looks again at every worker of a tree.
    pub(super) fn wake_tree(&self, root: &WorkerId) {
        let tree: Vec<WorkerId> = {
            let state = self.state.borrow();
            let of = state.workers.iter().filter(|(_, w)| &w.root == root);
            of.map(|(id, _)| id.clone()).collect()
        };
        for worker in tree {
            self.schedule_wake(&worker);
        }
    }

    /// Returns the parent as one a wake may start a turn in, unless something holds it.
    fn sleeper(&self, parent: &WorkerId) -> Option<Sleeper> {
        if !self.profile_available(parent) {
            return None;
        }
        let state = self.state.borrow();
        let w = state.workers.get(parent)?;
        let root = state.roots.get(&w.root)?;
        if state.shutting_down || root.closed || root.revoking || root.transferring {
            return None;
        }
        let session = state.workers.get(&w.root)?.session()?;
        if session.is_stopped_by_user() {
            return None;
        }
        if w.row.parent_id.is_none() {
            return (!w.registration_off).then_some(Sleeper::Root(session));
        }
        let idle = w.row.state == "completed"
            && w.row.delegation_status != "restricted"
            && w.run.is_none()
            && w.pending.is_none()
            && !w.dispatching
            && !w.preparing
            && state.child_specs.contains_key(parent)
            && !state.delivery_holds.contains_key(parent)
            && state.deferred.get(parent).is_none_or(|q| q.is_empty())
            && w.session().is_none_or(|s| !s.status().running_turn);
        idle.then_some(Sleeper::Worker)
    }

    /// Starts a turn in `parent` if a message it was not woken for asks for one.
    pub(super) async fn wake_if_due(self: &Rc<Self>, parent: &WorkerId) {
        if self.sleeper(parent).is_none() {
            return;
        }
        let of = parent.clone();
        let moves = self.inbox_moves(parent);
        let read = self
            .services
            .read(move |s| s.delegation_inbox(&of, &[]))
            .await;
        #[cfg(test)]
        {
            let gate = self.state.borrow().hold_wake.clone();
            while gate.as_ref().is_some_and(|g| g.get()) {
                glib::timeout_future(std::time::Duration::from_millis(1)).await;
            }
        }
        if self.inbox_moves(parent) != moves {
            self.schedule_wake(parent);
            return;
        }
        let mut groups = match read {
            Some(Ok(inbox)) => inbox.groups,
            Some(Err(e)) => {
                warn!(worker = %parent, error = %e, "cannot read what a parent was sent");
                return;
            }
            None => return,
        };
        let woken = {
            let state = self.state.borrow();
            for group in &mut groups {
                if let Some(child) = state.workers.get(&group.from) {
                    group.policy = child.row.wake_policy();
                    group.closed |= child.row.state == "closed";
                }
            }
            let Some(w) = state.workers.get(parent) else {
                return;
            };
            u64::try_from(w.row.woken_seq).unwrap_or(0)
        };
        let Some(point) = wake_point(&groups, woken) else {
            return;
        };
        let prompt = wake_prompt(&groups);
        let notice = format!("The agent was woken: {}", inbox_summary(&groups));
        match self.sleeper(parent) {
            None => {}
            Some(Sleeper::Root(session)) => {
                if session.wake_for_inbox(&prompt, &notice) == OwnTurnOutcome::Started {
                    info!(worker = %parent, "a root was woken for its unread messages");
                    self.set_woken(parent, point);
                    self.save_woken(parent, point);
                }
            }
            Some(Sleeper::Worker) => {
                let source = InputSource::Wake {
                    notice,
                    seq: point,
                    moves,
                };
                self.wake_worker(parent, point, prompt, source);
            }
        }
    }

    /// Starts a run in an idle worker for its unread messages.
    fn wake_worker(
        self: &Rc<Self>,
        worker: &WorkerId,
        seq: u64,
        prompt: String,
        source: InputSource,
    ) {
        let suffix = glib::uuid_string_random().replace('-', "");
        let (Ok(epoch), Ok(operation)) = (self.epoch(worker), OperationId::from_suffix(&suffix))
        else {
            return;
        };
        let label = {
            let mut state = self.state.borrow_mut();
            let Some(w) = state.workers.get_mut(worker) else {
                return;
            };
            w.dispatching = true;
            w.row.name.clone()
        };
        info!(%worker, "waking a worker for its unread messages");
        self.set_woken(worker, seq);
        self.start_delivery(Delivery {
            worker: worker.clone(),
            input: DelegatedInput {
                tag: operation.to_string(),
                operation,
                epoch,
                source,
                from: worker.clone(),
                from_label: label,
                text: prompt,
                plan: DeliveryPlan::StartTurn,
            },
            policy: DeliveryPolicy::NextTurn,
            reserved: true,
        });
    }

    fn set_woken(&self, worker: &WorkerId, seq: u64) {
        if let Some(w) = self.state.borrow_mut().workers.get_mut(worker) {
            w.row.woken_seq = i64::try_from(seq).unwrap_or(i64::MAX);
        }
    }

    /// Stores the newest message a worker's turn was started for.
    pub(super) fn save_woken(&self, worker: &WorkerId, seq: u64) {
        let worker = worker.to_string();
        self.services
            .write("record a delegation wake", None, true, move |s| {
                s.set_delegation_woken(&worker, seq)
            });
    }

    /// Notes that what a wake of `parent` would be judged on changed.
    pub(super) fn inbox_moved(&self, parent: &WorkerId) {
        let mut state = self.state.borrow_mut();
        let moves = state.inbox_moves.entry(parent.clone()).or_default();
        *moves = moves.wrapping_add(1);
    }

    /// Returns the count that rises whenever a parent's inbox or its children's settings change.
    fn inbox_moves(&self, parent: &WorkerId) -> u64 {
        let state = self.state.borrow();
        state.inbox_moves.get(parent).copied().unwrap_or_default()
    }

    /// Returns why a worker's wake must not be written any more.
    pub(super) fn wake_overtaken(
        &self,
        worker: &WorkerId,
        source: &InputSource,
    ) -> Option<ToolError> {
        let InputSource::Wake { moves, .. } = source else {
            return None;
        };
        let stopped = {
            let state = self.state.borrow();
            let root = state.workers.get(worker).map(|w| &w.root);
            let session = root.and_then(|r| state.workers.get(r)?.session());
            session.is_none_or(|s| s.is_stopped_by_user())
        };
        let why = if stopped {
            "the thread was stopped or closed"
        } else if self.inbox_moves(worker) != *moves {
            self.schedule_wake(worker);
            "what the worker was to be woken for changed"
        } else {
            return None;
        };
        Some(error(ErrorCode::StaleRun, why))
    }

    /// Lets a wake that something else overtook be tried again.
    pub(super) fn wake_undelivered(&self, worker: &WorkerId, source: &InputSource, e: &ToolError) {
        let InputSource::Wake { seq, .. } = source else {
            return;
        };
        warn!(%worker, code = %e.code, reason = %e.message, "a worker could not be woken");
        if matches!(
            e.code,
            ErrorCode::StaleEpoch | ErrorCode::StaleRun | ErrorCode::RuntimeUnavailable
        ) {
            self.set_woken(worker, seq.saturating_sub(1));
        }
    }
}
