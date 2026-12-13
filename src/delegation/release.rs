//! Letting go of what a closed worker or a closed thread's tree held in memory. The store keeps
//! everything: a closed worker's transcript stays readable, and a thread opened again is
//! restored from it.

use super::supervisor::{Supervisor, WorkerRt};
use agent_core::delegation::WorkerId;

impl Supervisor {
    /// Releases what `root`'s tree no longer needs. Nothing while a revocation is being
    /// committed, and nothing of a worker whose process has not been seen to exit, so it is
    /// called again as each of those ends.
    pub(super) fn release_closed(&self, root: &WorkerId) {
        // Sessions are dropped with no borrow held: dropping one reaches back into the runtime.
        let mut sessions = Vec::new();
        {
            let mut state = self.state.borrow_mut();
            let Some(r) = state.roots.get(root) else {
                return;
            };
            if r.revoking || r.transferring {
                return;
            }
            let thread_closed = r.closed;
            let thread = r.row.root_thread_id.clone();
            let tree: Vec<WorkerId> = state
                .workers
                .iter()
                .filter(|(_, w)| &w.root == root)
                .map(|(id, _)| id.clone())
                .collect();
            let exited = |w: &WorkerRt| w.generations.is_empty();
            if thread_closed && tree.iter().all(|id| exited(&state.workers[id])) {
                let generation = state.workers.get(root).map(|w| w.generation);
                if let Some(generation) = generation {
                    state.root_generations.insert(thread.clone(), generation);
                }
                for id in &tree {
                    sessions.extend(state.workers.remove(id).and_then(|w| w.session));
                    state.child_specs.remove(id);
                    state.deferred.remove(id);
                    state.delivery_holds.remove(id);
                    state.fences.remove(id);
                }
                state.controls.retain(|_, c| !tree.contains(&c.worker));
                state.roots.remove(root);
                state.threads.remove(&thread);
                state.wakes.remove(root);
                state.wake_armed.remove(root);
                state.wake_fallback.remove(root);
            } else {
                for id in &tree {
                    let observed = self.no_observed_calls();
                    let Some(w) = state.workers.get_mut(id) else {
                        continue;
                    };
                    if w.row.parent_id.is_none() || w.row.state != "closed" || !exited(w) {
                        continue;
                    }
                    sessions.extend(w.session.take());
                    w.staged = None;
                    w.pending = None;
                    w.token = None;
                    w.pending_overlay = None;
                    w.switch_original = None;
                    w.observed = observed;
                    w.seen_calls = Default::default();
                    w.readback = Default::default();
                    w.open_requests = Default::default();
                    w.child_mcp = Default::default();
                    w.pending_notices.clear();
                    state.child_specs.remove(id);
                    state.deferred.remove(id);
                    state.delivery_holds.remove(id);
                    state.controls.retain(|_, c| &c.worker != id);
                    // Its fence stays: work still in flight from before the close is void.
                    if let Some(queue) = state.wakes.get_mut(root) {
                        queue.forget_worker(id);
                    }
                }
            }
        }
        drop(sessions);
    }
}
