//! The cross-agent delegation supervisor.
//!
//! One application-owned runtime drives authenticated tools, scoped child sessions and
//! committed worker activity. It is shared by windows and never owned by an MCP process.

use std::cell::RefCell;
use std::rc::Rc;

pub(crate) mod seam;

mod agy_l2;
mod attest;
mod authority;
mod capacity;
mod catalog_info;
mod child;
mod deferred;
mod ipc;
mod launch;
mod managed;
mod ops;
mod publish;
mod readback;
mod reconcile;
mod release;
mod run_log;
mod rundir;
pub(crate) mod services;
mod show_image;
pub(crate) mod supervisor;
mod waits;
mod wake;
mod workspace;

pub(crate) use authority::withdraw_worker_sandboxes;
pub(crate) use services::AppServices;
pub(crate) use supervisor::Supervisor;
pub(crate) use workspace::WorktreeLease;

thread_local! {
    /// The app's one supervisor, on the GTK main thread. No window holds it strongly.
    static SUPERVISOR: RefCell<Option<Rc<Supervisor>>> = const { RefCell::new(None) };
}

/// The running supervisor; `None` before [`start`] finished or after shutdown.
pub(crate) fn supervisor() -> Option<Rc<Supervisor>> {
    SUPERVISOR.with(|s| s.borrow().clone())
}

/// Starts the supervisor on the main context (reconcile, sweep, bind).
pub(crate) fn start(services: AppServices) {
    STARTING.with(|s| {
        if s.replace(true) {
            return;
        }
        gtk4::glib::spawn_future_local(async move {
            match Supervisor::start(
                services,
                agent_core::delegation::Limits::default(),
                Rc::new(supervisor::P1Routes),
            )
            .await
            {
                Ok(supervisor) => SUPERVISOR.with(|s| *s.borrow_mut() = Some(supervisor)),
                Err(e) => tracing::error!("Cannot start delegation runtime: {e}"),
            }
            FINISHED.with(|s| s.set(true));
            for waiter in AWAITING_START.with(|w| w.take()) {
                let _ = waiter.send(());
            }
        });
    });
}

thread_local! {
    static STARTING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FINISHED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Those in [`ready`] while the startup runs.
    static AWAITING_START: RefCell<Vec<tokio::sync::oneshot::Sender<()>>> =
        const { RefCell::new(Vec::new()) };
}

/// How long [`ready`] waits for the startup to finish.
const START_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Waits for startup reconciliation and socket binding. A failed startup stays unavailable.
pub(crate) async fn ready() -> Option<Rc<Supervisor>> {
    if STARTING.with(|s| s.get()) && !FINISHED.with(|s| s.get()) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        AWAITING_START.with(|w| w.borrow_mut().push(tx));
        let _ = gtk4::glib::future_with_timeout(START_WAIT, rx).await;
    }
    supervisor()
}

/// The AppShutdown revocation row: every supervised process still to be seen exiting.
pub(crate) fn shutdown_all() -> Vec<seam::ChildStop> {
    supervisor().map(|s| s.shutdown()).unwrap_or_default()
}

/// Runs the main context until the revocations `shutdown_all` started are committed, at most
/// `wait`. They are futures on this context: without this they would only run in GLib's flush
/// after `shutdown`, once the store writer has closed, and be refused.
pub(crate) fn settle_shutdown(wait: std::time::Duration) {
    if let Some(sup) = supervisor() {
        sup.settle_revokes(wait);
    }
}

/// Removes the socket and the overlays of exited generations. Idempotent.
pub(crate) fn final_cleanup() {
    SUPERVISOR.with(|s| {
        s.borrow_mut().take();
    });
}
