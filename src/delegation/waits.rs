//! Wait registrations belong to a connection and principal turn.
use super::supervisor::Supervisor;
use agent_core::delegation::WorkerId;
use gtk4::glib;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
impl Supervisor {
    pub(super) fn release_waits(&self, worker: &WorkerId) {
        self.state.borrow_mut().waits.retain(|_, w| w != worker);
        self.state_changed(worker);
    }
}

/// Those waiting for something to change in one tree. Woken, they look again: a wake says
/// nothing about what changed.
pub(super) type Waiters = Vec<oneshot::Sender<()>>;

impl Supervisor {
    /// The tree `worker` is in (itself when it is not known).
    fn tree_of(&self, worker: &WorkerId) -> WorkerId {
        self.state
            .borrow()
            .workers
            .get(worker)
            .map_or_else(|| worker.clone(), |w| w.root.clone())
    }

    /// A message to `recipient` committed, or a page showed `recipient` its messages. When
    /// `recipient` is a root, the count of its workers' messages it has not been shown may have
    /// changed: [`AppServices::reports_changed`] is called once, after what is already due on
    /// the loop, however many changes come in this pass. Any other recipient changes no count.
    ///
    /// [`AppServices::reports_changed`]: super::AppServices::reports_changed
    pub(super) fn notify_reports(&self, recipient: &WorkerId) {
        {
            let mut state = self.state.borrow_mut();
            if !state.roots.contains_key(recipient)
                || std::mem::replace(&mut state.reports_dirty, true)
            {
                return;
            }
        }
        let weak = self.weak.clone();
        // On the supervisor's own context, as the registry's listing is.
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

    /// A run of `worker` ended: its result parts are messages to its parent.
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

    /// Ends with the next change in `worker`'s tree. Registered as it is called, so nothing
    /// between then and the wait is lost: call it before looking at what is waited for.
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

    /// Waits until `ready`, looking again at each change in `worker`'s tree, at most `within`.
    /// Whether it became ready.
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
