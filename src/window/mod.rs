mod agents;
mod agents_model;
pub(crate) use agents_model::{Agent, AgentState, Worker as LiveAgent};
pub(crate) mod compare;
mod diff_panel;
mod imp;
mod loading;
pub(crate) use loading::demo as loading_demo;
mod merge_queue_model;
pub(crate) mod schedule_model;
pub(crate) mod sidebar_model;
mod upgrade;
mod work_report_model;
pub(crate) use upgrade::{present_running as present_upgrade, when_store_ready};

use gtk4::gio;
use gtk4::glib;

glib::wrapper! {
    /// The main application window for Agent Terminal.
    pub struct AgentTerminalWindow(ObjectSubclass<imp::AgentTerminalWindow>)
        @extends adw::ApplicationWindow, gtk4::ApplicationWindow, gtk4::Window, gtk4::Widget,
        @implements gio::ActionGroup, gio::ActionMap, gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget, gtk4::Native, gtk4::Root, gtk4::ShortcutManager;
}

/// A counter that lets only the newest request's answer land.
#[derive(Debug, Default)]
pub(crate) struct Generation(std::cell::Cell<u64>);

impl Generation {
    pub(crate) const fn new() -> Self {
        Self(std::cell::Cell::new(0))
    }

    /// Starts a request: its generation, which supersedes every earlier one.
    pub(crate) fn next(&self) -> u64 {
        let next = self.0.get().wrapping_add(1);
        self.0.set(next);
        next
    }

    /// Whether `generation` is still the newest request.
    pub(crate) fn is_current(&self, generation: u64) -> bool {
        self.0.get() == generation
    }
}

/// Starts applying hand edits of config.json to every window.
pub fn watch_config_file(app: &adw::Application) {
    imp::AgentTerminalWindow::watch_config_file(app);
}

/// Starts the background schedule-check loop.
pub fn start_scheduler(app: &adw::Application) {
    imp::schedules::start_scheduler(app);
}

/// Continues the merge queues that the app's last exit interrupted, once a window is open.
pub fn continue_merge_queues(app: &adw::Application) {
    imp::merge_queue::continue_after_start(app);
}

/// Drains the thread store's writer and closes its connection.
pub fn close_store_writer(wait: std::time::Duration) {
    imp::close_store_writer(wait);
}

/// Lets the store writer commit what is queued when the process panics.
pub fn flush_store_for_panic(wait: std::time::Duration) {
    imp::flush_store_for_panic(wait);
}

impl AgentTerminalWindow {
    /// Creates a new AgentTerminalWindow instance.
    pub fn new(app: &adw::Application) -> Self {
        glib::Object::builder().property("application", app).build()
    }

    /// Opens a tab resuming `session_id`.
    pub fn resume_session(&self, session_id: String, dir: Option<String>) {
        use gtk4::subclass::prelude::ObjectSubclassIsExt;
        self.imp().request_resume(imp::ResumeRequest {
            session_id,
            dir,
            profile: None,
        });
    }

    /// Selects the tab with `key` and presents the window.
    pub fn show_tab(&self, key: u64) -> bool {
        use gtk4::subclass::prelude::ObjectSubclassIsExt;
        !self.is_closing() && self.imp().show_tab(key)
    }

    /// Hands the tab with `key` off to the profile named `target`.
    pub fn continue_tab_in(&self, key: u64, target: &str) -> bool {
        use gtk4::subclass::prelude::ObjectSubclassIsExt;
        !self.is_closing() && self.imp().continue_tab_in(key, target)
    }

    /// Returns whether the window is waiting for its agents to exit.
    pub fn is_closing(&self) -> bool {
        use gtk4::subclass::prelude::ObjectSubclassIsExt;
        self.imp().is_closing()
    }
}
