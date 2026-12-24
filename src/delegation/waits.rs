use super::supervisor::Supervisor;
use agent_core::delegation::WorkerId;
use gtk4::glib;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
impl Supervisor {
    pub(super) fn release_waits(&self, worker: &WorkerId) {
        self.state.borrow_mut().waits.retain(|_, w| w != worker);
        self.state_changed(worker);
        self.schedule_wake(worker);
    }
}

/// A list of waiters woken when something in a tree changes.
pub(super) type Waiters = Vec<oneshot::Sender<()>>;

impl Supervisor {
    /// Returns the tree a worker is in.
    fn tree_of(&self, worker: &WorkerId) -> WorkerId {
        self.state
            .borrow()
            .workers
            .get(worker)
            .map_or_else(|| worker.clone(), |w| w.root.clone())
    }

    /// Notifies that a recipient's messages changed.
    pub(super) fn notify_reports(&self, recipient: &WorkerId) {
        self.inbox_moved(recipient);
        self.state_changed(recipient);
        self.schedule_wake(recipient);
        {
            let mut state = self.state.borrow_mut();
            if !state.roots.contains_key(recipient)
                || std::mem::replace(&mut state.reports_dirty, true)
            {
                return;
            }
        }
        let weak = self.weak.clone();
        glib::MainContext::ref_thread_default().spawn_local_with_priority(
            glib::Priority::DEFAULT_IDLE,
            async move {
                if let Some(sup) = weak.upgrade() {
                    sup.state.borrow_mut().reports_dirty = false;
                    (sup.services.reports_changed)();
                }
            },
        );
    }

    /// Notifies that a run of a worker ended.
    pub(super) fn notify_run_reports(&self, worker: &WorkerId) {
        let parent = self
            .state
            .borrow()
            .workers
            .get(worker)
            .and_then(|w| w.row.parent());
        if let Some(parent) = parent {
            self.notify_reports(&parent);
        }
    }

    /// Returns a receiver that ends with the next change in a worker's tree.
    pub(super) fn changed(&self, worker: &WorkerId) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        let root = self.tree_of(worker);
        let mut state = self.state.borrow_mut();
        let waiters = state.changes.entry(root).or_default();
        waiters.retain(|w| !w.is_closed());
        waiters.push(tx);
        rx
    }

    /// Wakes what waits on `worker`'s tree.
    pub(super) fn state_changed(&self, worker: &WorkerId) {
        if self.state.borrow().changes.is_empty() {
            return;
        }
        let root = self.tree_of(worker);
        let waiters = self.state.borrow_mut().changes.remove(&root);
        for waiter in waiters.into_iter().flatten() {
            let _ = waiter.send(());
        }
    }

    /// Waits until a condition holds, looking again at each change, up to a limit.
    pub(super) async fn wait_until(
        &self,
        worker: &WorkerId,
        within: Duration,
        ready: impl Fn(&Self) -> bool,
    ) -> bool {
        let deadline = Instant::now() + within;
        loop {
            let changed = self.changed(worker);
            if ready(self) {
                return true;
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let _ = glib::future_with_timeout(left, changed).await;
        }
    }
}
