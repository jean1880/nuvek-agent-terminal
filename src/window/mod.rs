//! Main window implementation for Agent Terminal.

mod agents;
mod agents_model;
pub(crate) use agents_model::{Agent, AgentState, Worker as LiveAgent};
pub(crate) mod compare;
mod diff_panel;
mod imp;
mod loading;
pub(crate) use loading::demo as loading_demo;
pub(crate) mod schedule_model;
pub(crate) mod sidebar_model;

use gtk4::gio;
use gtk4::glib;

glib::wrapper! {
    /// The main application window for Agent Terminal.
    pub struct AgentTerminalWindow(ObjectSubclass<imp::AgentTerminalWindow>)
        // gtk4::ApplicationWindow belongs in this chain: AdwApplicationWindow
        // derives from it. Omitting it left the type without
        // IsA<gtk4::ApplicationWindow>, which ApplicationWindowImpl and
        // AdwApplicationWindowImpl both require.
        @extends adw::ApplicationWindow, gtk4::ApplicationWindow, gtk4::Window, gtk4::Widget,
        @implements gio::ActionGroup, gio::ActionMap, gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget, gtk4::Native, gtk4::Root, gtk4::ShortcutManager;
}

/// A stale-result counter: each request takes [`Generation::next`], and its answer lands only
/// while [`Generation::is_current`] says no newer request has started since.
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

/// Starts applying hand edits of config.json to every window. Once per
/// process, from the application's `startup`.
pub fn watch_config_file(app: &adw::Application) {
    imp::AgentTerminalWindow::watch_config_file(app);
}

/// Starts the background schedule-check loop (once per process, from application `startup`).
pub fn start_scheduler(app: &adw::Application) {
    imp::schedules::start_scheduler(app);
}

/// Drains the thread store's writer and closes its connection, waiting at most `wait`. Once per
/// process, from the application's `shutdown` (the windows are gone by then).
pub fn close_store_writer(wait: std::time::Duration) {
    imp::close_store_writer(wait);
}

/// From the panic hook (any thread): lets the store writer commit what is queued, at most `wait`.
pub fn flush_store_for_panic(wait: std::time::Duration) {
    imp::flush_store_for_panic(wait);
}

impl AgentTerminalWindow {
    /// Creates a new AgentTerminalWindow instance.
    pub fn new(app: &adw::Application) -> Self {
        glib::Object::builder().property("application", app).build()
    }

    /// Opens a tab resuming `session_id`, once the window is ready for it.
    ///
    /// `session_id` must already have passed
    /// [`crate::utils::validate_session_id`]. `dir` overrides the session-store
    /// lookup of where the session was recorded.
    pub fn resume_session(&self, session_id: String, dir: Option<String>) {
        use gtk4::subclass::prelude::ObjectSubclassIsExt;
        self.imp().request_resume(imp::ResumeRequest {
            session_id,
            dir,
            profile: None,
        });
    }

    /// Selects the tab with `key` (see `TabState::key`) and presents the
    /// window. `false` if this window does not hold that tab.
    pub fn show_tab(&self, key: u64) -> bool {
        use gtk4::subclass::prelude::ObjectSubclassIsExt;
        !self.is_closing() && self.imp().show_tab(key)
    }

    /// Hands the tab with `key` off to the profile named `target`. `false` if
    /// this window does not hold that tab.
    pub fn continue_tab_in(&self, key: u64, target: &str) -> bool {
        use gtk4::subclass::prelude::ObjectSubclassIsExt;
        !self.is_closing() && self.imp().continue_tab_in(key, target)
    }

    /// The window is waiting for its agents to exit before it goes: it takes no new work.
    pub fn is_closing(&self) -> bool {
        use gtk4::subclass::prelude::ObjectSubclassIsExt;
        self.imp().is_closing()
    }
}
