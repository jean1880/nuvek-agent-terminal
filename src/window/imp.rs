//! Private implementation details of the AgentTerminalWindow.

mod agents_prefs;
mod animated_menu;
mod announce;
mod ask_several;
mod closing;
mod commit;
mod diff_prefs;
mod diffs;
mod editor_prefs;
mod environment_review;
mod fork_compare;
mod merge;
mod pack_animation;
mod panel_resize;
use panel_resize::PanelWidth;
mod prompts_prefs;
mod regions;
mod remote;
pub(super) mod schedules;
mod setup;
mod spending;
mod thread_menu;
#[cfg(test)]
pub(super) use threads::agent_test_support;
mod threads;
pub(super) use threads::all_agent_roots;
mod uninstall_prefs;

#[cfg(test)]
#[path = "test_support.rs"]
pub(super) mod test_support;

use threads::{blocking_or, off_main};

pub(crate) use threads::{close_store_writer, flush_store_for_panic};

use super::diff_panel::DiffPanel;
use super::loading;
use crate::config::{Profile, SessionFormat};
use crate::dialogs::confirm_dialog;
use crate::handoff::QuotaState;
use crate::theme::Theme;
use crate::utils::{resolve_profile, resolve_working_directory, Launch};
use adw::prelude::*;
use adw::subclass::prelude::*;
use agent_core::adapter::Driver;
use gtk4::glib;
use gtk4::{Align, Box, Button, Image, Label, Orientation, ScrolledWindow, Stack};
use std::cell::RefCell;
use std::env;
use tracing::{debug, error, info, warn};
#[cfg(feature = "terminal")]
use vte4::prelude::*;
#[cfg(feature = "terminal")]
use vte4::{CursorBlinkMode, CursorShape, Format, PtyFlags, Terminal};

#[cfg(not(feature = "terminal"))]
use crate::terminal_stub as vte4;
#[cfg(not(feature = "terminal"))]
use crate::terminal_stub::{CursorBlinkMode, CursorShape, Format, PtyFlags, Terminal};

/// Static logo SVG for standalone binary.
const LOGO_SVG: &str = include_str!("../../assets/ca.nuvek.AgentTerminal.svg");

/// The smallest the window may be made (GNOME's minimum for adaptive apps). Every layout state
/// the breakpoints allow fits it at normal text size; large text, which scales the whole app,
/// is supported from a wider and taller window. `tests::small_window_fits` measures both.
const MIN_WINDOW: (i32, i32) = (360, 294);
/// The Settings descriptions of the two folder rows, restored once a typed path checks out.
const STARTING_DIRECTORY_HELP: &str = "Where new tabs and threads open (blank: your home folder)";
const WORKTREE_ROOT_HELP: &str =
    "Where new worktrees go, as &lt;folder&gt;/&lt;repo&gt;/&lt;branch&gt; (blank: a hidden folder beside the repository)";
/// At or below this width the header drops the drawer's toggle and "+"
/// ([`AgentTerminalWindow::add_narrow_breakpoint`]).
const NARROW_SP: f64 = 480.0;
/// The Changes panel's narrowest, default and widest-dragged widths: one width whatever the
/// window's (`panel_resize`), as the Threads sidebar has at the other end.
const CHANGES_WIDTH: PanelWidth = PanelWidth::new(360.0, 440.0, 1200.0);
/// The narrowest a page is left beside the docked Changes panel. Narrower, the panel is laid
/// over the page instead, as the Threads sidebar is below its own breakpoint.
const PAGE_MIN_BESIDE_CHANGES: i32 = 400;
/// The Threads sidebar's narrowest, default and widest-dragged widths.
const THREADS_WIDTH: PanelWidth = PanelWidth::new(240.0, 300.0, 480.0);
/// What a drag of the Threads sidebar leaves for the page beside it.
const PAGE_MIN_BESIDE_THREADS: f64 = 360.0;

/// Whether the Changes panel is laid over its page rather than beside it, in a window `width`
/// pixels wide with the Threads sidebar beside the pages (`threads`, its width) or not: overlaid
/// once the page would be left narrower than [`PAGE_MIN_BESIDE_CHANGES`].
fn changes_overlaid(width: i32, threads: Option<PanelWidth>, changes: PanelWidth) -> bool {
    let total = f64::from(width);
    let threads = threads.map_or(0.0, |t| t.width_in(total));
    total - threads < changes.wanted() + f64::from(PAGE_MIN_BESIDE_CHANGES)
}

/// Whether `panel` is laid over its page (a collapsed split view) rather than docked beside it.
fn panel_overlaid(panel: &DiffPanel) -> bool {
    panel.split().is_some_and(|s| s.is_collapsed())
}

/// A transcript path: the remembered one while its file is still there, else a fresh search
/// (the file was moved, rotated or removed, so the old answer is not trusted).
fn remembered_or_found(
    known: Option<std::path::PathBuf>,
    find: impl FnOnce() -> Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    known.filter(|path| path.is_file()).or_else(find)
}

/// Runs `update` once the window has been allocated at a new surface size: a resize, maximize,
/// restore or fullscreen. A widget has no `width` property, so `notify::width` never fires; the
/// surface's `layout` signal does, and the idle runs after the frame has allocated the window, so
/// `update` reads the new `width()`.
fn on_window_resized(window: &gtk4::Window, update: impl Fn() + 'static) {
    let update = std::rc::Rc::new(update);
    let connect = move |window: &gtk4::Window| {
        let Some(surface) = window.surface() else {
            return;
        };
        let update = update.clone();
        let last = std::cell::Cell::new((0, 0));
        surface.connect_layout(move |_, width, height| {
            if last.replace((width, height)) != (width, height) {
                let update = update.clone();
                glib::idle_add_local_once(move || update());
            }
        });
    };
    // A re-realized window has a new surface, which needs its own handler.
    let connect = std::rc::Rc::new(connect);
    if window.is_realized() {
        connect(window);
    }
    window.connect_realize(move |w| connect(w));
}

/// Embedded XML definition for GtkShortcutsWindow.
const SHORTCUTS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<interface>
  <object class="GtkShortcutsWindow" id="shortcuts_window">
    <property name="modal">True</property>
    <child>
      <object class="GtkShortcutsSection">
        <property name="section-name">shortcuts</property>
        <child>
          <object class="GtkShortcutsGroup">
            <property name="title">Chat &amp; Threads</property>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;&lt;Shift&gt;T</property>
                <property name="title">New Thread</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;&lt;Shift&gt;O</property>
                <property name="title">New Thread in Existing Folder</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;&lt;Shift&gt;G</property>
                <property name="title">New Thread in Isolated Git Worktree</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;&lt;Shift&gt;W</property>
                <property name="title">Close Thread or Tab</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;&lt;Shift&gt;S</property>
                <property name="title">Checkpoint Now</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;&lt;Shift&gt;R</property>
                <property name="title">Restart Agent</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;&lt;Shift&gt;E</property>
                <property name="title">Resume Session</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;&lt;Shift&gt;L</property>
                <property name="title">Schedule Prompt</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;&lt;Shift&gt;P</property>
                <property name="title">Pin or Unpin Thread</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Alt&gt;&lt;Shift&gt;Up &lt;Alt&gt;&lt;Shift&gt;Down</property>
                <property name="title">Move the Selected Pinned Thread (in the Sidebar)</property>
              </object>
            </child>
          </object>
        </child>
        <child>
          <object class="GtkShortcutsGroup">
            <property name="title">Panels &amp; Views</property>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">F9 &lt;Primary&gt;&lt;Shift&gt;B</property>
                <property name="title">Show or Hide Threads</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;J &lt;Primary&gt;grave</property>
                <property name="title">Show or Hide Terminal Drawer</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;&lt;Shift&gt;D</property>
                <property name="title">Show or Hide Changes</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;&lt;Alt&gt;M</property>
                <property name="title">Comment on the Selected Diff Lines (in the Changes Panel or a File Change)</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;&lt;Shift&gt;F</property>
                <property name="title">Search</property>
              </object>
            </child>
          </object>
        </child>
        <child>
          <object class="GtkShortcutsGroup">
            <property name="title">Approvals &amp; Agents</property>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;Return</property>
                <property name="title">Allow the Pending Approval</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;&lt;Shift&gt;Return</property>
                <property name="title">Allow for This Session</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;&lt;Alt&gt;Return</property>
                <property name="title">Always Allow</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;BackSpace</property>
                <property name="title">Deny the Pending Approval</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;period</property>
                <property name="title">Stop the Turn (from an Approval)</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;&lt;Shift&gt;A</property>
                <property name="title">Expand or Collapse All Sub-agents</property>
              </object>
            </child>
          </object>
        </child>
        <child>
          <object class="GtkShortcutsGroup">
            <property name="title">Navigation &amp; Tabs</property>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;&lt;Shift&gt;M</property>
                <property name="title">Running Agents</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;Tab &lt;Primary&gt;Page_Down</property>
                <property name="title">Next Tab</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;&lt;Shift&gt;Tab &lt;Primary&gt;Page_Up</property>
                <property name="title">Previous Tab</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">F6 &lt;Primary&gt;F6</property>
                <property name="title">Next Region (Threads, Transcript, Message Box, Drawer, Changes)</property>
                <property name="subtitle">In a terminal, F6 is the program's: use Ctrl+F6</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Shift&gt;F6 &lt;Primary&gt;&lt;Shift&gt;F6</property>
                <property name="title">Previous Region</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Alt&gt;1...9</property>
                <property name="title">Select Tab by Number</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;&lt;Alt&gt;1...9</property>
                <property name="title">New Tab as Profile by Number</property>
              </object>
            </child>
          </object>
        </child>
        <child>
          <object class="GtkShortcutsGroup">
            <property name="title">Terminal</property>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;&lt;Shift&gt;C</property>
                <property name="title">Copy</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;&lt;Shift&gt;V</property>
                <property name="title">Paste</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Shift&gt;F10 Menu</property>
                <property name="title">Open the Context Menu</property>
              </object>
            </child>
          </object>
        </child>
        <child>
          <object class="GtkShortcutsGroup">
            <property name="title">General</property>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;comma</property>
                <property name="title">Settings</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;question</property>
                <property name="title">Keyboard Shortcuts</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;plus</property>
                <property name="title">Zoom In</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;minus</property>
                <property name="title">Zoom Out</property>
              </object>
            </child>
            <child>
              <object class="GtkShortcutsShortcut">
                <property name="accelerator">&lt;Primary&gt;0</property>
                <property name="title">Reset Zoom</property>
              </object>
            </child>
          </object>
        </child>
      </object>
    </child>
  </object>
</interface>
"#;

/// The startup update check, once per process whatever the number of windows: not started,
/// running, or done (`Some`: a newer release than this build). GTK runs on one thread.
#[derive(Clone, Default)]
enum StartupUpdate {
    #[default]
    NotStarted,
    Running,
    Done(Option<agent_kit::update::Release>),
}

thread_local! {
    static STARTUP_UPDATE: RefCell<StartupUpdate> =
        const { RefCell::new(StartupUpdate::NotStarted) };
}

/// The newer release the startup check found, if any.
fn known_update() -> Option<agent_kit::update::Release> {
    STARTUP_UPDATE.with(|s| match &*s.borrow() {
        StartupUpdate::Done(release) => release.clone(),
        _ => None,
    })
}

/// The window menu's update entry: what the startup check found, else the plain check.
fn update_menu_label() -> String {
    match known_update() {
        Some(release) => format!("Download Update {}…", release.tag.trim_start_matches('v')),
        None => "Check for Updates…".to_owned(),
    }
}

/// How long after the shell is shown the startup check waits, so it never competes with
/// opening the window and its threads.
const STARTUP_UPDATE_DELAY_SECS: u32 = 5;

/// Per-tab state, tracked explicitly so terminal/directory lookups never depend
/// on walking the tab's widget hierarchy. `dir` is the directory the tab was
/// launched in — a running Claude/agy session cannot re-root itself, so it stays
/// valid for the tab's whole lifetime and drives "new tab in same directory".
struct TabState {
    page: adw::TabPage,
    terminal: Terminal,
    dir: String,
    /// Holds the loading screen and the terminal. Kept so a session that dies
    /// before printing anything can still be switched into view — otherwise the
    /// tab would sit on the loading screen with the error hidden behind it.
    stack: Stack,
    /// Revealed when a session exits non-zero, instead of closing the tab.
    exit_bar: Box,
    exit_label: Label,
    /// When the session was spawned, used to tell a failure to launch apart from
    /// a crash part-way through a session.
    spawned_at: std::time::Instant,
    /// Per-tab, because VTE holds the search regex and match position on the
    /// terminal itself — a single window-level bar would leak one tab's search
    /// state into another.
    search_bar: gtk4::SearchBar,
    search_entry: gtk4::SearchEntry,
    /// Which profile this tab is running, so a restart reuses it and the session
    /// file can record it.
    profile: Option<String>,
    /// The session this tab was opened to resume, so restarting a crashed tab
    /// resumes the same conversation instead of silently starting a new one.
    session_id: Option<String>,
    /// The ID this tab's new session was started under, for a profile that can
    /// pin one. Deliberately separate from `session_id`: restart does not
    /// resume it, because a session that died at launch never wrote the
    /// transcript a resume would need.
    pinned_id: Option<String>,
    /// Wall-clock launch time, to find a session whose ID the CLI chose itself.
    started_at: std::time::SystemTime,
    /// Offers a hand-off when the session runs out of quota.
    quota_banner: adw::Banner,
    quota: QuotaState,
    /// Set by every screen update and cleared when the screen is checked for
    /// quota markers, so an idle tab is never re-read.
    screen_dirty: std::rc::Rc<std::cell::Cell<bool>>,
    /// Unique for the life of the process, across windows, so a desktop
    /// notification can name this tab after it was sent.
    key: u64,
    /// Whether a quota notification is out for this tab, so a transcript that
    /// flickers to unreadable and back does not raise a second one.
    quota_notified: bool,
    /// Whether this tab's bell raised the (shared) bell notification and has
    /// not been looked at since. The notification is withdrawn once no tab in
    /// any window is still waiting. Tracked here rather than read from the
    /// page's attention marker, which the quota banner also sets.
    bell_pending: bool,
    /// When the terminal last showed new output. A turn is taken to have
    /// ended once this has been quiet for [`CHECKPOINT_QUIET`]. Kept apart
    /// from `screen_dirty`, which the quota poll consumes.
    last_output: std::rc::Rc<std::cell::Cell<std::time::Instant>>,
    /// When the tab's terminal (a terminal page, or a thread's drawer) last changed on screen:
    /// only its output, never a turn's end, so a merge can tell a shell at work from one idle.
    terminal_output: std::rc::Rc<std::cell::Cell<Option<std::time::Instant>>>,
    checkpoint: CheckpointTrack,
    /// What changed in this tab's repository, beside the terminal.
    diff_panel: DiffPanel,
    /// Set for a tab opened by New Tab in Worktree, so closing it can offer
    /// to remove a worktree left clean.
    worktree: Option<crate::worktree::WorktreeInfo>,
    /// A chat thread page (3.0). `None`: a 2.x terminal page. For a thread, `terminal`
    /// is its drawer's shell.
    chat: Option<threads::ChatTab>,
    /// Discovered enclosing git repository when `dir` is not a git repo (e.g. root home directory).
    discovered_repo: Option<String>,
    /// Whether this tab's diff has a repository to read (`dir`'s, or for a thread the one its
    /// edits are in). `None`: not read yet, or git failed. The Changes toggle shows either way;
    /// the panel explains a folder outside a repository.
    in_repo: Option<bool>,
    /// What this page's session has changed so far ([`crate::git::session_stat`]); `None`: not
    /// read yet, no repository or no checkpoint. Drives the Changes badge, the panel's session
    /// line, the sidebar marker and the panel opening on a first change.
    session_stat: Option<crate::git::SessionStat>,
    session_uncounted: usize,
    /// The user's own last choice for this page's panel: `Some(false)` hid it (a first change
    /// does not open it again), `Some(true)` opened it (learning the folder is outside a
    /// repository does not hide it). `None`: no choice made here.
    panel_choice: Option<bool>,
    /// Bumped by every session count started for this page, so only the newest one is shown.
    session_gen: u64,
    /// Set for a terminal page on another machine (`ssh -t`). Its `dir` is only the local
    /// folder the `ssh` process starts in: nothing local (checkpoints, diffs, hand-offs, a new
    /// thread "in this folder") reads it.
    remote: Option<RemoteTab>,
}

/// Where a terminal page on another machine runs: the alias `ssh` was given and the folder
/// there, as typed (`~` allowed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RemoteTab {
    pub alias: String,
    pub dir: String,
}

impl RemoteTab {
    /// The page's title and sidebar folder: `alias:folder`.
    pub(super) fn title(&self) -> String {
        agent_core::remote::page_title(&self.alias, &self.dir)
    }
}

/// A remote page's icon (bundled).
pub(super) const REMOTE_ICON: &str = "at-network-server-symbolic";

/// What a remote page refuses, said once for every local-only control.
const NOT_ON_REMOTE: &str = agent_core::remote::NOT_ON_REMOTE;

/// Whether a terminal page takes checkpoints when its turn ends: checkpoints are on, and its
/// folder is on this machine. A remote page's working tree is out of reach of the local git.
fn takes_checkpoints(enabled: bool, remote: Option<&RemoteTab>) -> bool {
    enabled && remote.is_none()
}

/// `env` (`KEY=value` entries) without the variables only the app may give an agent: the
/// delegation markers and credentials (`STRIP_ON_SPAWN`), the approval socket and the hook
/// binary's path. What every `ssh` to another machine starts in.
pub(super) fn ssh_env_from(mut env: Vec<String>) -> Vec<String> {
    let own: Vec<&str> = agent_core::delegation::env::STRIP_ON_SPAWN
        .iter()
        .copied()
        .chain(["AGENT_TERMINAL_APPROVAL_SOCKET"])
        .collect();
    env.retain(|entry| {
        let name = entry
            .split_once('=')
            .map_or(entry.as_str(), |(name, _)| name);
        !own.contains(&name)
    });
    env
}

/// Whether a page is saved for Reopen Terminal Tabs: a local terminal page. A remote page never
/// is, so no `ssh` starts at launch without the user asking.
fn restorable(tab: &TabState) -> bool {
    restorable_page(tab.chat.is_some(), tab.remote.as_ref())
}

/// [`restorable`] from what decides it: not a thread, and not on another machine.
fn restorable_page(is_thread: bool, remote: Option<&RemoteTab>) -> bool {
    !is_thread && remote.is_none()
}

/// How long a tab's output must be still before its turn counts as over and
/// its working tree is checkpointed. A CLI that redraws constantly (a clock in
/// its status line) never goes quiet; its bell is then the only trigger.
const CHECKPOINT_QUIET: std::time::Duration = std::time::Duration::from_secs(8);

/// After this long, an attempt whose result never arrived is treated as lost
/// and the tab may try again. Its result can go missing when the tab is
/// dragged between windows at the moment it lands. Comfortably above the
/// worst case of a snapshot: every git step at its timeout, plus the retry.
const CHECKPOINT_STALE: std::time::Duration = std::time::Duration::from_secs(120);

/// Per-tab checkpoint bookkeeping. See [`crate::git`].
#[derive(Default)]
struct CheckpointTrack {
    /// The `last_output` a checkpoint was last attempted for, so a quiet tab
    /// is snapshotted once rather than on every poll.
    attempted_for: Option<std::time::Instant>,
    /// When the attempt in flight started, if one is.
    started: Option<std::time::Instant>,
    /// Why the last attempt failed. Shown on the tab until one succeeds.
    error: Option<String>,
}

impl CheckpointTrack {
    fn running(&self) -> bool {
        self.started
            .is_some_and(|started| started.elapsed() < CHECKPOINT_STALE)
    }
}

/// What a checkpoint attempt came to, off the main thread.
enum CheckpointResult {
    NotRepo,
    Done(crate::git::CheckpointOutcome),
    Failed(String),
}

/// An indicator's three states, without the value text that changes between checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IndicatorKind {
    Ok,
    Problem,
    Unreadable,
}

impl IndicatorKind {
    fn of(state: &crate::utils::IndicatorState) -> Self {
        match state {
            crate::utils::IndicatorState::Ok { .. } => Self::Ok,
            crate::utils::IndicatorState::Warn { .. } => Self::Problem,
            crate::utils::IndicatorState::Unknown { .. } => Self::Unreadable,
        }
    }
}

/// Whether a tab in `dir` has a repository to diff: `dir`'s, or for `thread`, outside one, the
/// one the files its edits touched are in (as `refresh_diff` finds it). `None`: git failed.
/// What the Changes button says for a session count.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ChangesButtonWords {
    /// The count over the button; `None` when nothing is known to have changed.
    badge: Option<String>,
    /// The button's accessible name.
    name: String,
    tooltip: String,
}

/// A count as a panel toggle's badge shows it: up to 99, then `99+`.
pub(super) fn count_badge(n: usize) -> String {
    if n > 99 {
        "99+".to_owned()
    } else {
        n.to_string()
    }
}

/// The Threads toggle's badge while the sidebar is hidden: threads needing approval (`true`:
/// drawn in the warning colour), else unread ones, else none. A shown sidebar lists them itself.
pub(super) fn sidebar_badge(
    shown: bool,
    needs_attention: usize,
    unread: usize,
) -> Option<(String, bool)> {
    if shown {
        None
    } else if needs_attention > 0 {
        Some((count_badge(needs_attention), true))
    } else if unread > 0 {
        Some((count_badge(unread), false))
    } else {
        None
    }
}

fn changes_button_words(
    stat: Option<crate::git::SessionStat>,
    uncounted: usize,
) -> ChangesButtonWords {
    let mut words = counted_button_words(stat);
    if let Some(left) = super::diff_panel::uncounted_words(uncounted).filter(|_| stat.is_some()) {
        words.name = format!("{}, {left}", words.name);
        words.tooltip = format!("{}, {left}", words.tooltip);
    }
    words
}

/// The Changes button's words for a session total that leaves nothing out.
fn counted_button_words(stat: Option<crate::git::SessionStat>) -> ChangesButtonWords {
    const SHORTCUT: &str = "(Ctrl+Shift+D)";
    match stat {
        Some(stat) if stat.files > 0 => {
            let noun = if stat.files == 1 { "file" } else { "files" };
            let count = format!("{} {noun} changed this session", stat.files);
            ChangesButtonWords {
                badge: Some(count_badge(stat.files)),
                name: format!("Show or hide changes, {count}"),
                tooltip: format!(
                    "Show or Hide Changes {SHORTCUT}: {count}, +{} −{}",
                    stat.added, stat.deleted
                ),
            }
        }
        Some(_) => ChangesButtonWords {
            badge: None,
            name: "Show or hide changes, no files changed this session".to_owned(),
            tooltip: format!("Show or Hide Changes {SHORTCUT}: no files changed this session"),
        },
        None => ChangesButtonWords {
            badge: None,
            name: "Show or hide changes".to_owned(),
            tooltip: format!("Show or Hide Changes {SHORTCUT}"),
        },
    }
}

/// Whether a new session count opens the docked panel: the session's first change, the panel
/// not on show, and the user not having hidden it on this page.
fn opens_on_first_change(
    before: Option<crate::git::SessionStat>,
    now: crate::git::SessionStat,
    shown: bool,
    hidden_by_user: bool,
) -> bool {
    let had_changes = before.is_some_and(|b| b.files > 0);
    !had_changes && now.files > 0 && !shown && !hidden_by_user
}

/// Where a page's session starts: a thread's own baseline (its first turn's, taken before the
/// agent changed anything); a terminal page's first checkpoint, taken after output, so from
/// before it.
fn page_session_start(tab: &TabState) -> crate::diff::SessionStart {
    match tab.chat.as_ref() {
        Some(chat) => chat.diffs.session_start(),
        None => crate::diff::SessionStart::BeforeFirstCheckpoint,
    }
}

async fn repo_present(dir: String, thread: Option<String>) -> Option<bool> {
    let found = gtk4::gio::spawn_blocking(move || crate::git::discover(std::path::Path::new(&dir)))
        .await
        .ok()?;
    match found {
        Ok(Some(_)) => return Some(true),
        Err(_) => return None,
        Ok(None) => {}
    }
    let Some(tid) = thread else {
        return Some(false);
    };
    thread_enclosing_repo(tid).await.map(|repo| repo.is_some())
}

/// The heading over the thread's own folder when other worktrees are listed.
fn own_title(dir: &std::path::Path) -> String {
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| dir.display().to_string());
    format!("{name} · this thread's folder")
}

/// The session's worktrees other than `own`, each with its worker lease's base commit if any, and whether the list may be incomplete.
async fn session_others(
    thread: String,
    own: std::path::PathBuf,
) -> (
    Vec<(
        agent_core::session_worktrees::SessionWorktree,
        Option<String>,
    )>,
    bool,
) {
    use agent_core::session_worktrees::Source;
    let Some(Ok(inputs)) =
        threads::store_job(move |s| s.session_worktree_inputs(&thread, 2000)).await
    else {
        return (Vec::new(), false);
    };
    let found = gtk4::gio::spawn_blocking(move || {
        let own_top = agent_kit::git::discover(&own)
            .ok()
            .flatten()
            .map(|r| r.toplevel)
            .unwrap_or_else(|| own.clone());
        let set = agent_kit::session_worktrees::resolve(&own, &inputs);
        let others = set
            .list
            .into_iter()
            .filter(|w| !w.sources.contains(&Source::Own) && w.path != own_top)
            .map(|w| {
                let lease = w.sources.iter().find_map(|s| match s {
                    Source::Worker { base_commit, .. } => base_commit.clone(),
                    _ => None,
                });
                (w, lease)
            })
            .collect();
        (others, set.incomplete)
    })
    .await;
    found.unwrap_or_default()
}

/// Records a baseline for each newly found worktree, then refreshes the page's changes once they are taken.
fn note_session_worktrees(
    diffs: &std::rc::Rc<diffs::ThreadDiffs>,
    found: &[(
        agent_core::session_worktrees::SessionWorktree,
        Option<String>,
    )],
    child: gtk4::Widget,
) {
    let before = diffs.known_worktrees().len();
    diffs.note_worktrees(
        found
            .iter()
            .map(|(w, lease)| (w.path.clone(), lease.clone()))
            .collect(),
    );
    if diffs.known_worktrees().len() == before {
        return;
    }
    let settled = diffs.worktree_bases_settled();
    glib::MainContext::default().spawn_local(async move {
        settled.await;
        let Some(obj) = window_of(&child) else {
            return;
        };
        let page = obj
            .imp()
            .tabs
            .borrow()
            .iter()
            .find(|t| t.page.child() == child)
            .map(|t| t.page.clone());
        if let Some(page) = page {
            obj.imp().refresh_diff(&page);
        }
    });
}

/// One other worktree of a session with its first baseline and its last finished turn's start and end trees.
type OtherWorktree = (
    agent_core::session_worktrees::SessionWorktree,
    Option<String>,
    Option<(String, String)>,
);

/// Diffs each of the session's other worktrees for `base` against its own baseline; blocking.
fn diff_others(
    own: &std::path::Path,
    others: Vec<OtherWorktree>,
    base: crate::diff::DiffBase,
) -> Vec<super::diff_panel::WorktreeSection> {
    others
        .into_iter()
        .map(|(worktree, baseline, last_turn)| {
            let detail = worktree
                .sources
                .first()
                .map(agent_core::session_worktrees::source_words)
                .unwrap_or_default()
                .to_owned();
            super::diff_panel::WorktreeSection {
                title: agent_core::session_worktrees::label(&worktree, own),
                detail,
                outcome: agent_kit::git::worktree_diff(
                    &worktree.path,
                    base,
                    baseline.as_deref(),
                    last_turn
                        .as_ref()
                        .map(|(from, to)| (from.as_str(), to.as_str())),
                ),
                merge: section_merge(&worktree.path),
                git_dir: section_git_dir(&worktree.path),
                path: worktree.path,
            }
        })
        .collect()
}

/// The git directory of the checkout whose toplevel is `path`; `None` when `path` is not one's toplevel. Blocking.
fn section_git_dir(path: &std::path::Path) -> Option<std::path::PathBuf> {
    let repo = agent_kit::git::discover(path).ok().flatten()?;
    same_path(&repo.toplevel, path).then_some(repo.git_dir)
}

/// Whether two paths name the same place, links followed where they resolve.
fn same_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// Where the linked worktree at `path` merges back: its branch into the branch its main checkout has out. `None` for a main checkout, a detached HEAD on either side, or the same branch; blocking.
fn section_merge(path: &std::path::Path) -> Option<super::diff_panel::SectionMerge> {
    let top = agent_kit::git::discover(path).ok().flatten()?.toplevel;
    let main = crate::worktree::main_toplevel(&top).ok()?;
    if same_path(&main, &top) {
        return None;
    }
    let branch = crate::worktree::current_branch(&top)?;
    let base = crate::worktree::current_branch(&main)?;
    (branch != base).then_some(super::diff_panel::SectionMerge {
        branch,
        base,
        main_toplevel: main,
    })
}

/// Adds each other worktree's count since its baseline to the own folder's, `None` when any count is unknown; blocking.
fn add_other_stats(
    own: Option<crate::git::SessionStat>,
    others: &[(std::path::PathBuf, String)],
) -> Option<crate::git::SessionStat> {
    let mut total = own?;
    for (path, baseline) in others {
        if !path.exists() {
            continue;
        }
        let stat = agent_kit::git::worktree_stat(path, baseline).ok()??;
        total = crate::git::SessionStat {
            files: total.files + stat.files,
            added: total.added + stat.added,
            deleted: total.deleted + stat.deleted,
        };
    }
    Some(total)
}

/// The repository the files `thread`'s edits touched are in, read from the store and
/// discovered off the main thread. A store that does not answer gives no rows, so no
/// repository; `None`: the discovery thread panicked.
async fn thread_enclosing_repo(thread: String) -> Option<Option<std::path::PathBuf>> {
    let envelopes = threads::store_job(move |s| s.events(&thread, None, 500))
        .await
        .and_then(Result::ok)
        .unwrap_or_default();
    let paths = crate::diff::touched_paths_from_envelopes(
        &envelopes.into_iter().map(|(_, e)| e).collect::<Vec<_>>(),
    );
    gtk4::gio::spawn_blocking(move || crate::diff::discover_enclosing_repo(&paths))
        .await
        .ok()
}

/// Where the external diff tool runs for a panel file: the top of `dir`'s repository, else of
/// the file's, else `dir` itself. Blocking: run it off the main thread.
/// Binds `panel`'s comments to its tab's `thread`, the first time reading the thread's saved
/// ones off the main thread (nothing is written over them until that read has answered).
fn bind_review(panel: &DiffPanel, thread: &str) {
    if !panel.bind_review(thread) {
        return;
    }
    let loader = panel.clone();
    let thread = thread.to_owned();
    glib::MainContext::default().spawn_local(async move {
        let owned = thread.clone();
        match threads::store_job(move |s| s.review_drafts(&owned)).await {
            Some(Ok(drafts)) => loader.restore_review(&thread, drafts),
            Some(Err(e)) => {
                warn!("Could not read the review comments: {e}");
                loader.review_load_failed(&thread);
            }
            None => loader.review_load_failed(&thread),
        }
    });
}

fn diff_tool_working_dir(dir: &str, file: &str) -> std::path::PathBuf {
    if let Ok(Some(repo)) = crate::git::discover(std::path::Path::new(dir)) {
        repo.toplevel
    } else if let Ok(Some(repo)) = crate::git::discover(std::path::Path::new(file)) {
        repo.toplevel
    } else {
        std::path::PathBuf::from(dir)
    }
}

/// The main checkout of the repository `dir` is in, and the branch `dir` has checked out.
/// Blocking: run it off the main thread.
fn worktree_repo(dir: &std::path::Path) -> Result<(std::path::PathBuf, Option<String>), String> {
    crate::worktree::main_toplevel(dir)
        .map(|main| (main, crate::worktree::current_branch(dir)))
        .map_err(|err| worktree_repo_problem(dir, &err))
}

/// What to say when `dir` cannot be used for a worktree: git's own "not a git repository"
/// is reworded, and any other reason (a submodule, say) is passed on as it is.
fn worktree_repo_problem(dir: &std::path::Path, err: &str) -> String {
    if err.contains("not a git repository") {
        format!("{} is not in a Git repository", dir.display())
    } else {
        err.to_string()
    }
}

/// Shows the repository chosen in the worktree dialog, or that none is yet.
fn show_worktree_repo(label: &Label, main: Option<&std::path::Path>) {
    match main {
        Some(main) => {
            label.set_text(&main.display().to_string());
            label.set_tooltip_text(Some(&main.display().to_string()));
            label.remove_css_class("dim-label");
        }
        None => {
            label.set_text("No repository chosen");
            label.set_tooltip_text(None);
            label.add_css_class("dim-label");
        }
    }
}

/// Whether an evaluation is logged at info: the first one, and any change of
/// state. A value-only change within one state is debug noise.
fn indicator_log_at_info(previous: Option<IndicatorKind>, now: IndicatorKind) -> bool {
    previous != Some(now)
}

/// A tab's tooltip: the worktree branch it was opened on, if any, and its
/// latest checkpoint, if any.
fn tab_tooltip(branch: Option<&str>, checkpoint: Option<&str>) -> String {
    match (branch, checkpoint) {
        (Some(branch), Some(checkpoint)) => format!("⎇ {branch} · {checkpoint}"),
        (Some(branch), None) => format!("⎇ {branch}"),
        (None, Some(checkpoint)) => checkpoint.to_string(),
        (None, None) => String::new(),
    }
}

/// What a checkpoint result shows: the toast a manual request gets, and the
/// tab tooltip, which only a new checkpoint changes.
#[derive(Debug, PartialEq, Eq)]
struct CheckpointReport {
    toast: String,
    tooltip: Option<String>,
}

fn describe_checkpoint(result: &CheckpointResult, time: &str) -> CheckpointReport {
    use crate::git::CheckpointOutcome;
    let plain = |toast: &str| CheckpointReport {
        toast: toast.to_string(),
        tooltip: None,
    };
    match result {
        CheckpointResult::NotRepo => plain("Not a git repository: nothing to checkpoint"),
        CheckpointResult::Done(CheckpointOutcome::Busy) => {
            plain("Git is busy in this repository; try again shortly")
        }
        CheckpointResult::Done(CheckpointOutcome::Unchanged) => {
            plain("No changes since the last checkpoint")
        }
        CheckpointResult::Done(CheckpointOutcome::Created(cp, skipped)) => {
            let mut text = format!("Checkpoint {} · {time}", cp.seq);
            if !skipped.is_empty() {
                text.push_str(&format!(" · {} path(s) not captured", skipped.len()));
            }
            CheckpointReport {
                toast: text.clone(),
                tooltip: Some(text),
            }
        }
        CheckpointResult::Failed(err) => plain(&format!("Checkpoint failed: {err}")),
    }
}

/// Finds `dir`'s repository and checkpoints it. Blocking.
fn run_checkpoint(dir: &str, key: u64, label: &str) -> CheckpointResult {
    match crate::git::discover(std::path::Path::new(dir)) {
        Ok(None) => CheckpointResult::NotRepo,
        Ok(Some(repo)) => match crate::git::take_checkpoint(&repo, key, label) {
            Ok(outcome) => CheckpointResult::Done(outcome),
            Err(err) => CheckpointResult::Failed(err),
        },
        Err(err) => CheckpointResult::Failed(err),
    }
}

/// Source of [`TabState::key`].
static NEXT_TAB_KEY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Per-process offset for [`TabState::key`].
///
/// GNOME keeps a notification, and its target, across restarts of both the app
/// and the shell. Keys counting from 1 in every process would let a notification
/// left by a crashed run select, and hand off, whichever new tab reused its key.
static TAB_KEY_BASE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

fn next_tab_key() -> u64 {
    let base = *TAB_KEY_BASE.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64)
    });
    base.wrapping_add(NEXT_TAB_KEY.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

impl TabState {
    /// The session this tab is running, if the terminal knows it.
    fn known_session_id(&self) -> Option<&str> {
        self.session_id.as_deref().or(self.pinned_id.as_deref())
    }

    /// The repository this tab's diffs and branch come from: the one its session was found
    /// to run in, else its own folder.
    fn repo_dir(&self) -> String {
        self.discovered_repo
            .clone()
            .unwrap_or_else(|| self.dir.clone())
    }
}

/// A request to open a tab resuming a session.
///
/// Queued when it arrives before the window has a tab view — a freshly created
/// window is still resolving its profile off-thread when the command line that
/// created it asks for the tab.
#[derive(Debug, Clone)]
pub struct ResumeRequest {
    pub session_id: String,
    /// Where to resume. `None` means look it up in the profile's session store.
    pub dir: Option<String>,
    /// The profile to resume with, by name. `None` means the active profile,
    /// or the first that can resume. A session ID means nothing to any CLI
    /// but the one that recorded it, so callers that know which one say so.
    pub profile: Option<String>,
}

/// Renders VTE's `child-exited` status as something a person can act on.
///
/// The signal carries the raw `waitpid` status, not an exit code — a CLI exiting
/// 1 arrives here as 256 — so reporting it verbatim would put a meaningless
/// number in front of the user.
fn describe_exit(status: i32) -> String {
    use std::os::unix::process::ExitStatusExt;

    let exit = std::process::ExitStatus::from_raw(status);
    if let Some(code) = exit.code() {
        format!("exit status {code}")
    } else if let Some(signal) = exit.signal() {
        format!("killed by signal {signal}")
    } else {
        format!("wait status {status}")
    }
}

/// Whether a `child-exited` status represents an ordinary, deliberate exit.
fn exited_cleanly(status: i32) -> bool {
    use std::os::unix::process::ExitStatusExt;
    std::process::ExitStatus::from_raw(status).code() == Some(0)
}

/// A session that exits non-zero used to take its tab — and, if it was the last
/// tab, the whole window — with it, so a CLI that panicked left nothing on
/// screen to read. This bar replaces that: the tab stays, the scrollback stays,
/// and the exit is stated with a way to recover.
fn build_exit_bar() -> (Box, Label, Button, Button) {
    let bar = Box::builder()
        .orientation(Orientation::Horizontal)
        .spacing(12)
        .visible(false)
        .css_classes(["exit-bar"])
        .build();

    let label = Label::builder()
        .hexpand(true)
        .xalign(0.0)
        .wrap(true)
        .css_classes(["exit-bar-text"])
        .build();

    let restart = Button::builder()
        .label("Restart")
        .valign(Align::Center)
        .css_classes(["suggested-action"])
        .build();

    let close = Button::builder()
        .label("Close Tab")
        .valign(Align::Center)
        .build();

    bar.append(&label);
    bar.append(&restart);
    bar.append(&close);
    (bar, label, restart, close)
}

/// The font a terminal draws `spec` with: its first family that is installed, at its size. A
/// spec may be a fallback chain ("JetBrains Mono, Fira Code, Monospace 11", the default), which
/// terminals take as is but the font picker cannot show: it read "None". Generic names
/// (Monospace) are fontconfig aliases rather than installed families, so the last resort.
fn installed_font(spec: &str, widget: &impl IsA<gtk4::Widget>) -> gtk4::pango::FontDescription {
    let mut desc = gtk4::pango::FontDescription::from_string(spec);
    let Some(families) = desc.family().map(|f| f.to_string()) else {
        return desc;
    };
    let installed: Vec<String> = widget
        .pango_context()
        .font_map()
        .map(|map| {
            map.list_families()
                .iter()
                .map(|f| f.name().to_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let chosen = first_installed(&families, &installed);
    desc.set_family(&chosen);
    desc
}

/// The first of a comma-separated `families` list found in `installed` (lower-case names), else
/// the list's last entry (a generic family such as Monospace), else "Monospace".
fn first_installed(families: &str, installed: &[String]) -> String {
    let names: Vec<&str> = families
        .split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .collect();
    names
        .iter()
        .find(|n| installed.contains(&n.to_lowercase()))
        .or(names.last())
        .map_or_else(|| "Monospace".to_owned(), |n| (*n).to_owned())
}

/// Removes `stack`'s `names` pages once the crossfade away from them has finished, so loading
/// screens that are out of view stop animating and are freed.
fn drop_after_crossfade(stack: &Stack, names: Vec<&'static str>) {
    glib::timeout_add_local_once(
        std::time::Duration::from_millis(u64::from(loading::CROSSFADE_MS) + 50),
        glib::clone!(
            #[weak]
            stack,
            move || {
                for name in names {
                    // A page of that name shown again meanwhile ("Check again") stays.
                    if stack.visible_child_name().as_deref() == Some(name) {
                        continue;
                    }
                    if let Some(page) = stack.child_by_name(name) {
                        stack.remove(&page);
                    }
                }
            }
        ),
    );
}

/// Builds the centered logo + text shown while a session is starting.
fn build_loading_box() -> Box {
    let loading_box = Box::builder()
        .orientation(Orientation::Vertical)
        .valign(Align::Center)
        .halign(Align::Center)
        .spacing(10)
        .css_classes(["loading-container"])
        .build();

    // Logo (embedded SVG)
    let logo_image = if let Ok(loader) = gtk4::gdk_pixbuf::PixbufLoader::with_type("svg") {
        loader.set_size(128, 128);
        let load_result = loader
            .write(LOGO_SVG.as_bytes())
            .and_then(|()| loader.close())
            .and_then(|()| {
                loader.pixbuf().ok_or(glib::Error::new(
                    gtk4::gio::IOErrorEnum::Failed,
                    "Failed to get pixbuf",
                ))
            });

        match load_result {
            Ok(pixbuf) => {
                let texture = gtk4::gdk::Texture::for_pixbuf(&pixbuf);
                let img = Image::builder()
                    .pixel_size(96)
                    .css_classes(["loading-icon"])
                    .build();
                img.set_paintable(Some(&texture));
                Some(img)
            }
            Err(e) => {
                error!("Failed to load embedded logo: {}", e);
                None
            }
        }
    } else {
        error!("SVG PixbufLoader not available");
        None
    };

    let loading_label = Label::builder()
        .label("Starting your session…")
        .css_classes(["loading-text"])
        .build();

    let loading_sub = Label::builder()
        .label("Spawning terminal session")
        .css_classes(["loading-subtext"])
        .build();

    if let Some(img) = logo_image {
        loading_box.append(&img);
    }
    loading_box.append(&loading_label);
    loading_box.append(&loading_sub);
    loading_box
}

/// Applies the font and cursor settings to a terminal.
///
/// Split out so a settings change can re-apply to every open tab without
/// rebuilding the rest of the terminal's configuration.
fn apply_appearance(terminal: &Terminal, config: &crate::config::TerminalConfig) {
    let font_desc = gtk4::pango::FontDescription::from_string(&config.font);
    terminal.set_font(Some(&font_desc));

    terminal.set_cursor_shape(match config.cursor_shape {
        crate::config::CursorShapeChoice::Block => CursorShape::Block,
        crate::config::CursorShapeChoice::Ibeam => CursorShape::Ibeam,
        crate::config::CursorShapeChoice::Underline => CursorShape::Underline,
    });
    terminal.set_cursor_blink_mode(if config.cursor_blink {
        CursorBlinkMode::On
    } else {
        CursorBlinkMode::Off
    });
}

/// PCRE2 flags. VTE requires MULTILINE on search regexes; UTF makes the search
/// character- rather than byte-oriented.
const PCRE2_CASELESS: u32 = 0x0000_0008;
const PCRE2_MULTILINE: u32 = 0x0000_0400;
const PCRE2_UTF: u32 = 0x0008_0000;

/// Escapes PCRE2 metacharacters so a plain-text search means what it says.
fn escape_for_search(text: &str) -> String {
    const META: [char; 17] = [
        '\\', '^', '$', '.', '[', ']', '|', '(', ')', '?', '*', '+', '{', '}', '-', '#', '/',
    ];
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        if META.contains(&ch) {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

/// Builds the search bar shown above a tab's terminal.
///
/// 10,000 lines of default scrollback had no way to search it — the most
/// conspicuous gap against every other terminal, and worse here because an agent
/// session generates far more output than a person typing commands.
fn build_search_bar(terminal: &Terminal) -> (gtk4::SearchBar, gtk4::SearchEntry) {
    let entry = gtk4::SearchEntry::builder()
        .placeholder_text("Search scrollback")
        .hexpand(true)
        .build();

    let previous = Button::builder()
        .icon_name("at-go-up-symbolic")
        .tooltip_text("Previous match (Shift+Enter)")
        .build();
    previous.update_property(&[gtk4::accessible::Property::Label("Previous match")]);
    let next = Button::builder()
        .icon_name("at-go-down-symbolic")
        .tooltip_text("Next match (Enter)")
        .build();
    next.update_property(&[gtk4::accessible::Property::Label("Next match")]);

    let case_sensitive = gtk4::ToggleButton::builder()
        .icon_name("at-format-text-italic-symbolic")
        .tooltip_text("Match case")
        .build();
    case_sensitive.update_property(&[gtk4::accessible::Property::Label("Match case")]);
    let use_regex = gtk4::ToggleButton::builder()
        .icon_name("at-system-search-symbolic")
        .tooltip_text("Regular expression")
        .build();
    use_regex.update_property(&[gtk4::accessible::Property::Label("Regular expression")]);

    let row = Box::builder()
        .orientation(Orientation::Horizontal)
        .spacing(6)
        .build();
    row.append(&entry);
    row.append(&previous);
    row.append(&next);
    row.append(&case_sensitive);
    row.append(&use_regex);

    let bar = gtk4::SearchBar::builder()
        .child(&row)
        .show_close_button(true)
        .build();
    bar.connect_entry(&entry);

    // Recompiling on every change keeps the highlight in step with the query.
    // Weak: this closure is connected to the entry's and toggles' own signals,
    // so a strong capture of any of them is a cycle that keeps the whole tab —
    // terminal, scrollback and PTY — alive after it closes.
    let update = {
        let terminal = terminal.downgrade();
        let entry = entry.downgrade();
        let case_sensitive = case_sensitive.downgrade();
        let use_regex = use_regex.downgrade();
        move || {
            let (Some(terminal), Some(entry), Some(case_sensitive), Some(use_regex)) = (
                terminal.upgrade(),
                entry.upgrade(),
                case_sensitive.upgrade(),
                use_regex.upgrade(),
            ) else {
                return;
            };
            let text = entry.text().to_string();
            if text.is_empty() {
                terminal.search_set_regex(None, 0);
                return;
            }
            let pattern = if use_regex.is_active() {
                text
            } else {
                escape_for_search(&text)
            };
            let mut flags = PCRE2_MULTILINE | PCRE2_UTF;
            if !case_sensitive.is_active() {
                flags |= PCRE2_CASELESS;
            }
            match vte4::Regex::for_search(&pattern, flags) {
                Ok(regex) => terminal.search_set_regex(Some(&regex), 0),
                // An in-progress regex is invalid more often than not, so this is
                // an expected state rather than an error worth shouting about.
                Err(err) => debug!("Search pattern not usable yet: {err}"),
            }
        }
    };

    entry.connect_search_changed({
        let update = update.clone();
        move |_| update()
    });
    for toggle in [&case_sensitive, &use_regex] {
        toggle.connect_toggled({
            let update = update.clone();
            move |_| update()
        });
    }

    entry.connect_activate(glib::clone!(
        #[weak]
        terminal,
        move |_| {
            terminal.search_find_next();
        }
    ));
    next.connect_clicked(glib::clone!(
        #[weak]
        terminal,
        move |_| {
            terminal.search_find_next();
        }
    ));
    previous.connect_clicked(glib::clone!(
        #[weak]
        terminal,
        move |_| {
            terminal.search_find_previous();
        }
    ));

    (bar, entry)
}

/// The first entry of the profile dropdown: "resolve automatically".
const AUTO_PROFILE_LABEL: &str = "Auto-detect";
/// Its index. Every profile sits at its list position plus one.
const AUTO_INDEX: u32 = 0;

/// The three environment values CLI detection needs, read on the main thread so
/// they can be moved to a worker.
fn env_triplet() -> (Option<String>, Option<String>, Option<String>) {
    (
        env::var("PATH").ok(),
        env::var("HOME").ok(),
        env::var("SHELL").ok(),
    )
}

/// Resolves the CLI binary for `client` without blocking the main thread.
///
/// Detection runs `which`, stats a handful of paths, and finally `$SHELL -ic`,
/// which sources the user's rc file — seconds on a heavy shell, during which the
/// window previously could not even repaint. The result is cached process-wide,
/// so a second window or a settings change never pays for it twice.
async fn resolve_active_profile(
    profiles: Vec<crate::config::Profile>,
    preferred: Option<String>,
    path: Option<String>,
    home: Option<String>,
    shell: Option<String>,
) -> Option<crate::config::Profile> {
    // Results already known are handed to the worker rather than looked up from
    // it: the cache is a main-thread thread_local, so the worker cannot read it.
    let known: std::collections::HashMap<String, bool> = profiles
        .iter()
        .filter_map(|p| {
            crate::utils::cached_command_available(&p.command).map(|v| (p.command.clone(), v))
        })
        .collect();

    if known.len() == profiles.len() {
        debug!("Every profile command is already resolved; skipping the probe");
        return resolve_profile(&profiles, preferred.as_deref(), |command| {
            known.get(command).copied().unwrap_or(false)
        })
        .cloned();
    }

    let (chosen, discovered) = gtk4::gio::spawn_blocking(move || {
        let probe = crate::utils::SystemProbe::new(path, home, shell);
        let mut discovered: Vec<(String, bool)> = Vec::new();

        // resolve_profile short-circuits on the first usable profile, so an
        // installed first choice still costs exactly one lookup — the closure is
        // only called for commands it actually needs to know about.
        let chosen = resolve_profile(&profiles, preferred.as_deref(), |command| {
            if let Some(known) = known.get(command) {
                return *known;
            }
            if let Some((_, seen)) = discovered.iter().find(|(c, _)| c == command) {
                return *seen;
            }
            let available = probe.command_available(command);
            discovered.push((command.to_string(), available));
            available
        })
        .cloned();

        (chosen, discovered)
    })
    .await
    .unwrap_or_else(|_| {
        error!("Profile resolution panicked on the worker thread; treating as unavailable");
        (None, Vec::new())
    });

    for (command, available) in discovered {
        crate::utils::cache_command_available(&command, available);
    }
    chosen
}

/// Starts `argv` in `terminal` with exactly the environment `env`. VTE adds the app's own
/// environment under the one given unless told not to, which would bring back every variable
/// removed from `env` (`clear_env`'s session markers, a model provider's vendor variables), so
/// the block is passed as complete: `env` must hold everything the shell needs.
fn spawn_with_exact_env(
    terminal: &Terminal,
    work_dir: &str,
    argv: &[&str],
    env: &[&str],
    done: impl FnOnce(Result<glib::Pid, glib::Error>) + 'static,
) {
    terminal.spawn_async(
        PtyFlags::DEFAULT,
        Some(work_dir),
        argv,
        env,
        glib::SpawnFlags::from_bits_retain(vte4::ffi::VTE_SPAWN_NO_PARENT_ENVV as u32),
        || {},
        -1,
        None::<&gtk4::gio::Cancellable>,
        done,
    );
}

/// When `terminal` last changed on screen, kept from now on: `None` until it first does.
fn watch_terminal_output(
    terminal: &Terminal,
) -> std::rc::Rc<std::cell::Cell<Option<std::time::Instant>>> {
    let seen = std::rc::Rc::new(std::cell::Cell::new(None));
    let stamp = std::rc::Rc::clone(&seen);
    terminal.connect_contents_changed(move |_| stamp.set(Some(std::time::Instant::now())));
    seen
}

/// Whether a job other than `terminal`'s shell holds it in the foreground
/// ([`merge::foreground_job`] on its pty). A build without terminals has none.
#[cfg(feature = "terminal")]
fn terminal_runs_a_job(terminal: &Terminal) -> bool {
    terminal
        .pty()
        .is_some_and(|pty| merge::foreground_job(&pty.fd()))
}

#[cfg(not(feature = "terminal"))]
fn terminal_runs_a_job(_terminal: &Terminal) -> bool {
    false
}

/// Switches `stack` off its loading screen as soon as `terminal` prints anything, then
/// disconnects: the signal fires on every screen update for the life of the tab, and after the
/// first one there is nothing left for it to do.
fn reveal_on_first_output(terminal: &Terminal, stack: &Stack) {
    let reveal_handler: std::rc::Rc<RefCell<Option<glib::SignalHandlerId>>> =
        std::rc::Rc::new(RefCell::new(None));
    let handler_id = terminal.connect_contents_changed(glib::clone!(
        #[weak]
        stack,
        #[strong]
        reveal_handler,
        move |terminal| {
            if stack.visible_child_name().as_deref() == Some("loading") {
                debug!("Terminal content detected, switching from loading screen");
                stack.set_visible_child_name("terminal");
                // Hidden behind the loading screen, the terminal could not
                // take focus when the window opened, so it lands on a header
                // button instead. Take it now if this is the tab in view —
                // but not from an open dialog, or a keypress meant for the
                // dialog would go to the CLI.
                let take_focus = window_of(terminal).is_some_and(|obj| {
                    obj.visible_dialog().is_none()
                        && obj.imp().current_terminal().as_ref() == Some(terminal)
                });
                if take_focus {
                    terminal.grab_focus();
                }
            }
            if let Some(id) = reveal_handler.borrow_mut().take() {
                terminal.disconnect(id);
            }
        }
    ));
    reveal_handler.replace(Some(handler_id));
}

/// The `ssh -t` argv of a terminal page or drawer on another machine
/// ([`agent_core::remote::ssh_tty_argv`]), or why it cannot start: its machine must still be
/// listed in Settings ([`agent_core::remote::listed`], read at every start), so a page opened
/// from a toast, Reconnect, Restart or a thread's drawer never reaches a machine the user
/// removed.
fn remote_page_argv(
    hosts: &[agent_core::remote::RemoteHost],
    remote: &RemoteTab,
) -> Result<Vec<String>, String> {
    agent_core::remote::listed(hosts, &remote.alias)?;
    agent_core::remote::ssh_tty_argv(&remote.alias, &remote.dir, &[])
}

/// A terminal tab whose model provider refused it: nothing is spawned, and the tab (kept, with
/// the reason written into it) and a dialog say why.
fn refuse_terminal(
    parent: &super::AgentTerminalWindow,
    stack: &Stack,
    terminal: &Terminal,
    why: &str,
) {
    warn!("a terminal tab refused its start");
    stack.set_visible_child_name("terminal");
    terminal.feed(format!("{why}\r\n").as_bytes());
    present_message(parent, "Cannot Start", why);
}

/// Presents a one-button informational dialog anchored to `parent`.
fn present_message(parent: &super::AgentTerminalWindow, heading: &str, body: &str) {
    present_message_over(parent, heading, body);
}

/// A thread's subtitle: its folder, and the branch checked out when the repository's remote is
/// on GitHub (`~/git/app · feat/x`), with a tooltip naming the repository. Anything else (not
/// a repository, another host, a detached HEAD, git failing) is the folder alone.
fn thread_subtitle(
    folder: &str,
    branch: Option<&Result<agent_kit::github::PrOutcome, String>>,
) -> (String, Option<String>) {
    let Some(Ok(agent_kit::github::PrOutcome::Ready(state))) = branch else {
        return (folder.to_owned(), None);
    };
    let Some(repo) = &state.github else {
        return (folder.to_owned(), None);
    };
    (
        format!("{folder} · {}", state.branch),
        Some(format!(
            "On branch {} of {} on GitHub",
            state.branch,
            repo.slug()
        )),
    )
}

/// [`present_message`] over whichever window `parent` is in (a popped-out diff panel's, say).
fn present_message_over(parent: &impl IsA<gtk4::Widget>, heading: &str, body: &str) {
    let dialog = adw::AlertDialog::new(Some(heading), Some(body));
    dialog.add_response("close", "Close");
    dialog.set_default_response(Some("close"));
    dialog.set_close_response("close");
    dialog.present(Some(parent));
}

/// Opens `uri` in the user's browser, from the window `parent` is in. A failure is shown, since
/// the user asked for it. `what` names the page in the log ("the pull request page").
fn launch_uri(parent: &gtk4::Widget, uri: &str, what: &str) {
    let window = parent.root().and_downcast::<gtk4::Window>();
    let shown = parent.downgrade();
    let what = what.to_owned();
    gtk4::UriLauncher::new(uri).launch(
        window.as_ref(),
        None::<&gtk4::gio::Cancellable>,
        move |result| {
            if let Err(err) = result {
                warn!("Failed to open {what}: {err}");
                if let Some(parent) = shown.upgrade() {
                    present_message_over(&parent, "Could Not Open the Browser", &format!("{err}"));
                }
            }
        },
    );
}

#[cfg(test)]
thread_local! {
    /// Whether a terminal page starts its shell (or `ssh`). Tests that only need the page turn
    /// it off, so no shell of the user's and no connection to another machine is started.
    pub(super) static SPAWN_TERMINAL_PAGES: std::cell::Cell<bool> =
        const { std::cell::Cell::new(true) };
}

thread_local! {
    /// The process's one copy of the settings. GTK is single-threaded, so
    /// thread-local is process-wide in practice.
    static SHARED_CONFIG: std::rc::Rc<RefCell<crate::config::TerminalConfig>> =
        std::rc::Rc::new(RefCell::new(initial_config()));

    /// Whether a window has already reopened the previous session. Only the
    /// first window of a launch does: a later "New Window" wants one fresh
    /// tab, not a second copy of the last session.
    static SESSION_RESTORED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };

    /// Tabs mid-way through a drag from one window's tab view to another's,
    /// between the source's `page-detached` and the target's `page-attached`.
    static TRANSFERRING: RefCell<Vec<TabState>> = const { RefCell::new(Vec::new()) };

    /// Counts profile re-resolutions, so a slow one that finishes after a
    /// newer one is discarded rather than applied last.
    static PROFILE_GENERATION: super::Generation = const { super::Generation::new() };

    /// Watches config.json for hand edits, once per process.
    static CONFIG_MONITOR: RefCell<Option<gtk4::gio::FileMonitor>> = const { RefCell::new(None) };
}

/// The settings a process starts with. Tests start from defaults: loading
/// would read — and could migrate into, or copy files beside — the real
/// ~/.config of whoever runs them.
#[cfg(not(test))]
fn initial_config() -> crate::config::TerminalConfig {
    let config = crate::config::TerminalConfig::load();
    crate::config::mirror_quick_replies(config.suggest_quick_replies);
    crate::config::mirror_approval_policy(&config);
    config
}

#[cfg(test)]
fn initial_config() -> crate::config::TerminalConfig {
    crate::config::TerminalConfig::default()
}

/// After the desktop's style changed under the system theme or Automatic: every terminal and
/// diff panel, in every window, takes the colours now in effect.
fn recolour_for_system() {
    let Some(app) = gtk4::gio::Application::default().and_downcast::<gtk4::Application>() else {
        return;
    };
    let Some(window) = app
        .windows()
        .into_iter()
        .find_map(|w| w.downcast::<super::AgentTerminalWindow>().ok())
    else {
        return;
    };
    let imp = window.imp();
    let theme = crate::palette::in_effect();
    imp.for_each_terminal_everywhere(|term| Theme::apply(term, theme));
    imp.recolour_diff_panels(theme);
}

/// The window a widget currently sits in.
///
/// Signal handlers on a tab's widgets look their window up through this
/// rather than capturing it: a tab can be dragged into another window, and a
/// captured one would keep answering for a tab it no longer holds.
fn window_of(widget: &impl IsA<gtk4::Widget>) -> Option<super::AgentTerminalWindow> {
    widget
        .as_ref()
        .root()
        .and_downcast::<super::AgentTerminalWindow>()
}

/// Settings shared by every window.
///
/// Each window used to load its own copy and save the whole of it, so a change
/// made in one window was reverted by the next save from any other — even a
/// zoom. Hand edits to config.json are picked up as they happen; see
/// [`AgentTerminalWindow::watch_config_file`].
pub struct SharedConfig(std::rc::Rc<RefCell<crate::config::TerminalConfig>>);

impl Default for SharedConfig {
    fn default() -> Self {
        Self(SHARED_CONFIG.with(std::rc::Rc::clone))
    }
}

impl std::ops::Deref for SharedConfig {
    type Target = RefCell<crate::config::TerminalConfig>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// When a [`AgentTerminalWindow::config_switch`] writes its flag.
#[derive(Clone, Copy)]
pub(super) enum SaveWhen {
    /// Set on every change, saved through the debounce.
    Debounced(fn(&mut crate::config::TerminalConfig, bool)),
    /// Set only when it differs and written at once, with a toast if the file could not be:
    /// a security switch a stale read or a crash in the debounce must not bring back.
    Now(fn(&mut crate::config::TerminalConfig, bool)),
    /// The row's `then` sets and saves it through the setting's own setter.
    Owned,
}

/// Internal state for the AgentTerminalWindow.
#[derive(Default)]
pub struct AgentTerminalWindow {
    pub header: RefCell<Option<adw::HeaderBar>>,
    pub window_title: RefCell<Option<adw::WindowTitle>>,
    pub tab_view: RefCell<Option<adw::TabView>>,
    /// One entry per open tab. Pruned when a page is detached.
    tabs: RefCell<Vec<TabState>>,
    pub config: SharedConfig,
    /// The settings dialog's font-scale spin, while it is open, so zooming
    /// from the keyboard keeps it in step instead of leaving it stale.
    font_scale_spin: RefCell<glib::WeakRef<gtk4::SpinButton>>,
    /// Redraws the settings dialog's Saved Prompts group from the config, while it is open (it
    /// holds the group weakly): run when a reload of the file changed the saved prompts.
    saved_prompts_redraw: RefCell<Option<std::rc::Rc<dyn Fn()>>>,
    /// The profile resolved at startup, cached so opening a new tab does not
    /// re-run resolution (which may block on an interactive shell) on the UI
    /// thread. Refreshed when the selected profile changes.
    pub active_profile: RefCell<Option<Profile>>,
    /// A queued config save, cancelled and re-armed whenever a setting changes
    /// again before it fires. Held so it can also be flushed on window close.
    pending_save: RefCell<Option<glib::SourceId>>,
    /// Resume requests that arrived before the tab view existed.
    pending_resumes: RefCell<Vec<ResumeRequest>>,
    /// Set once the window settles on the welcome screen, which has no tab
    /// view and never will — so a resume must not wait for one.
    no_cli: std::cell::Cell<bool>,
    /// Set while a transcript quota check is running off-thread, so a slow
    /// disk cannot stack up overlapping checks.
    quota_poll_running: std::cell::Cell<bool>,
    /// The registry key of the thread page last shown in this window: where a terminal page's
    /// "Send … to Thread" goes. A key no longer in the registry (the thread closed or moved to
    /// another window) means there is nowhere to send.
    last_chat_key: std::cell::Cell<Option<u64>>,
    /// Where the quota poll found each 2.x session's transcript, by (store, session id), so a
    /// poll does not list the store's directories again. A new session id is a new key.
    transcript_paths: RefCell<std::collections::HashMap<(String, String), std::path::PathBuf>>,
    /// Wraps the tab view, for short confirmations that need no dialog.
    toast_overlay: RefCell<Option<adw::ToastOverlay>>,
    /// The screen reader's live regions (`announce.rs`).
    live: announce::LiveRegions,
    /// The header's "New Thread With" submenu, refilled when agent detection finishes.
    new_with_menu: RefCell<Option<gtk4::gio::Menu>>,
    /// The header's "New Thread in Existing Folder With" submenu, refilled when agent detection finishes.
    new_with_folder_menu: RefCell<Option<gtk4::gio::Menu>>,
    /// The yellow dot on the window menu button, shown while a newer release is known.
    update_dot: RefCell<Option<gtk4::Widget>>,
    /// The window menu's last section: "Check for Updates…", or "Download Update X…" once a
    /// newer release is known.
    update_menu: RefCell<Option<gtk4::gio::Menu>>,
    /// The stored threads as of the last load (archived included): the sidebar draws from this
    /// and never reads the store itself. Reloaded off the main thread when the store changes.
    summaries: RefCell<Option<Vec<agent_kit::store::ThreadSummary>>>,
    /// The tags' colours, loaded with `summaries`.
    tag_colours: RefCell<std::collections::BTreeMap<String, agent_core::thread_tag::TagColour>>,
    /// Ask Several participant → source, loaded with the thread summaries.
    compare_sources: RefCell<std::collections::HashMap<String, String>>,
    /// The comparison shelves of this window's built threads.
    compare_strips: RefCell<Vec<std::rc::Rc<ask_several::CompareStrip>>>,
    summaries_loading: std::cell::Cell<bool>,
    /// The "stop running threads and close?" question is on screen.
    close_prompt_open: std::cell::Cell<bool>,
    /// The "continue in an agent that edits unasked?" question is on screen.
    unasked_prompt_open: std::cell::Cell<bool>,
    /// The user agreed to stop busy threads: the next close request goes through.
    close_confirmed: std::cell::Cell<bool>,
    /// The window is waiting for its agents to exit before it goes ([`closing`]).
    closing: RefCell<Option<std::rc::Rc<closing::Closing>>>,
    /// The wait is over: the next close request destroys the window.
    close_done: std::cell::Cell<bool>,
    /// Sticky even when closing needs no screen or wait.
    closing_started: std::cell::Cell<bool>,
    /// Debounced Agent settings edits to flush before the window goes.
    agent_edits: RefCell<Vec<std::rc::Weak<agents_prefs::EditDebounce>>>,
    /// Extra processes the next close waits on, as if they were threads' agents (tests).
    #[cfg(test)]
    test_stops: RefCell<Vec<closing::StopTarget>>,
    /// Every toast shown, so a test can read it and press its button.
    #[cfg(test)]
    test_toasts: RefCell<Vec<adw::Toast>>,
    /// Each thread's one "needs approval / has a question" toast, shown or queued, and how many
    /// asks it stands for: a later ask updates it, never stacks another, and showing the thread
    /// or answering its asks dismisses it.
    attention_toasts: RefCell<std::collections::HashMap<String, (adw::Toast, u32)>>,
    /// A change arrived while a reload was running: load again when it ends.
    summaries_stale: std::cell::Cell<bool>,
    /// The sidebar's "Show Archived" toggle.
    show_archived: std::cell::Cell<bool>,
    /// A new thread asked for while agents were still being detected: what to create once the
    /// default agent is known.
    pending_new_thread: RefCell<Option<threads::PendingNewThread>>,
    /// The thread page last in view: left blank, it is discarded when another page is shown.
    shown_thread: RefCell<Option<String>>,
    /// The thread sidebar beside the pages.
    split_view: RefCell<Option<adw::OverlaySplitView>>,
    sidebar: RefCell<Option<std::rc::Rc<threads::Sidebar>>>,
    /// Last schedule read for every thread. `None` is unreadable or not loaded; an empty map
    /// is a successful read with no schedules. Sidebar drawing never performs store I/O.
    schedule_badges:
        RefCell<Option<std::collections::HashMap<String, super::sidebar_model::ScheduleBadge>>>,
    /// The toggle button in the header bar controlling the sidebar.
    pub(super) sidebar_toggle: RefCell<Option<gtk4::ToggleButton>>,
    /// Where the sidebar toggle goes: first in the header, at its outer edge.
    pub(super) sidebar_slot: RefCell<Option<gtk4::Box>>,
    /// The count over the sidebar toggle while the sidebar is hidden: threads needing approval,
    /// else unread ones (`update_sidebar_toggle_attention`).
    pub(super) sidebar_badge: RefCell<Option<gtk4::Label>>,
    /// Where the Changes toggle goes: last in the header, at its outer edge.
    changes_slot: RefCell<Option<gtk4::Box>>,
    /// The header's Changes toggle, in a holder of its own: hidden while no page is on show.
    diff_toggle: RefCell<Option<gtk4::Widget>>,
    /// The Changes button itself, whose name says the selected page's session count.
    diff_button: RefCell<Option<gtk4::ToggleButton>>,
    /// The count over the Changes button: files the selected page's session changed.
    diff_badge: RefCell<Option<gtk4::Label>>,
    /// The tab view, or the empty state when no page is open.
    pages_stack: RefCell<Option<gtk4::Stack>>,
    /// The last session's threads are still being reopened: an empty tab view shows a loading
    /// skeleton, not the empty state.
    restoring_threads: std::cell::Cell<bool>,
    /// The empty state's "Reopen N threads from your last session" button, hidden while there
    /// is nothing to reopen.
    reopen_button: RefCell<Option<gtk4::Button>>,
    /// The content below the header: the splash and skeleton, the welcome screen, and the
    /// shell (built at once, behind them).
    boot: RefCell<Option<Stack>>,
    /// CLI detection is running.
    detecting: std::cell::Cell<bool>,
    /// Detection found a CLI and [`Self::finish_shell`] ran: the shell is live.
    shell_ready: std::cell::Cell<bool>,
    /// The header controls that act on the shell, inactive until it is live.
    shell_controls: RefCell<Vec<gtk4::Widget>>,
    /// A resume opened a page in this window (it keeps the view over a restored thread).
    resume_opened: std::cell::Cell<bool>,
    /// The thread restore put its saved thread in view (it keeps the view over 2.x tabs).
    thread_selected_by_restore: std::cell::Cell<bool>,
    /// The actions [`Self::hold_actions`] switched off until the shell is live.
    held_actions: RefCell<Vec<gtk4::gio::SimpleAction>>,
    /// Agents whose sign-in tab was opened from a banner, whose button now checks again.
    sign_in_started: RefCell<std::collections::HashSet<agent_core::adapter::Driver>>,
}

#[glib::object_subclass]
impl ObjectSubclass for AgentTerminalWindow {
    const NAME: &'static str = "AgentTerminalWindow";
    type Type = super::AgentTerminalWindow;
    type ParentType = adw::ApplicationWindow;
}

impl ObjectImpl for AgentTerminalWindow {
    fn constructed(&self) {
        self.parent_constructed();
        // Before any card is built, so its "Open in …" button starts right.
        crate::diff_tool::DiffTools::shared().set(self.config.borrow().diff_tool.clone());
        crate::editor_tool::EditorTools::shared().set(self.config.borrow().editor.clone());
        crate::diff_tool::DiffTools::shared()
            .set_expand_by_default(self.config.borrow().diffs_expanded);
        self.setup_ui();
        self.setup_actions();
        self.hold_actions();
        self.start_quota_watch();
        self.start_checkpoint_watch();
        self.watch_focus();
        self.report_config_problem();
        self.report_store_failure();
        self.flush_pending_spending_warnings();
        // Every dialog shown here closes on a press outside it, as Escape does.
        crate::dialogs::close_dialogs_on_outside_click(&*self.obj());
    }
}

impl WidgetImpl for AgentTerminalWindow {}

impl WindowImpl for AgentTerminalWindow {
    /// Flushes any debounced config save before the window goes away, so a quick
    /// zoom-then-quit does not lose the change it was still waiting to write. Agents still
    /// leaving are waited for with the window up ([`closing`]), never by blocking at quit.
    fn close_request(&self) -> glib::Propagation {
        if self.close_done.get() {
            return self.parent_close_request();
        }
        // Already closing: the closing screen has its own way out (Quit Now).
        if self.is_closing() {
            return glib::Propagation::Stop;
        }
        // Threads mid-turn or waiting for an answer: ask before stopping them.
        if !self.close_confirmed.get() && self.confirm_close_busy() {
            return glib::Propagation::Stop;
        }
        // Both before the window goes: a quick zoom-then-quit must not lose the
        // change still waiting on the debounce timer, and the tab layout is only
        // knowable while the tabs still exist.
        self.closing_started.set(true);
        self.flush_agent_edits();
        let started = std::time::Instant::now();
        self.save_open_threads_at_close();
        self.save_session();
        self.flush_pending_save();
        tracing::debug!(ms = started.elapsed().as_millis(), "close: session saved");
        // Every live thread session closes its history out before the window (and, on the last
        // window, `terminate_all`) takes the processes down. The envelopes are stored before
        // they reach the sink, so the view going away does not lose them.
        let mut stopping = self.shutdown_thread_sessions();
        stopping.extend(self.demo_stop_targets());
        #[cfg(test)]
        stopping.extend(self.test_stops.take());
        tracing::debug!(
            ms = started.elapsed().as_millis(),
            agents = stopping.len(),
            "close: sessions shut down"
        );
        // GNOME keeps a notification after its app exits, counted on the dock
        // badge until withdrawn, and nothing would be left to act on it.
        self.withdraw_notifications();
        // Nothing to wait for: no agent leaving, no write still queued for the store.
        if stopping.is_empty() && threads::store_writes_pending() == 0 {
            return self.parent_close_request();
        }
        self.begin_closing(stopping);
        glib::Propagation::Stop
    }
}
impl ApplicationWindowImpl for AgentTerminalWindow {}
impl AdwApplicationWindowImpl for AgentTerminalWindow {}

impl AgentTerminalWindow {
    /// The page in view, once the window has its tab view.
    fn selected_page(&self) -> Option<adw::TabPage> {
        self.tab_view
            .borrow()
            .as_ref()
            .and_then(|v| v.selected_page())
    }

    /// Whether `page` is the page in view.
    fn is_selected(&self, page: &adw::TabPage) -> bool {
        self.selected_page().is_some_and(|p| &p == page)
    }

    /// Runs `f` on `page`'s registry entry, if it has one. The registry stays borrowed while
    /// `f` runs, so `f` returns owned data and never calls back into the window.
    fn with_page_tab<R>(&self, page: &adw::TabPage, f: impl FnOnce(&TabState) -> R) -> Option<R> {
        self.tabs.borrow().iter().find(|t| &t.page == page).map(f)
    }

    /// [`Self::with_page_tab`], mutably.
    fn with_page_tab_mut<R>(
        &self,
        page: &adw::TabPage,
        f: impl FnOnce(&mut TabState) -> R,
    ) -> Option<R> {
        self.tabs
            .borrow_mut()
            .iter_mut()
            .find(|t| &t.page == page)
            .map(f)
    }

    /// Runs `f` on the registry entry whose diff panel is rooted at `root`, as
    /// [`Self::with_page_tab`] does.
    fn tab_by_panel<R>(&self, root: &gtk4::Box, f: impl FnOnce(&TabState) -> R) -> Option<R> {
        self.tabs
            .borrow()
            .iter()
            .find(|t| t.diff_panel.root == *root)
            .map(f)
    }

    /// Asks `dialog` over this window, then runs `answered` with whether it was answered
    /// `accept_id`, whichever the answer. The window is held while the question is open;
    /// nothing is asked once it is gone.
    fn ask(
        &self,
        dialog: adw::AlertDialog,
        accept_id: &'static str,
        answered: impl FnOnce(&Self, bool) + 'static,
    ) {
        let obj = self.obj().downgrade();
        glib::MainContext::default().spawn_local(async move {
            let Some(window) = obj.upgrade() else { return };
            let yes = crate::dialogs::confirmed(&dialog, &window, accept_id).await;
            answered(window.imp(), yes);
        });
    }

    /// Tells the user, once, that their settings file could not be used or written.
    /// Deferred to idle so the dialog has a presented window to attach to.
    fn report_config_problem(&self) {
        let Some(problem) = crate::config::take_load_problem() else {
            return;
        };
        let obj = self.obj();
        glib::idle_add_local_once(glib::clone!(
            #[weak]
            obj,
            move || present_message(&obj, "Settings Problem", &problem)
        ));
    }

    /// Focusing the window acknowledges the bell of the tab in view, the same
    /// way selecting a tab does.
    fn watch_focus(&self) {
        self.obj().connect_is_active_notify(|window| {
            if !window.is_active() {
                return;
            }
            let imp = window.imp();
            if let Some(page) = imp.selected_page() {
                imp.acknowledge_bell(&page);
            }
        });
    }

    /// Clears `page`'s pending bell, and withdraws the bell notification once
    /// no tab in any window is still waiting on it.
    fn acknowledge_bell(&self, page: &adw::TabPage) {
        self.with_page_tab_mut(page, |tab| tab.bell_pending = false);
        self.withdraw_bell_if_answered();
    }

    /// Withdraws the shared bell notification unless some tab, in any window,
    /// has rung and not been looked at.
    fn withdraw_bell_if_answered(&self) {
        let waiting = std::cell::Cell::new(false);
        self.for_each_window(|window| {
            if window.tabs.borrow().iter().any(|t| t.bell_pending) {
                waiting.set(true);
            }
        });
        if waiting.get() {
            return;
        }
        if let Some(app) = self.obj().application() {
            app.withdraw_notification("agent-terminal-bell");
        }
    }

    /// Watches config.json and applies hand edits as they are saved.
    ///
    /// Profiles and indicators have no settings UI, so editing the file while
    /// the app runs is the ordinary way to change them. Without this the app
    /// would keep its old copy and the next in-app save — a zoom — would
    /// write it back over the edit. Installed once per process.
    ///
    /// Called from the application's `startup`, not from a window: a window
    /// has no application yet while it is being constructed (GtkWindow's
    /// `application` is not a construct property), so installing it there
    /// silently never happened.
    pub fn watch_config_file(app: &adw::Application) {
        if CONFIG_MONITOR.with(|m| m.borrow().is_some()) {
            return;
        }
        let file = gtk4::gio::File::for_path(crate::config::TerminalConfig::config_path());
        let monitor = match file.monitor_file(
            gtk4::gio::FileMonitorFlags::WATCH_MOVES,
            None::<&gtk4::gio::Cancellable>,
        ) {
            Ok(monitor) => monitor,
            Err(err) => {
                warn!("Cannot watch the settings file for edits: {err}");
                return;
            }
        };

        // An editor's save arrives as several events (write, close, rename),
        // and a file read in the middle of one may not parse yet; act once
        // the burst has settled.
        let pending: std::rc::Rc<RefCell<Option<glib::SourceId>>> = std::rc::Rc::default();
        monitor.connect_changed(glib::clone!(
            #[weak]
            app,
            move |_, _, _, _| {
                if let Some(id) = pending.borrow_mut().take() {
                    id.remove();
                }
                let source = glib::timeout_add_local_once(
                    std::time::Duration::from_millis(300),
                    glib::clone!(
                        #[weak]
                        app,
                        #[strong]
                        pending,
                        move || {
                            pending.replace(None);
                            let window = app
                                .windows()
                                .into_iter()
                                .find_map(|w| w.downcast::<super::AgentTerminalWindow>().ok());
                            if let Some(window) = window {
                                window.imp().reload_config_from_disk();
                            }
                        }
                    ),
                );
                pending.replace(Some(source));
            }
        ));
        CONFIG_MONITOR.with(|m| *m.borrow_mut() = Some(monitor));
    }

    /// Applies config.json as it now stands on disk, if something other than
    /// this process changed it.
    fn reload_config_from_disk(&self) {
        // An edit made in the app but not yet written would be lost under the file's version:
        // write it first (a file changed meanwhile is kept beside it as a copy), so the reload
        // reads what the app holds.
        self.for_each_window(|window| window.flush_pending_save());
        let change = self.config.borrow().check_disk();
        let new = match change {
            crate::config::DiskChange::Unchanged => return,
            crate::config::DiskChange::Invalid(problem) => {
                warn!("{problem}");
                // An editor that autosaves mid-edit produces a run of broken
                // versions; one dialog at a time is enough.
                if self.obj().visible_dialog().is_none() {
                    present_message(&self.obj(), "Settings File Has an Error", &problem);
                }
                return;
            }
            crate::config::DiskChange::Updated(new) => new,
        };

        info!("Settings file changed on disk; applying it");
        let (profiles_changed, clear_changed, theme_changed, prompts_changed) = {
            let old = self.config.borrow();
            (
                old.default_profile != new.default_profile || old.profiles != new.profiles,
                old.clear_env != new.clear_env,
                old.theme != new.theme || old.theme_pair() != new.theme_pair(),
                old.saved_prompts != new.saved_prompts,
            )
        };
        *self.config.borrow_mut() = *new;
        if prompts_changed {
            // An open Saved Prompts group would otherwise show, and edit, the old list.
            self.for_each_window(|window| {
                let redraw = window.saved_prompts_redraw.borrow().clone();
                if let Some(redraw) = redraw {
                    redraw();
                }
            });
        }
        self.refresh_local_contexts();
        if clear_changed {
            // An agent's env file is read against these patterns: read them again, at once, so a
            // launch (which only uses a resolution already made) finds every agent resolved.
            threads::forget_resolutions();
            self.refresh_agent_data(threads::Probes::IfDue);
        }
        crate::config::mirror_quick_replies(self.config.borrow().suggest_quick_replies);
        crate::config::mirror_approval_policy(&self.config.borrow());
        crate::diff_tool::DiffTools::shared().set(self.config.borrow().diff_tool.clone());
        crate::editor_tool::EditorTools::shared().set(self.config.borrow().editor.clone());
        crate::diff_tool::DiffTools::shared()
            .set_expand_by_default(self.config.borrow().diffs_expanded);

        if theme_changed {
            let config = self.config.borrow();
            crate::palette::apply(config.theme, config.theme_pair());
        }
        let (theme, scrollback, scale, warning) = {
            let config = self.config.borrow();
            (
                config.theme,
                config.scrollback_lines,
                // Held to the setting's range when read (`TerminalConfig::normalize`); again
                // here, as every other way in is.
                crate::style::clamp_text_scale(config.font_scale),
                config.context_warning,
            )
        };
        self.apply_appearance_to_all();
        // The whole app's text, whether or not a thread is open.
        crate::style::set_text_scale(scale);
        self.for_each_terminal_everywhere(|term| {
            Theme::apply(term, theme);
            term.set_scrollback_lines(i64::from(scrollback));
            term.set_font_scale(scale);
        });
        self.recolour_diff_panels(theme);
        // An open Settings dialog's font-scale spin follows too; its other
        // rows show the old values until reopened.
        self.for_each_window(|window| {
            for tab in window.tabs.borrow().iter() {
                if let Some(view) = tab.chat.as_ref().and_then(|chat| chat.view.as_ref()) {
                    view.set_text_scale(scale);
                    view.set_context_warning(warning);
                }
            }
            if let Some(spin) = window.font_scale_spin.borrow().upgrade() {
                spin.set_value(scale);
            }
        });
        if profiles_changed {
            // Ceiling: the header's profile menus and the indicators are built
            // with the window; new windows show the edited lists.
            self.refresh_profile_selection();
        }
    }

    /// Returns the terminal of the currently selected tab, if any.
    fn current_terminal(&self) -> Option<Terminal> {
        let page = self.selected_page()?;
        self.with_page_tab(&page, |t| {
            // A thread's drawer shell counts only while it has the keyboard: copy, paste and
            // search otherwise belong to the chat.
            (t.chat.is_none() || t.terminal.has_focus()).then(|| t.terminal.clone())
        })
        .flatten()
    }

    /// Applies a closure to every open tab's terminal.
    fn for_each_terminal(&self, f: impl Fn(&Terminal)) {
        for tab in self.tabs.borrow().iter() {
            f(&tab.terminal);
        }
    }

    /// Applies a closure to every window of the application, this one included.
    /// Settings are shared, so a change made in one window applies to all.
    fn for_each_window(&self, f: impl Fn(&Self)) {
        let Some(app) = self.obj().application() else {
            f(self);
            return;
        };
        for window in app.windows() {
            if let Ok(window) = window.downcast::<super::AgentTerminalWindow>() {
                f(window.imp());
            }
        }
    }

    /// Applies a closure to every tab's terminal in every window.
    fn for_each_terminal_everywhere(&self, f: impl Fn(&Terminal)) {
        self.for_each_window(|window| window.for_each_terminal(&f));
    }

    /// The launch directory of the currently selected tab, if tracked.
    fn current_dir(&self) -> Option<String> {
        let page = self.selected_page()?;
        // A remote page's folder is not on this machine: a new page "here" starts as usual.
        self.with_page_tab(&page, |t| t.remote.is_none().then(|| t.dir.clone()))
            .flatten()
    }

    /// Adds the window action `name`, which runs `f` (the window held weakly), and returns it.
    fn add_win_action(&self, name: &str, f: impl Fn(&Self) + 'static) -> gtk4::gio::SimpleAction {
        let action = gtk4::gio::SimpleAction::new(name, None);
        let obj = self.obj();
        action.connect_activate(glib::clone!(
            #[weak]
            obj,
            move |_, _| f(obj.imp())
        ));
        obj.add_action(&action);
        action
    }

    /// Adds the window action `name`, targeted by a profile name, which runs `f` with that
    /// profile. A missing name or an unknown profile is logged and does nothing.
    fn add_profile_action(
        &self,
        name: &'static str,
        f: impl Fn(&Self, Profile) + 'static,
    ) -> gtk4::gio::SimpleAction {
        let action = gtk4::gio::SimpleAction::new(name, Some(&String::static_variant_type()));
        let obj = self.obj();
        action.connect_activate(glib::clone!(
            #[weak]
            obj,
            move |_, target| {
                let Some(profile_name) = target.and_then(|t| t.get::<String>()) else {
                    warn!("{name} activated without a profile name");
                    return;
                };
                let imp = obj.imp();
                let profile = imp.profile_named(&profile_name);
                match profile {
                    Some(profile) => f(imp, profile),
                    None => warn!("No profile named '{profile_name}'"),
                }
            }
        ));
        obj.add_action(&action);
        action
    }

    /// The configured profile called `name`.
    fn profile_named(&self, name: &str) -> Option<Profile> {
        self.config
            .borrow()
            .profiles
            .iter()
            .find(|p| p.name == name)
            .cloned()
    }

    /// Sets up GAction handlers for context menu items.
    fn setup_actions(&self) {
        let obj = self.obj();

        self.add_win_action("copy", |imp| {
            if let Some(terminal) = imp.current_terminal() {
                debug!("Action: Copy");
                terminal.copy_clipboard_format(Format::Text);
            } else if let Some(focus) = gtk4::prelude::GtkWindowExt::focus(&*imp.obj()) {
                let _ = focus.activate_action("clipboard.copy", None);
            }
        });
        self.add_win_action("paste", |imp| {
            if let Some(terminal) = imp.current_terminal() {
                debug!("Action: Paste");
                terminal.paste_clipboard();
            } else if let Some(focus) = gtk4::prelude::GtkWindowExt::focus(&*imp.obj()) {
                let _ = focus.activate_action("clipboard.paste", None);
            }
        });

        // No accelerators: Ctrl+Shift+E is the resume chord, and Ctrl+Alt+E is the shell's own
        // (readline's shell-expand-line). Enabled by `refresh_send_actions` as the terminal's
        // menu opens, which the Menu key and Shift+F10 reach too.
        self.add_win_action("send-selection", |imp| {
            imp.send_to_thread(SendWhat::Selection)
        })
        .set_enabled(false);
        self.add_win_action("send-last-output", |imp| {
            imp.send_to_thread(SendWhat::LastOutput)
        })
        .set_enabled(false);

        // New Tab Action (bound to Ctrl+Shift+T in main.rs)
        self.add_win_action("new-tab", |imp| {
            debug!("Action: New Tab");
            imp.new_tab();
        });

        // Zoom, search and tab navigation as window actions rather than key
        // handlers on the terminal widget. Anything bound to the terminal is
        // inert the moment focus moves elsewhere — the settings dialog, the
        // search entry — which is why copy, paste and zoom used to stop working
        // in exactly the situations where you would reach for them.
        for (name, delta) in [("zoom-in", 0.1_f64), ("zoom-out", -0.1)] {
            self.add_win_action(name, move |imp| {
                let current = imp.config.borrow().font_scale;
                // Floor rather than clamp to zero: a scale of 0 renders an
                // invisible terminal with no obvious way back.
                imp.set_font_scale((current + delta).clamp(0.5, 3.0));
            });
        }
        self.add_win_action("zoom-reset", |imp| imp.set_font_scale(1.0));
        self.add_win_action("focus-next-region", |imp| {
            imp.cycle_region(true);
        });
        self.add_win_action("focus-previous-region", |imp| {
            imp.cycle_region(false);
        });
        // Bare F6 and Shift+F6: ahead of the panes, and left to a terminal's program.
        self.install_region_keys();
        self.add_win_action("search", Self::toggle_search);
        self.add_win_action("close-tab", |imp| {
            // Through the same door as the sidebar's X, so a running thread asks first.
            if let Some(key) = imp.selected_row_key() {
                imp.close_row(&key);
            }
        });

        for (name, forward) in [("next-tab", true), ("previous-tab", false)] {
            self.add_win_action(name, move |imp| {
                if let Some(view) = imp.tab_view.borrow().as_ref() {
                    // select_next_page stops at the end; wrap explicitly so
                    // cycling works the way it does in every other terminal.
                    let moved = if forward {
                        view.select_next_page()
                    } else {
                        view.select_previous_page()
                    };
                    if !moved && view.n_pages() > 0 {
                        let wrap = if forward { 0 } else { view.n_pages() - 1 };
                        view.set_selected_page(&view.nth_page(wrap));
                    }
                }
            });
        }

        // Alt+1..9 jump straight to a tab. Parameterised so one action covers all
        // nine rather than nine near-identical ones.
        let select_tab =
            gtk4::gio::SimpleAction::new("select-tab", Some(&i32::static_variant_type()));
        select_tab.connect_activate(glib::clone!(
            #[weak]
            obj,
            move |_, target| {
                let Some(index) = target.and_then(|t| t.get::<i32>()) else {
                    return;
                };
                if let Some(view) = obj.imp().tab_view.borrow().as_ref() {
                    if view.n_pages() == 0 {
                        return;
                    }
                    // -1 means "the last tab", which is what Alt+9 conventionally
                    // does regardless of how many tabs are actually open.
                    let target = if index < 0 { view.n_pages() - 1 } else { index };
                    if target < view.n_pages() {
                        view.set_selected_page(&view.nth_page(target));
                    }
                }
            }
        ));
        obj.add_action(&select_tab);

        // New Tab As <profile> and New Tab in Folder As <profile>. Parameterised
        // by profile name rather than index, so the menus stay correct if the
        // profile list changes underneath them.
        for (name, in_folder) in [("new-tab-profile", false), ("new-tab-folder-profile", true)] {
            self.add_profile_action(name, move |imp, profile| {
                if in_folder {
                    imp.new_tab_in_folder(Some(profile));
                } else {
                    imp.new_tab_with_profile(&profile);
                }
            });
        }

        // New Thread in Isolated Git Worktree, as the active profile or a named one.
        // Disabled (greyed out in menus) if git is not installed on the system. Looking runs
        // `git --version`, so it is done off the main thread; until it answers, both are off.
        let worktree = self.add_win_action("new-tab-worktree", |imp| {
            debug!("Action: New Thread in Isolated Git Worktree");
            imp.new_tab_in_worktree(None);
        });
        let worktree_profile =
            self.add_profile_action("new-tab-worktree-profile", |imp, profile| {
                imp.new_tab_in_worktree(Some(profile));
            });
        worktree.set_enabled(false);
        worktree_profile.set_enabled(false);
        let (worktree, worktree_profile) = (worktree.downgrade(), worktree_profile.downgrade());
        glib::MainContext::default().spawn_local(async move {
            let found = gtk4::gio::spawn_blocking(agent_kit::git::git_installed)
                .await
                .unwrap_or(false);
            for action in [worktree.upgrade(), worktree_profile.upgrade()]
                .into_iter()
                .flatten()
            {
                action.set_enabled(found);
            }
        });

        // Ctrl+Alt+1..9 open the Nth profile, so switching CLI (e.g. to Gemini
        // when Claude runs out of tokens) needs no menu. Indexed because an
        // accelerator is bound once per app, before any profile list is known.
        let new_tab_profile_at =
            gtk4::gio::SimpleAction::new("new-tab-profile-at", Some(&i32::static_variant_type()));
        new_tab_profile_at.connect_activate(glib::clone!(
            #[weak]
            obj,
            move |_, target| {
                let Some(index) = target.and_then(|t| t.get::<i32>()) else {
                    return;
                };
                let imp = obj.imp();
                let profile = usize::try_from(index)
                    .ok()
                    .and_then(|i| imp.config.borrow().profiles.get(i).cloned());
                match profile {
                    Some(profile) => imp.new_tab_with_profile(&profile),
                    None => debug!("No profile at position {index}"),
                }
            }
        ));
        obj.add_action(&new_tab_profile_at);

        // Restart Session Action. restart_tab already existed with exactly the
        // right semantics but was reachable only as a side effect of closing the
        // settings dialog — there was no way to ask for it directly.
        self.add_win_action("restart-tab", |imp| {
            debug!("Action: Restart Session");
            if let Some(page) = imp.selected_page() {
                imp.restart_tab(&page);
            }
        });

        // Checkpoint the current tab's working tree now, whatever the setting:
        // asking is an explicit choice.
        self.add_win_action("checkpoint-now", |imp| {
            debug!("Action: Checkpoint Now");
            if let Some(page) = imp.selected_page() {
                imp.request_checkpoint(&page, true);
            }
        });
        // Pins the shown thread to the top of the sidebar, or unpins it.
        self.add_win_action("toggle-pin", |imp| {
            debug!("Action: Pin or Unpin Thread");
            if let Some(thread) = imp.current_thread() {
                let pinned = imp
                    .summary_of(&thread)
                    .is_some_and(|s| s.pin_rank.is_some());
                imp.change_pin(
                    &thread,
                    if pinned {
                        thread_menu::PinChange::Unpin
                    } else {
                        thread_menu::PinChange::Pin { at: None }
                    },
                );
            }
        });
        self.add_win_action("toggle-diff", |imp| {
            debug!("Action: Toggle Diff Panel");
            imp.toggle_diff_panel();
        });

        // 3.0: the thread sidebar and a thread's terminal drawer.
        self.add_win_action("toggle-sidebar", Self::toggle_sidebar);
        self.add_win_action("toggle-drawer", Self::toggle_drawer);

        // New Thread With <agent>, by driver key.
        let new_thread_agent =
            gtk4::gio::SimpleAction::new("new-thread-agent", Some(&String::static_variant_type()));
        new_thread_agent.connect_activate(glib::clone!(
            #[weak]
            obj,
            move |_, target| {
                let driver = target
                    .and_then(|t| t.get::<String>())
                    .and_then(|k| crate::window::sidebar_model::parse_driver(&k));
                obj.imp().new_chat_thread_here(driver);
            }
        ));
        obj.add_action(&new_thread_agent);

        // New Thread in Existing Folder With <agent>, by driver key.
        let new_thread_agent_folder = gtk4::gio::SimpleAction::new(
            "new-thread-agent-folder",
            Some(&String::static_variant_type()),
        );
        new_thread_agent_folder.connect_activate(glib::clone!(
            #[weak]
            obj,
            move |_, target| {
                let driver = target
                    .and_then(|t| t.get::<String>())
                    .and_then(|k| crate::window::sidebar_model::parse_driver(&k));
                obj.imp().new_tab_in_folder_for_driver(driver);
            }
        ));
        obj.add_action(&new_thread_agent_folder);

        self.add_win_action("review-environment", Self::review_current_environment);

        // New Terminal Thread as <profile>: the 2.x terminal page, for any profile.
        let new_terminal = gtk4::gio::SimpleAction::new(
            "new-terminal-profile",
            Some(&String::static_variant_type()),
        );
        new_terminal.connect_activate(glib::clone!(
            #[weak]
            obj,
            move |_, target| {
                let Some(name) = target.and_then(|t| t.get::<String>()) else {
                    return;
                };
                let imp = obj.imp();
                match imp.profile_named(&name) {
                    Some(profile) => {
                        let dir = profile_tab_dir(profile.dir.as_deref(), imp.current_dir());
                        imp.add_terminal_tab(Some(&profile), dir.as_deref());
                    }
                    None => warn!("No profile named '{name}'"),
                }
            }
        ));
        obj.add_action(&new_terminal);

        // New Terminal Thread on Another Machine…: the user's own ssh, to a machine listed in
        // Settings. Only ever on this action, never at startup.
        self.add_win_action("new-remote-terminal", |imp| {
            debug!("Action: New Terminal Thread on Another Machine");
            imp.show_remote_terminal_dialog();
        });
        // New Thread on Another Machine…: Claude or Codex there, through the same ssh. The
        // machine is asked only once the user presses Create.
        self.add_win_action("new-remote-thread", |imp| {
            debug!("Action: New Thread on Another Machine");
            imp.show_remote_thread_dialog();
        });

        // New Tab in Folder Action (opens a folder picker)
        self.add_win_action("new-tab-folder", |imp| {
            debug!("Action: New Tab in Folder");
            imp.new_tab_in_folder(None);
        });

        // Resume Session Action (prompts for a session ID)
        self.add_win_action("resume-session", |imp| {
            debug!("Action: Resume Session");
            imp.show_session_browser(None);
        });
        self.add_win_action("preferences", |imp| {
            debug!("Action: Preferences");
            imp.show_preferences();
        });
        self.add_win_action("agents", |imp| {
            debug!("Action: Running Agents");
            super::agents::show(&imp.obj());
        });
        self.add_win_action("spending", |imp| {
            debug!("Action: Spending");
            imp.show_spending();
        });
        self.add_win_action("schedules", |imp| {
            debug!("Action: Scheduled Prompts");
            imp.show_schedules_manager();
        });
        self.add_win_action("schedule", |imp| {
            debug!("Action: Schedule Prompt");
            imp.open_active_schedule_dialog();
        });
        self.add_win_action("shortcuts", |imp| {
            debug!("Action: Keyboard Shortcuts");
            imp.show_shortcuts();
        });
        self.add_win_action("about", |imp| {
            debug!("Action: About");
            imp.show_about();
        });

        self.add_win_action("support", |imp| {
            debug!("Action: Support Agent Terminal");
            imp.show_support();
        });

        let updates_action = gtk4::gio::SimpleAction::new("check-updates", None);
        updates_action.connect_activate(glib::clone!(
            #[weak]
            obj,
            move |action, _| {
                debug!("Action: Check for Updates");
                // Already found at startup: show it, no second request.
                if let Some(release) = known_update() {
                    obj.imp().show_update_result(Ok(release));
                    return;
                }
                // One check at a time: enabled again when its answer is shown.
                action.set_enabled(false);
                obj.imp().check_for_updates(action.clone());
            }
        ));
        obj.add_action(&updates_action);

        // Both targeted by profile name, like the new-tab-as actions.
        for name in ["resume-session-profile", "continue-in"] {
            let action = gtk4::gio::SimpleAction::new(name, Some(&String::static_variant_type()));
            action.connect_activate(glib::clone!(
                #[weak]
                obj,
                move |_, target| {
                    let Some(profile_name) = target.and_then(|t| t.get::<String>()) else {
                        warn!("{name} activated without a profile name");
                        return;
                    };
                    debug!("Action: {name} {profile_name}");
                    let imp = obj.imp();
                    if name == "continue-in" {
                        imp.continue_in(&profile_name);
                    } else {
                        imp.show_session_browser(Some(&profile_name));
                    }
                }
            ));
            obj.add_action(&action);
        }
    }

    /// Adds the configured status indicators to the header bar.
    ///
    /// This replaces a single hard-coded Ansible-drift button whose source path
    /// no longer existed. Because a missing file read as "no drift", it rendered
    /// a green shield permanently — reporting a healthy system it had never
    /// actually checked. Indicators are data now, and unreadable is its own
    /// state rather than a synonym for fine.
    fn add_status_indicators(&self, header: &adw::HeaderBar) {
        let indicators = self.config.borrow().indicators.clone();
        if indicators.len() > crate::config::MAX_INDICATORS {
            warn!(
                "{} indicators configured; showing the first {}",
                indicators.len(),
                crate::config::MAX_INDICATORS
            );
        }

        for indicator in indicators.into_iter().take(crate::config::MAX_INDICATORS) {
            let button = gtk4::Button::builder()
                .icon_name(&indicator.icon_unknown)
                .tooltip_text(format!("{}: checking…", indicator.label))
                .build();
            button.update_property(&[gtk4::accessible::Property::Label(&format!(
                "{}: checking…",
                indicator.label
            ))]);
            header.pack_end(&button);
            self.drive_indicator(button, indicator);
        }
    }

    /// Evaluates one indicator now, and on its refresh interval if it has one.
    fn drive_indicator(&self, button: Button, indicator: crate::config::Indicator) {
        let obj = self.obj();
        // The latest detail, so the click handler shows what the button reflects
        // rather than re-reading and possibly disagreeing with its own icon.
        let detail = std::rc::Rc::new(RefCell::new(String::new()));

        button.connect_clicked(glib::clone!(
            #[weak]
            obj,
            #[strong]
            detail,
            #[strong]
            indicator,
            move |_| {
                obj.imp()
                    .present_indicator_detail(&indicator, &detail.borrow());
            }
        ));

        let refresh = indicator.refresh_secs;
        // Weak, so the refresh timer ends with the window instead of keeping its
        // button alive and running the check forever after the window closes.
        let button = button.downgrade();
        // One check at a time: a check slower than the refresh interval would
        // otherwise overlap the next, and the older result could land last.
        let in_flight = std::rc::Rc::new(std::cell::Cell::new(false));
        // The state the last evaluation landed in, so only a transition is logged at info.
        let last_kind: std::rc::Rc<std::cell::Cell<Option<IndicatorKind>>> =
            std::rc::Rc::new(std::cell::Cell::new(None));
        let evaluate = move || -> bool {
            let Some(button) = button.upgrade() else {
                return false;
            };
            if in_flight.replace(true) {
                return true;
            }
            let indicator = indicator.clone();
            let detail = detail.clone();
            let in_flight = in_flight.clone();
            let last_kind = last_kind.clone();
            glib::MainContext::default().spawn_local(async move {
                let source = indicator.source.clone();
                // A configured command is arbitrary and may block; it never runs
                // on the main thread.
                let state = blocking_or(
                    move || crate::utils::read_indicator(&source),
                    crate::utils::IndicatorState::Unknown {
                        reason: "Indicator check panicked".to_string(),
                    },
                )
                .await;
                in_flight.set(false);

                let (icon, css, tooltip) = match &state {
                    crate::utils::IndicatorState::Ok { detail } => {
                        let first_line =
                            detail.lines().find(|l| !l.trim().is_empty()).map(str::trim);
                        let tooltip = match first_line {
                            Some(line) => {
                                if line.starts_with(&format!("{}:", indicator.label))
                                    || line.starts_with(&indicator.label)
                                {
                                    line.to_string()
                                } else {
                                    format!("{}: {line}", indicator.label)
                                }
                            }
                            None => format!("{}: OK", indicator.label),
                        };
                        (&indicator.icon_ok, "success-indicator", tooltip)
                    }
                    crate::utils::IndicatorState::Warn { .. } => (
                        &indicator.icon_warn,
                        "warning-indicator",
                        format!("{}: needs attention", indicator.label),
                    ),
                    crate::utils::IndicatorState::Unknown { reason } => (
                        &indicator.icon_unknown,
                        "unknown-indicator",
                        format!("{}: unknown — {reason}", indicator.label),
                    ),
                };

                let kind = IndicatorKind::of(&state);
                if indicator_log_at_info(last_kind.replace(Some(kind)), kind) {
                    info!("Indicator {}", tooltip);
                } else {
                    debug!("Indicator {}", tooltip);
                }
                button.set_icon_name(icon);
                button.set_tooltip_text(Some(&tooltip));
                button.update_property(&[gtk4::accessible::Property::Label(&tooltip)]);
                for class in [
                    "success-indicator",
                    "warning-indicator",
                    "unknown-indicator",
                ] {
                    button.remove_css_class(class);
                }
                button.add_css_class(css);
                detail.replace(state.detail().to_string());
            });
            true
        };

        evaluate();

        // Re-check on an interval where one is configured. The predecessor read
        // its source once at window construction and never again, so a drift that
        // appeared later was never shown.
        if let Some(secs) = refresh.filter(|s| *s > 0) {
            glib::timeout_add_local(std::time::Duration::from_secs(secs), move || {
                if evaluate() {
                    glib::ControlFlow::Continue
                } else {
                    glib::ControlFlow::Break
                }
            });
        }
    }

    /// Shows an indicator's detail, and for SendToTerminal offers to hand it over.
    fn present_indicator_detail(&self, indicator: &crate::config::Indicator, detail: &str) {
        let obj = self.obj();
        let body = if detail.trim().is_empty() {
            "All systems healthy. No warnings or issues detected.".to_string()
        } else {
            detail.to_string()
        };

        if indicator.action == crate::config::IndicatorAction::ShowOutput
            || detail.trim().is_empty()
        {
            present_message(&obj, &indicator.label, &body);
            return;
        }

        // SendToTerminal types content into a live agent's stdin. That was a
        // default affordance when the only source was one hard-coded file; with
        // user-configurable sources it has to be an explicit, previewed choice.
        let dialog = confirm_dialog(
            &indicator.label,
            &body,
            ("close", "Close"),
            ("send", "Send to Session"),
            adw::ResponseAppearance::Suggested,
            false,
        );

        let detail = detail.to_string();
        dialog.connect_response(
            None,
            glib::clone!(
                #[weak]
                obj,
                move |_, response| {
                    if response != "send" {
                        return;
                    }
                    if let Some(terminal) = obj.imp().current_terminal() {
                        terminal.feed_child(detail.as_bytes());
                    }
                }
            ),
        );
        dialog.present(Some(obj.upcast_ref::<gtk4::Widget>()));
    }

    /// Initializes the user interface, switching between terminal and welcome screen.
    fn setup_ui(&self) {
        let obj = self.obj();
        debug!("Setting up UI for Agent Terminal");

        obj.set_default_width(950);
        obj.set_default_height(650);
        // With breakpoints, the window's own size request is its minimum, not its content's.
        obj.set_size_request(MIN_WINDOW.0, MIN_WINDOW.1);
        obj.set_title(Some("Agent Terminal"));
        // The whole app's colours, from the configured theme, before anything draws.
        {
            let config = self.config.borrow();
            crate::palette::apply(config.theme, config.theme_pair());
            // And its text scale: the sidebar and Settings follow it, not only the threads.
            crate::style::set_text_scale(config.font_scale);
        }
        crate::palette::set_on_system_change(recolour_for_system);

        let content = Box::builder().orientation(Orientation::Vertical).build();

        // Modern AdwHeaderBar
        let window_title = adw::WindowTitle::new("Agent Terminal", "");
        let header = adw::HeaderBar::builder()
            .title_widget(&window_title)
            .build();

        let settings_btn = gtk4::Button::builder()
            .icon_name("at-emblem-system-symbolic")
            .tooltip_text("Settings (Ctrl+,)")
            .build();
        settings_btn.update_property(&[gtk4::accessible::Property::Label("Settings")]);
        settings_btn.connect_clicked(glib::clone!(
            #[weak]
            obj,
            move |_| {
                let imp = obj.imp();
                imp.show_preferences();
            }
        ));
        // The Changes toggle goes last, at the outer edge, as the Threads toggle is first at the
        // other (`build_shell` fills it).
        let changes_slot = Box::new(Orientation::Horizontal, 0);
        header.pack_end(&changes_slot);
        *self.changes_slot.borrow_mut() = Some(changes_slot);
        header.pack_end(&settings_btn);

        // Configured status indicators, if any.
        self.add_status_indicators(&header);

        content.append(&header);
        *self.header.borrow_mut() = Some(header);
        *self.window_title.borrow_mut() = Some(window_title);

        // While detection runs (off the main thread, so this animates): the splash, then, if it
        // is still running, a skeleton of the shell. The real UI crossfades in over either.
        let boot = Stack::builder()
            .vexpand(true)
            .transition_type(gtk4::StackTransitionType::Crossfade)
            .transition_duration(loading::CROSSFADE_MS)
            .build();
        let (page, name) = self.loading_page();
        boot.add_named(&page, Some(name));
        // The screen reader's live regions ride over everything, drawn nowhere.
        let stage = gtk4::Overlay::builder().child(&boot).vexpand(true).build();
        stage.add_overlay(&self.build_live_regions());
        content.append(&stage);
        obj.set_content(Some(&content));

        // The chat shell is built now, behind the splash, not once detection is done: the thread
        // list, the threads left open and the agents' scan all load while it runs, and the
        // thread in view is read, built and its session started before the splash gives way.
        // Detection only decides what comes after it (`finish_shell`, or the welcome screen).
        let ready = Box::builder()
            .orientation(Orientation::Vertical)
            .vexpand(true)
            .build();
        self.build_shell(&ready);
        boot.add_named(&ready, Some("ready"));
        *self.boot.borrow_mut() = Some(boot);
        self.detect_cli();
    }

    /// What the window shows while it loads: the splash, or, with `skip_load_animation`, the
    /// shell's skeleton straight away. With its name in the boot stack.
    fn loading_page(&self) -> (gtk4::Widget, &'static str) {
        let config = self.config.borrow();
        if config.skip_load_animation {
            (
                loading::shell(!config.sidebar_collapsed, config.sidebar_width),
                "skeleton",
            )
        } else {
            (loading::splash("Looking for an AI CLI…"), "splash")
        }
    }

    /// How long to wait, `elapsed` into loading, before revealing what loaded: the rest of the
    /// splash's minimum, or nothing when the animation is skipped.
    fn splash_hold(&self, elapsed: std::time::Duration) -> std::time::Duration {
        if self.config.borrow().skip_load_animation {
            return std::time::Duration::ZERO;
        }
        std::time::Duration::from_millis(loading::SPLASH_MIN_MS).saturating_sub(elapsed)
    }

    /// Looks for the CLI (off the main thread) behind the splash, then shows the shell, or the
    /// welcome screen when there is none, once the splash has had its minimum time.
    fn detect_cli(&self) {
        let obj = self.obj();
        let Some(boot) = self.boot.borrow().clone() else {
            return;
        };
        self.detecting.set(true);
        let started = std::time::Instant::now();
        let show_sidebar = !self.config.borrow().sidebar_collapsed;
        let sidebar_width = self.config.borrow().sidebar_width;
        glib::timeout_add_local_once(
            std::time::Duration::from_millis(loading::SKELETON_AFTER_MS),
            glib::clone!(
                #[weak]
                boot,
                move || {
                    if boot.visible_child_name().as_deref() == Some("splash") {
                        boot.add_named(
                            &loading::shell(show_sidebar, sidebar_width),
                            Some("skeleton"),
                        );
                        boot.set_visible_child_name("skeleton");
                    }
                }
            ),
        );

        let (profiles, preferred) = {
            let config = self.config.borrow();
            (config.profiles.clone(), config.default_profile.clone())
        };
        let (path, home, shell) = env_triplet();

        glib::MainContext::default().spawn_local(glib::clone!(
            #[weak]
            obj,
            async move {
                let resolved = resolve_active_profile(profiles, preferred, path, home, shell).await;

                let imp = obj.imp();
                *imp.active_profile.borrow_mut() = resolved.clone();
                imp.detecting.set(false);
                // What detection decides happens now (behind the splash); only the reveal waits
                // for the splash's minimum.
                let hold = imp.splash_hold(started.elapsed());

                if let Some(ref profile) = resolved {
                    info!(
                        "Profile '{}' resolved to '{}', showing the shell",
                        profile.name, profile.command
                    );
                    imp.finish_shell(Some(profile));
                    glib::timeout_add_local_once(
                        hold,
                        glib::clone!(
                            #[weak]
                            obj,
                            move || {
                                obj.imp().reveal_shell();
                                obj.imp().offer_setup_on_first_run();
                            }
                        ),
                    );
                } else {
                    warn!("No compatible CLI detected, setting up welcome UI");
                    let welcome = Box::builder()
                        .orientation(Orientation::Vertical)
                        .vexpand(true)
                        .build();
                    imp.setup_welcome_ui(&welcome);
                    if let Some(boot) = imp.boot.borrow().as_ref() {
                        if let Some(old) = boot.child_by_name("welcome") {
                            boot.remove(&old);
                        }
                        boot.add_named(&welcome, Some("welcome"));
                    }
                    glib::timeout_add_local_once(
                        hold,
                        glib::clone!(
                            #[weak]
                            obj,
                            move || {
                                obj.imp().show_boot_page("welcome");
                                obj.imp().offer_setup_on_first_run();
                            }
                        ),
                    );
                }
            }
        ));
    }

    /// Crossfades the boot stack to `name` and, once the fade is over, removes the loading and
    /// welcome pages it left (never the shell, which lives for the window).
    fn show_boot_page(&self, name: &str) {
        let Some(boot) = self.boot.borrow().clone() else {
            return;
        };
        boot.set_visible_child_name(name);
        let stale: Vec<&'static str> = ["splash", "skeleton", "welcome"]
            .into_iter()
            .filter(|page| *page != name)
            .collect();
        drop_after_crossfade(&boot, stale);
    }

    /// The welcome screen's "Check again": the splash, and detection once more.
    fn check_again(&self) {
        // A second click while the first check runs (the page fades out, still clickable).
        if self.detecting.get() {
            return;
        }
        let Some(boot) = self.boot.borrow().clone() else {
            return;
        };
        self.no_cli.set(false);
        let (page, name) = self.loading_page();
        if let Some(old) = boot.child_by_name(name) {
            boot.remove(&old);
        }
        boot.add_named(&page, Some(name));
        self.show_boot_page(name);
        self.detect_cli();
    }

    /// Shows the finished shell (after [`Self::finish_shell`], once the splash has had its time)
    /// and brings its header controls and the window's actions back.
    fn reveal_shell(&self) {
        for control in self.shell_controls.borrow().iter() {
            control.set_sensitive(true);
        }
        for action in self.held_actions.take() {
            action.set_enabled(true);
        }
        self.show_boot_page("ready");
        self.check_updates_on_startup();
    }

    /// Switches the window's actions (every shortcut and menu entry) off while the shell is
    /// hidden behind the splash or the welcome screen, so none opens a thread nobody can see.
    /// [`Self::finish_shell`] switches back on exactly those it switched off.
    fn hold_actions(&self) {
        if self.shell_ready.get() {
            return;
        }
        let obj = self.obj();
        let mut held = self.held_actions.borrow_mut();
        for name in obj.list_actions() {
            if let Some(action) = obj
                .lookup_action(&name)
                .and_downcast::<gtk4::gio::SimpleAction>()
            {
                if action.is_enabled() {
                    action.set_enabled(false);
                    held.push(action);
                }
            }
        }
    }

    /// Builds the chat shell into `container` (sidebar, pages, the threads left open) and starts
    /// everything it loads. Its header controls wait for [`Self::finish_shell`].
    fn build_shell(&self, container: &Box) {
        let obj = self.obj();
        debug!("Initializing tabbed terminal UI");

        let tab_view = adw::TabView::new();
        *self.tab_view.borrow_mut() = Some(tab_view.clone());

        // Chat-first: the sidebar navigates; the tab view is the hidden page stack, with no
        // tab bar. The header has a quick "+" button for new threads on the default agent,
        // and an animated hamburger menu for thread creation options, handoffs, and resumes.
        let mut panel_buttons = Vec::new();
        if let Some(header) = self.header.borrow().as_ref() {
            // The Threads toggle goes first, at the outer edge, as the Changes toggle is last at
            // the other (`threads::setup_shell` fills it once the sidebar exists).
            let sidebar_slot = gtk4::Box::new(Orientation::Horizontal, 0);
            header.pack_start(&sidebar_slot);
            *self.sidebar_slot.borrow_mut() = Some(sidebar_slot);
            let menu_btn = animated_menu::build_animated_menu_button(&self.build_new_menu());
            // A yellow dot over the button while a newer release is known (see
            // `show_known_update`); clicks go through to the button.
            let dot = gtk4::Label::builder()
                .label("●")
                .halign(Align::End)
                .valign(Align::Start)
                .can_target(false)
                .visible(false)
                .css_classes(["update-dot"])
                .accessible_role(gtk4::AccessibleRole::Presentation)
                .build();
            let menu_overlay = gtk4::Overlay::builder().child(&menu_btn).build();
            menu_overlay.add_overlay(&dot);
            *self.update_dot.borrow_mut() = Some(dot.upcast());
            header.pack_start(&menu_overlay);

            let new_btn = Button::builder()
                .icon_name("at-list-add-symbolic")
                .tooltip_text("New Thread (Ctrl+Shift+T)")
                .build();
            new_btn.update_property(&[gtk4::accessible::Property::Label("New thread")]);
            new_btn.connect_clicked(glib::clone!(
                #[weak]
                obj,
                move |_| {
                    obj.imp().new_tab();
                }
            ));
            header.pack_start(&new_btn);

            let drawer_btn = Button::builder()
                .icon_name("at-utilities-terminal-symbolic")
                .tooltip_text("Show or Hide Terminal Drawer (Ctrl+J)")
                .action_name("win.toggle-drawer")
                .build();
            drawer_btn.update_property(&[gtk4::accessible::Property::Label(
                "Show or hide the terminal drawer",
            )]);
            // The mirror of the Threads toggle: pressed while the panel is on show
            // (`sync_diff_toggle`).
            let diff_btn = gtk4::ToggleButton::builder()
                .icon_name(crate::icons::CHANGES_PANEL_ICON)
                .tooltip_text("Show or Hide Changes (Ctrl+Shift+D)")
                .action_name("win.toggle-diff")
                .build();
            diff_btn.update_property(&[gtk4::accessible::Property::Label("Show or hide changes")]);
            // How many files the selected page's session changed (`sync_diff_badge`); clicks go
            // through to the button, and the button's own name says the count.
            let diff_badge = gtk4::Label::builder()
                .halign(Align::End)
                .valign(Align::Start)
                .can_target(false)
                .visible(false)
                .css_classes(["panel-count-badge"])
                .accessible_role(gtk4::AccessibleRole::Presentation)
                .build();
            let diff_overlay = gtk4::Overlay::builder().child(&diff_btn).build();
            diff_overlay.add_overlay(&diff_badge);
            *self.diff_badge.borrow_mut() = Some(diff_badge);
            *self.diff_button.borrow_mut() = Some(diff_btn.clone());
            // No page is on show yet: `sync_diff_toggle` reveals it.
            let diff_holder = gtk4::Box::builder().visible(false).build();
            diff_holder.append(&diff_overlay);
            match self.changes_slot.borrow().as_ref() {
                Some(slot) => slot.append(&diff_holder),
                None => header.pack_end(&diff_holder),
            }
            header.pack_end(&drawer_btn);
            *self.diff_toggle.borrow_mut() = Some(diff_holder.upcast());
            self.shell_controls.borrow_mut().extend([
                menu_btn.upcast::<gtk4::Widget>(),
                new_btn.clone().upcast::<gtk4::Widget>(),
                diff_btn.upcast(),
                drawer_btn.clone().upcast(),
            ]);
            // Both panels' toggles stay at every width, as the Threads one always has; the
            // drawer's toggle and "+" (New Thread is in the menu too) make room.
            panel_buttons.extend([drawer_btn, new_btn]);
        }
        self.setup_shell(container, &tab_view);
        self.add_narrow_breakpoint(&panel_buttons);
        // Built behind the splash: nothing to act on until it is shown.
        for control in self.shell_controls.borrow().iter() {
            control.set_sensitive(false);
        }

        // Immediately confirm tab closures (no unsaved-state prompt for a terminal).
        tab_view.connect_close_page(|view, page| {
            view.close_page_finish(page, true);
            glib::Propagation::Stop // the closure handled the close request
        });

        // The last page closing leaves the empty state (see `setup_shell`), not a closed
        // window: the threads are still in the sidebar.

        // Forget a tab's tracked state when it is removed — or, when it is being
        // dragged to another window, park it for that window to pick up.
        tab_view.connect_page_detached(glib::clone!(
            #[weak]
            obj,
            move |view, page, _| {
                let imp = obj.imp();
                let (leaving, staying): (Vec<TabState>, Vec<TabState>) =
                    imp.tabs.take().into_iter().partition(|t| &t.page == page);
                imp.tabs.replace(staying);
                for tab in &leaving {
                    // A terminal page here no longer sends to a thread that left (closed, or
                    // moved to another window, whose keys are its own).
                    if imp.last_chat_key.get() == Some(tab.key) {
                        imp.last_chat_key.set(None);
                    }
                    // A popped-out diff panel goes back into its place, which leaves (or
                    // travels to another window) with the page.
                    tab.diff_panel.dock();
                    if let Some(chat) = &tab.chat {
                        chat.slot.invalidate_pending_switch();
                        imp.unregister_thread(&chat.thread);
                    }
                }

                // A page being moved to another window. This cannot be vetoed here: the page has
                // already left, so a busy root's turn and its sub-agents are stopped with it. No
                // user path reaches this today (only tests call `transfer_page`); a future "Move
                // to Window" must check `Supervisor::root_busy` (and live sub-agents) and ask
                // before it calls `transfer_page`, never after.
                if view.is_transferring_page() {
                    for tab in &leaving {
                        if let Some(chat) = &tab.chat {
                            if let Some(supervisor) = crate::delegation::supervisor() {
                                let _ = supervisor.root_transfer_stop(&chat.thread);
                            } else if let Some(session) = chat.slot.get() {
                                session.rebind_stop();
                            }
                        }
                    }
                    TRANSFERRING.with(|parked| parked.borrow_mut().extend(leaving));
                    return;
                }
                // A notification offering to hand off a closed tab would do
                // nothing when clicked, and a closed tab's bell cannot be
                // looked at any more.
                for tab in &leaving {
                    // A closed thread page ends its session on purpose, so the stored history
                    // closes out (open items, approvals, the turn) instead of ending open.
                    if let Some(chat) = &tab.chat {
                        if let Some(supervisor) = crate::delegation::supervisor() {
                            let _ = supervisor.root_closing(&chat.thread);
                        }
                        if let Some(session) = chat.slot.get() {
                            session.shutdown(!chat.unread);
                        }
                        imp.withdraw_thread_notifications(&chat.thread);
                        imp.discard_if_blank(tab);
                    }
                    imp.withdraw_quota_notification(tab.key);
                    // A page Keep This One closes gets the Keep's own offer, never this one.
                    let thread = tab.chat.as_ref().map(|c| c.thread.clone());
                    let kept_over = thread
                        .as_deref()
                        .is_some_and(AgentTerminalWindow::worktree_offer_suppressed);
                    if let (Some(worktree), false) = (&tab.worktree, kept_over) {
                        imp.offer_worktree_removal(worktree.clone(), thread);
                    }
                }
                imp.withdraw_bell_if_answered();
            }
        ));

        // A tab dragged in from another window: adopt the state that window
        // parked. Its signal handlers find their window through the widget
        // tree (window_of), so they now answer to this one.
        tab_view.connect_page_attached(glib::clone!(
            #[weak]
            obj,
            move |_, page, _| {
                let mut adopted: Vec<TabState> = TRANSFERRING.with(|parked| {
                    let (mine, others) = parked
                        .take()
                        .into_iter()
                        .partition(|t: &TabState| &t.page == page);
                    parked.replace(others);
                    mine
                });
                if !adopted.is_empty() {
                    debug!("Adopting a tab dragged in from another window");
                    for tab in &mut adopted {
                        if let Some(chat) = &mut tab.chat {
                            // Pending source-window build/start callbacks cannot adopt a page.
                            // The destination re-resolves it behind its own store barrier.
                            chat.reset_transfer_preparation();
                            obj.imp().register_thread(&chat.thread);
                            obj.imp()
                                .resume_transferred_thread(&chat.thread, &chat.slot);
                        }
                    }
                    obj.imp().tabs.borrow_mut().extend(adopted);
                    obj.imp().start_transferred_threads();
                    obj.imp().for_each_window(|imp| imp.refresh_sidebar());
                }
            }
        ));

        // Keep the header title in sync with the active tab.
        tab_view.connect_selected_page_notify(glib::clone!(
            #[weak]
            obj,
            move |view| {
                let imp = obj.imp();
                // Looking at a tab is the acknowledgement, so clear its marker
                // and its bell. GNOME keeps a notification, and the dock's
                // unread badge, until the app withdraws it — even across
                // restarts — so one never withdrawn stays counted forever. At
                // startup nothing is pending, so this also clears a notification
                // a previous run left behind.
                if let Some(page) = view.selected_page() {
                    page.set_needs_attention(false);
                    imp.acknowledge_bell(&page);
                    // A thread page titles the window itself (title and folder).
                    if imp
                        .with_page_tab(&page, |t| t.chat.is_some())
                        .unwrap_or(false)
                    {
                        return;
                    }
                }
                let session_info = view
                    .selected_page()
                    .map(|p| p.title().to_string())
                    .unwrap_or_default();
                if let Some(window_title) = imp.window_title.borrow().as_ref() {
                    window_title.set_subtitle(&session_info);
                }
                if session_info.is_empty() {
                    obj.set_title(Some("Agent Terminal"));
                } else {
                    obj.set_title(Some(&format!("Agent Terminal — {}", session_info)));
                }
            }
        ));

        // Threads open as they were left, read while detection runs. Nothing restored shows the
        // empty state rather than a blank thread nobody asked for.
        self.restore_open_threads();
        self.refresh_sidebar();
    }

    /// Detection is done and found a CLI: the 2.x terminal pages come back (they need its
    /// profile) and queued resumes open, still behind the splash ([`Self::reveal_shell`] shows
    /// it). Once per window.
    ///
    /// A window opened *for* a resume shows that session rather than an extra blank tab beside
    /// it. Restored tabs still come back: restoring is the user's standing preference, and the
    /// resume is added to it.
    fn finish_shell(&self, profile: Option<&Profile>) {
        if self.tab_view.borrow().is_none() || self.shell_ready.replace(true) {
            return;
        }
        let pending: Vec<ResumeRequest> = self.pending_resumes.take();
        self.restore_previous_session(profile);
        for request in pending {
            self.open_resume_tab(request);
        }
        self.refresh_sidebar();
    }

    /// The narrowest windows (down to [`MIN_WINDOW`]): the sidebar overlaid, as below the collapse
    /// breakpoint, and the drawer's toggle and "+" hidden so the header fits (both stay on their
    /// shortcuts, New Thread in the menu too). Also where every resize places the Changes panel beside or over its page. Added after the collapse breakpoint, so it wins where
    /// both match.
    fn add_narrow_breakpoint(&self, panel_buttons: &[Button]) {
        let Some(split) = self.split_view.borrow().clone() else {
            return;
        };
        let narrow = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
            adw::BreakpointConditionLengthType::MaxWidth,
            NARROW_SP,
            adw::LengthUnit::Px,
        ));
        narrow.add_setter(&split, "collapsed", Some(&true.to_value()));
        for button in panel_buttons {
            narrow.add_setter(button, "visible", Some(&false.to_value()));
        }
        self.obj().add_breakpoint(narrow);

        // See the sidebar equivalent in `threads::setup_shell`: a live resize can retain the
        // window breakpoint's initial state. Keep the optional-panel buttons out of the titlebar
        // from the actual allocation so the window controls remain reachable at 360 px.
        let buttons = panel_buttons.to_vec();
        let obj = self.obj();
        let update_visibility = {
            let obj = obj.downgrade();
            move || {
                // Not allocated yet: leave the breakpoint's state alone rather than force 0 px.
                if let Some(obj) = obj.upgrade().filter(|o| o.width() > 0) {
                    let visible = obj.width() as f64 > NARROW_SP;
                    for button in &buttons {
                        button.set_visible(visible);
                    }
                }
            }
        };
        update_visibility();
        on_window_resized(obj.upcast_ref(), update_visibility);
        let weak = obj.downgrade();
        on_window_resized(obj.upcast_ref(), move || {
            if let Some(obj) = weak.upgrade() {
                obj.imp().sync_diff_toggle();
            }
        });
    }

    /// (Re)fills "New Thread With" with the agents that are installed and enabled. Detection is
    /// asynchronous, so this runs again when it finishes.
    pub(super) fn fill_new_with_menu(&self) {
        let Some(with) = self.new_with_menu.borrow().clone() else {
            return;
        };
        with.remove_all();
        let ready: Vec<_> = agent_core::adapter::Driver::ALL
            .into_iter()
            .filter(|d| self.agent_usable(*d))
            .collect();
        if ready.is_empty() {
            // An item whose action does not exist is drawn insensitive.
            let label = if crate::availability::AgentAvailability::shared().any_detecting() {
                "Detecting agents…"
            } else {
                "No agent installed and enabled"
            };
            with.append_item(&gtk4::gio::MenuItem::new(Some(label), Some("win.no-agent")));
        }
        for driver in ready {
            // The Local agent: one entry per server ready to answer, each a thread on that
            // server's profile.
            if driver.is_built_in() {
                let availability = crate::availability::AgentAvailability::shared();
                let servers: Vec<Profile> = self
                    .config
                    .borrow()
                    .local_servers()
                    .into_iter()
                    .filter(|p| !p.disabled && availability.server_ready(&p.id))
                    .cloned()
                    .collect();
                for server in servers {
                    let item = gtk4::gio::MenuItem::new(Some(&server.name), None);
                    item.set_action_and_target_value(
                        Some("win.new-tab-profile"),
                        Some(&server.name.to_variant()),
                    );
                    with.append_item(&item);
                }
                continue;
            }
            let item = gtk4::gio::MenuItem::new(Some(driver.info().label), None);
            item.set_action_and_target_value(
                Some("win.new-thread-agent"),
                Some(&driver.info().key.to_variant()),
            );
            with.append_item(&item);
        }
    }

    /// (Re)fills "New Thread in Existing Folder With" with the agents that are installed and enabled.
    pub(super) fn fill_new_with_folder_menu(&self) {
        let Some(with) = self.new_with_folder_menu.borrow().clone() else {
            return;
        };
        with.remove_all();
        let ready: Vec<_> = agent_core::adapter::Driver::ALL
            .into_iter()
            .filter(|d| self.agent_usable(*d))
            .collect();
        if ready.is_empty() {
            let label = if crate::availability::AgentAvailability::shared().any_detecting() {
                "Detecting agents…"
            } else {
                "No agent installed and enabled"
            };
            with.append_item(&gtk4::gio::MenuItem::new(Some(label), Some("win.no-agent")));
        }
        for driver in ready {
            if driver.is_built_in() {
                let availability = crate::availability::AgentAvailability::shared();
                let servers: Vec<Profile> = self
                    .config
                    .borrow()
                    .local_servers()
                    .into_iter()
                    .filter(|p| !p.disabled && availability.server_ready(&p.id))
                    .cloned()
                    .collect();
                for server in servers {
                    let item = gtk4::gio::MenuItem::new(Some(&server.name), None);
                    item.set_action_and_target_value(
                        Some("win.new-tab-folder-profile"),
                        Some(&server.name.to_variant()),
                    );
                    with.append_item(&item);
                }
                continue;
            }
            let item = gtk4::gio::MenuItem::new(Some(driver.info().label), None);
            item.set_action_and_target_value(
                Some("win.new-thread-agent-folder"),
                Some(&driver.info().key.to_variant()),
            );
            with.append_item(&item);
        }
    }

    /// The header's menu: threads first, then resume and hand-off.
    fn build_new_menu(&self) -> gtk4::gio::Menu {
        let menu = gtk4::gio::Menu::new();
        let threads = gtk4::gio::Menu::new();
        threads.append(Some("New Thread"), Some("win.new-tab"));
        let with = gtk4::gio::Menu::new();
        *self.new_with_menu.borrow_mut() = Some(with.clone());
        self.fill_new_with_menu();
        threads.append_submenu(Some("New Thread With"), &with);
        threads.append(
            Some("New Thread in Existing Folder…"),
            Some("win.new-tab-folder"),
        );
        let with_folder = gtk4::gio::Menu::new();
        *self.new_with_folder_menu.borrow_mut() = Some(with_folder.clone());
        self.fill_new_with_folder_menu();
        threads.append_submenu(Some("New Thread in Existing Folder With"), &with_folder);
        threads.append(
            Some("Review Multi-Agent Environment…"),
            Some("win.review-environment"),
        );
        threads.append(
            Some("New Thread in Isolated Git Worktree…"),
            Some("win.new-tab-worktree"),
        );
        threads.append(
            Some("New Thread on Another Machine…"),
            Some("win.new-remote-thread"),
        );
        threads.append(
            Some("New Terminal Thread on Another Machine…"),
            Some("win.new-remote-terminal"),
        );
        menu.append_section(None, &threads);
        menu.append_section(None, &self.build_session_section());
        // Last, on its own: a recovery tool for a stuck or misbehaving agent, rarely needed.
        let recovery = gtk4::gio::Menu::new();
        recovery.append(Some("Restart Agent"), Some("win.restart-tab"));
        menu.append_section(None, &recovery);
        let support = gtk4::gio::Menu::new();
        support.append(Some("Support Agent Terminal…"), Some("win.support"));
        menu.append_section(None, &support);
        let app = gtk4::gio::Menu::new();
        app.append(Some(&update_menu_label()), Some("win.check-updates"));
        app.append(Some("Running Agents"), Some("win.agents"));
        app.append(Some("Spending…"), Some("win.spending"));
        app.append(Some("Scheduled Prompts…"), Some("win.schedules"));
        app.append(Some("Settings"), Some("win.preferences"));
        app.append(Some("Keyboard Shortcuts"), Some("win.shortcuts"));
        app.append(Some("About Agent Terminal"), Some("win.about"));
        *self.update_menu.borrow_mut() = Some(app.clone());
        menu.append_section(None, &app);
        menu
    }

    /// "About Agent Terminal": name, version, licence and where to report a problem, all from
    /// the package metadata.
    fn show_about(&self) {
        let developer = env!("CARGO_PKG_AUTHORS")
            .split(['<', ':'])
            .next()
            .unwrap_or_default()
            .trim();
        let about = adw::AboutDialog::builder()
            .application_name("Agent Terminal")
            .application_icon(crate::icons::APP_ICON_COLOUR)
            .version(env!("CARGO_PKG_VERSION"))
            .developer_name(developer)
            .comments(env!("CARGO_PKG_DESCRIPTION"))
            .license_type(gtk4::License::MitX11)
            .website(env!("CARGO_PKG_HOMEPAGE"))
            .issue_url(concat!(env!("CARGO_PKG_REPOSITORY"), "/issues"))
            .build();
        about.present(Some(&*self.obj()));
    }

    /// "Support Agent Terminal…": one link opens straight in the browser; several are offered in
    /// a small chooser. The browser gets a fixed URL on this user action and the app makes no
    /// request itself ([`crate::support`]). `UriLauncher` is asynchronous, so nothing blocks.
    fn show_support(&self) {
        let links = crate::support::links();
        let obj = self.obj();
        if let [(_, url)] = links[..] {
            launch_uri(obj.upcast_ref(), url, "the support page");
            return;
        }
        let dialog = adw::AlertDialog::new(
            Some("Support Agent Terminal"),
            Some(
                "Agent Terminal is free and MIT licensed. Sponsorship helps keep it \
                 maintained. Thank you!",
            ),
        );
        for (index, (label, _)) in links.iter().enumerate() {
            dialog.add_response(&format!("link-{index}"), label);
        }
        dialog.add_response("close", "Not Now");
        dialog.set_default_response(Some("link-0"));
        dialog.set_close_response("close");
        let window = obj.downgrade();
        dialog.connect_response(None, move |_, response| {
            let url = crate::support::url_for_response(&links, response);
            if let (Some(url), Some(window)) = (url, window.upgrade()) {
                launch_uri(window.upcast_ref(), url, "the support page");
            }
        });
        dialog.present(Some(&*obj));
    }

    /// Shows what the startup check found, if it found a newer release: the yellow dot on the
    /// menu button and "Download Update X…" in place of "Check for Updates…".
    fn show_known_update(&self) {
        let found = known_update().is_some();
        if let Some(dot) = self.update_dot.borrow().as_ref() {
            dot.set_visible(found);
            // The dot cannot be hovered or read: the menu button it sits on says it.
            if let Some(button) = dot
                .parent()
                .and_downcast::<gtk4::Overlay>()
                .and_then(|overlay| overlay.child())
            {
                button.set_tooltip_text(Some(if found {
                    "Menu (update available)"
                } else {
                    "Menu"
                }));
                button.update_property(&[gtk4::accessible::Property::Description(if found {
                    "An update is available"
                } else {
                    ""
                })]);
            }
        }
        if let Some(menu) = self.update_menu.borrow().as_ref() {
            if menu.n_items() > 0 {
                menu.remove(0);
            }
            menu.insert(0, Some(&update_menu_label()), Some("win.check-updates"));
        }
    }

    /// The startup update check (Settings → Check for Updates at Startup): once per process, a
    /// few seconds after the first window's shell shows, off the main thread. A newer release
    /// marks every window's menu; "up to date" and failures are only logged (nobody asked).
    fn check_updates_on_startup(&self) {
        // On a first run the check waits for setup to close (it reads the then-current switch),
        // without using up the once-per-process check; setup's close calls this again.
        if setup::holds_update_check(self.config.borrow().is_first_run()) {
            return;
        }
        let start = self.config.borrow().check_updates_on_startup
            && STARTUP_UPDATE.with(|s| {
                let mut state = s.borrow_mut();
                let fresh = matches!(*state, StartupUpdate::NotStarted);
                if fresh {
                    *state = StartupUpdate::Running;
                }
                fresh
            });
        // A window opened after the check finished shows what it found.
        self.show_known_update();
        // Tests build real windows: they never reach the network.
        if !start || cfg!(test) {
            return;
        }
        let Some(slug) = agent_kit::update::github_slug(env!("CARGO_PKG_REPOSITORY")) else {
            STARTUP_UPDATE.with(|s| *s.borrow_mut() = StartupUpdate::Done(None));
            return;
        };
        let obj = self.obj().downgrade();
        glib::MainContext::default().spawn_local(async move {
            glib::timeout_future_seconds(STARTUP_UPDATE_DELAY_SECS).await;
            let result = blocking_or(
                move || {
                    agent_kit::update::fetch_latest(
                        &slug,
                        concat!("agent-terminal/", env!("CARGO_PKG_VERSION")),
                    )
                },
                Err("the update check stopped unexpectedly".to_owned()),
            )
            .await;
            let newer = match result {
                Ok(release)
                    if agent_kit::update::is_newer(env!("CARGO_PKG_VERSION"), &release.tag) =>
                {
                    info!(tag = %release.tag, "startup update check: a newer release is out");
                    Some(release)
                }
                Ok(_) => {
                    info!("startup update check: up to date");
                    None
                }
                Err(e) => {
                    info!("startup update check failed: {e}");
                    None
                }
            };
            STARTUP_UPDATE.with(|s| *s.borrow_mut() = StartupUpdate::Done(newer));
            if let Some(obj) = obj.upgrade() {
                obj.imp()
                    .for_each_window(|window| window.show_known_update());
            }
        });
    }

    /// The "Check for Updates at Startup" switch, shared by Settings → General and setup. It
    /// applies from the next start; on a first run setup's close starts the check if it is on.
    pub(super) fn update_check_row(&self) -> adw::SwitchRow {
        self.config_switch(
            "Check for Updates at Startup",
            "Ask GitHub in the background whether a newer release is out; one found puts a \
             yellow dot on the menu. Off, the app only checks when you pick Check for Updates",
            |c| c.check_updates_on_startup,
            SaveWhen::Debounced(|c, on| c.check_updates_on_startup = on),
            |_, _| {},
        )
    }

    /// "Check for Updates…": asks GitHub for the newest release (off the main thread; the one
    /// network request the app makes, and only when asked), then says what it found. `action`
    /// is enabled again once the answer is shown.
    fn check_for_updates(&self, action: gtk4::gio::SimpleAction) {
        let obj = self.obj().downgrade();
        let slug = agent_kit::update::github_slug(env!("CARGO_PKG_REPOSITORY"));
        // The menu closes at once and the answer can take seconds: say the check runs, until
        // its answer replaces this.
        let checking = self.progress_toast("Checking for updates…");
        glib::MainContext::default().spawn_local(async move {
            let result = match slug {
                Some(slug) => {
                    blocking_or(
                        move || {
                            agent_kit::update::fetch_latest(
                                &slug,
                                concat!("agent-terminal/", env!("CARGO_PKG_VERSION")),
                            )
                        },
                        Err("The update check stopped unexpectedly.".to_owned()),
                    )
                    .await
                }
                None => Err("This build names no GitHub repository to check.".to_owned()),
            };
            checking.dismiss();
            action.set_enabled(true);
            // A newer release found by hand marks the menus too, as one found at startup does.
            if let Ok(release) = &result {
                if agent_kit::update::is_newer(env!("CARGO_PKG_VERSION"), &release.tag) {
                    STARTUP_UPDATE
                        .with(|s| *s.borrow_mut() = StartupUpdate::Done(Some(release.clone())));
                }
            }
            if let Some(obj) = obj.upgrade() {
                obj.imp()
                    .for_each_window(|window| window.show_known_update());
                obj.imp().show_update_result(result);
            }
        });
    }

    /// The update check's answer: a newer release with its notes and a Download button that
    /// opens the release page, "up to date", or what went wrong.
    fn show_update_result(&self, result: Result<agent_kit::update::Release, String>) {
        let current = env!("CARGO_PKG_VERSION");
        let dialog = match result {
            Ok(release) if agent_kit::update::is_newer(current, &release.tag) => {
                let version = release.tag.trim_start_matches('v');
                let dialog = confirm_dialog(
                    &format!("Agent Terminal {version} is available"),
                    &format!(
                        "You have {current}. Installed from a package repository (apt, dnf, \
                         pacman)? Update it there instead."
                    ),
                    ("close", "Not Now"),
                    ("download", "Download"),
                    adw::ResponseAppearance::Suggested,
                    true,
                );
                if !release.notes.trim().is_empty() {
                    let notes = Label::builder()
                        .use_markup(true)
                        .label(crate::chat::view::markdown::passage_markup(&release.notes))
                        .wrap(true)
                        .wrap_mode(gtk4::pango::WrapMode::WordChar)
                        .xalign(0.0)
                        .selectable(true)
                        .build();
                    // Notes are markdown: a path in them is no file to open here.
                    crate::chat::view::guard_links(&notes);
                    let scroll = gtk4::ScrolledWindow::builder()
                        .hscrollbar_policy(gtk4::PolicyType::Never)
                        .min_content_height(160)
                        .max_content_height(360)
                        .propagate_natural_height(true)
                        .child(&notes)
                        .build();
                    dialog.set_extra_child(Some(&scroll));
                }
                let url = release.url;
                let window = self.obj().downgrade();
                dialog.connect_response(None, move |_, response| {
                    if response != "download" {
                        return;
                    }
                    let parent = window.upgrade();
                    gtk4::UriLauncher::new(&url).launch(
                        parent.as_ref(),
                        None::<&gtk4::gio::Cancellable>,
                        |result| {
                            if let Err(e) = result {
                                warn!("Could not open the release page: {e}");
                            }
                        },
                    );
                });
                dialog
            }
            Ok(_) => {
                let dialog = adw::AlertDialog::builder()
                    .heading("Agent Terminal is up to date")
                    .body(format!("{current} is the newest release."))
                    .build();
                dialog.add_response("close", "Close");
                dialog
            }
            Err(error) => {
                warn!("Update check failed: {error}");
                let dialog = adw::AlertDialog::builder()
                    .heading("Could not check for updates")
                    .body(error)
                    .build();
                dialog.add_response("close", "Close");
                dialog
            }
        };
        dialog.set_close_response("close");
        dialog.present(Some(&*self.obj()));
    }

    /// Opens a new tab rooted in the current tab's directory (fast path).
    fn new_tab(&self) {
        self.new_chat_thread_here(None);
    }

    /// Prompts for a folder, then opens a new tab rooted there running `profile`,
    /// or the active profile when `None`.
    fn new_tab_in_folder(&self, profile: Option<Profile>) {
        self.new_tab_in_folder_with(None, profile);
    }

    /// Prompts for a folder, then opens a new tab rooted there running `driver`,
    /// or the default agent when `None`.
    fn new_tab_in_folder_for_driver(&self, driver: Option<Driver>) {
        self.new_tab_in_folder_with(driver, None);
    }

    fn new_tab_in_folder_with(&self, driver: Option<Driver>, profile: Option<Profile>) {
        let obj = self.obj();
        let title = match (driver, profile.as_ref()) {
            (Some(d), _) => format!("Select Folder for New {} Thread", d.info().label),
            (None, Some(p)) => format!("Select Folder for New Thread ({})", p.name),
            (None, None) => "Select Folder for New Thread".to_string(),
        };
        let dialog = gtk4::FileDialog::builder()
            .title(&title)
            .accept_label("Open")
            .modal(true)
            .build();

        // Start the picker in the current tab's directory when known.
        if let Some(dir) = self.current_dir() {
            dialog.set_initial_folder(Some(&gtk4::gio::File::for_path(&dir)));
        }

        // FileDialog is future-based, so the dialog stays alive for as long as the
        // future is held and there is no manual destroy() to forget.
        glib::MainContext::default().spawn_local(glib::clone!(
            #[weak]
            obj,
            async move {
                let folder = dialog
                    .select_folder_future(Some(obj.upcast_ref::<gtk4::Window>()))
                    .await;
                match folder {
                    Ok(file) => {
                        if let Some(path) = file.path() {
                            let imp = obj.imp();
                            let dir = path.to_string_lossy().to_string();
                            match profile {
                                // A profile with no chat adapter runs as a terminal page.
                                Some(p) if crate::config::profile_driver(&p).is_none() => {
                                    imp.add_terminal_tab(Some(&p), Some(&dir));
                                }
                                // The folder picked; the driver / profile chosen.
                                p => {
                                    let profile_id = p.as_ref().map(|p| p.id.clone());
                                    let target_driver = driver.or_else(|| {
                                        p.as_ref().and_then(crate::config::profile_driver)
                                    });
                                    imp.new_chat_thread_with(target_driver, move |driver| {
                                        threads::NewThread {
                                            dir: Some(dir),
                                            profile_id,
                                            ..threads::NewThread::new(driver)
                                        }
                                    });
                                }
                            }
                        }
                    }
                    // Dismissing the picker is a normal outcome, not a failure.
                    Err(err) => debug!("Folder selection cancelled or failed: {err}"),
                }
            }
        ));
    }

    /// Builds a terminal, wraps it in a tab page, and spawns the CLI session.
    ///
    /// `dir_override` roots the tab in a specific directory; when `None` the
    /// configured starting directory (falling back to `$HOME`) is used.
    fn add_terminal_tab(&self, profile: Option<&Profile>, dir_override: Option<&str>) {
        self.add_terminal_tab_launching(profile, dir_override, Launch::Fresh);
    }

    /// [`Self::add_terminal_tab`], resuming a session or starting one with a
    /// prompt as `launch` says.
    ///
    /// A new session on a profile that can pin its ID gets a fresh UUID, so the
    /// tab knows its own transcript from the start — which quota detection and
    /// the hand-off brief both depend on.
    fn add_terminal_tab_launching(
        &self,
        profile: Option<&Profile>,
        dir_override: Option<&str>,
        launch: Launch<'_>,
    ) {
        self.add_terminal_page(profile, dir_override, launch, None);
    }

    /// A terminal page on another machine: the user's own `ssh -t` to `remote.alias`, in
    /// `remote.dir` there, running the login shell. Only ever opened by the user (the dialog,
    /// or Restart on such a page), never at startup: remote pages are not saved for restore.
    pub(super) fn add_remote_terminal_tab(&self, remote: RemoteTab) {
        self.add_terminal_page(None, None, Launch::Fresh, Some(remote));
    }

    /// [`Self::add_terminal_tab_launching`], or with `remote` a page on another machine: no
    /// profile, no provider, no checkpoints or diff panel, its title fixed to `alias:folder`.
    fn add_terminal_page(
        &self,
        profile: Option<&Profile>,
        dir_override: Option<&str>,
        launch: Launch<'_>,
        remote: Option<RemoteTab>,
    ) {
        let profile = if remote.is_some() { None } else { profile };
        let pinned_id = match launch {
            Launch::Resume(_) => None,
            _ => profile
                .filter(|p| p.can_pin_session_id())
                .map(|_| glib::uuid_string_random().to_string()),
        };
        let launch = match launch {
            Launch::Fresh if pinned_id.is_some() => Launch::New {
                session_id: pinned_id.as_deref(),
                prompt: None,
            },
            Launch::New { prompt, .. } => Launch::New {
                session_id: pinned_id.as_deref(),
                prompt,
            },
            other => other,
        };
        let session_id = match launch {
            Launch::Resume(id) => Some(id),
            _ => None,
        };
        debug!("Adding terminal tab");
        let terminal = Terminal::new();

        // Create Stack for transition
        let stack = Stack::builder()
            .transition_type(gtk4::StackTransitionType::Crossfade)
            .transition_duration(500)
            .vexpand(true)
            .build();

        let loading_box = build_loading_box();

        // Terminal Container
        let scrolled = ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vscrollbar_policy(gtk4::PolicyType::Automatic)
            .child(&terminal)
            .css_classes(["terminal-container"])
            .build();

        stack.add_named(&loading_box, Some("loading"));
        stack.add_named(&scrolled, Some("terminal"));
        stack.set_visible_child_name("loading");

        // The page holds an (initially hidden) exit bar above the stack, so a
        // dead session can report itself without the tab being torn down.
        let (exit_bar, exit_label, restart_btn, close_btn) = build_exit_bar();
        let (search_bar, search_entry) = build_search_bar(&terminal);
        // Titles quote the CLI's own message, which is data, not markup. The
        // button targets win.continue-in; its profile is set when revealed. The
        // empty placeholder target is only there so the action's string type
        // matches: with none, GTK logged a type-mismatch warning per banner.
        // The button has no label, and so is not shown, until a real one is set.
        let quota_banner = adw::Banner::builder()
            .use_markup(false)
            .action_name("win.continue-in")
            .action_target(&"".to_variant())
            .build();
        let screen_dirty = std::rc::Rc::new(std::cell::Cell::new(true));
        let last_output = std::rc::Rc::new(std::cell::Cell::new(std::time::Instant::now()));
        let terminal_output = watch_terminal_output(&terminal);
        terminal.connect_contents_changed(glib::clone!(
            #[strong]
            screen_dirty,
            #[strong]
            last_output,
            move |_| {
                screen_dirty.set(true);
                last_output.set(std::time::Instant::now());
            }
        ));
        // The terminal and, at the end, the tab's Changes panel, as a thread has it.
        let (diff_panel, paned) = {
            let config = self.config.borrow();
            let panel = DiffPanel::new(&Theme::diff_colours(config.theme));
            // A remote page has no local repository to diff.
            let shown = config.diff_panel_visible && remote.is_none();
            drop(config);
            let split = self.changes_split(&stack, &panel, shown);
            (panel, split)
        };
        self.wire_diff_panel(&diff_panel);
        let tab_content = Box::builder().orientation(Orientation::Vertical).build();
        tab_content.append(&quota_banner);
        tab_content.append(&exit_bar);
        tab_content.append(&search_bar);
        tab_content.append(&paned);

        // Add the page and focus it.
        let tab_view = match self.tab_view.borrow().as_ref() {
            Some(view) => view.clone(),
            None => {
                warn!("add_terminal_tab called before tab view was initialized");
                return;
            }
        };
        let page = tab_view.append(&tab_content);
        match &remote {
            Some(remote) => {
                page.set_title(&remote.title());
                page.set_icon(Some(&gtk4::gio::ThemedIcon::new(REMOTE_ICON)));
            }
            None => page.set_title("Terminal"),
        }
        tab_view.set_selected_page(&page);

        // Window looked up at click time: the tab may have been dragged to
        // another window since.
        restart_btn.connect_clicked(glib::clone!(
            #[weak]
            page,
            move |button| {
                if let Some(obj) = window_of(button) {
                    obj.imp().restart_tab(&page);
                }
            }
        ));
        close_btn.connect_clicked(glib::clone!(
            #[weak]
            page,
            move |button| {
                let Some(obj) = window_of(button) else {
                    return;
                };
                let view = obj.imp().tab_view.borrow().clone();
                if let Some(view) = view {
                    view.close_page(&page);
                }
            }
        ));

        self.configure_terminal(&terminal);
        self.wire_tab_signals(&terminal, &page);
        self.wire_input_controllers(&terminal, false, remote.is_some());

        // Launch the CLI from the override (per-tab dir) or configured starting
        // directory, falling back to $HOME. Record it so "new tab in same
        // directory" can reuse this tab's root.
        let home_dir = env::var("HOME").unwrap_or_else(|_| "/".to_string());
        // The local ssh starts in the home folder; the folder that matters is the remote one.
        let requested_dir = match (&remote, dir_override) {
            (Some(_), _) => home_dir.clone(),
            (None, Some(dir)) => dir.to_string(),
            (None, None) => self.config.borrow().starting_directory.clone(),
        };
        let work_dir = resolve_working_directory(&requested_dir, &home_dir);
        self.tabs.borrow_mut().push(TabState {
            page: page.clone(),
            terminal: terminal.clone(),
            dir: work_dir.clone(),
            stack: stack.clone(),
            exit_bar,
            exit_label,
            spawned_at: std::time::Instant::now(),
            search_bar,
            search_entry,
            profile: profile.map(|p| p.name.clone()),
            session_id: session_id.map(str::to_string),
            pinned_id: pinned_id.clone(),
            started_at: std::time::SystemTime::now(),
            quota_banner,
            quota: QuotaState::Unknown,
            screen_dirty,
            key: next_tab_key(),
            quota_notified: false,
            bell_pending: false,
            last_output,
            terminal_output,
            checkpoint: CheckpointTrack::default(),
            diff_panel: diff_panel.clone(),
            worktree: None,
            chat: None,
            discovered_repo: None,
            // Known outright: the Changes toggle stays hidden, and nothing asks git.
            in_repo: remote.as_ref().map(|_| false),
            session_stat: None,
            session_uncounted: 0,
            panel_choice: None,
            session_gen: 0,
            remote: remote.clone(),
        });

        #[cfg(test)]
        let spawn = SPAWN_TERMINAL_PAGES.with(std::cell::Cell::get);
        #[cfg(not(test))]
        let spawn = true;
        match &remote {
            _ if !spawn => stack.set_visible_child_name("terminal"),
            Some(remote) => self.spawn_remote_session(&terminal, &stack, remote, &work_dir),
            None => self.spawn_session(&terminal, &stack, profile, &work_dir, launch),
        }
        if diff_panel.is_shown() {
            self.refresh_diff(&page);
        }
        // Selected before it was registered: list it and title the window now.
        self.page_shown(&page);
        self.refresh_sidebar();
    }

    /// Applies theme, font, cursor, scrollback, and capability settings.
    fn configure_terminal(&self, terminal: &Terminal) {
        let config = self.config.borrow();
        Theme::apply(terminal, config.theme);
        apply_appearance(terminal, &config);

        terminal.set_scrollback_lines(i64::from(config.scrollback_lines));
        terminal.set_font_scale(config.font_scale);

        // Wrap around so the last match leads back to the first rather than
        // silently doing nothing.
        terminal.search_set_wrap_around(true);

        terminal.set_enable_sixel(true);
        terminal.set_allow_hyperlink(true);
        info!("Terminal configured, setting up controllers and signals");
    }

    /// Wires the terminal's title and exit signals to the tab and window.
    ///
    /// Each handler finds its window through [`window_of`] when it runs, not by
    /// capture, so a tab dragged into another window reports to that one.
    fn wire_tab_signals(&self, terminal: &Terminal, page: &adw::TabPage) {
        // Terminal title drives the tab label and (when active) the window title.
        terminal.connect_window_title_changed(glib::clone!(
            #[weak]
            page,
            move |terminal| {
                let title = terminal.window_title();
                debug!("Terminal window title changed: {:?}", title);
                let session_info = title.as_deref().unwrap_or("");
                let obj = window_of(terminal);
                // A remote page keeps `alias:folder`: the other machine's shell names neither.
                let fixed = obj
                    .as_ref()
                    .and_then(|obj| {
                        obj.imp()
                            .with_page_tab(&page, |t| t.remote.as_ref().map(RemoteTab::title))
                    })
                    .flatten();
                match &fixed {
                    Some(fixed) => page.set_title(fixed),
                    None if session_info.is_empty() => page.set_title("Terminal"),
                    None => page.set_title(session_info),
                }

                // Only drive the window title from the active tab.
                let Some(obj) = obj else {
                    return;
                };
                let imp = obj.imp();
                let is_active = imp.is_selected(&page);
                if !is_active {
                    return;
                }

                // The window says the same: the remote shell's own title is the other
                // machine's text, and may claim to be anything.
                let session_info = fixed.as_deref().unwrap_or(session_info);
                if let Some(window_title) = imp.window_title.borrow().as_ref() {
                    window_title.set_subtitle(session_info);
                    if session_info.is_empty() {
                        obj.set_title(Some("Agent Terminal"));
                    } else {
                        obj.set_title(Some(&format!("Agent Terminal — {}", session_info)));
                    }
                };
            }
        ));

        // A CLI rings the bell when it wants attention — typically when a long
        // turn has finished. If that tab is not the one being looked at, mark it
        // so, which is the whole reason to use this over a general terminal.
        terminal.connect_bell(glib::clone!(
            #[weak]
            page,
            move |terminal| {
                let Some(obj) = window_of(terminal) else {
                    return;
                };
                let imp = obj.imp();
                // Info, not debug: which CLIs ring at the end of a turn decides
                // whether the bell or the quiet timer drives their checkpoints.
                // Demote to debug once the expected callbacks have been observed.
                info!("Bell in tab \"{}\"", page.title());
                if imp.page_takes_checkpoints(&page) {
                    imp.request_checkpoint(&page, false);
                }
                let is_selected = imp.is_selected(&page);
                // The tab in view of a focused window is already being looked
                // at. The tab in view of a window in the background is not:
                // that is the "finished while I was elsewhere" case the
                // notification exists for.
                if is_selected && obj.is_active() {
                    return;
                }

                // Only a background tab gets the marker: on the tab in view it
                // would stay lit until the user switched away and back.
                if !is_selected {
                    debug!("Bell in a background tab; marking it as needing attention");
                    page.set_needs_attention(true);
                }
                imp.notify_bell(&page);
            }
        ));

        // A clean exit closes the tab, as before — that is someone typing `exit`
        // or Ctrl-D and expecting the tab to go away. A non-zero exit does NOT:
        // it used to close the tab and, if it was the last one, the whole window,
        // so a CLI that panicked took its own stack trace off screen before it
        // could be read.
        terminal.connect_child_exited(glib::clone!(
            #[weak]
            page,
            move |terminal, status| {
                info!("Terminal child exited: {}", describe_exit(status));
                let Some(obj) = window_of(terminal) else {
                    return;
                };
                let imp = obj.imp();
                if exited_cleanly(status) {
                    if let Some(tab_view) = imp.tab_view.borrow().as_ref() {
                        tab_view.close_page(&page);
                    };
                } else {
                    imp.reveal_exit_bar(&page, status);
                }
            }
        ));
    }

    /// Reopens the tabs from the previous window, if there are any.
    ///
    /// Returns whether anything was restored, so the caller can fall back to
    /// opening a single default tab. `fallback` covers a recorded profile that no
    /// longer resolves — a tab in the right directory is more useful than no tab.
    fn restore_previous_session(&self, fallback: Option<&Profile>) -> bool {
        if !self.config.borrow().restore_session {
            return false;
        }
        // Once per launch: later windows open one fresh tab.
        if SESSION_RESTORED.with(|done| done.replace(true)) {
            return false;
        }

        let state = crate::config::SessionState::load();
        if state.tabs.is_empty() {
            return false;
        }

        info!(
            "Restoring {} tab(s) from the previous session",
            state.tabs.len()
        );
        let profiles = self.config.borrow().profiles.clone();
        let first_page = self
            .tab_view
            .borrow()
            .as_ref()
            .map_or(0, |v| v.n_pages() as usize);
        // Each tab added below takes the selection; a thread the restore put in view gets it back.
        let thread_in_view = self
            .thread_selected_by_restore
            .get()
            .then(|| self.selected_page())
            .flatten();
        let mut missing = Vec::new();
        for tab in &state.tabs {
            let profile = tab
                .profile
                .as_ref()
                .and_then(|name| profiles.iter().find(|p| &p.name == name))
                .or(fallback);
            // A folder can be gone since — a removed worktree, most often. The
            // tab still opens, in the starting folder, but not silently.
            if !std::path::Path::new(&tab.dir).is_dir() {
                missing.push(tab.dir.clone());
            }
            self.add_terminal_tab(profile, Some(&tab.dir));
        }
        if let Some(first) = missing.first() {
            let others = missing.len() - 1;
            let more = if others == 0 {
                String::new()
            } else {
                format!(" and {others} more")
            };
            warn!(
                "Restored tab folder(s) no longer exist: {}",
                missing.join(", ")
            );
            self.show_toast(&format!(
                "{first}{more} no longer exists; opened in your home folder instead"
            ));
        }

        if let Some(view) = self.tab_view.borrow().as_ref() {
            // Its position counts its own tabs, which follow any thread already reopened. A
            // thread the restore put in view keeps it, as when threads reopened after them.
            let position = first_page + state.selected;
            if let Some(page) = &thread_in_view {
                view.set_selected_page(page);
            } else if position < view.n_pages() as usize {
                view.set_selected_page(&view.nth_page(position as i32));
            }
        }
        true
    }

    /// Records the open tabs so the next launch can reopen them.
    fn save_session(&self) {
        if !self.config.borrow().restore_session {
            return;
        }

        // Among the tabs saved (terminal pages only), as `restore_previous_session` reads it.
        let selected = self
            .selected_page()
            .and_then(|page| {
                self.tabs
                    .borrow()
                    .iter()
                    .filter(|t| restorable(t))
                    .position(|t| t.page == page)
            })
            .unwrap_or(0);

        let tabs: Vec<crate::config::SessionTab> = self
            .tabs
            .borrow()
            .iter()
            .filter(|t| restorable(t))
            .take(crate::config::SessionState::MAX_TABS)
            .map(|t| crate::config::SessionTab {
                profile: t.profile.clone(),
                dir: t.dir.clone(),
            })
            .collect();

        debug!("Saving {} tab(s) to the session file", tabs.len());
        crate::config::SessionState { tabs, selected }.save();
    }

    /// Optionally raises a desktop notification for a background tab's bell.
    ///
    /// Off by default: a notification per bell is intrusive if the CLI uses it
    /// for anything other than "I am finished". The in-window attention marker
    /// always applies and costs nothing.
    fn notify_bell(&self, page: &adw::TabPage) {
        if !self.config.borrow().notify_on_bell {
            return;
        }
        let Some(app) = self.obj().application() else {
            return;
        };

        let title = page.title();
        let notification = gtk4::gio::Notification::new("Session needs attention");
        notification.set_body(Some(&format!("{title} is waiting")));
        notification.set_priority(gtk4::gio::NotificationPriority::Normal);
        // Without a default action, clicking it plainly activates the app,
        // which opens a second window rather than showing this tab.
        // Marked pending under the borrow, sent after it: GApplication is not
        // called into with a tab borrowed.
        let key = self.with_page_tab_mut(page, |t| {
            t.bell_pending = true;
            t.key
        });
        if let Some(key) = key {
            notification
                .set_default_action_and_target_value("app.show-tab", Some(&key.to_variant()));
        }
        // One id, so repeated bells replace rather than stack up.
        app.send_notification(Some("agent-terminal-bell"), &notification);
    }

    /// Re-applies font and cursor settings to every open tab.
    fn apply_appearance_to_all(&self) {
        let config = self.config.borrow();
        self.for_each_terminal_everywhere(|term| apply_appearance(term, &config));
    }

    /// Reveals the current tab's search bar and puts the cursor in it.
    fn toggle_search(&self) {
        let Some(page) = self.selected_page() else {
            return;
        };
        let tabs = self.tabs.borrow();
        let Some(tab) = tabs.iter().find(|t| t.page == page) else {
            return;
        };

        let revealing = !tab.search_bar.is_search_mode();
        tab.search_bar.set_search_mode(revealing);
        if revealing {
            tab.search_entry.grab_focus();
        } else {
            // Drop the highlight so a dismissed search leaves no residue.
            tab.terminal.search_set_regex(None, 0);
            tab.terminal.grab_focus();
        }
    }

    /// Keeps a failed tab open and explains why, leaving the scrollback readable.
    fn reveal_exit_bar(&self, page: &adw::TabPage, status: i32) {
        // A session that dies almost immediately never really started — usually a
        // missing binary or a shell rc that aborts — which is a different problem
        // from a session that ran and then crashed, so say which one it was.
        const LAUNCH_FAILURE_WINDOW: std::time::Duration = std::time::Duration::from_secs(2);

        let tabs = self.tabs.borrow();
        let Some(tab) = tabs.iter().find(|t| &t.page == page) else {
            warn!("Exit reported for a tab that is no longer tracked");
            return;
        };

        let detail = describe_exit(status);
        let message = if tab.spawned_at.elapsed() < LAUNCH_FAILURE_WINDOW {
            format!("Session failed to start ({detail})")
        } else {
            format!("Session ended unexpectedly ({detail})")
        };
        tab.exit_label.set_label(&message);

        // If the session died before printing anything the tab is still showing
        // the loading screen, which would hide whatever it did manage to write.
        tab.stack.set_visible_child_name("terminal");
        tab.exit_bar.set_visible(true);
        page.set_title("Session ended");
    }

    /// Replaces `page` with a fresh session rooted in the same directory.
    ///
    /// The user is recovering a specific tab and expects to land back where they
    /// were. Opening before closing keeps the window from dropping to zero tabs.
    fn restart_tab(&self, page: &adw::TabPage) {
        let Some(tab_view) = self.tab_view.borrow().clone() else {
            return;
        };
        // A thread keeps its page: its agent process restarts on the same conversation.
        let chat = self
            .with_page_tab(page, |t| t.chat.as_ref().map(|c| c.view.clone()))
            .flatten();
        if let Some(view) = chat {
            if let Some(view) = view {
                view.restart_agent();
            }
            return;
        }
        // The user asked: connect again, to the same machine and folder.
        if let Some(remote) = self.with_page_tab(page, |t| t.remote.clone()).flatten() {
            info!("Reconnecting a remote terminal page");
            self.add_remote_terminal_tab(remote);
            tab_view.close_page(page);
            return;
        }
        let (dir, session_id, profile) = self
            .with_page_tab(page, |t| {
                (Some(t.dir.clone()), t.session_id.clone(), t.profile.clone())
            })
            .unwrap_or_default();
        info!("Restarting session in {:?}", dir);
        match session_id {
            // A resumed tab resumes again, rather than trading the conversation
            // the user asked for for a blank one — and with its own profile,
            // since another CLI cannot resume this one's session. Its directory
            // is already known, so this opens synchronously, before the old page
            // closes. Checking the profile first matters: if resume was switched
            // off in config, open_resume_tab would add nothing and closing
            // would lose the tab.
            Some(session_id) if self.resume_profile_named(profile.as_deref()).is_some() => self
                .open_resume_tab(ResumeRequest {
                    session_id,
                    dir,
                    profile,
                }),
            _ => {
                let profile = self.active_profile.borrow().clone();
                self.add_terminal_tab(profile.as_ref(), dir.as_deref());
            }
        }
        tab_view.close_page(page);
    }

    /// Opens a terminal's context menu, with the terminal focused (a right click does not
    /// always move focus first) and the actions that depend on it brought up to date. The window
    /// is the one the terminal is in now, found when the menu opens: its page may have been moved
    /// to another window since it was made.
    fn popup_terminal_menu(
        terminal: &Terminal,
        popover: &gtk4::PopoverMenu,
        send: &gtk4::gio::Menu,
    ) {
        terminal.grab_focus();
        if let Some(win) = window_of(terminal) {
            win.imp().refresh_send_actions(Some(send));
        }
        popover.popup();
    }

    /// Attaches the right-click menu and the ctrl-click hyperlink handler.
    ///
    /// `drawer` is whether the terminal is a thread's drawer rather than a terminal page, and
    /// `remote` whether it is a page on another machine.
    fn wire_input_controllers(&self, terminal: &Terminal, drawer: bool, remote: bool) {
        // Context Menu (Right Click)
        let menu = if remote {
            self.remote_terminal_menu()
        } else {
            self.local_terminal_menu()
        };

        let section = gtk4::gio::Menu::new();
        section.append(Some("Copy"), Some("win.copy"));
        section.append(Some("Paste"), Some("win.paste"));
        // A drawer sends to its own thread, a page to the thread last shown; the entries name it
        // (or say to open a thread first) each time the menu opens.
        let send = gtk4::gio::Menu::new();
        let from = if drawer {
            SendFrom::Drawer
        } else {
            SendFrom::Page
        };
        let [selection, last_output] = send_menu_labels(Some(from), None);
        send.append(Some(&selection), Some("win.send-selection"));
        send.append(Some(&last_output), Some("win.send-last-output"));
        section.append_section(None, &send);
        menu.append_section(None, &section);
        self.attach_terminal_menu(terminal, &menu, remote, &send);
    }

    /// A remote page's menu: nothing that reads a local folder (checkpoints, changes, sessions
    /// or a new page "in this folder").
    fn remote_terminal_menu(&self) -> gtk4::gio::Menu {
        let menu = gtk4::gio::Menu::new();
        menu.append(Some("New Thread"), Some("win.new-tab"));
        menu.append(
            Some("New Thread on Another Machine…"),
            Some("win.new-remote-thread"),
        );
        menu.append(
            Some("New Terminal Thread on Another Machine…"),
            Some("win.new-remote-terminal"),
        );
        menu.append(Some("New Window"), Some("app.new-window"));
        menu.append(Some("Reconnect"), Some("win.restart-tab"));
        menu
    }

    /// A local terminal page's (or drawer's) menu.
    fn local_terminal_menu(&self) -> gtk4::gio::Menu {
        let menu = gtk4::gio::Menu::new();
        menu.append(Some("New Thread"), Some("win.new-tab"));
        menu.append_submenu(
            Some("New Tab As"),
            &self.build_profile_menu("win.new-tab-profile", |_| true),
        );
        menu.append(
            Some("New Thread in Existing Folder…"),
            Some("win.new-tab-folder"),
        );
        menu.append_submenu(
            Some("New Tab in Existing Folder As"),
            &self.build_profile_menu("win.new-tab-folder-profile", |_| true),
        );
        menu.append(
            Some("New Thread in Isolated Git Worktree…"),
            Some("win.new-tab-worktree"),
        );
        menu.append_submenu(
            Some("New Tab in Isolated Git Worktree As"),
            &self.build_profile_menu("win.new-tab-worktree-profile", |_| true),
        );
        menu.append(Some("New Window"), Some("app.new-window"));
        menu.append(Some("Restart Agent"), Some("win.restart-tab"));
        menu.append(Some("Checkpoint Now"), Some("win.checkpoint-now"));
        menu.append(Some("Show or Hide Changes"), Some("win.toggle-diff"));
        menu.append_section(None, &self.build_session_section());
        menu
    }

    /// Opens `menu` on a right click, the Menu key, Shift+F10 or a long press, and Ctrl+click
    /// opens a hyperlink (on a `remote` page, only a web link:
    /// [`agent_core::remote::remote_link_allowed`]).
    fn attach_terminal_menu(
        &self,
        terminal: &Terminal,
        menu: &gtk4::gio::Menu,
        remote: bool,
        send: &gtk4::gio::Menu,
    ) {
        let popover = gtk4::PopoverMenu::builder()
            .menu_model(menu)
            .has_arrow(false)
            .build();
        popover.set_parent(terminal);
        // A child attached with set_parent must be detached by hand before its
        // parent goes: VTE does not know about it, so nothing else would.
        terminal.connect_destroy(glib::clone!(
            #[weak]
            popover,
            move |_| popover.unparent()
        ));

        let click_gesture = gtk4::GestureClick::new();
        click_gesture.set_button(3); // Right click
        click_gesture.connect_pressed(glib::clone!(
            #[weak]
            popover,
            #[weak]
            terminal,
            #[weak]
            send,
            move |gesture, _, x, y| {
                gesture.set_state(gtk4::EventSequenceState::Claimed);
                let rect = gtk4::gdk::Rectangle::new(x as i32, y as i32, 1, 1);
                popover.set_pointing_to(Some(&rect));
                Self::popup_terminal_menu(&terminal, &popover, &send);
            }
        ));
        terminal.add_controller(click_gesture);

        // The same menu by keyboard (the Menu key, Shift+F10) and by a long press on a touch
        // screen, as the sidebar's thread menu opens. Captured, so the terminal never sees it.
        let menu_keys = gtk4::EventControllerKey::new();
        menu_keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        menu_keys.connect_key_pressed(glib::clone!(
            #[weak]
            popover,
            #[weak]
            terminal,
            #[weak]
            send,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, key, _, state| {
                let shift_f10 = key == gtk4::gdk::Key::F10
                    && state.contains(gtk4::gdk::ModifierType::SHIFT_MASK);
                if key != gtk4::gdk::Key::Menu && !shift_f10 {
                    return glib::Propagation::Proceed;
                }
                popover.set_pointing_to(None);
                Self::popup_terminal_menu(&terminal, &popover, &send);
                glib::Propagation::Stop
            }
        ));
        terminal.add_controller(menu_keys);
        let long_press = gtk4::GestureLongPress::new();
        long_press.set_touch_only(true);
        long_press.connect_pressed(glib::clone!(
            #[weak]
            popover,
            #[weak]
            terminal,
            #[weak]
            send,
            move |gesture, x, y| {
                gesture.set_state(gtk4::EventSequenceState::Claimed);
                let rect = gtk4::gdk::Rectangle::new(x as i32, y as i32, 1, 1);
                popover.set_pointing_to(Some(&rect));
                Self::popup_terminal_menu(&terminal, &popover, &send);
            }
        ));
        terminal.add_controller(long_press);

        // Hyperlink Click Handler (Ctrl + Left Click)
        let link_click_gesture = gtk4::GestureClick::new();
        link_click_gesture.set_button(1); // Left click
        link_click_gesture.connect_pressed(glib::clone!(
            #[weak]
            terminal,
            move |gesture, _, _x, _y| {
                if let Some(event) = gesture.current_event() {
                    let modifiers = event.modifier_state();
                    if modifiers.contains(gtk4::gdk::ModifierType::CONTROL_MASK) {
                        if let Some(uri) = terminal.hyperlink_hover_uri() {
                            gesture.set_state(gtk4::EventSequenceState::Claimed);
                            // A remote page's links were written by the other machine: only a
                            // web link opens here, never a file:// or a handler's scheme.
                            if remote && !agent_core::remote::remote_link_allowed(&uri) {
                                info!("Refused a non-web link on a remote page");
                                if let Some(obj) = window_of(&terminal) {
                                    obj.imp()
                                        .show_toast(agent_core::remote::REMOTE_LINK_REFUSED);
                                }
                                return;
                            }
                            // A link can carry a token in its query: logged masked.
                            debug!("Opening hyperlink: {}", agent_core::redact::redact(&uri));
                            // Launched exactly as judged above: the same `uri`, never trimmed
                            // or rebuilt. UriLauncher replaces the deprecated gtk4::show_uri.
                            // Fire-and-forget: the portal owns the outcome, and a
                            // failure to launch is not actionable from here.
                            gtk4::UriLauncher::new(&uri).launch(
                                None::<&gtk4::Window>,
                                None::<&gtk4::gio::Cancellable>,
                                |result| {
                                    if let Err(err) = result {
                                        warn!("Failed to open hyperlink: {err}");
                                    }
                                },
                            );
                        }
                    }
                }
            }
        ));
        terminal.add_controller(link_click_gesture);

        // Copy, paste and zoom used to live here, on a controller attached to the
        // terminal, which meant they went dead whenever focus was anywhere else
        // and were duplicated once per tab. They are application accelerators
        // bound to window actions now (see main.rs), leaving nothing that has to
        // be handled widget-locally.
    }

    /// Sets the text scale: the whole app's text (one stylesheet for every window, Settings
    /// and dialogs included), every terminal's font and each thread header's breakpoints, live;
    /// and queues a save.
    pub(super) fn set_font_scale(&self, scale: f64) {
        // Every path in (keys, the spin's arrows) steps by 0.1; rounding here
        // keeps float error (1.2000000000000002) out of config.json.
        let scale = crate::style::clamp_text_scale((scale * 10.0).round() / 10.0);
        debug!("Setting font scale: {}", scale);
        self.config.borrow_mut().font_scale = scale;
        crate::style::set_text_scale(scale);
        self.for_each_window(|window| {
            window.for_each_terminal(|term| term.set_font_scale(scale));
            for tab in window.tabs.borrow().iter() {
                if let Some(chat) = &tab.chat {
                    if let Some(view) = &chat.view {
                        view.set_text_scale(scale);
                    }
                }
            }
            // Setting an unchanged value emits nothing, so the spin's own
            // handler calling back in here ends the round trip.
            if let Some(spin) = window.font_scale_spin.borrow().upgrade() {
                spin.set_value(scale);
            }
        });
        self.schedule_config_save();
    }

    /// Persists the config once changes have settled.
    ///
    /// Zoom shortcuts repeat many times a second while a key is held, and the
    /// previous behaviour rewrote config.json on every one of them. Re-arming a
    /// single timer coalesces a burst into one write; [`Self::flush_pending_save`]
    /// covers the case where the window closes before it fires.
    fn schedule_config_save(&self) {
        const SAVE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(500);

        if let Some(pending) = self.pending_save.borrow_mut().take() {
            pending.remove();
        }

        let obj = self.obj();
        let source = glib::timeout_add_local_once(
            SAVE_DEBOUNCE,
            glib::clone!(
                #[weak]
                obj,
                move || {
                    let imp = obj.imp();
                    // The source fires once and is consumed; clear it before saving so
                    // flush_pending_save cannot try to remove an already-dead source.
                    imp.pending_save.replace(None);
                    imp.config.borrow().save();
                    imp.report_config_problem();
                }
            ),
        );
        self.pending_save.replace(Some(source));
    }

    /// Gives every open thread view of this window the context warning setting, as it is made.
    fn apply_context_warning(&self, warning: agent_core::context_meter::ContextWarning) {
        for tab in self.tabs.borrow().iter() {
            if let Some(view) = tab.chat.as_ref().and_then(|chat| chat.view.as_ref()) {
                view.set_context_warning(warning);
            }
        }
    }

    /// Turns quick replies on or off: the setting, the copy chat sessions read, and the file.
    fn set_quick_replies(&self, on: bool) {
        if self.config.borrow().suggest_quick_replies != on {
            self.config.borrow_mut().suggest_quick_replies = on;
            self.schedule_config_save();
        }
        crate::config::mirror_quick_replies(on);
    }

    /// Drops a queued save and writes now; whether the file was written.
    fn save_config_now(&self) -> bool {
        if let Some(pending) = self.pending_save.borrow_mut().take() {
            pending.remove();
        }
        let saved = self.config.borrow().save_checked();
        self.report_config_problem();
        saved
    }

    /// A settings switch over one config flag: starts at `get`, writes a change as `save` says,
    /// then runs `then` with the new state (side effects, mirrors).
    pub(super) fn config_switch(
        &self,
        title: &str,
        subtitle: &str,
        get: fn(&crate::config::TerminalConfig) -> bool,
        save: SaveWhen,
        then: impl Fn(&Self, bool) + 'static,
    ) -> adw::SwitchRow {
        let obj = self.obj();
        let row = adw::SwitchRow::builder()
            .title(title)
            .subtitle(subtitle)
            .active(get(&self.config.borrow()))
            .build();
        row.connect_active_notify(glib::clone!(
            #[weak]
            obj,
            move |row| {
                let imp = obj.imp();
                let active = row.is_active();
                match save {
                    SaveWhen::Debounced(set) => {
                        set(&mut imp.config.borrow_mut(), active);
                        then(imp, active);
                        imp.schedule_config_save();
                    }
                    SaveWhen::Now(set) => {
                        if get(&imp.config.borrow()) != active {
                            set(&mut imp.config.borrow_mut(), active);
                            imp.save_approval_switch();
                        }
                        then(imp, active);
                    }
                    SaveWhen::Owned => then(imp, active),
                }
            }
        ));
        row
    }

    /// A settings row whose entry names a folder (the starting directory, the worktree folder).
    /// A path that does not exist is refused inline and never saved: one used to be accepted,
    /// saved, and then silently swapped for $HOME at spawn time with only a log line, so the
    /// user saw a tab in the wrong place and no explanation. The path is checked as it is
    /// typed but saved only when committed (Enter, or focus leaving the entry), so a
    /// half-typed path that happens to exist is never saved.
    fn directory_row(
        &self,
        title: &str,
        help: &'static str,
        placeholder: &str,
        get: fn(&crate::config::TerminalConfig) -> &String,
        set: fn(&mut crate::config::TerminalConfig, String),
    ) -> adw::ActionRow {
        let obj = self.obj();
        let entry = gtk4::Entry::builder()
            .text(get(&self.config.borrow()))
            .hexpand(true)
            .valign(gtk4::Align::Center)
            .placeholder_text(placeholder)
            .build();
        entry.update_property(&[gtk4::accessible::Property::Label(title)]);
        let row = adw::ActionRow::builder()
            .title(title)
            .subtitle(help)
            .build();
        row.add_suffix(&entry);
        entry.connect_changed(glib::clone!(
            #[weak]
            row,
            move |entry| {
                check_directory_entry(entry, &row, help);
            }
        ));
        let commit = std::rc::Rc::new(glib::clone!(
            #[weak]
            obj,
            #[weak]
            row,
            #[weak]
            entry,
            move || {
                if !check_directory_entry(&entry, &row, help) {
                    return;
                }
                let text = entry.text().to_string();
                let imp = obj.imp();
                if *get(&imp.config.borrow()) == text {
                    return;
                }
                set(&mut imp.config.borrow_mut(), text);
                imp.schedule_config_save();
            }
        ));
        entry.connect_activate(glib::clone!(
            #[strong]
            commit,
            move |_| commit()
        ));
        let focus = gtk4::EventControllerFocus::new();
        focus.connect_leave(move |_| commit());
        entry.add_controller(focus);
        row
    }

    /// Cancels a queued save and writes immediately, if one was pending.
    fn flush_pending_save(&self) {
        if let Some(pending) = self.pending_save.borrow_mut().take() {
            pending.remove();
            debug!("Flushing pending config save");
            self.config.borrow().save();
            self.report_config_problem();
        }
    }

    /// Spawns the shell/CLI in the terminal and reveals it once output appears.
    fn spawn_session(
        &self,
        terminal: &Terminal,
        stack: &Stack,
        profile: Option<&Profile>,
        work_dir: &str,
        launch: Launch<'_>,
    ) {
        let obj = self.obj();
        let shell = env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        // A profile on a model server runs on it here too, or not at all: never on the
        // vendor's models.
        let provider = profile.and_then(crate::utils::terminal_provider);
        // The model the tab's CLI starts on, which Claude's own model names follow.
        let terminal_model = profile.and_then(|p| match crate::config::profile_driver(p) {
            Some(driver) => threads::start_model(p, driver),
            None => p.effective_default_model(None),
        });
        let on_provider = match profile
            .map(|p| crate::utils::with_provider_args(p, terminal_model.as_deref()))
            .transpose()
        {
            Ok(p) => p,
            Err(why) => {
                refuse_terminal(&obj, stack, terminal, &why);
                return;
            }
        };
        // Made a shell command only once Claude's key helper is bound to the tab's key file,
        // written off the main thread below.
        let mut argv = crate::utils::startup_argv(on_provider.as_ref(), launch);
        let env_file = profile
            .and_then(|p| p.env_file.clone())
            .filter(|f| !f.trim().is_empty());
        info!("Spawning terminal with shell: {}, argv: {:?}", shell, argv);
        reveal_on_first_output(terminal, stack);
        let mut env_strs = self.terminal_env();
        let clear = self.config.borrow().clear_env.clone();
        // A profile's env_file is sourced in a subshell, which is a subprocess and
        // so must not run on the main thread. The terminal widget already exists
        // and is showing the loading screen, so deferring the spawn by one turn of
        // the loop costs nothing visible.
        let work_dir = work_dir.to_string();
        glib::MainContext::default().spawn_local(glib::clone!(
            #[weak]
            obj,
            #[weak]
            stack,
            #[weak]
            terminal,
            async move {
                if let Some(path) = env_file {
                    // With the patterns: an export of a cleared variable equal to its inherited
                    // value is kept, since the block below no longer has it to fall back on.
                    let read = gtk4::gio::spawn_blocking(move || {
                        crate::utils::load_env_file_for_profile(&path, &clear)
                    })
                    .await
                    .unwrap_or_else(|_| Err("reading the environment file failed".to_owned()));
                    let extra = match crate::utils::terminal_env_file(read, provider.is_some()) {
                        Ok(extra) => extra,
                        Err(why) => {
                            refuse_terminal(&obj, &stack, &terminal, &why);
                            return;
                        }
                    };

                    // Later entries win in the environment block, so appending
                    // lets the profile override an inherited value.
                    for (key, value) in extra {
                        debug!("Env file sets {key}");
                        env_strs.push(format!("{key}={value}"));
                    }
                }
                let mut key_file = crate::agent_proc::KeyFileHold::default();
                let mut prelude = String::new();
                if let Some((provider, driver)) = &provider {
                    let key = match crate::utils::apply_provider_env(
                        provider,
                        *driver,
                        terminal_model.as_deref(),
                        &shell,
                        &mut env_strs,
                    ) {
                        // Run after the user's rc, which may export the vendor's variables
                        // again: environment only, nothing written to the terminal.
                        Ok((text, key)) => {
                            prelude = text;
                            key
                        }
                        Err(why) => {
                            refuse_terminal(&obj, &stack, &terminal, &why);
                            return;
                        }
                    };
                    // The key goes to the file the command line's key helper reads.
                    if let (Some(key), Some(argv)) = (key, argv.as_mut()) {
                        match crate::agent_proc::write_key_file(argv, key).await {
                            Ok(file) => key_file = file,
                            Err(why) => {
                                refuse_terminal(&obj, &stack, &terminal, &why);
                                return;
                            }
                        }
                    }
                }
                // A key helper never bound to a key file never starts.
                if argv
                    .as_deref()
                    .is_some_and(agent_core::provider::needs_key_file)
                {
                    refuse_terminal(
                        &obj,
                        &stack,
                        &terminal,
                        "Cannot start: the model server's key was not prepared for this tab.",
                    );
                    return;
                }
                let mut command = crate::utils::exec_command(argv.as_deref());
                command[1] = format!("{prelude}{}", command[1]);
                // Kept until the tab's process exits (or the tab goes), then removed.
                let key_file = std::rc::Rc::new(RefCell::new(Some(key_file)));
                let exited: std::rc::Rc<RefCell<Option<glib::SignalHandlerId>>> =
                    std::rc::Rc::new(RefCell::new(None));
                let id = terminal.connect_child_exited(glib::clone!(
                    #[strong]
                    key_file,
                    #[strong]
                    exited,
                    move |terminal, _| {
                        drop(key_file.take());
                        if let Some(id) = exited.borrow_mut().take() {
                            terminal.disconnect(id);
                        }
                    }
                ));
                exited.replace(Some(id));

                let env_ptrs: Vec<&str> = env_strs.iter().map(String::as_str).collect();
                spawn_with_exact_env(
                    &terminal,
                    &work_dir,
                    &[&shell, &command[0], &command[1]],
                    &env_ptrs,
                    glib::clone!(
                        #[weak]
                        obj,
                        #[weak]
                        stack,
                        #[strong]
                        key_file,
                        move |result| {
                            match result {
                                Ok(_) => {
                                    info!("Terminal process spawned, waiting for content...")
                                }
                                Err(err) => {
                                    // No process will read it.
                                    drop(key_file.take());
                                    error!("Error spawning terminal: {}", err);
                                    // Show the terminal anyway so the error is visible.
                                    stack.set_visible_child_name("terminal");
                                    present_message(
                                        &obj,
                                        "Terminal Error",
                                        &format!("Error spawning terminal: {err}"),
                                    );
                                }
                            }
                        }
                    ),
                );
            }
        ));
    }

    /// The environment a terminal page's process gets before any profile adds to it: the app's
    /// own, minus `clear_env`, with `TERM`/`COLORTERM` guaranteed. Passed whole to
    /// [`spawn_with_exact_env`].
    fn terminal_env(&self) -> Vec<String> {
        // Inherit the current user environment, then guarantee terminal
        // capability vars so Claude Code renders its full TUI (status line, etc.).
        // When launched from the desktop menu the GUI process has no TERM/COLORTERM,
        // which makes Claude fall back to a degraded renderer that drops the status line.
        let mut env_strs: Vec<String> = glib::environ()
            .iter()
            .map(|os| os.to_string_lossy().to_string())
            .collect();

        // Drop the launching agent session's own identity before the new session
        // sees it. Inheriting the environment wholesale is deliberate — it is how
        // nvm- and asdf-managed CLIs stay reachable — but when this terminal was
        // itself started from inside an agent session, the parent's session
        // markers come with it and the CLI we spawn concludes it is a nested
        // child. Stripping happens before the env_file merge, so a profile
        // can deliberately put any of these back.
        let clear = self.config.borrow().clear_env.clone();
        let cleared = crate::utils::strip_env(&mut env_strs, &clear);
        if !cleared.is_empty() {
            info!(
                "Cleared {} inherited session variable(s) from the child environment: {}",
                cleared.len(),
                cleared.join(", ")
            );
        }

        if !env_strs.iter().any(|s| s.starts_with("TERM=")) {
            env_strs.push("TERM=xterm-256color".to_string());
        }
        if !env_strs.iter().any(|s| s.starts_with("COLORTERM=")) {
            env_strs.push("COLORTERM=truecolor".to_string());
        }
        env_strs
    }

    /// The environment of every `ssh` the app starts for another machine (a remote page or
    /// drawer, Check, a thread's probe and folder check): [`Self::terminal_env`] without what
    /// only the app may hand an agent ([`ssh_env_from`]), so a `SendEnv` in the user's ssh
    /// configuration can never carry an approval socket or a delegation credential there.
    pub(super) fn ssh_env(&self) -> Vec<String> {
        ssh_env_from(self.terminal_env())
    }

    /// Starts a remote page's `ssh -t` in `terminal`: the argv of
    /// [`agent_core::remote::ssh_tty_argv`] with the local `ssh` resolved on `PATH` (off the
    /// main thread), no shell around it, in [`Self::terminal_env`] exactly. No profile env file,
    /// provider or key file: they would only shape the local `ssh`, and the other machine's
    /// sshd drops most variables anyway. Nothing is written to the terminal before it.
    fn spawn_remote_session(
        &self,
        terminal: &Terminal,
        stack: &Stack,
        remote: &RemoteTab,
        work_dir: &str,
    ) {
        let obj = self.obj();
        let argv = remote_page_argv(&self.config.borrow().remote_hosts, remote);
        let mut argv = match argv {
            Ok(argv) => argv,
            Err(why) => {
                refuse_terminal(&obj, stack, terminal, &format!("Cannot connect: {why}"));
                return;
            }
        };
        reveal_on_first_output(terminal, stack);
        let env_strs = self.ssh_env();
        let work_dir = work_dir.to_string();
        glib::MainContext::default().spawn_local(glib::clone!(
            #[weak]
            obj,
            #[weak]
            stack,
            #[weak]
            terminal,
            async move {
                let ssh = gtk4::gio::spawn_blocking(|| glib::find_program_in_path("ssh"))
                    .await
                    .ok()
                    .flatten();
                let Some(ssh) = ssh else {
                    refuse_terminal(
                        &obj,
                        &stack,
                        &terminal,
                        "Cannot connect: ssh was not found. Install the OpenSSH client.",
                    );
                    return;
                };
                argv[0] = ssh.to_string_lossy().into_owned();
                info!("Opening a terminal page on another machine: {:?}", argv);
                let argv_ptrs: Vec<&str> = argv.iter().map(String::as_str).collect();
                let env_ptrs: Vec<&str> = env_strs.iter().map(String::as_str).collect();
                spawn_with_exact_env(
                    &terminal,
                    &work_dir,
                    &argv_ptrs,
                    &env_ptrs,
                    glib::clone!(
                        #[weak]
                        obj,
                        #[weak]
                        stack,
                        move |result| {
                            if let Err(err) = result {
                                error!("Error starting ssh: {}", err);
                                stack.set_visible_child_name("terminal");
                                present_message(
                                    &obj,
                                    "Terminal Error",
                                    &format!("Could not start ssh: {err}"),
                                );
                            }
                        }
                    ),
                );
            }
        ));
    }

    /// Sets up the welcome screen using AdwStatusPage.
    fn setup_welcome_ui(&self, container: &Box) {
        let obj = self.obj();

        // Nothing can run, so a queued resume cannot either; say so rather than
        // drop it silently.
        self.no_cli.set(true);
        let pending: Vec<ResumeRequest> = self.pending_resumes.take();
        if !pending.is_empty() {
            warn!(
                "Dropping {} resume request(s): no CLI detected",
                pending.len()
            );
            present_message(
                &obj,
                "Cannot Resume Session",
                "No AI CLI was found, so there is nothing to resume the session with.",
            );
        }

        // Name whatever is actually configured. The previous copy told every user
        // to install `agy` from antigravity.google even when they had explicitly
        // selected Claude.
        let description = {
            let config = self.config.borrow();
            match config.selected_profile() {
                Some(profile) => format!(
                    concat!(
                        "The profile \"{}\" is selected, but its command `{}` was not ",
                        "found. Your PATH, the usual install directories, and your ",
                        "interactive shell environment (-ic) were all checked.\n\n",
                        "Install it, or choose a different profile in Settings, then ",
                        "check again."
                    ),
                    profile.name, profile.command
                ),
                None => {
                    let commands: Vec<&str> =
                        config.profiles.iter().map(|p| p.command.as_str()).collect();
                    format!(
                        concat!(
                            "No configured AI CLI was found. Your PATH, the usual ",
                            "install directories, and your interactive shell ",
                            "environment (-ic) were all checked for: {}.\n\n",
                            "Install one of them, or add a profile to ",
                            "~/.config/agent-terminal/config.json, then check again."
                        ),
                        if commands.is_empty() {
                            "nothing — no profiles are configured".to_string()
                        } else {
                            commands.join(", ")
                        }
                    )
                }
            }
        };

        let status_page = adw::StatusPage::builder()
            .title("No AI CLI Detected")
            .description(description)
            .vexpand(true)
            .build();
        crate::icons::set_status_icon(&status_page, "at-utilities-terminal-symbolic");

        let refresh_button = Button::builder()
            .label("Check Again")
            .halign(Align::Center)
            .margin_top(20)
            .css_classes(["suggested-action"])
            .build();

        refresh_button.connect_clicked(glib::clone!(
            #[weak]
            obj,
            move |_| obj.imp().check_again()
        ));

        status_page.set_child(Some(&refresh_button));
        container.append(&status_page);
    }

    fn show_preferences(&self) {
        let obj = self.obj();
        let config = self.config.borrow().clone();

        let dialog = adw::PreferencesDialog::builder()
            .search_enabled(false)
            .title("Settings")
            .build();

        let starting_directory_row = self.directory_row(
            "Starting Directory",
            STARTING_DIRECTORY_HELP,
            "Home folder",
            |c| &c.starting_directory,
            |c, dir| c.starting_directory = dir,
        );

        let scroll_adj = gtk4::Adjustment::new(
            config.scrollback_lines as f64,
            100.0,
            100000.0,
            100.0,
            1000.0,
            0.0,
        );
        let scroll_spin = gtk4::SpinButton::builder()
            .adjustment(&scroll_adj)
            .valign(gtk4::Align::Center)
            .build();

        let scrollback_row = adw::ActionRow::builder()
            .title("Scrollback Lines")
            .subtitle(
                "How many lines of output a terminal keeps to scroll back through \
                 (100 to 100,000; default 10,000)",
            )
            .build();
        scrollback_row.add_suffix(&scroll_spin);
        scroll_spin.update_property(&[gtk4::accessible::Property::Label("Scrollback Lines")]);
        crate::a11y::name_spin_buttons(&scroll_spin, "scrollback lines");

        // Built from the configured profiles. Index 0 is auto-detection, so the
        // list is one longer than the profile list and every later index is
        // offset by one — see AUTO_INDEX below, which is the only place that
        // relationship is expressed.
        let mut client_names: Vec<String> = vec![AUTO_PROFILE_LABEL.to_string()];
        client_names.extend(config.profiles.iter().map(|p| p.name.clone()));
        let client_name_refs: Vec<&str> = client_names.iter().map(String::as_str).collect();
        let client_model = gtk4::StringList::new(&client_name_refs);
        let selected_index = config
            .default_profile
            .as_ref()
            .and_then(|name| config.profiles.iter().position(|p| &p.name == name))
            .map_or(AUTO_INDEX, |i| i as u32 + 1);

        let (scale_min, scale_max) = crate::style::TEXT_SCALE_RANGE;
        let font_scale_adj =
            gtk4::Adjustment::new(config.font_scale, scale_min, scale_max, 0.1, 0.5, 0.0);
        let font_scale_spin = gtk4::SpinButton::builder()
            .adjustment(&font_scale_adj)
            .digits(1)
            .valign(gtk4::Align::Center)
            .build();

        let font_scale_row = adw::ActionRow::builder()
            .title("Text Scale")
            .subtitle(
                "Text size of the whole app: threads, the sidebar, Settings, dialogs and \
                 terminals; default 1.0 (Ctrl+= and Ctrl+- change it)",
            )
            .build();
        font_scale_row.add_suffix(&font_scale_spin);
        font_scale_spin.update_property(&[gtk4::accessible::Property::Label("Text Scale")]);
        crate::a11y::name_spin_buttons(&font_scale_spin, "text scale");
        *self.font_scale_spin.borrow_mut() = font_scale_spin.downgrade();

        let cli_client_row = adw::ComboRow::builder()
            .title("Terminal Tab CLI")
            .subtitle("The CLI new terminal tabs run; open tabs keep theirs")
            .model(&client_model)
            .selected(selected_index)
            .build();

        // The two members of the Automatic pair, each offering only the schemes of its
        // polarity, shown only while Automatic is the theme.
        let pair_row = |light: bool| {
            let (title, subtitle, current) = if light {
                (
                    "Light Theme",
                    "Used while your desktop prefers a light style",
                    config.theme_light,
                )
            } else {
                (
                    "Dark Theme",
                    "Used while your desktop prefers a dark style",
                    config.theme_dark,
                )
            };
            let row = self.choice_row(
                title,
                subtitle,
                crate::config::ThemeChoice::pair_choices(light)
                    .into_iter()
                    .map(|t| (t, t.to_string()))
                    .collect(),
                current,
                move |imp, choice| {
                    let Some(choice) = choice else {
                        return;
                    };
                    let automatic = {
                        let mut config = imp.config.borrow_mut();
                        if light {
                            config.theme_light = choice;
                        } else {
                            config.theme_dark = choice;
                        }
                        config.theme == crate::config::ThemeChoice::Automatic
                    };
                    if automatic {
                        imp.apply_theme_everywhere();
                    }
                    imp.schedule_config_save();
                },
            );
            row.set_visible(config.theme == crate::config::ThemeChoice::Automatic);
            Self::keep_value_whole(&row);
            row
        };
        let theme_light_row = pair_row(true);
        let theme_dark_row = pair_row(false);
        let pair_rows = [theme_light_row.downgrade(), theme_dark_row.downgrade()];
        let theme_row = self.choice_row(
            "Theme",
            "Colours of the whole app: threads, terminals and diffs. “Use System Theme” takes \
             them from your desktop; “Match Desktop” switches between the light and dark themes \
             below as your desktop does",
            crate::config::ThemeChoice::ALL
                .iter()
                .map(|t| (*t, t.to_string()))
                .collect(),
            config.theme,
            move |imp, theme| {
                let theme = theme.unwrap_or_default();
                imp.config.borrow_mut().theme = theme;
                for row in pair_rows.iter().filter_map(glib::WeakRef::upgrade) {
                    row.set_visible(theme == crate::config::ThemeChoice::Automatic);
                }
                // Themes apply live to the whole app and every open tab; no restart needed.
                imp.apply_theme_everywhere();
                imp.schedule_config_save();
            },
        );
        Self::keep_value_whole(&theme_row);
        Self::keep_value_whole(&cli_client_row);

        let setup_row = adw::ActionRow::builder()
            .title("Setup")
            .subtitle("Go through the first-start setup again: which agents to use, and sign-in")
            .build();
        let setup_button = Button::builder()
            .label("Run Setup Again…")
            .valign(Align::Center)
            .build();
        setup_row.add_suffix(&setup_button);
        setup_button.connect_clicked(glib::clone!(
            #[weak]
            obj,
            #[weak]
            dialog,
            move |_| {
                dialog.close();
                obj.imp().show_setup();
            }
        ));

        // Font family and size were a hard-coded constant while the *scale* was a
        // setting, which is an odd place to have drawn the line.
        let font_button = gtk4::FontDialogButton::new(Some(gtk4::FontDialog::new()));
        font_button.set_font_desc(&installed_font(&config.font, &font_button));
        font_button.set_valign(gtk4::Align::Center);
        let font_row = adw::ActionRow::builder()
            .title("Terminal Font")
            .subtitle("Font for terminal pages and the drawer (a monospace font works best)")
            .build();
        font_row.add_suffix(&font_button);

        let cursor_row = self.choice_row(
            "Cursor Shape",
            "How the terminal draws its cursor",
            crate::config::CursorShapeChoice::ALL
                .iter()
                .map(|c| (*c, c.to_string()))
                .collect(),
            config.cursor_shape,
            |imp, shape| {
                imp.config.borrow_mut().cursor_shape = shape.unwrap_or_default();
                imp.apply_appearance_to_all();
                imp.schedule_config_save();
            },
        );
        Self::keep_value_whole(&cursor_row);

        let blink_row = self.config_switch(
            "Blinking Cursor",
            "Blink the terminal cursor",
            |c| c.cursor_blink,
            SaveWhen::Debounced(|c, on| c.cursor_blink = on),
            |imp, _| imp.apply_appearance_to_all(),
        );

        let reopen_thread_row = self.config_switch(
            "Reopen Last Thread",
            "Start with the threads open when you last closed the app, showing the one you \
             were in. Off: start with no thread open and pick one from the sidebar",
            |c| c.reopen_last_thread,
            SaveWhen::Debounced(|c, on| c.reopen_last_thread = on),
            |_, _| {},
        );

        let quick_replies_row = self.config_switch(
            "Suggest Quick Replies After a Question",
            "Codex and Antigravity: when a reply ends with a question and a short list of \
             choices, offer the choices under the reply. Choosing one fills the message box; \
             nothing is sent until you press Enter",
            |c| c.suggest_quick_replies,
            SaveWhen::Owned,
            Self::set_quick_replies,
        );

        let skip_animation_row = self.config_switch(
            "Skip Load Animation",
            "Show the window as soon as it is ready, without the logo intro",
            |c| c.skip_load_animation,
            SaveWhen::Debounced(|c, on| c.skip_load_animation = on),
            |_, _| {},
        );

        // `notify_on_bell` in the file: once only a terminal's bell, now a thread's finished turn too.
        let notify_row = self.config_switch(
            "Notify When an Agent Finishes",
            "A desktop notification when a thread you are not looking at finishes its turn, or \
             a terminal tab rings its bell. Requests for your approval always notify",
            |c| c.notify_on_bell,
            SaveWhen::Debounced(|c, on| c.notify_on_bell = on),
            |imp, on| {
                // Off means off: a notification already raised would otherwise
                // stay on the dock badge until something withdrew it.
                if !on {
                    imp.for_each_window(|window| {
                        for tab in window.tabs.borrow_mut().iter_mut() {
                            tab.bell_pending = false;
                        }
                    });
                    imp.withdraw_bell_if_answered();
                }
            },
        );

        let notify_quota_row = self.config_switch(
            "Notify When Out of Quota",
            "A desktop notification offering to continue the work in another agent",
            |c| c.notify_on_quota,
            SaveWhen::Debounced(|c, on| c.notify_on_quota = on),
            |imp, on| {
                if !on {
                    imp.for_each_window(Self::withdraw_quota_notifications);
                }
            },
        );

        let announce_row = self.config_switch(
            "Announce Events to Screen Readers",
            "Tell a screen reader when a turn finishes or fails, a thread asks for approval or \
             a question, or an error arrives. Nothing is said twice: what a desktop \
             notification already said is left to it",
            |c| c.announce_events,
            SaveWhen::Debounced(|c, on| c.announce_events = on),
            |_, _| {},
        );

        let update_check_row = self.update_check_row();

        let restore_row = self.config_switch(
            "Reopen Terminal Tabs",
            "Reopen the last session's terminal tabs, in their folders, as fresh sessions",
            |c| c.restore_session,
            SaveWhen::Debounced(|c, on| c.restore_session = on),
            |_, on| {
                // Nothing is recorded while this is off, so a layout left behind
                // now would come back, however old, the day it is turned on.
                if !on {
                    crate::config::SessionState::default().save();
                }
            },
        );

        let checkpoints_row = self.config_switch(
            "Checkpoint Each Turn",
            "When a turn ends in a git repository, snapshot the files into hidden refs, so \
             each turn can be diffed and undone. Your branches, index and stash are untouched",
            |c| c.checkpoints,
            SaveWhen::Debounced(|c, on| c.checkpoints = on),
            |_, _| {},
        );

        let worktree_root_row = self.directory_row(
            "Worktree Folder",
            WORKTREE_ROOT_HELP,
            "Beside the repository",
            |c| &c.worktree_root,
            |c, dir| c.worktree_root = dir,
        );
        let merge_method_row = self.choice_row(
            "Default Merge Method",
            "How Merge into Base combines a worktree branch by default; you can still change \
             it per merge in the confirmation dialog",
            agent_kit::merge::MergeMethod::ALL
                .iter()
                .map(|m| (*m, m.label().to_owned()))
                .collect(),
            config.default_merge_method,
            |imp, choice| {
                let Some(method) = choice else {
                    return;
                };
                if imp.config.borrow().default_merge_method == method {
                    return;
                }
                imp.config.borrow_mut().default_merge_method = method;
                imp.schedule_config_save();
            },
        );
        Self::keep_value_whole(&merge_method_row);

        // Pages by what a setting touches: the app as a whole, the agents (added below), git, and
        // the terminal pages and drawer.
        let general = adw::PreferencesPage::builder()
            .title("General")
            .icon_name("at-document-properties-symbolic")
            .build();
        let look = adw::PreferencesGroup::builder().title("Appearance").build();
        look.add(&theme_row);
        look.add(&theme_light_row);
        look.add(&theme_dark_row);
        look.add(&font_scale_row);
        general.add(&look);
        let startup = adw::PreferencesGroup::builder().title("Startup").build();
        startup.add(&starting_directory_row);
        startup.add(&reopen_thread_row);
        startup.add(&restore_row);
        startup.add(&skip_animation_row);
        startup.add(&update_check_row);
        startup.add(&setup_row);
        general.add(&startup);
        // How threads and their agents behave, whatever page they are on.
        let threads = adw::PreferencesGroup::builder().title("Threads").build();
        let continue_row = self.config_switch(
            "Continue When Usage Limits Reset",
            "A thread whose agent ran out of usage waits for its limit to reset, then restarts \
             the agent if needed and asks it to carry on. A thread's Don't Continue cancels its \
             wait",
            |c| c.continue_after_limit,
            SaveWhen::Debounced(|c, on| c.continue_after_limit = on),
            |imp, on| {
                if !on {
                    imp.for_each_window(Self::cancel_limit_waits);
                }
            },
        );
        threads.add(&continue_row);
        let context_row = self.choice_row(
            "Offer to Compact When Context Runs Low",
            "When a thread has used this much of its context, a note above the message box \
             offers to compact it or continue in a new thread, once each time it gets there. \
             Nothing is sent until you choose; the note is not saved with the thread. The \
             header's context bar turns amber at the same point",
            agent_core::context_meter::ContextWarning::ALL
                .iter()
                .map(|w| (*w, w.label().to_owned()))
                .collect(),
            config.context_warning,
            |imp, choice| {
                let Some(warning) = choice else {
                    return;
                };
                if imp.config.borrow().context_warning == warning {
                    return;
                }
                imp.config.borrow_mut().context_warning = warning;
                imp.for_each_window(|window| window.apply_context_warning(warning));
                imp.schedule_config_save();
            },
        );
        Self::keep_value_whole(&context_row);
        threads.add(&context_row);
        let outside_row = self.config_switch(
            "Show Sessions Started Outside Agent Terminal",
            "List the agents' own recent sessions (started in a terminal or another tool) as \
             threads in the sidebar. Off: their session files are not scanned; threads \
             already listed stay",
            |c| c.list_outside_sessions,
            SaveWhen::Owned,
            Self::set_list_outside_sessions,
        );
        threads.add(&outside_row);
        let schedules_row = self.config_switch(
            "Run Scheduled Prompts",
            "Check due one-shot and repeating prompts on a minute timer and run them \
             when the target thread is idle. Bypass-mode turns and non-worktree \
             Antigravity runs are never scheduled",
            |c| c.schedules_enabled,
            SaveWhen::Debounced(|c, on| c.schedules_enabled = on),
            |imp, _| imp.refresh_schedule_status(),
        );
        threads.add(&schedules_row);
        general.add(&threads);
        let notifications = adw::PreferencesGroup::builder()
            .title("Notifications")
            .build();
        notifications.add(&notify_row);
        notifications.add(&notify_quota_row);
        let notify_scheduled_row = self.config_switch(
            "Notify When a Scheduled Prompt Starts",
            "Raise a desktop notification when a scheduled prompt starts on its own",
            |c| c.notify_scheduled,
            SaveWhen::Debounced(|c, on| c.notify_scheduled = on),
            |_, _| {},
        );
        notifications.add(&notify_scheduled_row);
        notifications.add(&announce_row);
        general.add(&notifications);
        let replies = adw::PreferencesGroup::builder().title("Replies").build();
        replies.add(&quick_replies_row);
        general.add(&replies);
        general.add(&self.saved_prompts_group());
        general.add(&self.spending_group());
        general.add(&self.remote_machines_group());
        general.add(&self.uninstall_group());
        dialog.add(&general);

        self.add_agents_page(&dialog);

        let git = adw::PreferencesPage::builder()
            .title("Git")
            .icon_name(crate::icons::CHECKPOINT_ICON)
            .build();
        let history = adw::PreferencesGroup::builder()
            .title("Checkpoints and Worktrees")
            .description(
                "A worktree is a second checkout of a repository, on its own branch, in its own \
                 folder. New Thread in Isolated Git Worktree (Ctrl+Shift+G) makes one, so an \
                 agent can work without touching the checkout you are using. The starting \
                 directory (General) is only where new threads open by default.",
            )
            .build();
        history.add(&checkpoints_row);
        history.add(&worktree_root_row);
        history.add(&merge_method_row);
        git.add(&history);
        self.add_diff_tool_group(&git);
        self.add_editor_group(&git);
        dialog.add(&git);

        let terminal = adw::PreferencesPage::builder()
            .title("Terminal")
            .icon_name("at-utilities-terminal-symbolic")
            .description(
                "Terminal tabs and the terminal drawer (Ctrl+J). Their colours follow the theme \
                 (General).",
            )
            .build();
        let appearance = adw::PreferencesGroup::builder().title("Appearance").build();
        appearance.add(&font_row);
        appearance.add(&cursor_row);
        appearance.add(&blink_row);
        terminal.add(&appearance);
        let behaviour = adw::PreferencesGroup::builder().title("Behaviour").build();
        behaviour.add(&cli_client_row);
        behaviour.add(&scrollback_row);
        terminal.add(&behaviour);
        dialog.add(&terminal);

        font_button.connect_font_desc_notify(glib::clone!(
            #[weak]
            obj,
            move |button| {
                let Some(desc) = button.font_desc() else {
                    return;
                };
                let imp = obj.imp();
                imp.config.borrow_mut().font = desc.to_str().to_string();
                imp.apply_appearance_to_all();
                imp.schedule_config_save();
            }
        ));

        // Settings apply as they change rather than in one batch when the dialog
        // closes. AdwPreferencesDialog has no close-request signal to hang a batch
        // commit on, and applying per-row is better behaved anyway: each change is
        // visible immediately, and a rejected value (see the directory row) never
        // reaches the config at all.

        scroll_spin.connect_value_changed(glib::clone!(
            #[weak]
            obj,
            move |spin| {
                let lines = spin.value() as u32;
                obj.imp().config.borrow_mut().scrollback_lines = lines;
                obj.imp().for_each_terminal_everywhere(|term| {
                    term.set_scrollback_lines(i64::from(lines))
                });
                obj.imp().schedule_config_save();
            }
        ));

        font_scale_spin.connect_value_changed(glib::clone!(
            #[weak]
            obj,
            move |spin| {
                // Reuses the shared setter, so the zoom shortcuts and this row
                // debounce through the same timer.
                obj.imp().set_font_scale(spin.value());
            }
        ));

        cli_client_row.connect_selected_notify(glib::clone!(
            #[weak]
            obj,
            move |row| {
                let imp = obj.imp();
                let chosen = if row.selected() == AUTO_INDEX {
                    None
                } else {
                    let index = (row.selected() - 1) as usize;
                    match imp.config.borrow().profiles.get(index) {
                        Some(profile) => Some(profile.name.clone()),
                        // The list is rebuilt from the profiles each time the
                        // dialog opens, so this should not happen; do nothing
                        // rather than silently selecting something else.
                        None => {
                            warn!("Profile row {index} has no matching profile");
                            return;
                        }
                    }
                };

                if imp.config.borrow().default_profile == chosen {
                    return;
                }
                imp.config.borrow_mut().default_profile = chosen.clone();
                imp.schedule_config_save();
                info!(
                    "Profile selection changed to {}; applies to new tabs",
                    chosen.as_deref().unwrap_or("auto-detect")
                );
                imp.refresh_profile_selection();
            }
        ));

        dialog.present(Some(obj.upcast_ref::<gtk4::Widget>()));
    }

    /// Presents the GtkShortcutsWindow with keyboard shortcut documentation.
    fn show_shortcuts(&self) {
        let obj = self.obj();
        let builder = gtk4::Builder::from_string(SHORTCUTS_XML);
        if let Some(window) = builder.object::<gtk4::ShortcutsWindow>("shortcuts_window") {
            window.set_transient_for(Some(&*obj));
            window.present();
        }
    }

    /// Re-resolves the selected profile for the tabs opened from now on.
    ///
    /// The open tabs keep running: replacing the active one used to end a live
    /// conversation just because the default changed. Resolution can shell out,
    /// so it takes the same off-thread path as startup rather than freezing the
    /// window while the settings dialog is open.
    fn refresh_profile_selection(&self) {
        let obj = self.obj();
        let (profiles, preferred) = {
            let config = self.config.borrow();
            (config.profiles.clone(), config.default_profile.clone())
        };
        let (path, home, shell) = env_triplet();
        // A slow resolution (an -ic probe) can finish after a quicker one
        // started later — for a newer choice, or a newer profile list under
        // auto-detect. Only the latest request may land.
        let generation = PROFILE_GENERATION.with(super::Generation::next);
        glib::MainContext::default().spawn_local(glib::clone!(
            #[weak]
            obj,
            async move {
                let resolved = resolve_active_profile(profiles, preferred, path, home, shell).await;
                if !PROFILE_GENERATION.with(|g| g.is_current(generation)) {
                    debug!("Dropping a profile resolution a newer one has superseded");
                    return;
                }
                // The default is shared, so every window's new tabs follow it.
                obj.imp().for_each_window(|window| {
                    *window.active_profile.borrow_mut() = resolved.clone();
                });
            }
        ));
    }

    /// Opens a new tab running `profile`, rooted in that profile's directory when
    /// it names one, else in the current tab's — switching CLI mid-task should
    /// not lose the project.
    fn new_tab_with_profile(&self, profile: &Profile) {
        info!("Opening a thread for profile '{}'", profile.name);
        match crate::config::profile_driver(profile) {
            // The profile chosen is the thread's (kept with it), and its folder comes first
            // after a picked one (`resolve_new_thread_dir`).
            Some(driver) => {
                self.create_chat_thread(threads::NewThread {
                    here: self.current_dir(),
                    profile_id: Some(profile.id.clone()),
                    ..threads::NewThread::new(driver)
                });
            }
            None => {
                let dir = profile_tab_dir(profile.dir.as_deref(), self.current_dir());
                self.add_terminal_tab(Some(profile), dir.as_deref());
            }
        }
    }

    /// Opens a tab resuming a session, or queues it until the window can.
    ///
    /// The entry point for the command line and the Resume dialog. A new window
    /// cannot resume until profile resolution finishes; the queue is drained
    /// by [`Self::finish_shell`] (or reported by the welcome screen).
    pub fn request_resume(&self, request: ResumeRequest) {
        if self.shell_ready.get() {
            self.open_resume_tab(request);
        } else if self.no_cli.get() {
            warn!(
                "Cannot resume {}: no CLI detected in this window",
                request.session_id
            );
        } else {
            debug!(
                "Queueing resume of {} until the window is ready",
                request.session_id
            );
            self.pending_resumes.borrow_mut().push(request);
        }
    }

    /// The profile to resume with: the active one if it can, otherwise the
    /// first configured profile that can and is not known to be missing.
    fn resume_profile(&self) -> Option<Profile> {
        if let Some(active) = self.active_profile.borrow().as_ref() {
            if active.can_resume() {
                return Some(active.clone());
            }
        }
        self.config
            .borrow()
            .profiles
            .iter()
            // Only a command *known* to be missing is skipped. One not probed yet
            // is tried: if it is missing, the tab's exit bar says so.
            .find(|p| {
                p.can_resume() && crate::utils::cached_command_available(&p.command) != Some(false)
            })
            .cloned()
    }

    /// The named profile if it can resume; with no name, [`Self::resume_profile`].
    ///
    /// A named profile that cannot resume yields `None` rather than a
    /// substitute: handing its session ID to a different CLI would fail.
    fn resume_profile_named(&self, name: Option<&str>) -> Option<Profile> {
        match name {
            Some(name) => self
                .config
                .borrow()
                .profiles
                .iter()
                .find(|p| p.name == name && p.can_resume())
                .cloned(),
            None => self.resume_profile(),
        }
    }

    /// Opens a tab resuming `request.session_id`.
    ///
    /// Without an explicit directory, the profile's session store is searched
    /// off the main thread for where the session was recorded. A CLI that scopes
    /// sessions per project cannot find one from any other directory, and it
    /// says so only inside the tab, so a failed lookup is reported here.
    fn open_resume_tab(&self, request: ResumeRequest) {
        self.resume_opened.set(true);
        let ResumeRequest {
            session_id,
            dir,
            profile,
        } = request;
        let Some(profile) = self.resume_profile_named(profile.as_deref()) else {
            warn!("No profile can resume session {session_id}");
            present_message(
                &self.obj(),
                "Cannot Resume Session",
                "No configured profile knows how to resume a session. Add \"resume_args\" \
                 to a profile in config.json, e.g. [\"--resume\", \"{id}\"].",
            );
            return;
        };

        let format = profile.session_format;
        let store = match (&dir, &profile.session_store) {
            (None, Some(store)) => store.clone(),
            // An explicit directory wins, and a profile without a store has
            // nothing to look up: use the profile or starting directory.
            _ => {
                info!(
                    "Resuming session {session_id} with profile '{}' in {:?}",
                    profile.name, dir
                );
                let dir = dir.or_else(|| profile.dir.clone());
                // Claude and agy sessions resume as chat threads; other CLIs in a terminal.
                if self.resume_mapped(&profile, &session_id, dir.clone()) {
                    return;
                }
                self.add_terminal_tab_launching(
                    Some(&profile),
                    dir.as_deref(),
                    Launch::Resume(&session_id),
                );
                return;
            }
        };

        let obj = self.obj();
        glib::MainContext::default().spawn_local(glib::clone!(
            #[weak]
            obj,
            async move {
                let lookup_id = session_id.clone();
                let found = gtk4::gio::spawn_blocking(move || {
                    crate::utils::find_session_dir_in(format, &store, &lookup_id)
                })
                .await
                .unwrap_or_else(|_| {
                    error!("Session lookup panicked on the worker thread");
                    None
                });

                // The window may have closed while the lookup ran. Spawning now
                // would start a CLI in a window nobody can see or reach.
                if !obj.is_visible() {
                    warn!("Window closed before session {session_id} could be resumed");
                    return;
                }
                let imp = obj.imp();
                let dir = match found {
                    Some(dir) => {
                        info!("Session {session_id} was recorded in {dir}");
                        Some(dir)
                    }
                    None => {
                        let fallback = profile.dir.clone();
                        present_message(
                            &obj,
                            "Session Directory Not Found",
                            &format!(
                                "Could not find where session {session_id} was recorded, so it \
                                 is being resumed from the default directory. If the CLI says \
                                 the conversation does not exist, reopen it with \
                                 `agent-terminal --resume {session_id} --dir <project>`."
                            ),
                        );
                        fallback
                    }
                };
                if imp.resume_mapped(&profile, &session_id, dir.clone()) {
                    return;
                }
                imp.add_terminal_tab_launching(
                    Some(&profile),
                    dir.as_deref(),
                    Launch::Resume(&session_id),
                );
            }
        ));
    }

    /// Lists the resumable sessions, newest first, and resumes the one picked.
    ///
    /// Falls back to [`Self::show_resume_id_dialog`] when the profile declares no
    /// session store, since there is then nothing to list. The store is read off
    /// the main thread; the dialog shows a spinner meanwhile.
    fn show_session_browser(&self, profile_name: Option<&str>) {
        let obj = self.obj();
        let Some(profile) = self.resume_profile_named(profile_name) else {
            // Reuses open_resume_tab's explanation rather than a second copy.
            self.show_resume_id_dialog(profile_name.map(str::to_string));
            return;
        };
        let Some(store) = profile.session_store.clone() else {
            self.show_resume_id_dialog(Some(profile.name));
            return;
        };
        let title_pointer = profile.session_title.clone();
        let format = profile.session_format;
        let profile_name = profile.name.clone();

        let dialog = adw::Dialog::builder()
            .title(format!("Resume {} Session", profile.name))
            .content_width(620)
            .content_height(560)
            .build();

        let header = adw::HeaderBar::new();
        let enter_id = Button::builder()
            .label("Enter ID…")
            .tooltip_text("Resume a session by pasting its ID")
            .build();
        header.pack_start(&enter_id);

        let search = gtk4::SearchEntry::builder()
            .placeholder_text("Search by title, folder or ID")
            .hexpand(true)
            .build();

        let list = gtk4::ListBox::builder()
            .selection_mode(gtk4::SelectionMode::None)
            .valign(Align::Start)
            .css_classes(["boxed-list"])
            .build();
        let scrolled = ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vexpand(true)
            .child(&list)
            .build();

        let spinner = gtk4::Spinner::builder()
            .spinning(true)
            .width_request(32)
            .height_request(32)
            .halign(Align::Center)
            .valign(Align::Center)
            .build();
        let empty = adw::StatusPage::builder()
            .title("No Sessions Found")
            .build();
        crate::icons::set_status_icon(&empty, "at-document-open-recent-symbolic");

        let pages = Stack::builder()
            .vexpand(true)
            .transition_type(gtk4::StackTransitionType::Crossfade)
            .transition_duration(loading::CROSSFADE_MS)
            .build();
        pages.add_named(&spinner, Some("loading"));
        pages.add_named(&scrolled, Some("list"));
        pages.add_named(&empty, Some("empty"));
        pages.set_visible_child_name("loading");

        let content = Box::builder()
            .orientation(Orientation::Vertical)
            .spacing(12)
            .margin_top(6)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build();
        content.append(&search);
        content.append(&pages);

        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&content));
        dialog.set_child(Some(&toolbar));

        // Row index → session, and row index → lower-cased search text. Rows
        // are appended once and never reordered, and filtering hides rows
        // without changing their index, so the index is a stable key.
        let sessions: std::rc::Rc<RefCell<Vec<crate::utils::SessionSummary>>> =
            std::rc::Rc::default();
        let haystacks: std::rc::Rc<RefCell<Vec<String>>> = std::rc::Rc::default();

        list.set_filter_func(glib::clone!(
            #[weak]
            search,
            #[strong]
            haystacks,
            #[upgrade_or]
            true,
            move |row| {
                let query = search.text().to_lowercase();
                let query = query.trim();
                query.is_empty()
                    || usize::try_from(row.index())
                        .ok()
                        .and_then(|i| haystacks.borrow().get(i).cloned())
                        .is_some_and(|text| text.contains(query))
            }
        ));
        search.connect_search_changed(glib::clone!(
            #[weak]
            list,
            move |_| list.invalidate_filter()
        ));
        // A search entry keeps Escape for itself (`stop-search`); in a dialog it means close.
        search.connect_stop_search(glib::clone!(
            #[weak]
            dialog,
            move |_| {
                dialog.close();
            }
        ));
        // Enter resumes the top match, so type-then-Enter works without a mouse.
        search.connect_activate(glib::clone!(
            #[weak]
            list,
            move |_| {
                let mut index = 0;
                while let Some(row) = list.row_at_index(index) {
                    if row.is_child_visible() {
                        row.activate();
                        return;
                    }
                    index += 1;
                }
            }
        ));

        list.connect_row_activated(glib::clone!(
            #[weak]
            obj,
            #[weak]
            dialog,
            #[strong]
            sessions,
            move |_, row| {
                let Some(session) = usize::try_from(row.index())
                    .ok()
                    .and_then(|i| sessions.borrow().get(i).cloned())
                else {
                    return;
                };
                dialog.close();
                // The directory is already known from the listing, so the tab
                // opens without a second lookup. When it is not known, None
                // takes the lookup path, which reports the failure properly.
                obj.imp().request_resume(ResumeRequest {
                    session_id: session.id,
                    dir: session.dir,
                    profile: Some(profile_name.clone()),
                });
            }
        ));

        let id_profile = profile.name;
        enter_id.connect_clicked(glib::clone!(
            #[weak]
            obj,
            #[weak]
            dialog,
            move |_| {
                dialog.close();
                obj.imp().show_resume_id_dialog(Some(id_profile.clone()));
            }
        ));

        dialog.present(Some(obj.upcast_ref::<gtk4::Widget>()));
        search.grab_focus();

        // The weak refs upgrade once, when the task first runs, so a dialog
        // closed mid-scan stays alive until the scan finishes. That's bounded
        // (one scan, no cycle) and harmless: filling a closed dialog shows
        // nothing. The listing and every per-file summary run in this one
        // spawn_blocking, not lazily per row.
        glib::MainContext::default().spawn_local(glib::clone!(
            #[weak]
            list,
            #[weak]
            pages,
            #[weak]
            empty,
            async move {
                let listing = off_main("Listing sessions", move || {
                    crate::utils::list_sessions_in(format, &store, title_pointer.as_deref())
                })
                .await;

                let found = match listing {
                    Ok(found) => found,
                    Err(reason) => {
                        warn!("Could not list sessions: {reason}");
                        // Distinct from an empty store: an unreadable one must
                        // not look like there is simply nothing to resume.
                        crate::icons::set_status_icon(&empty, "at-dialog-warning-symbolic");
                        empty.set_title("Could Not Read Sessions");
                        empty.set_description(Some(&reason));
                        pages.set_visible_child_name("empty");
                        return;
                    }
                };
                debug!("Listed {} session(s)", found.len());
                if found.is_empty() {
                    pages.set_visible_child_name("empty");
                    return;
                }

                let now = std::time::SystemTime::now();
                let home = env::var("HOME").unwrap_or_default();
                for session in &found {
                    let dir = session
                        .dir
                        .as_deref()
                        .map(|d| crate::utils::tildify(d, &home))
                        .unwrap_or_else(|| "folder unknown".to_string());
                    let age = now
                        .duration_since(session.modified)
                        .map(crate::utils::describe_age)
                        .unwrap_or_else(|_| "just now".to_string());
                    let title = session.title.as_deref().unwrap_or(&session.id);

                    let row = adw::ActionRow::builder()
                        .use_markup(false)
                        .title(title)
                        .subtitle(format!("{dir} · {age}"))
                        // Titles and paths are data; & or < must not be
                        // read as Pango markup.
                        .use_markup(false)
                        .activatable(true)
                        .tooltip_text(&session.id)
                        .build();
                    row.add_suffix(&Image::from_icon_name("at-go-next-symbolic"));
                    list.append(&row);

                    haystacks
                        .borrow_mut()
                        .push(format!("{title}\n{dir}\n{}", session.id).to_lowercase());
                }
                *sessions.borrow_mut() = found;
                pages.set_visible_child_name("list");
            }
        ));
    }

    /// Prompts for a session ID, then opens a tab resuming it with `profile`,
    /// or the active profile when `None`.
    ///
    /// The profile is carried through from the session browser: an ID means
    /// nothing to any CLI but the one that recorded it, so one pasted into
    /// "Resume Agy Session" must go to Agy, not to whichever CLI is active.
    ///
    /// The Resume button stays disabled until the ID is valid, so a bad paste is
    /// caught in the dialog rather than surfacing later as a failed tab.
    fn show_resume_id_dialog(&self, profile: Option<String>) {
        let obj = self.obj();
        let entry = gtk4::Entry::builder()
            .placeholder_text("Session ID")
            .activates_default(true)
            .build();

        let heading = match &profile {
            Some(name) => format!("Resume {name} Session"),
            None => "Resume Session".to_string(),
        };
        let dialog = confirm_dialog(
            &heading,
            "Opens a new tab that resumes the session with this ID.",
            ("cancel", "Cancel"),
            ("resume", "Resume"),
            adw::ResponseAppearance::Suggested,
            true,
        );
        dialog.set_extra_child(Some(&entry));
        dialog.set_response_enabled("resume", false);

        entry.connect_changed(glib::clone!(
            #[weak]
            dialog,
            move |entry| {
                let text = entry.text();
                let valid = crate::utils::validate_session_id(&text);
                dialog.set_response_enabled("resume", valid.is_ok());
                // Say why, but not for an empty field the user has not typed in yet.
                match valid {
                    Err(reason) if !text.is_empty() => {
                        entry.add_css_class("error");
                        entry.set_tooltip_text(Some(&reason));
                    }
                    _ => {
                        entry.remove_css_class("error");
                        entry.set_tooltip_text(None);
                    }
                }
            }
        ));

        dialog.connect_response(
            Some("resume"),
            glib::clone!(
                #[weak]
                obj,
                #[weak]
                entry,
                move |_, _| {
                    let text = entry.text();
                    match crate::utils::validate_session_id(&text) {
                        Ok(id) => obj.imp().request_resume(ResumeRequest {
                            session_id: id.to_string(),
                            dir: None,
                            profile: profile.clone(),
                        }),
                        // Unreachable while the button tracks validity; logged,
                        // not trusted, in case Enter slips past it.
                        Err(reason) => warn!("Ignoring invalid session ID: {reason}"),
                    }
                }
            ),
        );

        dialog.present(Some(obj.upcast_ref::<gtk4::Widget>()));
        entry.grab_focus();
    }

    /// Builds a "… as <profile>" menu, one item per configured profile, each
    /// activating `action` with the profile name.
    ///
    /// Rebuilt on demand rather than cached, so editing config.json and
    /// reopening the window is enough to see a new profile.
    fn build_profile_menu(&self, action: &str, include: fn(&Profile) -> bool) -> gtk4::gio::Menu {
        let menu = gtk4::gio::Menu::new();
        for profile in self.config.borrow().profiles.iter().filter(|p| include(p)) {
            // The profile name is the action target, so the action handler does
            // not depend on menu ordering.
            let item = gtk4::gio::MenuItem::new(Some(&profile.name), None);
            item.set_action_and_target_value(Some(action), Some(&profile.name.to_variant()));
            menu.append_item(&item);
        }
        menu
    }

    /// Hands the current tab's task to `target_name` in a new tab.
    ///
    /// The source CLI is usually out of quota and cannot be asked for a
    /// summary, so the brief is assembled here — transcript, working tree, or
    /// failing both the screen — off the main thread, written privately, and
    /// named in the new session's opening prompt. The source tab is left as it
    /// is, so its session can be resumed once its quota resets.
    fn continue_in(&self, target_name: &str) {
        // A page on another machine is never handed to another agent or profile here, nor its
        // brief built from this machine's files.
        if self
            .selected_page()
            .is_some_and(|page| self.page_is_remote(&page))
        {
            self.show_toast(threads::REMOTE_KEEPS_AGENT);
            return;
        }
        let target = self.profile_named(target_name);
        // A thread hands itself over in place: budgeted, fenced, redacted, shown as a switch
        // divider. That needs no prompt arguments (the handoff rides on the next message), so it
        // comes before the check a terminal tab's hand-off needs. Ceiling: the switch launches
        // the agent's own profile (Settings → Agents), not a second profile of the same agent.
        if let (Some(thread), Some(target)) = (self.current_thread(), target.as_ref()) {
            match crate::config::profile_driver(target) {
                Some(driver) => {
                    // Mid-turn, ask first: switching stays in this thread and stops its turn.
                    let id = thread.clone();
                    self.when_not_busy(&thread, move |imp| imp.switch_in_place(&id, driver));
                }
                None => present_message(
                    &self.obj(),
                    "Cannot Continue There",
                    &format!(
                        "'{}' has no chat adapter. Open it from New Terminal Thread instead.",
                        target.name
                    ),
                ),
            }
            return;
        }
        let Some(target) = target.filter(Profile::can_take_prompt) else {
            present_message(
                &self.obj(),
                "Cannot Hand Off",
                &format!(
                    "Profile '{target_name}' cannot start with a prompt. Add \"prompt_args\" \
                     to it in config.json, e.g. [\"{{prompt}}\"]."
                ),
            );
            return;
        };
        let Some(page) = self.selected_page() else {
            return;
        };
        // Its brief would be built from this machine's files, and its target started here.
        if self
            .with_page_tab(&page, |t| t.remote.is_some())
            .unwrap_or(false)
        {
            present_message(&self.obj(), "Cannot Hand Off", NOT_ON_REMOTE);
            return;
        }

        let (source, dir, session_id, since_ms, screen_tail) = {
            let tabs = self.tabs.borrow();
            let Some(tab) = tabs.iter().find(|t| t.page == page) else {
                warn!("Hand-off asked for a tab that is not tracked");
                return;
            };
            let source = tab
                .profile
                .as_deref()
                .and_then(|name| self.profile_named(name));
            let since_ms = tab
                .started_at
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
                .unwrap_or(0);
            (
                source,
                tab.dir.clone(),
                tab.known_session_id().map(str::to_string),
                since_ms,
                screen_text(&tab.terminal).map(|t| crate::handoff::tail_lines(&t, 80)),
            )
        };

        // The menus are shared by every tab, so they cannot leave out the one
        // CLI this tab is running; handing a session to itself is refused here.
        if source.as_ref().is_some_and(|p| p.name == target.name) {
            present_message(
                &self.obj(),
                "Already Running Here",
                &format!(
                    "This tab is already running {}. Choose another CLI to continue in.",
                    target.name
                ),
            );
            return;
        }
        let from = source
            .as_ref()
            .map_or_else(|| "The previous session".to_string(), |p| p.name.clone());
        let format = source
            .as_ref()
            .map_or(SessionFormat::Jsonl, |p| p.session_format);
        let store = source.as_ref().and_then(|p| p.session_store.clone());
        let written_at = glib::DateTime::now_local()
            .and_then(|now| now.format("%Y-%m-%d %H:%M %Z"))
            .map(|s| s.to_string())
            .unwrap_or_default();
        let unix_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let briefs = crate::handoff::briefs_dir(
            env::var("XDG_STATE_HOME").ok().as_deref(),
            env::var("HOME").ok().as_deref(),
        );
        info!(
            "Handing off from '{from}' to '{}' in {dir} (session {:?})",
            target.name, session_id
        );

        let obj = self.obj();
        glib::MainContext::default().spawn_local(glib::clone!(
            #[weak]
            obj,
            async move {
                let to = target.name.clone();
                let from_for_brief = from.clone();
                let tab_dir = dir.clone();
                let written = off_main("Writing the brief", move || {
                    use crate::handoff::*;
                    // An AGY tab's ID is AGY's own choice; find the session it
                    // recorded in this directory since the tab opened.
                    let session_id = session_id.or_else(|| match (format, store.as_deref()) {
                        (SessionFormat::AgyHistory, Some(store)) => {
                            latest_agy_session_in(store, &dir, since_ms)
                        }
                        _ => None,
                    });
                    let input = BriefInput {
                        conversation: gather_conversation(
                            format,
                            store.as_deref(),
                            session_id.as_deref(),
                        ),
                        tree: read_working_tree(&dir),
                        from: from_for_brief.clone(),
                        to: to.clone(),
                        dir,
                        session_id,
                        written_at,
                        screen_tail,
                    };
                    write_brief(
                        &briefs,
                        &brief_stem(unix_secs, &from_for_brief, &to),
                        &render_brief(&input),
                    )
                })
                .await;

                match written {
                    Ok(path) => {
                        let prompt = crate::handoff::handoff_prompt(&from, &path);
                        match crate::config::profile_driver(&target) {
                            // The brief's pointer is the new thread's first message.
                            Some(driver) => {
                                obj.imp()
                                    .new_chat_thread(Some(driver), Some(tab_dir), Some(prompt))
                            }
                            None => obj.imp().add_terminal_tab_launching(
                                Some(&target),
                                Some(&tab_dir),
                                Launch::New {
                                    session_id: None,
                                    prompt: Some(&prompt),
                                },
                            ),
                        }
                    }
                    Err(reason) => {
                        error!("Hand-off failed: {reason}");
                        present_message(&obj, "Hand-Off Failed", &reason);
                    }
                }
            }
        ));
    }

    /// The profile a quota banner offers to continue in: the first other
    /// profile that can take a hand-off and is not known to be missing.
    fn handoff_target(&self, source: Option<&str>) -> Option<String> {
        self.config
            .borrow()
            .profiles
            .iter()
            .find(|p| {
                Some(p.name.as_str()) != source
                    && p.can_take_prompt()
                    && crate::utils::cached_command_available(&p.command) != Some(false)
            })
            .map(|p| p.name.clone())
    }

    /// Checks every tab's quota every few seconds for the life of the window.
    fn start_quota_watch(&self) {
        const QUOTA_POLL_SECS: u32 = 10;
        let obj = self.obj();
        glib::timeout_add_seconds_local(
            QUOTA_POLL_SECS,
            glib::clone!(
                #[weak]
                obj,
                #[upgrade_or]
                glib::ControlFlow::Break,
                move || {
                    obj.imp().poll_quota();
                    obj.imp().report_store_failure();
                    glib::ControlFlow::Continue
                }
            ),
        );
    }

    /// Says, once, that the store cannot be used, or could not save something since the last
    /// time it said so (the log has each failure in full; this is what the user sees of it).
    fn report_store_failure(&self) {
        let Some(notice) = threads::take_store_failure() else {
            return;
        };
        let Some(heading) = notice.heading else {
            self.show_toast(&format!(
                "{}. Some of a thread may not be saved.",
                notice.text
            ));
            return;
        };
        let obj = self.obj();
        glib::idle_add_local_once(glib::clone!(
            #[weak]
            obj,
            move || present_message(&obj, heading, &notice.text)
        ));
    }

    /// Checks every couple of seconds for tabs whose output has gone quiet.
    /// In-memory only: git runs just for a tab that is due.
    fn start_checkpoint_watch(&self) {
        const CHECKPOINT_POLL_SECS: u32 = 2;
        let obj = self.obj();
        glib::timeout_add_seconds_local(
            CHECKPOINT_POLL_SECS,
            glib::clone!(
                #[weak]
                obj,
                #[upgrade_or]
                glib::ControlFlow::Break,
                move || {
                    obj.imp().poll_checkpoints();
                    glib::ControlFlow::Continue
                }
            ),
        );
    }

    /// Checkpoints each tab that has shown output since its last attempt and
    /// has been quiet for [`CHECKPOINT_QUIET`] since.
    fn poll_checkpoints(&self) {
        if !self.config.borrow().checkpoints {
            return;
        }
        let now = std::time::Instant::now();
        let due: Vec<adw::TabPage> = self
            .tabs
            .borrow()
            .iter()
            .filter(|tab| {
                let last = tab.last_output.get();
                takes_checkpoints(true, tab.remote.as_ref())
                    && !tab.checkpoint.running()
                    && tab.checkpoint.attempted_for != Some(last)
                    && now.saturating_duration_since(last) >= CHECKPOINT_QUIET
            })
            .map(|tab| tab.page.clone())
            .collect();
        for page in due {
            self.request_checkpoint(&page, false);
        }
    }

    /// Whether `page`'s bell or quiet output takes a checkpoint ([`takes_checkpoints`]).
    fn page_takes_checkpoints(&self, page: &adw::TabPage) -> bool {
        let enabled = self.config.borrow().checkpoints;
        self.with_page_tab(page, |t| takes_checkpoints(enabled, t.remote.as_ref()))
            .unwrap_or(false)
    }

    /// Snapshots `page`'s working tree off the main thread. `manual` reports
    /// every outcome as a toast; an automatic attempt stays silent unless git
    /// fails, which marks the tab.
    fn request_checkpoint(&self, page: &adw::TabPage, manual: bool) {
        let (dir, key, label) = {
            let mut tabs = self.tabs.borrow_mut();
            let Some(tab) = tabs.iter_mut().find(|t| &t.page == page) else {
                return;
            };
            if !takes_checkpoints(true, tab.remote.as_ref()) {
                drop(tabs);
                if manual {
                    self.show_toast(NOT_ON_REMOTE);
                }
                return;
            }
            if tab.checkpoint.running() {
                return;
            }
            tab.checkpoint.started = Some(std::time::Instant::now());
            tab.checkpoint.attempted_for = Some(tab.last_output.get());
            (
                tab.dir.clone(),
                tab.key,
                tab.profile.clone().unwrap_or_else(|| "session".to_string()),
            )
        };
        let child = page.child();
        glib::MainContext::default().spawn_local(async move {
            let result = blocking_or(
                move || run_checkpoint(&dir, key, &label),
                CheckpointResult::Failed("the checkpoint thread panicked".to_string()),
            )
            .await;
            // Looked up afterwards, not captured: the tab may have been
            // dragged to another window meanwhile, or closed.
            let Some(obj) = window_of(&child) else {
                return;
            };
            // Through the registry, not TabView::page, which is a critical
            // (and a panic in the bindings) for a child it does not hold.
            let page = obj
                .imp()
                .tabs
                .borrow()
                .iter()
                .find(|t| t.page.child() == child)
                .map(|t| t.page.clone());
            if let Some(page) = page {
                obj.imp().apply_checkpoint(&page, result, manual);
            }
        });
    }

    fn apply_checkpoint(&self, page: &adw::TabPage, result: CheckpointResult, manual: bool) {
        let time = glib::DateTime::now_local()
            .and_then(|now| now.format("%H:%M"))
            .map(|s| s.to_string())
            .unwrap_or_default();
        let report = describe_checkpoint(&result, &time);
        // Decided under the borrow; the page is touched after it is released,
        // since its property setters emit notify signals synchronously.
        let (error, branch) = {
            let mut tabs = self.tabs.borrow_mut();
            let Some(tab) = tabs.iter_mut().find(|t| &t.page == page) else {
                return;
            };
            let branch = tab.worktree.as_ref().map(|w| w.branch.clone());
            let track = &mut tab.checkpoint;
            track.started = None;
            match &result {
                CheckpointResult::Done(crate::git::CheckpointOutcome::Busy) => {
                    // Git is mid-operation; the next poll tries again.
                    track.attempted_for = None;
                }
                CheckpointResult::Done(crate::git::CheckpointOutcome::Created(cp, _)) => {
                    info!("Checkpoint {} for tab {}", cp.refname, tab.key);
                    track.error = None;
                }
                CheckpointResult::Failed(err) => {
                    warn!("Checkpoint failed in {}: {err}", tab.dir);
                    track.error = Some(err.clone());
                }
                CheckpointResult::NotRepo
                | CheckpointResult::Done(crate::git::CheckpointOutcome::Unchanged) => {
                    track.error = None;
                }
            }
            (track.error.clone(), branch)
        };

        if let Some(tooltip) = &report.tooltip {
            page.set_tooltip(&tab_tooltip(branch.as_deref(), Some(tooltip)));
        }
        match error {
            Some(err) => {
                page.set_indicator_icon(Some(&gtk4::gio::ThemedIcon::new(
                    "at-dialog-warning-symbolic",
                )));
                page.set_indicator_tooltip(&format!("Checkpoint failed: {err}"));
            }
            None => {
                page.set_indicator_icon(None::<&gtk4::gio::Icon>);
                page.set_indicator_tooltip("");
            }
        }
        if manual {
            self.show_toast(&report.toast);
        }
        // A new checkpoint moves the "last turn" and "this session" bases (and `refresh_diff`
        // counts the session again); an unchanged one still answers "nothing changed".
        match result {
            CheckpointResult::Done(crate::git::CheckpointOutcome::Created(..)) => {
                self.refresh_diff(page);
            }
            CheckpointResult::Done(crate::git::CheckpointOutcome::Unchanged) => {
                self.refresh_session_stat(page);
            }
            _ => {}
        }

        // Optional turn command: runs asynchronously on turn quiescence.
        if let Some(cmd) = &self.config.borrow().turn_command {
            if let Some(prog) = cmd.first() {
                let prog = prog.clone();
                let (sess, dir) = self
                    .with_page_tab(page, |t| {
                        (
                            t.session_id
                                .clone()
                                .or_else(|| t.pinned_id.clone())
                                .unwrap_or_default(),
                            t.dir.clone(),
                        )
                    })
                    .unwrap_or_default();
                let args: Vec<String> = cmd[1..]
                    .iter()
                    .map(|arg| arg.replace("{id}", &sess).replace("{dir}", &dir))
                    .collect();
                gtk4::gio::spawn_blocking(move || {
                    let mut command = std::process::Command::new(prog);
                    command.args(&args);
                    let _ = command.status();
                });
            }
        }
    }

    /// A page's `content` with its Changes panel at the end, shown or not: an
    /// `adw::OverlaySplitView`, as the Threads sidebar is at the start, so the two panels size,
    /// slide and lay themselves over the page the same way. Whether it is laid over the page is
    /// [`changes_overlaid`]'s, kept current by [`Self::sync_diff_toggle`].
    fn changes_split(
        &self,
        content: &impl IsA<gtk4::Widget>,
        panel: &DiffPanel,
        shown: bool,
    ) -> adw::OverlaySplitView {
        let split = adw::OverlaySplitView::builder()
            .sidebar_position(gtk4::PackType::End)
            .collapsed(self.changes_overlaid_now().unwrap_or(false))
            .content(content)
            .vexpand(true)
            .build();
        self.changes_width().apply(&split);
        // Dragging its inner edge sizes the panel, on every page: one width for them all.
        let weak = split.downgrade();
        panel_resize::make_resizable(
            &split,
            move || {
                weak.upgrade()
                    .and_then(|s| window_of(&s))
                    .map_or(CHANGES_WIDTH, |obj| obj.imp().changes_width())
            },
            f64::from(PAGE_MIN_BESIDE_CHANGES),
            glib::clone!(
                #[weak]
                split,
                move |width| {
                    if let Some(obj) = window_of(&split) {
                        obj.imp().remember_changes_width(width);
                    }
                }
            ),
        );
        panel.attach(&split);
        split.set_show_sidebar(shown);
        panel_resize::keep_shown_through_collapse(&split, shown);
        // However it was shown or hidden (the toggle, a click outside the overlay, a pop-out),
        // the header's toggle follows.
        split.connect_show_sidebar_notify(|split| {
            if let Some(obj) = window_of(split) {
                obj.imp().sync_diff_toggle();
            }
        });
        split
    }

    /// Connects a new tab's diff panel: its refresh requests, pop-out, PR, commit, review,
    /// editor and undo actions.
    fn wire_diff_panel(&self, panel: &DiffPanel) {
        // Found at click time, like the exit bar's buttons: the tab may have
        // been dragged to another window since.
        let root = panel.root.clone();
        panel.connect_refresh(move || {
            let Some(obj) = window_of(&root) else {
                return;
            };
            let imp = obj.imp();
            if let Some(page) = imp.tab_by_panel(&root, |t| t.page.clone()) {
                imp.refresh_diff(&page);
            }
        });

        // Pop the panel out into its own window, or back in.
        let root = panel.root.clone();
        let popped = panel.clone();
        panel.connect_pop(move || {
            if popped.is_detached() {
                // After the click: the button is in the window docking destroys, and GTK
                // still finishes the click on it.
                let popped = popped.clone();
                glib::idle_add_local_once(move || popped.dock());
                return;
            }
            let Some(obj) = window_of(&root) else {
                return;
            };
            let title = obj
                .imp()
                .tab_by_panel(&root, |t| t.page.title().to_string())
                .unwrap_or_else(|| "Agent Terminal".to_owned());
            popped.pop_out(obj.upcast_ref(), &title);
        });

        // "Open a PR": push first when the branch is not on the remote as it is here.
        let root = panel.root.clone();
        panel.connect_open_pr(move |state| {
            if let Some(obj) = window_of(&root) {
                obj.imp().open_pull_request(&root, state);
            }
        });

        // "Commit…": the ticked files, after showing the command.
        let root = panel.root.clone();
        panel.connect_commit(move |ask| {
            if let Some(obj) = window_of(&root) {
                obj.imp().commit_from_panel(&root, ask);
            }
        });

        // Review comments: every change is written whole, redacted, through the store writer.
        panel.connect_review_persist(|thread, drafts| {
            let what = if drafts.is_empty() {
                "delete review comments"
            } else {
                "save review comments"
            };
            let handle = threads::app_handle();
            let owned = thread.clone();
            if let Err(e) = handle.write(what, Some(&thread), move |s| {
                s.replace_review_drafts(&owned, &drafts)
            }) {
                warn!("Could not save the review comments: {e}");
            }
        });

        // "Send Review": one message to the panel's own thread, queued behind a running turn.
        // Weak: the handler is owned by a widget inside the panel.
        let weak_root = panel.root.downgrade();
        panel.connect_send_review(move |text| {
            let closed = || "the thread is not open".to_owned();
            let root = weak_root.upgrade().ok_or_else(closed)?;
            let obj = window_of(&root).ok_or_else(closed)?;
            let view = obj
                .imp()
                .tab_by_panel(&root, |t| t.chat.as_ref().and_then(|c| c.view.clone()))
                .flatten()
                .ok_or_else(closed)?;
            view.submit_review(&text)
        });

        // "Merge into …" on a worktree tab: the preview, then the merge once confirmed.
        let root = panel.root.clone();
        panel.connect_merge(move || {
            if let Some(obj) = window_of(&root) {
                obj.imp().merge_from_panel(&root);
            }
        });

        let root = panel.root.clone();
        panel.connect_section_merge(move |ask| {
            if let Some(obj) = window_of(&root) {
                obj.imp().merge_section_from_panel(&root, ask);
            }
        });

        // Before a review is composed, each comment's lines are looked for in the working file,
        // off the main thread: only files inside the thread's folder, against the panel's repo for
        // diff-panel comments and the thread's folder/repo for file-change-card comments.
        let weak_root = panel.root.downgrade();
        panel.connect_review_check(move |asks, done| {
            // A page on another machine has no working files here to check comments against:
            // every comment is unchecked (`NoRepository`), and nothing local is read.
            let place = weak_root.upgrade().and_then(|root| {
                window_of(&root)?
                    .imp()
                    .tab_by_panel(&root, |t| {
                        t.remote.is_none().then(|| {
                            let repo = t
                                .diff_panel
                                .shown_repo()
                                .unwrap_or_else(|| t.repo_dir().into());
                            (t.dir.clone(), repo)
                        })
                    })
                    .flatten()
            });
            glib::MainContext::default().spawn_local(async move {
                let unchecked = vec![
                    agent_core::review::Checked::Unchecked(
                        agent_core::review::Unchecked::NoRepository
                    );
                    asks.len()
                ];
                let Some((folder, repo)) = place else {
                    done(unchecked);
                    return;
                };
                let found = blocking_or(
                    move || {
                        let folder_path = std::path::Path::new(&folder);
                        let folder_top = agent_kit::review_check::toplevel(folder_path);
                        let card_top = folder_top
                            .clone()
                            .or_else(|| folder_path.canonicalize().ok());
                        let panel_top = folder_top
                            .or_else(|| agent_kit::review_check::toplevel(&repo))
                            .or_else(|| card_top.clone());
                        agent_kit::review_check::check_in(
                            folder_path,
                            panel_top.as_deref(),
                            card_top.as_deref(),
                            &asks,
                        )
                    },
                    unchecked,
                )
                .await;
                done(found);
            });
        });

        // "Open in …" on a file row.
        let root = panel.root.clone();
        panel.connect_open(move |file| {
            let Some(obj) = window_of(&root) else {
                return;
            };
            obj.imp().open_panel_file(&root, file);
        });

        // "Open in ‹editor›" on a file row.
        let root = panel.root.clone();
        panel.connect_open_in_editor(move |file| {
            let Some(obj) = window_of(&root) else {
                return;
            };
            obj.imp().open_panel_file_in_editor(&root, file);
        });

        let root = panel.root.clone();
        let base_of = panel.clone();
        panel.connect_undo(move |target| {
            let Some(obj) = window_of(&root) else {
                return;
            };
            let imp = obj.imp();
            let page = imp.tab_by_panel(&root, |t| t.page.clone());
            let to = match base_of.base() {
                crate::diff::DiffBase::ThisTab => "how they were when this session started",
                _ => "how they were before the last turn",
            };
            if let Some(page) = page {
                imp.confirm_restore(&page, target, to);
            }
        });
    }

    /// Ctrl+Shift+D: shows or hides the current tab's Changes panel, as F9 does the Threads
    /// sidebar. Beside the page, the choice is kept for that page and becomes the default for new
    /// ones; laid over a narrow page it is not a preference, so nothing is kept.
    fn toggle_diff_panel(&self) {
        let Some(page) = self.selected_page() else {
            return;
        };
        let Some((panel, remote)) =
            self.with_page_tab(&page, |t| (t.diff_panel.clone(), t.remote.is_some()))
        else {
            return;
        };
        if remote {
            self.show_toast(NOT_ON_REMOTE);
            self.sync_diff_toggle();
            return;
        }
        // A panel in its own window is on show already: bring that window up (and keep the
        // toggle pressed, which the click let go of).
        if panel.is_detached() {
            panel.present();
            self.sync_diff_toggle();
            return;
        }
        let visible = !panel.is_beside();
        panel.set_shown(visible);
        if !panel_overlaid(&panel) {
            self.with_page_tab_mut(&page, |t| t.panel_choice = Some(visible));
            self.config.borrow_mut().diff_panel_visible = visible;
            self.schedule_config_save();
        }
        if visible {
            self.refresh_diff(&page);
        }
    }

    /// Shows `page`'s Changes panel (never hides it): beside the page, laid over it in a narrow
    /// window, or its own window brought up when it is popped out.
    pub(super) fn show_changes(&self, page: &adw::TabPage) {
        let Some((panel, remote)) =
            self.with_page_tab(page, |t| (t.diff_panel.clone(), t.remote.is_some()))
        else {
            return;
        };
        if remote {
            self.show_toast(NOT_ON_REMOTE);
            return;
        }
        if panel.is_detached() {
            panel.present();
            return;
        }
        panel.set_shown(true);
        if !panel_overlaid(&panel) {
            self.with_page_tab_mut(page, |t| t.panel_choice = Some(true));
        }
        self.refresh_diff(page);
    }

    /// Recomputes `page`'s diff off the main thread, if its panel is showing.
    fn refresh_diff(&self, page: &adw::TabPage) {
        let Some((dir, key, thread_id, panel, worktree, diffs)) = self
            .with_page_tab(page, |t| {
                t.remote.is_none().then(|| {
                    (
                        t.repo_dir(),
                        t.key,
                        t.chat.as_ref().map(|c| c.thread.clone()),
                        t.diff_panel.clone(),
                        t.worktree.as_ref().map(|w| super::diff_panel::MergeOffer {
                            branch: w.branch.clone(),
                            base: w.base.clone(),
                        }),
                        t.chat.as_ref().map(|c| c.diffs.clone()),
                    )
                })
            })
            .flatten()
        else {
            return;
        };
        let session_thread = thread_id.clone();
        // The session count follows every refresh, panel on show or not.
        self.refresh_session_stat(page);
        if !panel.is_shown() {
            // No panel to read it for, but the subtitle still follows the branch.
            self.refresh_branch(page);
            if let (Some(thread), Some(diffs)) = (session_thread, diffs) {
                let child = page.child();
                glib::MainContext::default().spawn_local(async move {
                    let (found, _) = session_others(thread, dir.into()).await;
                    note_session_worktrees(&diffs, &found, child);
                });
            }
            return;
        }
        // A thread's panel takes comments; its saved ones are read once, off the main thread.
        if let Some(thread) = thread_id.as_deref() {
            bind_review(&panel, thread);
        }
        let base = panel.base();
        let start = self
            .with_page_tab(page, page_session_start)
            .unwrap_or_default();
        let generation = panel.begin();
        let obj = self.obj().downgrade();
        let page = page.clone();
        glib::MainContext::default().spawn_local(async move {
            let initial = off_main("the diff thread", {
                let dir = dir.clone();
                let start = start.clone();
                move || crate::git::tab_diff(std::path::Path::new(&dir), key, base, &start)
            })
            .await;

            let (result, repo_dir) = match (initial, thread_id) {
                (Ok(crate::git::DiffOutcome::NotRepo), Some(tid)) => {
                    if let Some(Some(repo_dir)) = thread_enclosing_repo(tid).await {
                        let diffed = repo_dir.clone();
                        let result = off_main("the diff thread", move || {
                            crate::git::tab_diff(&diffed, key, base, &start)
                        })
                        .await;
                        (result, repo_dir)
                    } else {
                        (Ok(crate::git::DiffOutcome::NotRepo), dir.into())
                    }
                }
                (res, _) => (res, dir.into()),
            };
            let in_repo = !matches!(result, Ok(crate::git::DiffOutcome::NotRepo));
            let presence = result.is_ok().then_some(in_repo);
            panel.show(generation, result);
            if let Some(obj) = obj.upgrade() {
                obj.imp().record_repo_presence(&page, presence);
            }
            // The "Commit…" and "Open a PR" bars follow the same repository, read after the diff
            // (reads only; nothing is fetched).
            let (pr, op) = if in_repo {
                let read = repo_dir.clone();
                let (pr, op) = blocking_or(
                    move || {
                        (
                            agent_kit::github::pr_state(&read),
                            agent_kit::commit::in_progress(&read).ok().flatten(),
                        )
                    },
                    (Err("reading the branch panicked".to_owned()), None),
                )
                .await;
                (Some(pr), op)
            } else {
                (None, None)
            };
            if let Some(obj) = obj.upgrade() {
                obj.imp().show_branch(&page, pr.as_ref());
            }
            panel.set_own_title(&own_title(&repo_dir));
            panel.show_commit(generation, in_repo.then_some(repo_dir.clone()), op);
            panel.show_pr(generation, pr);
            panel.show_merge(generation, worktree.filter(|_| in_repo));
            let (Some(thread), Some(diffs)) = (session_thread, diffs) else {
                return;
            };
            let (found, incomplete) = session_others(thread, repo_dir.clone()).await;
            note_session_worktrees(&diffs, &found, page.child());
            let others: Vec<_> = found
                .into_iter()
                .map(|(w, lease)| {
                    let start = lease.or_else(|| diffs.worktree_start(&w.path));
                    let last_turn = diffs.worktree_last_turn(&w.path);
                    (w, start, last_turn)
                })
                .collect();
            let sections = if others.is_empty() {
                Vec::new()
            } else {
                blocking_or(move || diff_others(&repo_dir, others, base), Vec::new()).await
            };
            panel.show_others(
                generation,
                sections,
                incomplete.then_some(super::diff_panel::INCOMPLETE_WORDS),
            );
        });
    }

    /// Reads, off the main thread, whether `page` has a repository to diff, and shows or hides
    /// the Changes toggle to match. The last answer stays on show meanwhile.
    pub(super) fn refresh_repo_presence(&self, page: &adw::TabPage) {
        self.sync_diff_toggle();
        self.refresh_session_stat(page);
        // A remote page's answer is fixed: no local repository.
        let Some((dir, thread_id)) = self
            .with_page_tab(page, |t| {
                t.remote
                    .is_none()
                    .then(|| (t.repo_dir(), t.chat.as_ref().map(|c| c.thread.clone())))
            })
            .flatten()
        else {
            return;
        };
        let obj = self.obj().downgrade();
        let page = page.clone();
        glib::MainContext::default().spawn_local(async move {
            let presence = repo_present(dir, thread_id).await;
            if let Some(obj) = obj.upgrade() {
                obj.imp().record_repo_presence(&page, presence);
            }
        });
    }

    /// Keeps what was learnt of `page`'s repository (`None`: nothing, and the last answer
    /// stands). A docked panel with nothing to diff is hidden, since its toggle goes too; it
    /// comes back, if panels are shown by default, once a repository appears.
    fn record_repo_presence(&self, page: &adw::TabPage, presence: Option<bool>) {
        let Some(present) = presence else {
            return;
        };
        let Some((was, panel, choice)) = self.with_page_tab_mut(page, |t| {
            (
                t.in_repo.replace(present),
                t.diff_panel.clone(),
                t.panel_choice,
            )
        }) else {
            return;
        };
        // Hidden only when first learnt and never against the user's own opening, so a panel
        // opened there (to read why it is empty) stays open.
        if !present && was.is_none() && choice != Some(true) && panel.is_beside() {
            panel.set_shown(false);
        } else if present
            && was == Some(false)
            && !panel.is_shown()
            && self.config.borrow().diff_panel_visible
        {
            panel.set_shown(true);
            self.refresh_diff(page);
        }
        self.sync_diff_toggle();
    }

    /// Shows the Changes toggle, and enables its action, while a page is on show. A folder
    /// outside a repository keeps it: the panel says why it has nothing to show.
    pub(super) fn sync_diff_toggle(&self) {
        let selected = self.selected_page();
        let usable = selected
            .as_ref()
            .is_some_and(|page| self.with_page_tab(page, |_| ()).is_some());
        // A page on another machine shows the toggle insensitive, saying why; its shortcut stays
        // live and answers with the same reason (`toggle_diff_panel`).
        let remote = selected.is_some_and(|page| {
            self.with_page_tab(&page, |t| t.remote.is_some())
                .unwrap_or(false)
        });
        if let Some(toggle) = self.diff_toggle.borrow().as_ref() {
            toggle.set_visible(usable);
            toggle.set_sensitive(!remote);
            toggle.set_tooltip_text(remote.then_some(NOT_ON_REMOTE));
        }
        // The panel laid over the page or beside it for the window as it is now, and the toggle
        // pressed while the panel is on show (beside the page or in its own window), as the
        // Threads toggle is while the sidebar is.
        let panel = self
            .selected_page()
            .and_then(|page| self.with_page_tab(&page, |t| t.diff_panel.clone()));
        if let (Some(split), Some(overlaid)) = (
            panel.as_ref().and_then(DiffPanel::split),
            self.changes_overlaid_now(),
        ) {
            if split.is_collapsed() != overlaid {
                split.set_collapsed(overlaid);
            }
        }
        if let Some(button) = self.diff_button.borrow().as_ref() {
            let shown = panel.as_ref().is_some_and(DiffPanel::is_shown);
            if button.is_active() != shown {
                button.set_active(shown);
            }
        }
        self.sync_diff_badge();
        if let Some(action) = self
            .obj()
            .lookup_action("toggle-diff")
            .and_downcast::<gtk4::gio::SimpleAction>()
        {
            action.set_enabled(usable);
        }
    }

    /// Whether a page's Changes panel is laid over it in this window as it is now
    /// ([`changes_overlaid`]); `None` before the window has a size.
    fn changes_overlaid_now(&self) -> Option<bool> {
        let width = self.obj().width();
        if width <= 0 {
            return None;
        }
        let threads_beside = f64::from(width) > threads::SIDEBAR_COLLAPSE_SP
            && self
                .split_view
                .borrow()
                .as_ref()
                .is_some_and(adw::OverlaySplitView::shows_sidebar);
        Some(self.changes_overlaid_at(width, threads_beside))
    }

    /// [`changes_overlaid`] with the panels' widths as the user left them.
    fn changes_overlaid_at(&self, width: i32, threads_beside: bool) -> bool {
        changes_overlaid(
            width,
            threads_beside.then(|| self.threads_width()),
            self.changes_width(),
        )
    }

    /// The Threads sidebar's width, with the one it was dragged to.
    fn threads_width(&self) -> PanelWidth {
        THREADS_WIDTH.with_dragged(self.config.borrow().sidebar_width)
    }

    /// The Changes panel's width, with the one it was dragged to.
    fn changes_width(&self) -> PanelWidth {
        CHANGES_WIDTH.with_dragged(self.config.borrow().changes_width)
    }

    /// Keeps the width the Threads sidebar was dragged to, and places the Changes panel again
    /// for the room left.
    fn remember_threads_width(&self, width: u32) {
        if self.config.borrow().sidebar_width != Some(width) {
            self.config.borrow_mut().sidebar_width = Some(width);
            self.schedule_config_save();
        }
        self.sync_diff_toggle();
    }

    /// Keeps the width a Changes panel was dragged to and gives it to every page's panel.
    fn remember_changes_width(&self, width: u32) {
        if self.config.borrow().changes_width != Some(width) {
            self.config.borrow_mut().changes_width = Some(width);
            self.schedule_config_save();
        }
        let spec = self.changes_width();
        let splits: Vec<_> = self
            .tabs
            .borrow()
            .iter()
            .filter_map(|t| t.diff_panel.split())
            .collect();
        for split in splits {
            spec.apply(&split);
        }
        self.sync_diff_toggle();
    }

    /// Shows the selected page's session count in the Changes button's name, and over it while
    /// the panel is hidden (shown, its own header says it), as the Threads toggle's badge is.
    fn sync_diff_badge(&self) {
        let Some((stat, shown)) = self.selected_page().and_then(|page| {
            self.with_page_tab(&page, |t| {
                (
                    (t.session_stat, t.session_uncounted),
                    t.diff_panel.is_shown(),
                )
            })
        }) else {
            if let Some(badge) = self.diff_badge.borrow().as_ref() {
                badge.set_visible(false);
            }
            return;
        };
        let words = changes_button_words(stat.0, stat.1);
        if let Some(badge) = self.diff_badge.borrow().as_ref() {
            match words.badge.as_deref().filter(|_| !shown) {
                Some(text) => {
                    badge.set_text(text);
                    badge.set_visible(true);
                }
                None => badge.set_visible(false),
            }
        }
        if let Some(button) = self.diff_button.borrow().as_ref() {
            button.update_property(&[gtk4::accessible::Property::Label(&words.name)]);
            button.set_tooltip_text(Some(&words.tooltip));
        }
    }

    /// Counts, off the main thread, what `page`'s session has changed, then shows it: the badge,
    /// the panel's session line, the sidebar marker, and the panel opening on a first change.
    pub(super) fn refresh_session_stat(&self, page: &adw::TabPage) {
        let Some((dir, key, start, generation, others, pending, uncounted)) = self
            .with_page_tab_mut(page, |t| {
                t.remote.is_none().then(|| {
                    t.session_gen += 1;
                    let others: Vec<(std::path::PathBuf, String)> = t
                        .chat
                        .as_ref()
                        .map(|c| {
                            c.diffs
                                .known_worktrees()
                                .into_iter()
                                .filter_map(|p| c.diffs.worktree_start(&p).map(|b| (p, b)))
                                .collect()
                        })
                        .unwrap_or_default();
                    let pending = t.chat.as_ref().is_some_and(|c| {
                        c.diffs
                            .known_worktrees()
                            .iter()
                            .any(|p| c.diffs.worktree_base_pending(p))
                    });
                    let uncounted = t.chat.as_ref().map_or(0, |c| {
                        c.diffs
                            .known_worktrees()
                            .iter()
                            .filter(|p| {
                                !c.diffs.worktree_base_pending(p)
                                    && c.diffs.worktree_start(p).is_none()
                            })
                            .count()
                    });
                    (
                        t.repo_dir(),
                        t.key,
                        page_session_start(t),
                        t.session_gen,
                        others,
                        pending,
                        uncounted,
                    )
                })
            })
            .flatten()
        else {
            return;
        };
        let child = page.child();
        glib::MainContext::default().spawn_local(async move {
            let read = blocking_or(
                move || {
                    if pending {
                        return Ok(None);
                    }
                    let path = std::path::Path::new(&dir);
                    let own = match crate::git::session_stat(path, key, &start)? {
                        None if !others.is_empty()
                            && matches!(agent_kit::git::discover(path), Ok(None)) =>
                        {
                            Some(crate::git::SessionStat {
                                files: 0,
                                added: 0,
                                deleted: 0,
                            })
                        }
                        own => own,
                    };
                    Ok(add_other_stats(own, &others))
                },
                Err("the session count panicked".to_owned()),
            )
            .await;
            let stat = match read {
                Ok(stat) => stat,
                Err(err) => {
                    debug!("could not count the session's changes: {err}");
                    return;
                }
            };
            // Looked up afterwards: the page may have moved to another window, or closed.
            let Some(obj) = window_of(&child) else {
                return;
            };
            let page = obj
                .imp()
                .tabs
                .borrow()
                .iter()
                .find(|t| t.page.child() == child)
                .map(|t| t.page.clone());
            if let Some(page) = page {
                obj.imp()
                    .apply_session_stat(&page, generation, stat, uncounted);
            }
        });
    }

    fn apply_session_stat(
        &self,
        page: &adw::TabPage,
        generation: u64,
        stat: Option<crate::git::SessionStat>,
        uncounted: usize,
    ) {
        // No answer (git busy, no baseline yet): the last count stands.
        let Some(stat) = stat else {
            return;
        };
        // A newer count was started meanwhile: it, not this older one, is shown.
        let Some(Some((before, uncounted_before, panel, choice))) =
            self.with_page_tab_mut(page, |t| {
                (t.session_gen == generation).then(|| {
                    (
                        t.session_stat.replace(stat),
                        std::mem::replace(&mut t.session_uncounted, uncounted),
                        t.diff_panel.clone(),
                        t.panel_choice,
                    )
                })
            })
        else {
            return;
        };
        panel.set_session_stat(Some(stat), uncounted);
        // Never laid over the page unasked: in a narrow window the badge says it instead.
        if opens_on_first_change(before, stat, panel.is_shown(), choice == Some(false))
            && !self.changes_overlaid_now().unwrap_or(false)
        {
            panel.set_shown(true);
            self.refresh_diff(page);
        }
        if before != Some(stat) || uncounted_before != uncounted {
            self.sync_diff_badge();
            self.refresh_sidebar();
        }
    }

    /// Reads `page`'s branch off the main thread and shows it in the subtitle, if `page` is a
    /// thread still on show ([`thread_subtitle`]).
    pub(super) fn refresh_branch(&self, page: &adw::TabPage) {
        // A thread on another machine has no branch here: its subtitle stays `alias:/path`.
        let Some(dir) = self
            .with_page_tab(page, |t| {
                (t.chat.is_some() && t.remote.is_none()).then(|| t.repo_dir())
            })
            .flatten()
        else {
            return;
        };
        let obj = self.obj().downgrade();
        let page = page.clone();
        glib::MainContext::default().spawn_local(async move {
            let read = off_main("reading the branch", move || {
                agent_kit::github::pr_state(std::path::Path::new(&dir))
            })
            .await;
            if let Some(obj) = obj.upgrade() {
                obj.imp().show_branch(&page, Some(&read));
            }
        });
    }

    /// Puts `branch` (a read of `page`'s repository; `None`: not in one) in the subtitle while
    /// `page` is the thread on show.
    fn show_branch(
        &self,
        page: &adw::TabPage,
        branch: Option<&Result<agent_kit::github::PrOutcome, String>>,
    ) {
        if !self.is_selected(page) {
            return;
        }
        let Some(dir) = self
            .with_page_tab(page, |t| t.chat.is_some().then(|| t.dir.clone()))
            .flatten()
        else {
            return;
        };
        let home = env::var("HOME").unwrap_or_default();
        let (subtitle, tooltip) = thread_subtitle(&crate::utils::tildify(&dir, &home), branch);
        if let Some(window_title) = self.window_title.borrow().as_ref() {
            window_title.set_subtitle(&subtitle);
            window_title.set_tooltip_text(tooltip.as_deref());
        }
    }

    /// Whether `panel_root`'s page is on another machine, said in a toast when it is: its diff
    /// panel reads and opens nothing of this machine's (a remote page's `dir` is `ssh://`).
    fn refuse_remote_panel(&self, panel_root: &gtk4::Box) -> bool {
        let remote = self
            .tab_by_panel(panel_root, |t| t.remote.is_some())
            .unwrap_or(false);
        if remote {
            self.show_toast(NOT_ON_REMOTE);
        }
        remote
    }

    /// "Open a PR" in a diff panel: opens GitHub's compare page for the branch in the browser.
    /// A branch whose commits are not all on its remote is pushed first (never forced), once the
    /// user confirms it; one never pushed can only be pushed, since its page would be empty.
    fn open_pull_request(&self, panel_root: &gtk4::Box, state: agent_kit::github::PrState) {
        if self.refuse_remote_panel(panel_root) {
            return;
        }
        let Some((page, dir, panel)) = self.tab_by_panel(panel_root, |t| {
            (t.page.clone(), t.repo_dir(), t.diff_panel.clone())
        }) else {
            return;
        };
        let Some(url) = state.compare_url() else {
            self.show_toast("This branch's remote is not on GitHub");
            return;
        };
        let parent = panel.dialog_parent();
        if !state.needs_push() {
            launch_uri(&parent, &url, "the pull request page");
            return;
        }
        use agent_kit::github::PushState;
        let what = match state.push {
            PushState::NoUpstream => format!(
                "{} is not on {} yet. Push it there (it becomes the branch's upstream), then \
                 open its pull request in the browser?",
                state.branch, state.remote
            ),
            PushState::Ahead(1) => format!(
                "{} has 1 commit that is not on {} yet. Push it, then open the pull request in \
                 the browser?",
                state.branch, state.remote
            ),
            PushState::Ahead(n) => format!(
                "{} has {n} commits that are not on {} yet. Push them, then open the pull \
                 request in the browser?",
                state.branch, state.remote
            ),
            PushState::Unknown => format!(
                "{} may have commits that are not on {} yet; that cannot be read from here. \
                 Push it, then open the pull request in the browser?",
                state.branch, state.remote
            ),
            PushState::UpToDate => String::new(),
        };
        let body = format!(
            "{what}\n\ngit {}\n\nThe push is never forced.{}",
            agent_kit::github::push_args(&state).join(" "),
            if state.uncommitted {
                " Uncommitted changes stay here and are not part of the pull request."
            } else {
                ""
            }
        );
        let dialog = adw::AlertDialog::builder()
            .heading("Push and Open a Pull Request?")
            .body(body)
            .build();
        dialog.add_response("cancel", "Cancel");
        // A branch the remote already has can open as it is there.
        if state.push != PushState::NoUpstream {
            dialog.add_response("open", "Open Without Pushing");
        }
        dialog.add_response("push", "Push & Open");
        dialog.set_response_appearance("push", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        let obj = self.obj().downgrade();
        dialog.present(Some(&parent));
        dialog.connect_response(None, move |_, response| match response {
            "open" => launch_uri(&parent, &url, "the pull request page"),
            "push" => {
                let (obj, parent, url, state, dir, page, panel) = (
                    obj.clone(),
                    parent.clone(),
                    url.clone(),
                    state.clone(),
                    dir.clone(),
                    page.clone(),
                    panel.clone(),
                );
                // A push can take a while (a slow remote, a credential helper): say it runs.
                panel.set_pushing(true);
                glib::MainContext::default().spawn_local(async move {
                    let branch = state.branch.clone();
                    let pushed = off_main("the push", move || {
                        agent_kit::github::push_branch(std::path::Path::new(&dir), &state)
                    })
                    .await;
                    panel.set_pushing(false);
                    let Some(obj) = obj.upgrade() else { return };
                    match pushed {
                        Ok(()) => {
                            info!("pushed a branch for its pull request");
                            obj.imp()
                                .show_toast(&format!("Pushed {branch}; opening its pull request"));
                            launch_uri(&parent, &url, "the pull request page");
                        }
                        Err(why) => {
                            warn!("push for a pull request failed: {why}");
                            present_message_over(&parent, "Could Not Push the Branch", &why);
                        }
                    }
                    obj.imp().refresh_diff(&page);
                });
            }
            _ => {}
        });
    }

    /// Opens a diff-panel file in the external diff tool, off the main thread. A missing tool or
    /// binary, or any failure, is a toast.
    fn open_panel_file(&self, panel_root: &gtk4::Box, file: super::diff_panel::OpenFile) {
        if self.refuse_remote_panel(panel_root) {
            return;
        }
        let Some(tool) = crate::diff_tool::DiffTools::shared().get() else {
            self.show_toast(crate::diff_tool::NO_TOOL_HINT);
            return;
        };
        let Some(own) = self.tab_by_panel(panel_root, TabState::repo_dir) else {
            return;
        };
        let dir = file
            .worktree
            .as_ref()
            .map_or(own, |w| w.to_string_lossy().into_owned());
        let new_side = match file.to_checkpoint {
            Some(rev) => crate::diff_tool::NewSide::Rev(rev),
            None => crate::diff_tool::NewSide::Working,
        };
        let obj = self.obj().downgrade();
        glib::MainContext::default().spawn_local(async move {
            let working_dir = blocking_or(
                {
                    let (dir, path) = (dir.clone(), file.path.clone());
                    move || diff_tool_working_dir(&dir, &path)
                },
                std::path::PathBuf::from(dir),
            )
            .await;
            let result =
                crate::diff_tool::open_from_dir(tool, working_dir, file.path, file.from, new_side)
                    .await;
            if let (Err(why), Some(obj)) = (result, obj.upgrade()) {
                obj.imp().show_toast(&why);
            }
        });
    }

    /// Opens a diff-panel file in the editor (or the system's handler) at its line. The panel
    /// names files from the repository's top; one outside the tab's own folder is asked about
    /// first, over the panel (in whichever window it is in). Everything that touches the disk
    /// runs off the main thread; a failure is a toast.
    fn open_panel_file_in_editor(&self, panel_root: &gtk4::Box, file: super::diff_panel::EditFile) {
        if self.refuse_remote_panel(panel_root) {
            return;
        }
        let Some((folder, own, parent)) = self.tab_by_panel(panel_root, |t| {
            (t.dir.clone(), t.repo_dir(), t.diff_panel.dialog_parent())
        }) else {
            return;
        };
        let repo = file
            .worktree
            .as_ref()
            .map_or(own, |w| w.to_string_lossy().into_owned());
        let obj = self.obj().downgrade();
        glib::MainContext::default().spawn_local(async move {
            let top = blocking_or(
                {
                    let (repo, path) = (repo.clone(), file.path.clone());
                    move || diff_tool_working_dir(&repo, &path)
                },
                std::path::PathBuf::from(&repo),
            )
            .await;
            let request = crate::editor_tool::OpenRequest {
                folder: std::path::PathBuf::from(folder),
                path: top.join(&file.path).to_string_lossy().into_owned(),
                line: file.line,
                column: None,
            };
            crate::editor_tool::open_with_toast(request, Some(parent), move |why| {
                if let Some(obj) = obj.upgrade() {
                    obj.imp().show_toast(why);
                }
            });
        });
    }

    /// Applies the configured theme (for Automatic, its member for the desktop's preference) to
    /// the whole app, and every terminal and diff panel in every window.
    fn apply_theme_everywhere(&self) {
        let (theme, pair) = {
            let config = self.config.borrow();
            (config.theme, config.theme_pair())
        };
        crate::palette::apply(theme, pair);
        let theme = crate::palette::in_effect();
        self.for_each_terminal_everywhere(|term| Theme::apply(term, theme));
        self.recolour_diff_panels(theme);
    }

    /// Follows a theme change in every window's diff panels.
    fn recolour_diff_panels(&self, theme: crate::config::ThemeChoice) {
        let colours = Theme::diff_colours(theme);
        self.for_each_window(|window| {
            let panels: Vec<DiffPanel> = window
                .tabs
                .borrow()
                .iter()
                .map(|t| t.diff_panel.clone())
                .collect();
            for panel in panels {
                panel.set_colours(&colours);
            }
        });
    }

    /// New Thread in Isolated Git Worktree: finds, off the main thread, the repository the
    /// current tab is in, then asks for the repository, the branch and its base. With no tab in
    /// a repository the dialog opens with none chosen, so one can be picked first.
    fn new_tab_in_worktree(&self, profile: Option<Profile>) {
        if !agent_kit::git::git_installed() {
            self.show_toast("Git is not installed on this system");
            return;
        }
        let dir = self.current_dir().map(std::path::PathBuf::from);
        let obj = self.obj();
        glib::MainContext::default().spawn_local(glib::clone!(
            #[weak]
            obj,
            async move {
                let found = match dir.clone() {
                    Some(dir) => gtk4::gio::spawn_blocking(move || worktree_repo(&dir))
                        .await
                        .ok()
                        .and_then(Result::ok),
                    None => None,
                };
                obj.imp().show_worktree_dialog(found, dir, profile);
            }
        ));
    }

    /// Asks for the repository, the new branch and its base, checking them as they change.
    /// `found` is the repository's main checkout and current branch, when one is known;
    /// `start` is where the folder picker opens without one.
    fn show_worktree_dialog(
        &self,
        found: Option<(std::path::PathBuf, Option<String>)>,
        start: Option<std::path::PathBuf>,
        profile: Option<Profile>,
    ) {
        let root = {
            let root = self.config.borrow().worktree_root.trim().to_string();
            (!root.is_empty()).then(|| std::path::PathBuf::from(crate::utils::expand_tilde(&root)))
        };
        let (main, current) = found.unzip();
        let current = current.flatten();
        let has_repo = main.is_some();
        // The main checkout chosen so far; the picker below replaces it.
        let repo = std::rc::Rc::new(std::cell::RefCell::new(main));

        let repo_label = Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk4::pango::EllipsizeMode::Start)
            .build();
        show_worktree_repo(&repo_label, repo.borrow().as_deref());
        let choose = gtk4::Button::with_label("Choose…");
        let repo_row = Box::builder()
            .orientation(Orientation::Horizontal)
            .spacing(6)
            .build();
        repo_row.append(&repo_label);
        repo_row.append(&choose);
        let repo_problem = Label::builder()
            .wrap(true)
            .xalign(0.0)
            .css_classes(["error"])
            .build();

        let branch = gtk4::Entry::builder()
            .placeholder_text("feat/my-change")
            .activates_default(true)
            .build();
        let base = gtk4::Entry::builder()
            .text(current.as_deref().unwrap_or("HEAD"))
            .activates_default(true)
            .build();
        let problem = Label::builder()
            .wrap(true)
            .xalign(0.0)
            .css_classes(["error"])
            .build();
        let location = Label::builder()
            .wrap(true)
            .xalign(0.0)
            .selectable(true)
            .css_classes(["dim-label", "caption"])
            .build();
        let note = Label::builder()
            .label(
                "Ignored files (node_modules, .env, build output) are not copied into an \
                 isolated worktree.",
            )
            .wrap(true)
            .xalign(0.0)
            .css_classes(["dim-label", "caption"])
            .build();
        let form = Box::builder()
            .orientation(Orientation::Vertical)
            .spacing(6)
            .build();
        form.append(&Label::builder().label("Repository").xalign(0.0).build());
        form.append(&repo_row);
        form.append(&repo_problem);
        form.append(&Label::builder().label("Branch").xalign(0.0).build());
        form.append(&branch);
        form.append(&Label::builder().label("Starting from").xalign(0.0).build());
        form.append(&base);
        form.append(&location);
        form.append(&problem);
        form.append(&note);

        let dialog = confirm_dialog(
            "New Thread in Isolated Git Worktree",
            "Creates a new Git branch and an isolated checkout folder so the agent can \
             experiment without modifying your current branch or uncommitted work.",
            ("cancel", "Cancel"),
            ("create", "Create"),
            adw::ResponseAppearance::Suggested,
            true,
        );
        dialog.set_response_enabled("create", false);
        dialog.set_extra_child(Some(&form));

        // Each edit supersedes the check before it: only the newest may
        // enable Create. Checked after a pause, and off the main thread.
        let generation = std::rc::Rc::new(super::Generation::new());
        let validate = std::rc::Rc::new(glib::clone!(
            #[weak]
            dialog,
            #[weak]
            branch,
            #[weak]
            base,
            #[weak]
            problem,
            #[weak]
            location,
            #[strong]
            repo,
            #[strong]
            root,
            #[strong]
            generation,
            move || {
                let current = generation.next();
                dialog.set_response_enabled("create", false);
                let name = branch.text().trim().to_string();
                let start = base.text().trim().to_string();
                let Some(main) = repo.borrow().clone().filter(|_| !name.is_empty()) else {
                    location.set_text("");
                    problem.set_text("");
                    return;
                };
                location.set_text(&format!(
                    "In {}",
                    crate::worktree::default_path(&main, &name, root.as_deref()).display()
                ));
                let generation = generation.clone();
                glib::timeout_add_local_once(
                    std::time::Duration::from_millis(250),
                    glib::clone!(
                        #[weak]
                        dialog,
                        #[weak]
                        problem,
                        move || {
                            if !generation.is_current(current) {
                                return;
                            }
                            glib::MainContext::default().spawn_local(async move {
                                let checked = off_main("the check", move || {
                                    crate::worktree::check_new_branch(&main, &name)?;
                                    crate::worktree::resolve_base(&main, &start).map(|_| ())
                                })
                                .await;
                                if !generation.is_current(current) {
                                    return;
                                }
                                match checked {
                                    Ok(()) => {
                                        problem.set_text("");
                                        dialog.set_response_enabled("create", true);
                                    }
                                    Err(err) => problem.set_text(&err),
                                }
                            });
                        }
                    ),
                );
            }
        ));
        for entry in [&branch, &base] {
            let validate = validate.clone();
            entry.connect_changed(move |_| validate());
        }

        // A folder that is not in a repository keeps the previous choice and says why.
        choose.connect_clicked(glib::clone!(
            #[weak]
            dialog,
            #[weak]
            base,
            #[weak]
            repo_label,
            #[weak]
            repo_problem,
            #[strong]
            repo,
            #[strong]
            validate,
            move |_| {
                let picker = gtk4::FileDialog::builder()
                    .title("Select the Git Repository")
                    .accept_label("Select")
                    .modal(true)
                    .build();
                if let Some(folder) = repo.borrow().clone().or_else(|| start.clone()) {
                    picker.set_initial_folder(Some(&gtk4::gio::File::for_path(folder)));
                }
                let parent = dialog.root().and_downcast::<gtk4::Window>();
                let repo = repo.clone();
                let validate = validate.clone();
                glib::MainContext::default().spawn_local(glib::clone!(
                    #[weak]
                    base,
                    #[weak]
                    repo_label,
                    #[weak]
                    repo_problem,
                    async move {
                        let picked = picker.select_folder_future(parent.as_ref()).await;
                        // Dismissing the picker is a normal outcome, not a failure.
                        let Some(path) = picked.ok().and_then(|f| f.path()) else {
                            return;
                        };
                        let found =
                            off_main("the repository check", move || worktree_repo(&path)).await;
                        match found {
                            Ok((main, current)) => {
                                repo_problem.set_text("");
                                show_worktree_repo(&repo_label, Some(&main));
                                *repo.borrow_mut() = Some(main);
                                base.set_text(current.as_deref().unwrap_or("HEAD"));
                            }
                            Err(err) => repo_problem.set_text(&err),
                        }
                        validate();
                    }
                ));
            }
        ));

        let obj = self.obj();
        if has_repo {
            branch.grab_focus();
        } else {
            choose.grab_focus();
        }
        glib::MainContext::default().spawn_local(glib::clone!(
            #[weak]
            obj,
            async move {
                let response = dialog
                    .choose_future(Some(obj.upcast_ref::<gtk4::Widget>()))
                    .await;
                if response != "create" {
                    return;
                }
                // Create is only enabled once a repository is chosen.
                let Some(main) = repo.borrow().clone() else {
                    return;
                };
                let name = branch.text().trim().to_string();
                let start = base.text().trim().to_string();
                let path = crate::worktree::default_path(&main, &name, root.as_deref());
                let mut info = crate::worktree::WorktreeInfo {
                    path: path.clone(),
                    branch: name.clone(),
                    main_toplevel: main.clone(),
                    base: None,
                };
                // Checked again: the repository may have moved on since. The branch it starts
                // from is kept, for "Merge into …" to merge back into.
                let created = off_main("creating the worktree", move || {
                    crate::worktree::check_new_branch(&main, &name)?;
                    let based_on = crate::worktree::base_branch(&main, &start);
                    let commit = crate::worktree::resolve_base(&main, &start)?;
                    crate::worktree::add(&main, &name, &path, &commit).map(|()| based_on)
                })
                .await;
                match created {
                    Ok(based_on) => {
                        info.base = based_on;
                        info!(
                            "Created worktree {} on {}",
                            info.path.display(),
                            info.branch
                        );
                        obj.imp().open_worktree_tab(info, profile);
                    }
                    Err(err) => present_message(&obj, "Could Not Create the Worktree", &err),
                }
            }
        ));
    }

    /// Opens a tab in a worktree just created, and remembers it is one.
    fn open_worktree_tab(&self, info: crate::worktree::WorktreeInfo, profile: Option<Profile>) {
        let dir = info.path.to_string_lossy().to_string();
        match &profile {
            Some(p) if crate::config::profile_driver(p).is_none() => {
                self.add_terminal_tab(Some(p), Some(&dir));
                // A terminal page is added at once: the page just added, unless adding failed
                // and the last is another.
                let page = {
                    let mut tabs = self.tabs.borrow_mut();
                    tabs.last_mut().filter(|t| t.dir == dir).map(|t| {
                        t.worktree = Some(info.clone());
                        t.page.clone()
                    })
                };
                if let Some(page) = page {
                    page.set_tooltip(&tab_tooltip(Some(&info.branch), None));
                    // Its first refresh ran before it knew its worktree: the merge bar follows.
                    self.refresh_diff(&page);
                }
            }
            // A thread carries its worktree through its creation (stored with it), so its page
            // knows it whenever it opens, and again after a reopen.
            p => {
                let profile_id = p.as_ref().map(|p| p.id.clone());
                self.new_chat_thread_with(
                    p.as_ref().and_then(crate::config::profile_driver),
                    move |driver| threads::NewThread {
                        dir: Some(dir),
                        profile_id,
                        worktree: Some(info),
                        ..threads::NewThread::new(driver)
                    },
                );
            }
        }
    }

    /// When a worktree tab closes and leaves its worktree clean, offers to
    /// remove it. Never offered for a worktree another open tab is still in
    /// (folders compared with links resolved), or one with anything
    /// uncommitted — that is simply kept. `thread` is the closing page's
    /// thread, which its Remove does not count as working there.
    fn offer_worktree_removal(&self, info: crate::worktree::WorktreeInfo, thread: Option<String>) {
        let dirs = self.open_tab_dirs();
        let obj = self.obj();
        glib::MainContext::default().spawn_local(glib::clone!(
            #[weak]
            obj,
            async move {
                // The worktree may have come back from the store (a reopened thread): it is
                // offered only while git still has it, at that path and on that branch.
                let checked = info.clone();
                let clean = off_main("the status check", move || {
                    if crate::worktree::any_inside(&dirs, &checked.path) {
                        return Err("a tab is open in it".into());
                    }
                    if !crate::worktree::is_registered(&checked)? {
                        return Err("it is no longer a registered worktree on its branch".into());
                    }
                    crate::worktree::is_clean(&checked.path)
                })
                .await;
                match clean {
                    Ok(true) => {}
                    Ok(false) => {
                        debug!("Worktree {} has changes; keeping it", info.path.display());
                        return;
                    }
                    Err(err) => {
                        debug!(
                            "Worktree {} not offered for removal: {err}",
                            info.path.display()
                        );
                        return;
                    }
                }
                #[cfg(test)]
                fork_compare::tests::note_generic_offer();
                obj.imp().action_toast(
                    &format!("Worktree ⎇ {} is clean", info.branch),
                    "Remove",
                    10,
                    adw::ToastPriority::Normal,
                    move |imp| imp.remove_worktree(info.clone(), thread.clone()),
                );
            }
        ));
    }

    /// The folders of every open tab, in every window: what a removal checks, off the main
    /// thread and with links resolved ([`crate::worktree::any_inside`]), in the same step as it
    /// removes.
    fn open_tab_dirs(&self) -> Vec<std::path::PathBuf> {
        let dirs = std::cell::RefCell::new(Vec::new());
        self.for_each_window(|window| {
            // A page on another machine is in no local worktree, whatever its `ssh://` folder.
            dirs.borrow_mut().extend(
                window
                    .tabs
                    .borrow()
                    .iter()
                    .filter(|t| t.remote.is_none())
                    .map(|t| std::path::PathBuf::from(&t.dir)),
            );
        });
        dirs.into_inner()
    }

    /// Removes a worktree the user asked to, keeping its branch. `thread` is the thread whose
    /// page closed in it, not counted as working there.
    fn remove_worktree(&self, info: crate::worktree::WorktreeInfo, thread: Option<String>) {
        // Asked again at the click, all in one step off the main thread with the removal: a tab
        // may have opened there while the offer was up (folders compared with links resolved),
        // another thread may work there (git does not check who is inside a worktree), and it
        // must still be clean: `worktree remove` refuses uncommitted and untracked files but
        // deletes ignored ones without asking.
        let dirs = self.open_tab_dirs();
        let obj = self.obj();
        glib::MainContext::default().spawn_local(glib::clone!(
            #[weak]
            obj,
            async move {
                let checked = info.clone();
                let removed = threads::store_job(move |store| -> Result<(), String> {
                    if crate::worktree::any_inside(&dirs, &checked.path) {
                        return Err("The worktree was kept: a tab is open in it.".to_owned());
                    }
                    let except = thread.as_deref().unwrap_or("");
                    if let Some(who) = store
                        .worktree_occupant(&checked.path, except)
                        .map_err(|e| format!("The thread store could not say who is in it: {e}"))?
                    {
                        return Err(format!("The worktree was kept: {who} works in it."));
                    }
                    if let Some(why) = crate::worktree::removal_blocker(&checked) {
                        return Err(format!("The worktree was kept: {why}."));
                    }
                    crate::worktree::remove(&checked.main_toplevel, &checked.path)
                })
                .await
                .unwrap_or_else(|| Err("The thread store could not be read.".to_owned()));
                #[cfg(test)]
                fork_compare::tests::note_removal(&removed);
                match removed {
                    Ok(()) => {
                        info!("Removed worktree {}", info.path.display());
                        obj.imp().show_toast(&format!(
                            "Removed the worktree; branch {} is kept",
                            info.branch
                        ));
                    }
                    Err(err) => present_message(&obj, "Could Not Remove the Worktree", &err),
                }
            }
        ));
    }

    /// Undo: pins the working tree, shows what restoring `page`'s tree to
    /// `target` would do, and does it only if confirmed. `to` finishes
    /// "Puts … back to" in the confirmation.
    fn confirm_restore(&self, page: &adw::TabPage, target: String, to: &'static str) {
        // Undo restores this machine's working tree: a page on another machine has none here.
        if self.page_is_remote(page) {
            self.show_toast(NOT_ON_REMOTE);
            return;
        }
        let Some((dir, key, mid_turn)) = self.with_page_tab(page, |t| {
            let quiet_for = t.last_output.get().elapsed();
            (t.dir.clone(), t.key, quiet_for < CHECKPOINT_QUIET)
        }) else {
            return;
        };
        let obj = self.obj();
        let page = page.clone();
        glib::MainContext::default().spawn_local(glib::clone!(
            #[weak]
            obj,
            async move {
                let prepared = off_main("preparing the undo", move || {
                    let repo = crate::git::discover(std::path::Path::new(&dir))?
                        .ok_or_else(|| "This tab's folder is not in a repository".to_string())?;
                    let plan = crate::restore::prepare(&repo, key, &target)?;
                    Ok::<_, String>((repo, plan))
                })
                .await;
                let (repo, plan) = match prepared {
                    Ok(prepared) => prepared,
                    Err(err) => {
                        present_message(&obj, "Could Not Prepare the Undo", &err);
                        return;
                    }
                };
                if plan.changed.is_empty() {
                    obj.imp()
                        .show_toast("Nothing to undo: the files already match");
                    return;
                }

                let dialog = confirm_dialog(
                    "Undo These Changes?",
                    "",
                    ("cancel", "Cancel"),
                    ("restore", "Undo Changes"),
                    adw::ResponseAppearance::Destructive,
                    false,
                );
                let text = Label::builder()
                    .label(crate::restore::summary(&plan, to, mid_turn))
                    .wrap(true)
                    .xalign(0.0)
                    // Not selectable: as the dialog's first focusable widget it
                    // would open with all of its text selected.
                    .selectable(false)
                    .build();
                let scroll = ScrolledWindow::builder()
                    .hscrollbar_policy(gtk4::PolicyType::Never)
                    .max_content_height(360)
                    .propagate_natural_height(true)
                    .child(&text)
                    .build();
                dialog.set_extra_child(Some(&scroll));
                if !crate::dialogs::confirmed(&dialog, &obj, "restore").await {
                    // Cancelled: the undo point is not needed.
                    gtk4::gio::spawn_blocking(move || crate::restore::discard(&repo, &plan.pinned));
                    return;
                }

                let pinned = plan.pinned.commit.clone();
                // The confirmation is gone and a large tree takes a moment: say it runs.
                let undoing = obj.imp().progress_toast("Undoing changes…");
                let done = off_main("the undo", move || crate::restore::apply(&repo, &plan)).await;
                undoing.dismiss();
                let imp = obj.imp();
                match done {
                    Ok(done) if done.mismatched.is_empty() && done.refused.is_empty() => {
                        info!("Restored a tab's working tree; undo point {pinned}");
                        let page = page.downgrade();
                        imp.action_toast(
                            "Changes undone",
                            "Undo",
                            15,
                            adw::ToastPriority::Normal,
                            move |imp| {
                                if let Some(page) = page.upgrade() {
                                    imp.confirm_restore(
                                        &page,
                                        pinned.clone(),
                                        "how they were before the undo",
                                    );
                                }
                            },
                        );
                    }
                    Ok(done) => {
                        warn!(
                            "Restore left differences: {:?}; refused: {:?}",
                            done.mismatched, done.refused
                        );
                        present_message(
                            &obj,
                            "Undo Was Incomplete",
                            &format!(
                                "These still differ from the checkpoint: {}\n\nNot deleted, \
                                 being outside this folder: {}\n\nThe files as they were \
                                 before are kept as commit {pinned}; restore it with\n\
                                 git restore --source={pinned} --worktree -- :/",
                                if done.mismatched.is_empty() {
                                    "none".to_string()
                                } else {
                                    done.mismatched.join(", ")
                                },
                                if done.refused.is_empty() {
                                    "none".to_string()
                                } else {
                                    done.refused.join(", ")
                                },
                            ),
                        );
                    }
                    Err(err) => present_message(&obj, "Could Not Undo the Changes", &err),
                }
                imp.refresh_diff(&page);
            }
        ));
    }

    /// The page in view as "Send … to Thread" sees it: where the text comes from, the terminal
    /// it is read from, and the thread it goes to (with a composer to take it). A thread page
    /// sends its drawer to itself; a terminal page sends to the thread last shown in this
    /// window. Found through the registry, never the widget tree.
    fn send_context(&self) -> Option<SendContext> {
        let page = self.selected_page()?;
        let tabs = self.tabs.borrow();
        let facts: Vec<SendTab> = tabs
            .iter()
            .map(|t| SendTab {
                key: t.key,
                thread: t.chat.is_some(),
                built: t.chat.as_ref().is_some_and(|c| c.view.is_some()),
            })
            .collect();
        let selected = tabs.iter().find(|t| t.page == page)?;
        let from = if selected.chat.is_some() {
            SendFrom::Drawer
        } else {
            SendFrom::Page
        };
        let source = send_source(from, selected.remote.is_some());
        let target = send_target_key(selected.key, self.last_chat_key.get(), &facts)
            .and_then(|key| tabs.iter().find(|t| t.key == key))
            .and_then(|t| {
                let chat = t.chat.as_ref()?;
                Some(SendTarget {
                    view: chat.view.clone()?,
                    // An untitled thread is named as the sidebar names it.
                    title: crate::window::sidebar_model::display_title(&chat.title).to_owned(),
                    page: t.page.clone(),
                })
            });
        Some(SendContext {
            from,
            source,
            terminal: selected.terminal.clone(),
            target,
        })
    }

    /// Whether a send of `what` can run now, and where it would go.
    fn send_readiness(&self, what: SendWhat) -> (SendSelection, Option<SendContext>) {
        let Some(ctx) = self.send_context() else {
            return (SendSelection::NoThread, None);
        };
        let state = send_state(
            ctx.from,
            ctx.target.is_some(),
            ctx.terminal.has_focus(),
            what,
            ctx.terminal.has_selection(),
        );
        (state, Some(ctx))
    }

    /// Brings "Send Selection" and "Send Last Output" up to date for the terminal in view: each
    /// action enabled only when it can run, and the menu's `send` section naming where they go
    /// (the thread's title from a terminal page, or that a thread must be opened first).
    fn refresh_send_actions(&self, send: Option<&gtk4::gio::Menu>) {
        let obj = self.obj();
        for (name, what) in [
            ("send-selection", SendWhat::Selection),
            ("send-last-output", SendWhat::LastOutput),
        ] {
            let enabled = self.send_readiness(what).0 == SendSelection::Ready;
            if let Some(action) = obj
                .lookup_action(name)
                .and_then(|a| a.downcast::<gtk4::gio::SimpleAction>().ok())
            {
                action.set_enabled(enabled);
            }
        }
        let Some(send) = send else {
            return;
        };
        let ctx = self.send_context();
        let labels = send_menu_labels(
            ctx.as_ref().map(|c| c.from),
            ctx.as_ref()
                .and_then(|c| c.target.as_ref())
                .map(|t| t.title.as_str()),
        );
        send.remove_all();
        send.append(Some(&labels[0]), Some("win.send-selection"));
        send.append(Some(&labels[1]), Some("win.send-last-output"));
    }

    /// Puts the terminal's selection, or its last command's output, in the target thread's
    /// draft: cleaned, redacted, capped and fenced, with a label saying where it came from. From
    /// a terminal page the thread is brought into view. The draft is never sent.
    fn send_to_thread(&self, what: SendWhat) {
        let (state, ctx) = self.send_readiness(what);
        let (SendSelection::Ready, Some(ctx)) = (state, ctx) else {
            return;
        };
        let Some(target) = ctx.target else {
            return;
        };
        let (raw, fell_back) = match what {
            SendWhat::Selection => (
                ctx.terminal
                    .text_selected(Format::Text)
                    .map(|t| t.to_string()),
                false,
            ),
            SendWhat::LastOutput => {
                let (text, fell_back) = last_output_text(&ctx.terminal);
                (Some(text), fell_back)
            }
        };
        self.put_in_draft(&target, ctx.source, raw.as_deref(), fell_back);
    }

    /// Formats `raw` (terminal text from `source`) and adds it to `target`'s draft, bringing the
    /// thread into view first when it is not, then says what was added. "Nothing to send" when
    /// it holds nothing but blanks.
    fn put_in_draft(
        &self,
        target: &SendTarget,
        source: agent_core::terminal_excerpt::Source,
        raw: Option<&str>,
        fell_back: bool,
    ) {
        let excerpt = raw.and_then(|text| {
            agent_core::terminal_excerpt::format_excerpt(
                text,
                source,
                agent_core::terminal_excerpt::Caps::default(),
            )
        });
        let Some(excerpt) = excerpt else {
            self.show_toast("Nothing to send");
            return;
        };
        if !self.is_selected(&target.page) {
            if let Some(view) = self.tab_view.borrow().as_ref() {
                view.set_selected_page(&target.page);
            }
        }
        target.view.insert_attachment_text(&excerpt.text);
        self.show_toast(&excerpt_toast(&excerpt, &target.title, fell_back));
    }

    /// A short confirmation over the tab view. The text is data, not markup.
    fn show_toast(&self, text: &str) {
        self.add_toast(adw::Toast::builder().title(text).use_markup(false).build());
    }

    /// One quota check across all tabs.
    ///
    /// A tab whose session the terminal knows, on a profile with transcripts,
    /// is read from its transcript — the structured signal. Otherwise a profile
    /// with `limit_markers` has its screen searched, but only if it changed.
    fn poll_quota(&self) {
        let profiles = self.config.borrow().profiles.clone();
        let mut pages = Vec::new();
        let mut jobs: Vec<(String, String)> = Vec::new();
        let mut screen_states = Vec::new();

        for tab in self.tabs.borrow().iter() {
            let Some(profile) = tab
                .profile
                .as_deref()
                .and_then(|name| profiles.iter().find(|p| p.name == name))
            else {
                continue;
            };
            match (
                profile.session_format,
                profile.session_store.as_deref(),
                tab.known_session_id(),
            ) {
                (SessionFormat::Jsonl, Some(store), Some(id)) => {
                    pages.push(tab.page.clone());
                    jobs.push((store.to_string(), id.to_string()));
                }
                _ => {
                    let Some(markers) = profile.limit_markers.as_deref() else {
                        continue;
                    };
                    if markers.is_empty() || !tab.screen_dirty.replace(false) {
                        continue;
                    }
                    let rows = tab.terminal.row_count();
                    let state = match text_above_cursor(&tab.terminal, rows) {
                        Some(text) => match crate::handoff::screen_quota_line(&text, markers) {
                            Some(line) => QuotaState::Exhausted { detail: line },
                            None => QuotaState::Available,
                        },
                        None => QuotaState::Unknown,
                    };
                    screen_states.push((tab.page.clone(), state));
                }
            }
        }
        for (page, state) in screen_states {
            self.apply_quota_state(&page, state);
        }

        // Only live sessions keep a remembered path.
        self.transcript_paths
            .borrow_mut()
            .retain(|key, _| jobs.contains(key));
        if jobs.is_empty() || self.quota_poll_running.get() {
            return;
        }
        self.quota_poll_running.set(true);
        let known: Vec<Option<std::path::PathBuf>> = jobs
            .iter()
            .map(|key| self.transcript_paths.borrow().get(key).cloned())
            .collect();
        let obj = self.obj();
        glib::MainContext::default().spawn_local(glib::clone!(
            #[weak]
            obj,
            async move {
                // Finding a transcript lists the store's project directories (a few hundred
                // stat calls), so a path found once is reused while the file is still there.
                let (states, found): (Vec<_>, Vec<_>) = gtk4::gio::spawn_blocking(move || {
                    jobs.into_iter()
                        .zip(known)
                        .map(|((store, id), known)| {
                            let path = remembered_or_found(known, || {
                                crate::utils::find_transcript(&store, &id)
                            });
                            let state = path.as_ref().map_or(QuotaState::Unknown, |path| {
                                crate::handoff::transcript_quota_state(path)
                            });
                            (state, path.map(|path| ((store, id), path)))
                        })
                        .unzip()
                })
                .await
                .unwrap_or_default();
                let imp = obj.imp();
                imp.quota_poll_running.set(false);
                {
                    let mut paths = imp.transcript_paths.borrow_mut();
                    for (key, path) in found.into_iter().flatten() {
                        paths.insert(key, path);
                    }
                }
                for (page, state) in pages.iter().zip(states) {
                    imp.apply_quota_state(page, state);
                }
            }
        ));
    }

    /// Shows or hides a tab's quota banner.
    ///
    /// `Unknown` changes nothing on screen: an unreadable transcript neither
    /// proves nor disproves the limit, so it must not hide a banner that is up.
    fn apply_quota_state(&self, page: &adw::TabPage, state: QuotaState) {
        let target = {
            let tabs = self.tabs.borrow();
            let Some(tab) = tabs.iter().find(|t| &t.page == page) else {
                return;
            };
            if tab.quota == state {
                return;
            }
            self.handoff_target(tab.profile.as_deref())
        };

        // Decided under the borrow, sent after it: the notification calls
        // into GApplication, which must not run with a tab borrowed.
        let mut notify: Option<(u64, String, String)> = None;
        let mut withdraw: Option<u64> = None;
        {
            let mut tabs = self.tabs.borrow_mut();
            let Some(tab) = tabs.iter_mut().find(|t| &t.page == page) else {
                return;
            };
            match &state {
                QuotaState::Exhausted { detail } => {
                    let who = tab.profile.as_deref().unwrap_or("This session");
                    info!("{who} is out of quota: {detail}");
                    tab.quota_banner
                        .set_title(&format!("{who} is out of quota — {detail}"));
                    match &target {
                        Some(name) => {
                            tab.quota_banner
                                .set_button_label(Some(&format!("Continue in {name}")));
                            tab.quota_banner
                                .set_action_target_value(Some(&name.to_variant()));
                        }
                        None => tab.quota_banner.set_button_label(None),
                    }
                    tab.quota_banner.set_revealed(true);
                    // The tab in view shows its banner; a marker there would
                    // stay lit until the user switched away and back.
                    let in_view = self.is_selected(page);
                    if !in_view {
                        page.set_needs_attention(true);
                    }
                    if !tab.quota_notified && self.config.borrow().notify_on_quota {
                        tab.quota_notified = true;
                        notify = Some((tab.key, who.to_string(), detail.clone()));
                    }
                }
                QuotaState::Available => {
                    tab.quota_banner.set_revealed(false);
                    if std::mem::take(&mut tab.quota_notified) {
                        withdraw = Some(tab.key);
                    }
                }
                QuotaState::Unknown => {}
            }
            tab.quota = state;
        }

        if let Some((key, who, detail)) = notify {
            self.send_quota_notification(key, &who, &detail, target.as_deref());
        }
        if let Some(key) = withdraw {
            self.withdraw_quota_notification(key);
        }
    }

    fn quota_notification_id(key: u64) -> String {
        format!("agent-terminal-quota-{key}")
    }

    /// Raises the desktop notification for a tab out of quota.
    ///
    /// Clicking the body brings the tab forward; the button, when there is a
    /// profile to hand off to, runs the same hand-off as the banner. Both go
    /// through app actions keyed by the tab, since a notification outlives the
    /// focus and selection it was sent under.
    fn send_quota_notification(&self, key: u64, who: &str, detail: &str, target: Option<&str>) {
        let Some(app) = self.obj().application() else {
            return;
        };
        let notification = gtk4::gio::Notification::new(&format!("{who} is out of quota"));
        notification.set_body(Some(detail));
        notification.set_priority(gtk4::gio::NotificationPriority::High);
        notification.set_default_action_and_target_value("app.show-tab", Some(&key.to_variant()));
        if let Some(target) = target {
            notification.add_button_with_target_value(
                &format!("Continue in {target}"),
                "app.continue-tab-in",
                Some(&(key, target.to_string()).to_variant()),
            );
        }
        app.send_notification(Some(&Self::quota_notification_id(key)), &notification);
    }

    /// Withdraws every notification raised for this window's tabs. The bell's
    /// is shared by every window, so it goes only if no other is still waiting.
    fn withdraw_notifications(&self) {
        for tab in self.tabs.borrow_mut().iter_mut() {
            tab.bell_pending = false;
        }
        self.withdraw_bell_if_answered();
        self.withdraw_quota_notifications();
    }

    /// Withdraws the out-of-quota notifications raised for this window's tabs.
    fn withdraw_quota_notifications(&self) {
        let Some(app) = self.obj().application() else {
            return;
        };
        // Decided under the borrow, withdrawn after it: GApplication must not
        // be called into with a tab borrowed.
        let keys: Vec<u64> = self
            .tabs
            .borrow_mut()
            .iter_mut()
            .filter_map(|tab| std::mem::take(&mut tab.quota_notified).then_some(tab.key))
            .collect();
        for key in keys {
            app.withdraw_notification(&Self::quota_notification_id(key));
        }
    }

    fn withdraw_quota_notification(&self, key: u64) {
        if let Some(app) = self.obj().application() {
            app.withdraw_notification(&Self::quota_notification_id(key));
        }
    }

    /// Selects the tab with `key` and brings its window forward. `false` if
    /// this window does not hold it.
    pub fn show_tab(&self, key: u64) -> bool {
        let page = self
            .tabs
            .borrow()
            .iter()
            .find(|t| t.key == key)
            .map(|t| t.page.clone());
        let Some(page) = page else {
            return false;
        };
        if let Some(view) = self.tab_view.borrow().as_ref() {
            view.set_selected_page(&page);
        }
        self.obj().present();
        true
    }

    /// [`Self::continue_in`] for the tab with `key`, from a notification.
    pub fn continue_tab_in(&self, key: u64, target: &str) -> bool {
        if !self.show_tab(key) {
            return false;
        }
        self.continue_in(target);
        true
    }

    /// The session items shared by the new-tab dropdown and the context menu:
    /// resume (with the active profile, or as a chosen one), and hand the
    /// current tab's task to another CLI.
    fn build_session_section(&self) -> gtk4::gio::Menu {
        let section = gtk4::gio::Menu::new();
        section.append(Some("Resume Session…"), Some("win.resume-session"));
        section.append_submenu(
            Some("Resume Session As"),
            &self.build_profile_menu("win.resume-session-profile", Profile::can_resume),
        );
        section.append_submenu(
            Some("Continue In"),
            &self.build_profile_menu("win.continue-in", Profile::can_take_prompt),
        );
        section
    }
}

/// Up to `rows` rows of a terminal's buffer ending just above the cursor, as
/// plain text — the live screen, not wherever the user has scrolled to.
///
/// The quota watcher calls this every few seconds on the main thread (VTE can
/// only be read there), so it reads just those rows rather than the whole
/// scrollback that [`screen_text`] copies. The cursor's own row is left out:
/// in a line-based CLI it is where the user types, so a message that merely
/// mentions "quota exceeded" does not raise a banner while it is written.
/// Ceiling: a TUI that parks its cursor below an input box still has that box
/// scanned, and a sent message echoed above the cursor can still match.
fn text_above_cursor(terminal: &Terminal, rows: i64) -> Option<String> {
    // Absolute buffer rows, the same coordinates text_range_format takes.
    let (_, cursor_row) = terminal.cursor_position();
    let end = cursor_row - 1;
    if end < 0 {
        return None;
    }
    let start = (end - rows + 1).max(0);
    let (text, _) =
        terminal.text_range_format(Format::Text, start, 0, end, terminal.column_count());
    text.map(|t| t.to_string())
}

/// A terminal's scrollback and screen as plain text, or `None` if VTE could
/// not write it. Copies the whole scrollback: for on-demand use only (a
/// hand-off brief), never on a timer — see [`text_above_cursor`].
fn screen_text(terminal: &Terminal) -> Option<String> {
    let stream = gtk4::gio::MemoryOutputStream::new_resizable();
    if let Err(err) = terminal.write_contents_sync(
        &stream,
        vte4::WriteFlags::Default,
        None::<&gtk4::gio::Cancellable>,
    ) {
        warn!("Could not read the terminal's contents: {err}");
        return None;
    }
    stream.close(None::<&gtk4::gio::Cancellable>).ok()?;
    Some(String::from_utf8_lossy(&stream.steal_as_bytes()).into_owned())
}

/// Where a "new tab as <profile>" tab is rooted: the profile's own directory
/// wins, then the current tab's; `None` falls through to the starting directory.
fn profile_tab_dir(profile_dir: Option<&str>, current_dir: Option<String>) -> Option<String> {
    profile_dir.map(str::to_string).or(current_dir)
}

/// Whether a configured starting directory can actually be used.
///
/// Blank is valid and means "$HOME"; `~` is expanded the same way
/// [`resolve_working_directory`] expands it, so the dialog accepts exactly what
/// the spawn path will accept.
fn directory_is_usable(dir: &str) -> bool {
    let trimmed = dir.trim();
    if trimmed.is_empty() {
        return true;
    }
    let home = env::var("HOME").unwrap_or_else(|_| "/".to_string());
    std::path::Path::new(&crate::utils::expand_tilde_with(trimmed, &home)).is_dir()
}

/// What a folder row says about `dir` when it cannot be used, or `None` when it can.
fn directory_problem(dir: &str) -> Option<String> {
    (!directory_is_usable(dir)).then(|| {
        format!(
            "“{}” is not an existing folder. The previous value is still in use.",
            dir.trim()
        )
    })
}

/// Shows on a folder row whether its entry names a usable folder: the reason in the subtitle
/// (escaped: the row's help is markup) and the entry's tooltip, and the entry marked invalid
/// for assistive technology. Returns whether it is usable.
fn check_directory_entry(entry: &gtk4::Entry, row: &adw::ActionRow, help: &str) -> bool {
    match directory_problem(&entry.text()) {
        Some(problem) => {
            entry.add_css_class("error");
            row.set_subtitle(&glib::markup_escape_text(&problem));
            entry.set_tooltip_text(Some(&problem));
            entry.update_property(&[gtk4::accessible::Property::Description(&problem)]);
            entry.update_state(&[gtk4::accessible::State::Invalid(
                gtk4::AccessibleInvalidState::True,
            )]);
            false
        }
        None => {
            entry.remove_css_class("error");
            row.set_subtitle(help);
            entry.set_tooltip_text(None);
            entry.update_property(&[gtk4::accessible::Property::Description("")]);
            entry.update_state(&[gtk4::accessible::State::Invalid(
                gtk4::AccessibleInvalidState::False,
            )]);
            true
        }
    }
}

/// What a "Send … to Thread" action reads from the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendWhat {
    /// The selected text.
    Selection,
    /// The last command's output, found by [`agent_core::terminal_excerpt::last_output_range`].
    LastOutput,
}

/// Which kind of terminal a send reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendFrom {
    /// A thread's drawer: it sends to its own thread.
    Drawer,
    /// A terminal page: it sends to the thread last shown in its window.
    Page,
}

/// The thread a send goes to.
struct SendTarget {
    view: crate::chat::view::ChatView,
    title: String,
    page: adw::TabPage,
}

/// The terminal in view and where its text would go.
struct SendContext {
    from: SendFrom,
    source: agent_core::terminal_excerpt::Source,
    terminal: Terminal,
    target: Option<SendTarget>,
}

/// What [`send_target_key`] needs to know of a registry entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SendTab {
    key: u64,
    /// The page is a thread.
    thread: bool,
    /// Its composer exists (the thread has been shown).
    built: bool,
}

/// The registry key of the thread a send from the page `selected` goes to: a thread page's own,
/// a terminal page's the thread last shown (`last_chat`) while it is still open here. `None`
/// when there is no composer to take it. Never a thread opened for the purpose.
fn send_target_key(selected: u64, last_chat: Option<u64>, tabs: &[SendTab]) -> Option<u64> {
    let open = |key: u64| tabs.iter().find(|t| t.key == key && t.thread && t.built);
    let own = tabs.iter().find(|t| t.key == selected)?;
    if own.thread {
        return open(selected).map(|t| t.key);
    }
    open(last_chat?).map(|t| t.key)
}

/// The label a send's block goes under. Text from a page on another machine is that machine's,
/// whatever kind of terminal shows it, so `remote` always wins.
fn send_source(from: SendFrom, remote: bool) -> agent_core::terminal_excerpt::Source {
    use agent_core::terminal_excerpt::Source;
    match (from, remote) {
        (_, true) => Source::RemotePage,
        (SendFrom::Drawer, false) => Source::Drawer,
        (SendFrom::Page, false) => Source::Page,
    }
}

/// Whether "Send Selection to Thread" or "Send Last Output to Thread" can run for the terminal in
/// view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendSelection {
    /// The text is there and a thread's composer can take it.
    Ready,
    /// No composer to send to: a terminal page with no open thread shown, or a thread whose
    /// view is not built yet.
    NoThread,
    /// A drawer that does not have the keyboard: its selection is not the one in play.
    NotFocused,
    /// Nothing is selected (for "Send Selection").
    NoSelection,
}

/// What a send does, from facts read off the registry and the terminal. A drawer must have the
/// keyboard (its thread's chat otherwise has it); a terminal page is the page's only content.
fn send_state(
    from: SendFrom,
    has_target: bool,
    focused: bool,
    what: SendWhat,
    has_selection: bool,
) -> SendSelection {
    if !has_target {
        SendSelection::NoThread
    } else if from == SendFrom::Drawer && !focused {
        SendSelection::NotFocused
    } else if what == SendWhat::Selection && !has_selection {
        SendSelection::NoSelection
    } else {
        SendSelection::Ready
    }
}

/// The most characters of a thread's title a menu entry shows.
const SEND_MENU_TITLE_MAX: usize = 32;

/// The two send entries of a terminal's menu: to "Thread" from a drawer, to the thread's title
/// from a terminal page, and from a page with nowhere to send, a hint to open a thread first.
/// A title's underscores are doubled, since a menu label reads one as a mnemonic, control
/// characters become spaces, and bidirectional and zero-width characters are dropped, so a title
/// cannot reorder or hide the rest of the label.
fn send_menu_labels(from: Option<SendFrom>, target_title: Option<&str>) -> [String; 2] {
    let to = match (from, target_title) {
        (Some(SendFrom::Page), Some(title)) => {
            let clean: String = title
                .chars()
                .filter(|c| !agent_core::text::is_bidi_or_zero_width(*c))
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            let clean = clean.trim();
            let shown: String = if clean.chars().count() > SEND_MENU_TITLE_MAX {
                let cut: String = clean.chars().take(SEND_MENU_TITLE_MAX - 1).collect();
                format!("{}…", cut.trim_end())
            } else {
                clean.to_owned()
            };
            if shown.is_empty() {
                "Thread".to_owned()
            } else {
                format!("“{}”", shown.replace('_', "__"))
            }
        }
        (Some(SendFrom::Drawer), _) => "Thread".to_owned(),
        _ => "Thread (open a thread first)".to_owned(),
    };
    [
        format!("Send Selection to {to}"),
        format!("Send Last Output to {to}"),
    ]
}

/// The last command's output in `terminal`, and whether no previous prompt was found (so it is
/// the last rows instead). Reads at most [`agent_core::terminal_excerpt::LAST_OUTPUT_SCAN_ROWS`]
/// rows above the cursor, on the main thread, as the quota watcher does.
fn last_output_text(terminal: &Terminal) -> (String, bool) {
    use agent_core::terminal_excerpt::{last_output_range, LAST_OUTPUT_SCAN_ROWS};
    let (_, row) = terminal.cursor_position();
    let columns = terminal.column_count();
    let before = text_before_cursor(terminal);
    let scan = i64::try_from(LAST_OUTPUT_SCAN_ROWS).unwrap_or(i64::MAX);
    let start = row.saturating_sub(scan).max(0);
    let above = if row > 0 {
        terminal
            .text_range_format(Format::Text, start, 0, row - 1, columns)
            .0
            .map(|t| t.to_string())
            .unwrap_or_default()
    } else {
        String::new()
    };
    let mut rows: Vec<&str> = above.lines().collect();
    if start > 0 && !rows.is_empty() {
        // The window may start inside a wrapped line: only whole lines go on to redaction.
        rows.remove(0);
    }
    let found = last_output_range(&rows, &before);
    (rows[found.range].join("\n"), found.fell_back)
}

/// The cursor row's text up to the cursor, as the terminal lays it out. The cursor column counts
/// cells, not characters (a wide glyph takes two, a combining mark none, a tab up to eight), so
/// the terminal is asked for the cells before it rather than the line being cut by a count.
/// Empty with the cursor in the first column.
///
/// The range ends at the cursor's own column: VTE stops before it (an end column one less drops
/// the cell just left of the cursor, which can be the prompt sign). Were the end included, the
/// one more cell would be the cell under the cursor, blank at a prompt, and a prompt is cut at
/// its sign anyway.
fn text_before_cursor(terminal: &Terminal) -> String {
    let (col, row) = terminal.cursor_position();
    if col <= 0 {
        return String::new();
    }
    let (text, _) = terminal.text_range_format(Format::Text, row, 0, row, col);
    text.map(|t| t.trim_end_matches('\n').to_owned())
        .unwrap_or_default()
}

/// The toast after a block went into `thread`'s draft: the lines, any masking and any cut, and
/// when the last output was not found by its prompt, that these are the terminal's last lines.
fn excerpt_toast(
    excerpt: &agent_core::terminal_excerpt::Excerpt,
    thread: &str,
    fell_back: bool,
) -> String {
    let lines = if excerpt.lines == 1 {
        "1 line".to_owned()
    } else {
        format!("{} lines", excerpt.lines)
    };
    let mut notes = Vec::new();
    if excerpt.masked > 0 {
        notes.push(if excerpt.masked == 1 {
            "1 secret masked".to_owned()
        } else {
            format!("{} secrets masked", excerpt.masked)
        });
    }
    if excerpt.truncated {
        use agent_core::terminal_excerpt::{Trim, EXCERPT_MAX_CHARS, EXCERPT_MAX_LINES};
        notes.push(match excerpt.trimmed_by {
            Some(Trim::Chars) => format!(
                "trimmed to the last {},{:03} characters",
                EXCERPT_MAX_CHARS / 1000,
                EXCERPT_MAX_CHARS % 1000
            ),
            _ => format!("trimmed to the last {EXCERPT_MAX_LINES} lines"),
        });
    }
    let notes = if notes.is_empty() {
        String::new()
    } else {
        format!(" ({})", notes.join(", "))
    };
    // The count is already in "Added N lines": a short terminal gives fewer than the fallback's
    // most, so the notice names no number of its own.
    let fallback = if fell_back {
        ". No earlier prompt was found, so these are the terminal's last lines".to_owned()
    } else {
        String::new()
    };
    format!("Added {lines}{notes} to the draft of {thread}{fallback}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(files: usize) -> crate::git::SessionStat {
        crate::git::SessionStat {
            files,
            added: 10,
            deleted: 2,
        }
    }

    #[test]
    fn the_changes_panel_is_laid_over_a_page_left_too_narrow_beside_it() {
        let threads = Some(THREADS_WIDTH);
        let changes = CHANGES_WIDTH;
        // Threads hidden: the page keeps 400 px beside the panel's 440.
        assert!(!changes_overlaid(840, None, changes));
        assert!(changes_overlaid(839, None, changes));
        // Threads beside the pages take their 300 px first, whatever the window's width.
        assert!(changes_overlaid(1139, threads, changes));
        assert!(!changes_overlaid(1140, threads, changes));
        assert!(!changes_overlaid(2560, threads, changes));
        assert!(changes_overlaid(360, None, changes), "the narrowest window");
    }

    #[test]
    fn dragged_panels_change_the_room_a_page_has() {
        // A Changes panel dragged to 600 px needs 600 + 400 beside the page.
        let wide = CHANGES_WIDTH.with_dragged(Some(600));
        assert!(!changes_overlaid(1000, None, wide));
        assert!(changes_overlaid(999, None, wide));
        // A Threads sidebar dragged to 450 px takes that.
        let threads = Some(THREADS_WIDTH.with_dragged(Some(450)));
        assert!(changes_overlaid(1289, threads, CHANGES_WIDTH));
        assert!(!changes_overlaid(1290, threads, CHANGES_WIDTH));
    }

    #[test]
    fn the_threads_badge_counts_what_waits_only_while_the_sidebar_is_hidden() {
        assert_eq!(sidebar_badge(true, 3, 5), None, "the list shows them");
        assert_eq!(sidebar_badge(false, 0, 0), None);
        assert_eq!(sidebar_badge(false, 0, 5), Some(("5".to_owned(), false)));
        assert_eq!(
            sidebar_badge(false, 2, 5),
            Some(("2".to_owned(), true)),
            "approvals first, in the warning colour"
        );
        assert_eq!(
            sidebar_badge(false, 0, 140),
            Some(("99+".to_owned(), false))
        );
        assert_eq!(count_badge(99), "99");
        assert_eq!(count_badge(100), "99+");
    }

    #[test]
    fn the_changes_button_counts_what_the_session_changed_and_names_it() {
        let words = changes_button_words(Some(stat(3)), 0);
        assert_eq!(words.badge.as_deref(), Some("3"));
        assert_eq!(
            words.name,
            "Show or hide changes, 3 files changed this session"
        );
        assert!(words.tooltip.contains("+10 −2"), "{}", words.tooltip);
        assert_eq!(
            changes_button_words(Some(stat(1)), 0).name,
            "Show or hide changes, 1 file changed this session"
        );
        assert_eq!(
            changes_button_words(Some(stat(250)), 0).badge.as_deref(),
            Some("99+")
        );
        // Nothing changed, or nothing known: no badge, and the name says which.
        let none = changes_button_words(Some(stat(0)), 0);
        assert_eq!(none.badge, None);
        assert!(none.name.ends_with("no files changed this session"));
        let unknown = changes_button_words(None, 0);
        assert_eq!(unknown.badge, None);
        assert_eq!(unknown.name, "Show or hide changes");
    }

    #[test]
    fn a_total_that_leaves_worktrees_out_says_how_many() {
        let partial = changes_button_words(Some(stat(0)), 2);
        assert_eq!(
            partial.name,
            "Show or hide changes, no files changed this session, 2 other worktrees not counted"
        );
        assert!(partial.tooltip.ends_with("2 other worktrees not counted"));
        assert_eq!(changes_button_words(None, 2).name, "Show or hide changes");
        assert_eq!(
            super::super::diff_panel::uncounted_words(1).as_deref(),
            Some("1 other worktree not counted")
        );
        assert_eq!(super::super::diff_panel::uncounted_words(0), None);
    }

    #[test]
    fn the_panel_opens_once_on_a_sessions_first_change_unless_the_user_hid_it() {
        // The first change opens it.
        assert!(opens_on_first_change(None, stat(1), false, false));
        assert!(opens_on_first_change(Some(stat(0)), stat(2), false, false));
        // Already on show, hidden by the user, or no change: it stays as it is.
        assert!(!opens_on_first_change(None, stat(1), true, false));
        assert!(!opens_on_first_change(None, stat(1), false, true));
        assert!(!opens_on_first_change(None, stat(0), false, false));
        // A later change, after the user closed it, never reopens it.
        assert!(!opens_on_first_change(Some(stat(1)), stat(2), false, false));
    }

    /// The shortcuts window shows the region keys as they are bound: the bare key, then the
    /// accelerator spelled as the table spells it (`<Primary>`, the Command key on macOS).
    #[test]
    fn the_shortcuts_window_lists_the_region_keys_as_bound() {
        let escape = |a: &str| a.replace('<', "&lt;").replace('>', "&gt;");
        for (action, bare) in [
            ("win.focus-next-region", "F6"),
            ("win.focus-previous-region", "&lt;Shift&gt;F6"),
        ] {
            let accels = crate::accels::accels_for(action);
            assert!(!accels.is_empty(), "{action} is not bound");
            let shown: Vec<String> = accels.iter().map(|a| escape(a)).collect();
            let line = format!(
                "<property name=\"accelerator\">{bare} {}</property>",
                shown.join(" ")
            );
            assert!(SHORTCUTS_XML.contains(&line), "{action}: no {line}");
        }
    }

    #[test]
    fn send_resolves_by_target_focus_and_selection() {
        use SendFrom::{Drawer, Page};
        use SendSelection::*;
        use SendWhat::{LastOutput, Selection};
        // No composer to take it: disabled, whatever else is true.
        for from in [Drawer, Page] {
            for what in [Selection, LastOutput] {
                assert_eq!(send_state(from, false, true, what, true), NoThread);
            }
        }
        // A drawer must have the keyboard; a page is its own content.
        assert_eq!(send_state(Drawer, true, false, Selection, true), NotFocused);
        assert_eq!(
            send_state(Drawer, true, false, LastOutput, false),
            NotFocused
        );
        assert_eq!(send_state(Page, true, false, Selection, true), Ready);
        // The last output needs no selection; the selection does.
        assert_eq!(
            send_state(Drawer, true, true, Selection, false),
            NoSelection
        );
        assert_eq!(send_state(Page, true, false, Selection, false), NoSelection);
        assert_eq!(send_state(Drawer, true, true, LastOutput, false), Ready);
        assert_eq!(send_state(Page, true, false, LastOutput, false), Ready);
        assert_eq!(send_state(Drawer, true, true, Selection, true), Ready);
    }

    #[test]
    fn a_send_goes_to_the_drawers_thread_or_the_last_thread_shown() {
        let thread = |key, built| SendTab {
            key,
            thread: true,
            built,
        };
        let page = |key| SendTab {
            key,
            thread: false,
            built: false,
        };
        let tabs = [thread(1, true), thread(2, true), page(3), thread(4, false)];
        // A drawer sends to its own thread, whatever was shown last.
        assert_eq!(send_target_key(1, Some(2), &tabs), Some(1));
        assert_eq!(send_target_key(2, None, &tabs), Some(2));
        // A thread not built yet has no composer.
        assert_eq!(send_target_key(4, Some(1), &tabs), None);
        // A terminal page sends to the thread last shown.
        assert_eq!(send_target_key(3, Some(2), &tabs), Some(2));
        assert_eq!(send_target_key(3, Some(1), &tabs), Some(1));
        // No thread shown yet: nowhere to send, never a thread made for it.
        assert_eq!(send_target_key(3, None, &tabs), None);
        // The last thread was closed (or moved to another window): disabled, no other picked.
        assert_eq!(send_target_key(3, Some(9), &tabs), None);
        // A key that names a page, not a thread, is never a target.
        assert_eq!(send_target_key(3, Some(3), &tabs), None);
        // An unknown selected page sends nowhere.
        assert_eq!(send_target_key(8, Some(1), &tabs), None);
    }

    #[test]
    fn a_remote_terminal_is_always_labelled_as_another_machine() {
        use agent_core::terminal_excerpt::Source;
        assert_eq!(send_source(SendFrom::Drawer, false), Source::Drawer);
        assert_eq!(send_source(SendFrom::Page, false), Source::Page);
        assert_eq!(send_source(SendFrom::Page, true), Source::RemotePage);
        assert_eq!(send_source(SendFrom::Drawer, true), Source::RemotePage);
    }

    /// The last output is read off the rows above the cursor of a real terminal, and says when
    /// no prompt was found.
    #[test]
    #[ignore = "needs a display; run alone in an isolated display"]
    fn the_last_output_is_read_above_the_cursor() {
        use crate::testutil::pump_until;
        crate::testutil::gtk_init().unwrap();
        crate::testutil::adw_init().unwrap();
        crate::load_css();
        let ctx = glib::MainContext::default();
        let terminal = Terminal::new();
        let window = gtk4::Window::new();
        window.set_default_size(600, 400);
        window.set_child(Some(&terminal));
        window.present();
        assert!(pump_until(&ctx, 5, || terminal.is_mapped()));
        terminal.feed(b"$ ls\r\na b\r\n$ make\r\nerror: one\r\nerror: two\r\n$ ");
        assert!(pump_until(&ctx, 5, || terminal.cursor_position() == (2, 5)));
        assert_eq!(
            last_output_text(&terminal),
            ("$ make\nerror: one\nerror: two".to_owned(), false)
        );
        // Output with no prompt above it, and the cursor in column 0: the last rows, said so.
        terminal.feed(b"\r\nplain\r\n");
        assert!(pump_until(&ctx, 5, || terminal.cursor_position() == (0, 7)));
        let (text, fell_back) = last_output_text(&terminal);
        assert!(fell_back);
        assert!(
            text.starts_with("$ ls\n") && text.contains("error: two\n") && text.ends_with("plain"),
            "{text:?}"
        );

        // A new terminal in the window, fed `bytes`, with the cursor waited for at `(col, row)`.
        // A new one each time: a reset does not number its rows from 0 again.
        let fresh = |bytes: &[u8], at: (i64, i64)| {
            let terminal = Terminal::new();
            terminal.set_scrollback_lines(5_000);
            window.set_child(Some(&terminal));
            assert!(pump_until(&ctx, 5, || terminal.is_mapped()));
            terminal.feed(bytes);
            assert!(
                pump_until(&ctx, 5, || terminal.cursor_position() == at),
                "{:?}",
                terminal.cursor_position()
            );
            terminal
        };
        // The text before the cursor is the cells left of it, the last one included.
        assert_eq!(text_before_cursor(&fresh(b"$ ab", (4, 0))), "$ ab");
        assert_eq!(text_before_cursor(&fresh(b"", (0, 0))), "");
        // The cursor on row 0: nothing above it, said as a fallback.
        assert_eq!(
            last_output_text(&fresh(b"$ ", (2, 0))),
            (String::new(), true)
        );
        // Wide glyphs take two cells and a combining mark none: the prompt sign is still found.
        let t = fresh("日本$ ls\r\nout\r\n日本$ ".as_bytes(), (6, 2));
        assert_eq!(last_output_text(&t), ("日本$ ls\nout".to_owned(), false));
        let t = fresh("e\u{301}$ ls\r\nout\r\ne\u{301}$ ".as_bytes(), (3, 2));
        assert_eq!(
            last_output_text(&t),
            ("e\u{301}$ ls\nout".to_owned(), false)
        );
        // An output line that only starts with the sign is not a prompt.
        let t = fresh(b"$ env\r\n$PATH\r\n$ ", (2, 2));
        assert_eq!(last_output_text(&t), ("$ env\n$PATH".to_owned(), false));

        // More rows than the scan reads: the window starts past row 0 and its first (perhaps
        // partial) line is dropped, but a prompt inside it is still found.
        let scan = agent_core::terminal_excerpt::LAST_OUTPUT_SCAN_ROWS;
        let mut bytes = String::new();
        for n in 0..200 {
            bytes.push_str(&format!("old {n}\r\n"));
        }
        bytes.push_str("$ make\r\n");
        let run = scan - 50;
        for n in 0..run {
            bytes.push_str(&format!("out {n}\r\n"));
        }
        bytes.push_str("$ ");
        let t = fresh(bytes.as_bytes(), (2, i64::try_from(200 + 1 + run).unwrap()));
        let (text, fell_back) = last_output_text(&t);
        assert!(!fell_back);
        assert!(text.starts_with("$ make\nout 0\n"), "{:?}", &text[..40]);
        assert!(text.ends_with(&format!("out {}", run - 1)));
        // With no prompt inside the window: the last 60 lines, said so.
        let mut bytes = String::from("$ make\r\n");
        let run = scan + 100;
        for n in 0..run {
            bytes.push_str(&format!("out {n}\r\n"));
        }
        bytes.push_str("$ ");
        let t = fresh(bytes.as_bytes(), (2, i64::try_from(1 + run).unwrap()));
        let (text, fell_back) = last_output_text(&t);
        assert!(fell_back);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines.len(),
            agent_core::terminal_excerpt::LAST_OUTPUT_FALLBACK_LINES
        );
        assert_eq!(lines.last(), Some(&format!("out {}", run - 1).as_str()));
        window.destroy();
        crate::testutil::settle(&ctx);
    }

    #[test]
    fn the_send_menu_names_its_target_or_says_to_open_a_thread() {
        assert_eq!(
            send_menu_labels(Some(SendFrom::Drawer), Some("Fix build")),
            [
                "Send Selection to Thread".to_owned(),
                "Send Last Output to Thread".to_owned()
            ]
        );
        assert_eq!(
            send_menu_labels(Some(SendFrom::Page), Some("Fix build")),
            [
                "Send Selection to “Fix build”".to_owned(),
                "Send Last Output to “Fix build”".to_owned()
            ]
        );
        for from in [Some(SendFrom::Page), None] {
            let [sel, last] = send_menu_labels(from, None);
            assert_eq!(sel, "Send Selection to Thread (open a thread first)");
            assert_eq!(last, "Send Last Output to Thread (open a thread first)");
        }
        // Underscores are not mnemonics, control characters are spaces, and a long title is cut.
        let [sel, _] = send_menu_labels(Some(SendFrom::Page), Some("fix_the\nbuild"));
        assert_eq!(sel, "Send Selection to “fix__the build”");
        let long = "a".repeat(80);
        let [sel, _] = send_menu_labels(Some(SendFrom::Page), Some(&long));
        assert_eq!(sel, format!("Send Selection to “{}…”", "a".repeat(31)));
        let [sel, _] = send_menu_labels(Some(SendFrom::Page), Some("  "));
        assert_eq!(sel, "Send Selection to Thread");
        // Bidi controls and zero-width characters are dropped: they could reorder or hide the
        // rest of the label.
        let [sel, _] = send_menu_labels(Some(SendFrom::Page), Some("fix\u{202e}dliub\u{200b}"));
        assert_eq!(sel, "Send Selection to “fixdliub”");
        let [sel, _] = send_menu_labels(Some(SendFrom::Page), Some("\u{2066}\u{feff}"));
        assert_eq!(sel, "Send Selection to Thread");
    }

    #[test]
    fn the_send_toast_names_lines_masking_and_cut() {
        use agent_core::terminal_excerpt::{Excerpt, Trim};
        let mut e = Excerpt {
            text: String::new(),
            lines: 42,
            truncated: false,
            trimmed_by: None,
            masked: 0,
        };
        assert_eq!(
            excerpt_toast(&e, "Fix build", false),
            "Added 42 lines to the draft of Fix build"
        );
        e.masked = 1;
        e.truncated = true;
        e.trimmed_by = Some(Trim::Lines);
        assert_eq!(
            excerpt_toast(&e, "T", false),
            "Added 42 lines (1 secret masked, trimmed to the last 200 lines) to the draft of T"
        );
        e.trimmed_by = Some(Trim::Chars);
        assert_eq!(
            excerpt_toast(&e, "T", false),
            "Added 42 lines (1 secret masked, trimmed to the last 12,000 characters) to the draft of T"
        );
        e.lines = 1;
        e.masked = 3;
        e.truncated = false;
        assert_eq!(
            excerpt_toast(&e, "T", false),
            "Added 1 line (3 secrets masked) to the draft of T"
        );
        // The last output found no prompt: the toast says what was taken instead.
        e.lines = 60;
        e.masked = 0;
        assert_eq!(
            excerpt_toast(&e, "T", true),
            "Added 60 lines to the draft of T. No earlier prompt was found, so these are the \
             terminal's last lines"
        );
        // A short terminal gives fewer: the notice claims no count of its own.
        e.lines = 2;
        assert_eq!(
            excerpt_toast(&e, "T", true),
            "Added 2 lines to the draft of T. No earlier prompt was found, so these are the \
             terminal's last lines"
        );
    }

    #[test]
    fn settings_help_texts_are_valid_markup() {
        for text in [STARTING_DIRECTORY_HELP, WORKTREE_ROOT_HELP] {
            gtk4::pango::parse_markup(text, '\0').unwrap();
        }
        agents_prefs::tests::help_texts_are_valid_markup();
    }

    #[test]
    fn a_folder_row_names_a_missing_folder_and_accepts_blank_or_existing_ones() {
        assert_eq!(directory_problem(""), None);
        let tmp = tempfile::tempdir().expect("tmp");
        assert_eq!(directory_problem(&tmp.path().to_string_lossy()), None);
        let missing = tmp.path().join("pro");
        let problem = directory_problem(&format!(" {} ", missing.display())).expect("missing");
        assert!(
            problem.contains(&format!("“{}”", missing.display())),
            "{problem}"
        );
        assert!(
            problem.contains("previous value is still in use"),
            "{problem}"
        );
        // The subtitle escapes it: a path with markup characters stays valid markup.
        let odd = directory_problem("/no/<such>&dir").expect("missing");
        gtk4::pango::parse_markup(&glib::markup_escape_text(&odd), '\0').unwrap();
    }

    #[test]
    fn indicator_logs_at_info_only_on_a_state_transition() {
        use IndicatorKind::{Ok, Problem, Unreadable};
        // First evaluation.
        assert!(indicator_log_at_info(None, Ok));
        assert!(indicator_log_at_info(None, Unreadable));
        // Same state with a changed value: debug.
        assert!(!indicator_log_at_info(Some(Ok), Ok));
        assert!(!indicator_log_at_info(Some(Problem), Problem));
        assert!(!indicator_log_at_info(Some(Unreadable), Unreadable));
        // Transitions.
        assert!(indicator_log_at_info(Some(Ok), Problem));
        assert!(indicator_log_at_info(Some(Problem), Unreadable));
        assert!(indicator_log_at_info(Some(Unreadable), Ok));
    }

    #[test]
    fn a_thread_outside_a_repository_finds_the_one_its_session_ran_in() {
        let repo = tempfile::tempdir().unwrap();
        let ran = std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(repo.path())
            .status();
        if !ran.is_ok_and(|s| s.success()) {
            eprintln!("git is not available; skipping");
            return;
        }
        let inside = repo.path().join("src");
        std::fs::create_dir(&inside).unwrap();
        let store = threads::app_store();
        let thread = store.create_thread("/", None).unwrap();
        store
            .append_event(
                &thread,
                None,
                &agent_core::event::Envelope::new(agent_core::event::Event::SessionStarted {
                    native_id: "s-1".into(),
                    model: None,
                    cwd: Some(inside.to_string_lossy().into_owned()),
                }),
            )
            .unwrap();
        let ctx = glib::MainContext::default();
        let found = ctx
            .block_on(thread_enclosing_repo(thread))
            .expect("the discovery thread answered")
            .expect("the session's repository");
        assert_eq!(
            found.canonicalize().unwrap(),
            repo.path().canonicalize().unwrap()
        );
        // A thread with no rows has nothing to search.
        assert_eq!(
            ctx.block_on(thread_enclosing_repo("absent".into())),
            Some(None)
        );
    }

    #[test]
    fn the_diff_tool_runs_in_the_tab_repository_then_the_file_one_then_the_tab_folder() {
        let repo = tempfile::tempdir().unwrap();
        let ran = std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(repo.path())
            .status();
        if !ran.is_ok_and(|s| s.success()) {
            eprintln!("git is not available; skipping");
            return;
        }
        let top = repo.path().canonicalize().unwrap();
        let inside = repo.path().join("sub");
        std::fs::create_dir(&inside).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_dir = outside.path().to_string_lossy().into_owned();
        let canon = |p: std::path::PathBuf| p.canonicalize().unwrap();
        assert_eq!(
            canon(diff_tool_working_dir(&inside.to_string_lossy(), "x.rs")),
            top
        );
        assert_eq!(
            canon(diff_tool_working_dir(
                &outside_dir,
                &inside.to_string_lossy()
            )),
            top
        );
        assert_eq!(
            diff_tool_working_dir(&outside_dir, "/nonexistent/x.rs"),
            std::path::PathBuf::from(&outside_dir)
        );
    }

    fn init_gtk() {
        if !gtk4::is_initialized_main_thread() {
            // These GTK checks run in one dedicated test on a private display.
            // The test backend exposes the accessible properties and relations.
            std::env::set_var("GTK_A11Y", "test");
            crate::testutil::gtk_init().expect("GTK init failed");
        }
    }

    #[test]
    fn a_remembered_transcript_is_reused_only_while_its_file_exists() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("s.jsonl");
        std::fs::write(&file, "{}\n").unwrap();
        let searched = std::cell::Cell::new(0);
        let search = |found: Option<std::path::PathBuf>| {
            searched.set(searched.get() + 1);
            found
        };
        // Still there: no search.
        let got = remembered_or_found(Some(file.clone()), || search(None));
        assert_eq!((got, searched.get()), (Some(file.clone()), 0));
        // Never found: searched.
        let got = remembered_or_found(None, || search(Some(file.clone())));
        assert_eq!((got, searched.get()), (Some(file.clone()), 1));
        // Gone: searched again, and the new answer wins.
        std::fs::remove_file(&file).unwrap();
        let moved = dir.path().join("moved.jsonl");
        let got = remembered_or_found(Some(file), || search(Some(moved.clone())));
        assert_eq!((got, searched.get()), (Some(moved), 2));
    }

    /// The font picker shows one installed family of a fallback chain, never the chain (which
    /// it rendered as "None").
    #[test]
    fn font_picker_shows_the_first_installed_family() {
        let installed = ["fira code".to_owned(), "dejavu sans mono".to_owned()];
        let chain = "JetBrains Mono, Fira Code, Monospace";
        assert_eq!(first_installed(chain, &installed), "Fira Code");
        assert_eq!(
            first_installed(chain, &[]),
            "Monospace",
            "none installed: the generic last resort"
        );
        assert_eq!(
            first_installed("DejaVu Sans Mono", &installed),
            "DejaVu Sans Mono"
        );
        assert_eq!(first_installed("", &installed), "Monospace");
    }

    #[test]
    fn exit_status_is_decoded_not_echoed() {
        // VTE hands over the raw waitpid status, so `exit 1` arrives as 256.
        // Reporting that verbatim would show the user a meaningless number.
        assert_eq!(describe_exit(256), "exit status 1");
        assert_eq!(describe_exit(0), "exit status 0");
        assert_eq!(describe_exit(2 << 8), "exit status 2");
        // Low bits set means killed by a signal rather than a normal exit.
        assert_eq!(describe_exit(9), "killed by signal 9");
    }

    #[test]
    fn checkpoint_results_become_toasts_and_only_new_ones_change_the_tooltip() {
        use crate::git::{Checkpoint, CheckpointOutcome, SkipReason, Skipped};
        let created = CheckpointResult::Done(CheckpointOutcome::Created(
            Checkpoint {
                seq: 4,
                refname: "refs/agent-terminal/1/0004".into(),
                commit: "c".into(),
                tree: "t".into(),
            },
            vec![Skipped {
                path: ".env".into(),
                reason: SkipReason::Secret,
            }],
        ));
        assert_eq!(
            describe_checkpoint(&created, "14:02"),
            CheckpointReport {
                toast: "Checkpoint 4 · 14:02 · 1 path(s) not captured".into(),
                tooltip: Some("Checkpoint 4 · 14:02 · 1 path(s) not captured".into()),
            }
        );
        for other in [
            CheckpointResult::NotRepo,
            CheckpointResult::Done(CheckpointOutcome::Busy),
            CheckpointResult::Done(CheckpointOutcome::Unchanged),
            CheckpointResult::Failed("boom".into()),
        ] {
            let report = describe_checkpoint(&other, "14:02");
            assert_eq!(report.tooltip, None);
            assert!(!report.toast.is_empty());
        }
        assert_eq!(
            describe_checkpoint(&CheckpointResult::Failed("boom".into()), "").toast,
            "Checkpoint failed: boom"
        );
    }

    #[test]
    fn a_worktree_tab_names_its_branch_before_its_checkpoint() {
        assert_eq!(
            tab_tooltip(Some("feat/x"), Some("Checkpoint 2 · 14:02")),
            "⎇ feat/x · Checkpoint 2 · 14:02"
        );
        assert_eq!(tab_tooltip(Some("feat/x"), None), "⎇ feat/x");
        assert_eq!(
            tab_tooltip(None, Some("Checkpoint 1 · 09:00")),
            "Checkpoint 1 · 09:00"
        );
        assert_eq!(tab_tooltip(None, None), "");
    }

    #[test]
    fn the_worktree_dialog_finds_a_picked_repository_and_explains_any_other_folder() {
        if !agent_kit::git::git_installed() {
            return;
        }
        let plain = tempfile::tempdir().unwrap();
        let err = worktree_repo(plain.path()).unwrap_err();
        assert_eq!(
            err,
            format!("{} is not in a Git repository", plain.path().display())
        );

        let repo = tempfile::tempdir().unwrap();
        let inited = std::process::Command::new("git")
            .args(["-c", "init.defaultBranch=trunk", "init", "-q"])
            .arg(repo.path())
            .status()
            .unwrap();
        assert!(inited.success());
        let inner = repo.path().join("src");
        std::fs::create_dir(&inner).unwrap();
        let (main, current) = worktree_repo(&inner).unwrap();
        assert_eq!(main, repo.path().canonicalize().unwrap());
        assert_eq!(current.as_deref(), Some("trunk"));

        // Any other reason is passed on as git or the kit gave it.
        assert_eq!(
            worktree_repo_problem(plain.path(), "submodules are not supported"),
            "submodules are not supported"
        );
    }

    /// The bell handler, the quiet-output poll and Checkpoint Now all ask `takes_checkpoints`
    /// first: a remote page's working tree is never handed to the local git.
    /// Every `ssh` to another machine starts without what only an agent may be given, whatever
    /// the app itself inherited: a `SendEnv` there could otherwise forward it.
    #[test]
    fn an_ssh_to_another_machine_never_inherits_an_agents_credentials() {
        let mut env = vec![
            "PATH=/usr/bin".to_owned(),
            "HOME=/home/me".to_owned(),
            format!("{}=/run/socket", "AGENT_TERMINAL_APPROVAL_SOCKET"),
        ];
        for name in agent_core::delegation::env::STRIP_ON_SPAWN {
            env.push(format!("{name}=secret"));
        }
        assert_eq!(
            ssh_env_from(env),
            ["PATH=/usr/bin".to_owned(), "HOME=/home/me".to_owned()]
        );
    }

    /// A terminal page or drawer on another machine (a toast's "Open a Terminal There", Reconnect,
    /// Restart, a thread's drawer) builds its `ssh` only for a machine still listed in Settings:
    /// one removed since is refused with the reason, before any process.
    #[test]
    fn a_remote_page_reaches_only_a_listed_machine() {
        let page = RemoteTab {
            alias: "box".into(),
            dir: "~/src".into(),
        };
        let listed = vec![agent_core::remote::RemoteHost::new("box", "").expect("a host")];
        let argv = remote_page_argv(&listed, &page).expect("listed");
        assert!(argv.iter().any(|a| a == "box"), "{argv:?}");
        let other = vec![agent_core::remote::RemoteHost::new("other", "").expect("a host")];
        for hosts in [Vec::new(), other] {
            let why = remote_page_argv(&hosts, &page).unwrap_err();
            assert!(why.contains("not listed"), "{why}");
        }
    }

    #[test]
    fn remote_tab_takes_no_checkpoint_on_bell() {
        let remote = RemoteTab {
            alias: "box".into(),
            dir: "~/src".into(),
        };
        assert!(takes_checkpoints(true, None));
        assert!(!takes_checkpoints(false, None));
        assert!(!takes_checkpoints(true, Some(&remote)));
        assert!(!takes_checkpoints(false, Some(&remote)));
        assert_eq!(remote.title(), "box:~/src");
    }

    /// Reopen Terminal Tabs saves local terminal pages only: a remote page reopened at launch
    /// would start ssh without the user asking.
    #[test]
    fn a_remote_page_is_never_saved_for_restore() {
        let remote = RemoteTab {
            alias: "box".into(),
            dir: "~".into(),
        };
        assert!(restorable_page(false, None));
        assert!(!restorable_page(false, Some(&remote)));
        assert!(!restorable_page(true, None));
    }

    #[test]
    fn a_lost_checkpoint_attempt_expires() {
        let mut track = CheckpointTrack::default();
        assert!(!track.running());
        track.started = Some(std::time::Instant::now());
        assert!(track.running());
        // A result that never came back must not stop checkpoints for good.
        track.started = std::time::Instant::now().checked_sub(CHECKPOINT_STALE);
        assert!(!track.running());
    }

    #[test]
    fn only_a_zero_exit_counts_as_clean() {
        assert!(exited_cleanly(0));
        assert!(!exited_cleanly(256), "exit 1 must not be treated as clean");
        assert!(
            !exited_cleanly(9),
            "a signal death must not be treated as clean"
        );
    }

    #[test]
    fn every_window_sees_one_config() {
        // Per-window copies let one window's save revert another's change.
        let first = SharedConfig::default();
        let second = SharedConfig::default();
        first.borrow_mut().scrollback_lines = 4242;
        assert_eq!(second.borrow().scrollback_lines, 4242);
    }

    #[test]
    fn tab_keys_are_unique_and_not_reused_across_runs() {
        // A stored notification from an earlier run names that run's keys;
        // counting from 1 again would point it at an unrelated live tab.
        let first = next_tab_key();
        let second = next_tab_key();
        assert_ne!(first, second);
        assert!(first > 1 << 32, "keys must carry a per-process offset");
    }

    #[test]
    fn profile_tab_follows_current_tab_unless_profile_pins_a_dir() {
        let current = Some("/work/project".to_string());
        // Switching CLI mid-task keeps the project.
        assert_eq!(
            profile_tab_dir(None, current.clone()).as_deref(),
            Some("/work/project")
        );
        // A profile rooted elsewhere still wins.
        assert_eq!(
            profile_tab_dir(Some("~/other"), current).as_deref(),
            Some("~/other")
        );
        // No tab yet: fall through to the starting directory.
        assert_eq!(profile_tab_dir(None, None), None);
    }

    /// A terminal's child sees the environment block it was given and nothing else: a variable
    /// the app has but the block leaves out (one `clear_env` removed) does not come back.
    #[test]
    #[cfg(feature = "terminal")] // the stub never spawns
    fn a_terminal_gets_exactly_the_environment_it_is_given() {
        init_gtk();
        let ctx = glib::MainContext::default();
        // In the app's own environment, left out of the block the terminal is given.
        std::env::set_var("AGENT_TERMINAL_TEST_CLEARED", "inherited");
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("seen");
        let script = format!(
            "printf %s \"${{AGENT_TERMINAL_TEST_CLEARED-unset}}:${{AGENT_TERMINAL_TEST_GIVEN-unset}}\" > '{}'",
            out.display()
        );
        let terminal = Terminal::new();
        let spawned = std::rc::Rc::new(std::cell::Cell::new(None::<bool>));
        let s = spawned.clone();
        spawn_with_exact_env(
            &terminal,
            &dir.path().to_string_lossy(),
            &["/bin/sh", "-c", &script],
            &["PATH=/usr/bin:/bin", "AGENT_TERMINAL_TEST_GIVEN=given"],
            move |result| s.set(Some(result.is_ok())),
        );
        assert!(crate::testutil::pump_until(&ctx, 10, || {
            spawned.get().is_some() && std::fs::read_to_string(&out).is_ok_and(|t| !t.is_empty())
        }));
        assert_eq!(spawned.get(), Some(true));
        // With VTE's default flags this read "inherited:given".
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "unset:given");
    }

    #[test]
    fn test_window_initialization() {
        init_gtk();

        // Under test a window starts from default settings (initial_config), so
        // constructing one must not touch any config directory — it used to
        // read, and could migrate into, the developer's real ~/.config.
        // XDG_CONFIG_HOME is redirected as a net: if that regresses, the
        // damage lands in a temp directory and the assertion below says so.
        //
        // Safe despite tests running in parallel: this is the only test that
        // could reach config_dir() at all, since the config tests all use
        // explicit paths via load_from/save_to.
        let config_home = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", config_home.path());

        // Registered, so `startup` has run before a window is added — as in
        // the real app. NON_UNIQUE: no session bus name to claim, which also
        // keeps the test independent of whether a bus is running.
        let app = adw::Application::builder()
            .application_id("org.test.Window")
            .flags(gtk4::gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gtk4::gio::Cancellable>)
            .expect("registering a non-unique application");
        let window = super::super::AgentTerminalWindow::new(&app);
        // Before anything turns the main loop (detection would then end): the shell is hidden
        // behind the splash, and no shortcut can open a thread in it.
        assert!(
            window
                .lookup_action("new-tab")
                .is_some_and(|a| !a.is_enabled()),
            "the window's actions wait for the shell"
        );
        assert!(
            window.lookup_action("check-updates").is_some(),
            "the menu's Check for Updates… has its action"
        );
        assert!(
            agent_kit::update::github_slug(env!("CARGO_PKG_REPOSITORY")).is_some(),
            "this build names the repository its updates come from"
        );

        // The splash plays its minimum however fast loading was, unless the user skips it.
        {
            use std::time::Duration;
            let imp = window.imp();
            let min = Duration::from_millis(loading::SPLASH_MIN_MS);
            assert_eq!(imp.splash_hold(Duration::ZERO), min);
            assert_eq!(imp.splash_hold(min / 4), min - min / 4);
            assert_eq!(
                imp.splash_hold(min * 2),
                Duration::ZERO,
                "a slow load waits no more"
            );
            imp.config.borrow_mut().skip_load_animation = true;
            assert_eq!(imp.splash_hold(Duration::ZERO), Duration::ZERO);
            imp.config.borrow_mut().skip_load_animation = false;
        }

        assert_eq!(window.title(), Some("Agent Terminal".into()));
        assert!(
            !config_home.path().join("agent-terminal").exists(),
            "window construction touched the config directory"
        );

        // Here rather than in a test of its own: GTK belongs to the one
        // thread that initialised it, and tests run on several.
        agents_prefs::tests::invalid_agent_drafts_are_not_saved(window.imp());
        agents_prefs::tests::the_master_switch_sets_every_enabled_agent(window.imp());
        agents_prefs::tests::pages_have_renderable_titles(window.imp());
        diff_panel_shows_each_outcome();
        super::super::diff_panel::tests::the_panel_pops_out_docks_and_offers_a_pr(
            window.upcast_ref(),
        );
        super::super::compare::tests::the_window_lines_columns_up_by_turn(window.upcast_ref());
        super::super::diff_panel::tests::the_commit_bar_follows_the_view_and_the_ticks();
        super::super::diff_panel::tests::comments_are_kept_anchored_and_sent_as_one_review();
        super::super::diff_panel::tests::review_rows_budget_and_loading();
        super::super::diff_panel::tests::card_comments_join_the_review_and_are_checked_when_sent();
        commit::tests::the_commit_dialog_follows_its_message();
        super::super::diff_panel::tests::the_merge_bar_shows_only_for_a_worktree();
        merge::tests::the_merge_dialog_refuses_what_it_must();
        crate::chat::view::tests::ui_checks();
        crate::chat::view::tests::diff_ui_checks();
        crate::chat::view::tests::reasoning_ui_checks();
        crate::chat::view::tests::subagent_ui_checks();
        thread_menu::tests::gtk_checks();
        ask_several::tests::gtk_checks(&window);
        animated_menu::tests::gtk_checks();
        let menu = window.imp().build_new_menu();
        assert_eq!(
            menu.n_items(),
            5,
            "menu has threads, sessions, recovery, support and app sections, no terminal section"
        );
        let app_section = menu
            .item_link(4, gtk4::gio::MENU_LINK_SECTION)
            .expect("app section");
        let app_actions: Vec<Option<String>> = (0..app_section.n_items())
            .map(|i| {
                app_section
                    .item_attribute_value(i, "action", None)
                    .and_then(|v| v.get::<String>())
            })
            .collect();
        assert_eq!(
            app_actions,
            [
                "win.check-updates",
                "win.agents",
                "win.spending",
                "win.schedules",
                "win.preferences",
                "win.shortcuts",
                "win.about"
            ]
            .map(|a| Some(a.to_owned())),
            "the app section offers updates, Spending, Settings, Keyboard Shortcuts and About"
        );
        assert!(window.lookup_action("about").is_some());
        let action_of = |section: i32| {
            menu.item_link(section, gtk4::gio::MENU_LINK_SECTION)
                .expect("section")
                .item_attribute_value(0, "action", None)
                .and_then(|v| v.get::<String>())
        };
        assert_eq!(
            action_of(2),
            Some("win.restart-tab".into()),
            "Restart Agent in its own recovery section"
        );
        assert_eq!(
            action_of(3),
            Some("win.support".into()),
            "Support Agent Terminal… sits in its own section before the app section"
        );
        assert!(
            window.lookup_action("support").is_some(),
            "the menu's Support entry has its action"
        );
        assert_eq!(
            action_of(4),
            Some("win.check-updates".into()),
            "Check for Updates… sits last, in the window menu"
        );

        // A newer release known (as the startup check leaves it): the yellow dot shows and the
        // entry says what to download; no release known: back to the plain check.
        let imp = window.imp();
        let label = |imp: &AgentTerminalWindow| {
            imp.update_menu
                .borrow()
                .as_ref()
                .and_then(|m| m.item_attribute_value(0, "label", None))
                .and_then(|v| v.get::<String>())
        };
        let dot = || {
            imp.update_dot
                .borrow()
                .as_ref()
                .is_some_and(|d| d.property::<bool>("visible"))
        };
        assert_eq!(label(imp).as_deref(), Some("Check for Updates…"));
        assert!(!dot());
        STARTUP_UPDATE.with(|s| {
            *s.borrow_mut() = StartupUpdate::Done(Some(agent_kit::update::Release {
                tag: "v9.9.9".into(),
                name: "Agent Terminal 9.9.9".into(),
                notes: "Notes".into(),
                url: "https://github.com/jean1880/nuvek-agent-terminal/releases/tag/v9.9.9".into(),
            }))
        });
        imp.show_known_update();
        assert!(dot(), "the yellow dot shows");
        assert_eq!(label(imp).as_deref(), Some("Download Update 9.9.9…"));
        assert_eq!(
            imp.update_menu
                .borrow()
                .as_ref()
                .and_then(|m| m.item_attribute_value(0, "action", None))
                .and_then(|v| v.get::<String>())
                .as_deref(),
            Some("win.check-updates"),
            "the same entry, which now opens the found release"
        );
        STARTUP_UPDATE.with(|s| *s.borrow_mut() = StartupUpdate::Done(None));
        imp.show_known_update();
        assert!(!dot());
        assert_eq!(label(imp).as_deref(), Some("Check for Updates…"));
        chat_shell_opens_threads_and_lists_them(&window);
        environment_review::tests::confirmation_preserves_target(&window);
        changes_toggle_needs_a_repository(&window);
    }

    /// The narrowest window that still shows the sidebar beside the thread (at 1× text scale).
    const COLLAPSE_BELOW: i32 = threads::SIDEBAR_COLLAPSE_SP as i32;

    /// The narrowest window large text (2×) is supported in. [`MIN_WINDOW`] is a phone-width
    /// floor for normal text; doubling the text there leaves no room for a thread's controls,
    /// and is not a layout anyone works in.
    const LARGE_TEXT_MIN_WIDTH: i32 = 600;
    /// The shortest window large text (2×) is supported in. The text scale is the whole app's, so
    /// the header bar, the thread's header and the message box all double with it, and
    /// [`MIN_WINDOW`]'s height leaves the transcript no room.
    const LARGE_TEXT_MIN_HEIGHT: i32 = 400;

    /// A message-search hit opens its thread scrolled to that message, on a shown window (a
    /// jump is placed only once its row is laid out).
    #[test]
    #[ignore = "lays out a shown window; run on a private display"]
    fn a_message_hit_opens_its_thread_at_the_message() {
        init_gtk();
        crate::testutil::adw_init().expect("adw init");
        crate::icons::register();
        let app = crate::window::imp::test_support::test_app("org.test.MessageHit", false);
        let window = super::super::AgentTerminalWindow::new(&app);
        let imp = window.imp();
        for p in imp.config.borrow_mut().profiles.iter_mut() {
            p.command = format!("/nonexistent/{}", p.command);
        }
        let ctx = glib::MainContext::default();
        crate::testutil::pump_until(&ctx, 20, || !imp.detecting.get());
        imp.finish_shell(None);
        imp.reveal_shell();
        window.set_default_size(1000, 700);
        window.present();
        while ctx.iteration(false) {}
        threads::message_search::tests::hits_open_at_their_message(&window);
        window.destroy();
    }

    /// Settings → Appearance: the Light Theme and Dark Theme rows show only while "Match
    /// Desktop" is the theme, each offers only its polarity, and every pick applies at once (the
    /// member for the desktop's preference is the one in effect, libadwaita's colour scheme is
    /// left to the desktop) and is kept in the settings.
    #[test]
    #[ignore = "opens Settings on a shown window; run on a private display"]
    fn the_automatic_pair_rows_apply_as_they_are_picked() {
        use crate::config::ThemeChoice;
        use adw::prelude::PreferencesRowExt;
        init_gtk();
        crate::testutil::adw_init().expect("adw init");
        crate::icons::register();
        crate::load_css();
        let app = crate::window::imp::test_support::test_app("org.test.ThemePair", false);
        let window = super::super::AgentTerminalWindow::new(&app);
        let imp = window.imp();
        for p in imp.config.borrow_mut().profiles.iter_mut() {
            p.command = format!("/nonexistent/{}", p.command);
        }
        imp.config.borrow_mut().theme = ThemeChoice::Dracula;
        let ctx = glib::MainContext::default();
        crate::testutil::pump_until(&ctx, 20, || !imp.detecting.get());
        imp.finish_shell(None);
        imp.reveal_shell();
        window.present();
        crate::testutil::settle(&ctx);

        imp.show_preferences();
        crate::testutil::pump_until(&ctx, 5, || window.visible_dialog().is_some());
        let dialog = window.visible_dialog().expect("Settings is open");
        let rows = crate::testutil::find_all::<adw::ComboRow>(dialog.upcast_ref());
        let row = |title: &str| {
            rows.iter()
                .find(|r| r.title() == title)
                .cloned()
                .unwrap_or_else(|| panic!("a {title} row"))
        };
        let (theme_row, light_row, dark_row) =
            (row("Theme"), row("Light Theme"), row("Dark Theme"));
        let labels = |r: &adw::ComboRow| -> Vec<String> {
            let model = r.model().expect("a model");
            (0..model.n_items())
                .filter_map(|i| model.item(i).and_downcast::<gtk4::StringObject>())
                .map(|s| s.string().to_string())
                .collect()
        };
        let names = |light: bool| -> Vec<String> {
            ThemeChoice::pair_choices(light)
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        assert_eq!(labels(&light_row), names(true));
        assert_eq!(labels(&dark_row), names(false));
        assert!(!light_row.is_visible() && !dark_row.is_visible());

        let index = |list: &[ThemeChoice], t: ThemeChoice| -> u32 {
            list.iter().position(|c| *c == t).expect("offered") as u32
        };
        theme_row.set_selected(index(&ThemeChoice::ALL, ThemeChoice::Automatic));
        assert_eq!(imp.config.borrow().theme, ThemeChoice::Automatic);
        assert!(light_row.is_visible() && dark_row.is_visible());
        let style = adw::StyleManager::default();
        assert_eq!(style.color_scheme(), adw::ColorScheme::Default);
        let pair = imp.config.borrow().theme_pair();
        assert_eq!(crate::palette::in_effect(), pair.pick(style.is_dark()));

        light_row.set_selected(index(
            &ThemeChoice::pair_choices(true),
            ThemeChoice::GithubLight,
        ));
        dark_row.set_selected(index(&ThemeChoice::pair_choices(false), ThemeChoice::Nord));
        let pair = imp.config.borrow().theme_pair();
        assert_eq!(pair.light, ThemeChoice::GithubLight);
        assert_eq!(pair.dark, ThemeChoice::Nord);
        assert_eq!(crate::palette::in_effect(), pair.pick(style.is_dark()));
        assert_eq!(style.color_scheme(), adw::ColorScheme::Default);

        theme_row.set_selected(index(&ThemeChoice::ALL, ThemeChoice::OneDark));
        assert_eq!(crate::palette::in_effect(), ThemeChoice::OneDark);
        assert!(!light_row.is_visible() && !dark_row.is_visible());
        // A pair member picked while another theme is in use is kept, and changes nothing now.
        light_row.set_selected(index(
            &ThemeChoice::pair_choices(true),
            ThemeChoice::OneLight,
        ));
        assert_eq!(imp.config.borrow().theme_light, ThemeChoice::OneLight);
        assert_eq!(crate::palette::in_effect(), ThemeChoice::OneDark);

        let closed = std::rc::Rc::new(std::cell::Cell::new(false));
        dialog.connect_closed({
            let closed = closed.clone();
            move |_| closed.set(true)
        });
        dialog.close();
        crate::testutil::pump_until(&ctx, 5, || closed.get());
        window.destroy();
    }

    /// The merge preview over a shown window opens (under libadwaita 1.5 only on its second
    /// frame, so this waits for it), and closing it, as Escape or a press outside does, answers
    /// Cancel: nothing runs.
    #[test]
    #[ignore = "presents a dialog on a shown window; run on a private display"]
    fn the_merge_preview_opens_and_closing_it_cancels() {
        init_gtk();
        crate::testutil::adw_init().expect("adw init");
        crate::icons::register();
        crate::load_css();
        let app = crate::window::imp::test_support::test_app("org.test.MergePreview", false);
        let window = super::super::AgentTerminalWindow::new(&app);
        let imp = window.imp();
        for p in imp.config.borrow_mut().profiles.iter_mut() {
            p.command = format!("/nonexistent/{}", p.command);
        }
        let ctx = glib::MainContext::default();
        crate::testutil::pump_until(&ctx, 20, || !imp.detecting.get());
        imp.finish_shell(None);
        imp.reveal_shell();
        window.present();
        crate::testutil::settle(&ctx);

        let plan = merge::tests::plan();
        let parts = merge::merge_dialog(&plan, &Default::default());
        let answer = std::rc::Rc::new(std::cell::RefCell::new(None::<String>));
        parts.dialog.connect_response(None, {
            let answer = answer.clone();
            move |_, response| *answer.borrow_mut() = Some(response.to_owned())
        });
        parts.dialog.present(Some(&window));
        assert!(
            crate::testutil::pump_until_dialog_open(&ctx, parts.dialog.upcast_ref(), 5),
            "the preview opened"
        );
        parts.dialog.close();
        assert!(
            crate::testutil::pump_until(&ctx, 5, || answer.borrow().is_some()),
            "the preview answered"
        );
        assert_eq!(answer.borrow().as_deref(), Some("cancel"));
        window.destroy();
    }

    /// The window, with a thread open and full of history and the sidebar shown, fits itself at
    /// every size from [`MIN_WINDOW`] up: in whichever layout the breakpoints pick, nothing
    /// (header buttons, composer, transcript) is pushed out of view. Prints what holds it open
    /// when it fails. Needs the brand CSS on a display, so it runs on a private one (an isolated Broadway or
    /// Xvfb session) with the test binary and `small_window_fits --ignored --nocapture`.
    #[test]
    #[ignore = "measures the real UI with the brand CSS; run on a private display"]
    fn small_window_fits() {
        use crate::testutil::{min_size, min_size_report};
        use agent_core::adapter::Driver;
        use gtk4::Orientation::{Horizontal, Vertical};
        init_gtk();
        crate::testutil::adw_init().expect("adw init");
        crate::icons::register();
        crate::load_css();
        let app = crate::window::imp::test_support::test_app("org.test.SmallWindow", false);
        let window = super::super::AgentTerminalWindow::new(&app);
        let imp = window.imp();
        for p in imp.config.borrow_mut().profiles.iter_mut() {
            p.command = format!("/nonexistent/{}", p.command);
        }
        // The shell, built behind the splash, shown as once detection finds a CLI (whatever this
        // machine's detection said).
        let ctx = glib::MainContext::default();
        crate::testutil::pump_until(&ctx, 20, || !imp.detecting.get());
        imp.finish_shell(None);
        imp.reveal_shell();
        let content = window
            .content()
            .and_downcast::<Box>()
            .expect("the window's content box");

        let dir = tempfile::tempdir().unwrap();
        // A repository, so the diff panel measured below is not hidden as having nothing to diff.
        let _ = std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(dir.path())
            .status();
        imp.new_chat_thread(
            Some(Driver::Claude),
            Some(dir.path().to_string_lossy().into_owned()),
            None,
        );
        let built = crate::testutil::pump_until(&ctx, 30, || {
            imp.tabs
                .borrow()
                .iter()
                .any(|t| t.chat.as_ref().is_some_and(|c| c.view.is_some()))
        });
        assert!(built, "the thread's view was built");
        let view = imp
            .tabs
            .borrow()
            .iter()
            .find_map(|t| t.chat.as_ref().and_then(|c| c.view.clone()))
            .expect("a thread view");
        // A long history, then the demo session: gauge, sub-agents, plan, an open approval.
        let mut history = crate::chat::view::demo::DemoBackend::stress_history(40);
        history.extend(crate::chat::view::demo::DemoBackend::script_envelopes());
        view.replay(&history);
        view.sink()(&agent_core::event::Envelope::new(
            agent_core::event::Event::TurnStarted { model: None },
        ));
        view.sink()(&agent_core::event::Envelope::new(
            agent_core::event::Event::WorkersUpdated {
                workers: vec![
                    agent_core::event::WorkerSnapshot {
                        id: "layout-worker".into(),
                        name: Some(
                            "A worker reviewing a deliberately long application flow".into(),
                        ),
                        task: Some("Check layout at enlarged text sizes".into()),
                        state: agent_core::event::WorkerState::Running,
                        activity: None,
                        delegation: None,
                    },
                    agent_core::event::WorkerSnapshot {
                        id: "layout-unknown".into(),
                        name: None,
                        task: None,
                        state: agent_core::event::WorkerState::Unknown,
                        activity: None,
                        delegation: None,
                    },
                ],
                waiting_for: vec!["layout-worker".into()],
            },
        ));
        let mode_picks = std::rc::Rc::new(std::cell::Cell::new(0));
        view.sink()(&agent_core::event::Envelope::new(
            agent_core::event::Event::ModeChanged {
                mode: agent_core::adapter::Mode::AcceptEdits,
            },
        ));
        let seen = mode_picks.clone();
        view.connect_action(move |action| {
            if matches!(action, crate::chat::view::ViewAction::ModeChosen { .. }) {
                seen.set(seen.get() + 1);
            }
        });
        // Both agents found, with plan usage: the sidebar footer and the header at their
        // fullest. After the window's own scan, which would otherwise mark them missing again.
        let availability = crate::availability::AgentAvailability::shared();
        crate::testutil::pump_until(&ctx, 20, || !availability.any_detecting());
        for driver in [Driver::Claude, Driver::Agy] {
            availability.set(
                driver,
                crate::availability::Availability::Ready("/bin/true".into()),
            );
        }
        crate::chat::view::demo::observe_demo_quota(&crate::account_status::AccountStatus::shared());
        window.present();
        let root: gtk4::Widget = content.upcast();
        let mut failures = Vec::new();
        let mut report = String::new();
        // As it opens, at its default size: nothing in the first frames may want more either.
        while ctx.iteration(false) {}
        let opened = min_size(&root, Horizontal);
        report.push_str(&format!(
            "== as opened, {} px wide: minimum width {opened} px\n{}\n",
            window.width(),
            min_size_report(&root, Horizontal, 120)
        ));
        if opened > window.width() {
            failures.push(format!(
                "as opened: minimum width {opened} px > {}",
                window.width()
            ));
        }
        // Long enough for timers (the restore skeleton's removal) to run.
        crate::testutil::pump_until(&ctx, 1, || false);

        // GDK's toplevel size includes client-side shadows; widget allocations do not.
        // Request the intended content size, so breakpoint neighbours are measured at their
        // actual allocation on both X11 and Broadway rather than ten pixels below it.
        let surface = window.surface().expect("mapped test surface");
        let frame_width = (surface.width() - root.width()).max(0);
        let frame_height = (surface.height() - root.height()).max(0);

        let split = imp.split_view.borrow().clone().expect("the split view");
        split.set_show_sidebar(true);
        // The window at each width either side of every breakpoint, the real breakpoints
        // choosing the layout, at the smallest height it may have. Whatever the layout, its
        // content must fit the window.
        let height_at = |scale: f64| {
            if scale > 1.0 {
                LARGE_TEXT_MIN_HEIGHT
            } else {
                MIN_WINDOW.1
            }
        };
        // Native runners may cap windows to the monitor (Broadway defaults to 1024 px).
        // Verify every reachable breakpoint without mistaking that cap for an app failure.
        let display_width = window
            .surface()
            .and_then(|surface| {
                gtk4::prelude::WidgetExt::display(&window).monitor_at_surface(&surface)
            })
            .map(|monitor| monitor.geometry().width())
            .filter(|width| *width > 0)
            .unwrap_or(window.width());
        let widths = [
            MIN_WINDOW.0,
            NARROW_SP as i32,
            NARROW_SP as i32 + 1,
            COLLAPSE_BELOW,
            // The narrowest window with the sidebar beside the thread (the condition is max-width).
            COLLAPSE_BELOW + 1,
            950,
        ];
        for diff_shown in [false, true] {
            if diff_shown {
                imp.toggle_diff_panel();
            }
            for scale in [2.0, 1.0] {
                view.set_text_scale(scale);
                let mut scaled_widths = widths.to_vec();
                for threshold in [500.0, 760.0, 976.0] {
                    let edge = (threshold * scale) as i32;
                    scaled_widths.extend([edge - 1, edge + 1]);
                }
                scaled_widths.sort_unstable();
                scaled_widths.dedup();
                scaled_widths.retain(|width| *width + frame_width <= display_width);
                if scale > 1.0 {
                    scaled_widths.retain(|width| *width >= LARGE_TEXT_MIN_WIDTH);
                }
                let height = height_at(scale);
                for width in scaled_widths {
                    window.set_default_size(width + frame_width, height + frame_height);
                    let sized = crate::testutil::pump_until(&ctx, 3, || {
                        root.width() == width && root.height() == height
                    });
                    // Let the breakpoint the new size selects apply.
                    crate::testutil::pump_until(&ctx, 1, || false);
                    assert!(
                        sized,
                        "the window took {width}×{height} (it is {}×{})",
                        root.width(),
                        root.height()
                    );
                    let state = format!(
                        "{width}×{height}, text {scale}×, sidebar {}, diff panel {}",
                        if split.is_collapsed() {
                            "overlaid"
                        } else {
                            "beside"
                        },
                        if diff_shown { "shown" } else { "hidden" }
                    );
                    // Follows the real allocation after a resize, not the size at construction.
                    assert_eq!(
                        split.is_collapsed(),
                        width <= COLLAPSE_BELOW,
                        "sidebar placement at {state}"
                    );
                    // The Changes toggle leaves the header with its holder, spacing and all.
                    if let Some(holder) = imp.diff_toggle.borrow().as_ref() {
                        assert_eq!(
                            holder.is_visible(),
                            holder.first_child().is_some_and(|b| b.is_visible()),
                            "Changes toggle holder at {state}"
                        );
                    }
                    // Both panels' toggles stay at every width, and the Changes panel sits beside
                    // its page or over it by the room the page has, as the sidebar does.
                    assert!(
                        imp.sidebar_toggle
                            .borrow()
                            .as_ref()
                            .is_some_and(|t| t.is_visible()),
                        "Threads toggle at {state}"
                    );
                    let page_panel = imp
                        .selected_page()
                        .and_then(|page| imp.with_page_tab(&page, |t| t.diff_panel.clone()));
                    if let Some(panel) = page_panel {
                        assert!(
                            imp.diff_button.borrow().as_ref().is_some_and(
                                |b| b.is_visible() && b.is_active() == panel.is_shown()
                            ),
                            "Changes toggle, pressed while the panel shows, at {state}"
                        );
                        let threads_beside = !split.is_collapsed() && split.shows_sidebar();
                        assert_eq!(
                            panel.split().map(|s| s.is_collapsed()),
                            Some(imp.changes_overlaid_at(width, threads_beside)),
                            "Changes panel placement at {state}"
                        );
                    }
                    if width == MIN_WINDOW.0 || width == 950 {
                        crate::testutil::capture_window(
                            window.upcast_ref(),
                            &format!(
                                "window-{width}-scale-{}-diff-{diff_shown}",
                                (scale * 100.0) as u32
                            ),
                        );
                    }
                    for overflow in crate::testutil::overflowing_bins(&root) {
                        eprintln!("layout overflow at {state}: {overflow}");
                        report.push_str(&format!("== {state}: {overflow}\n"));
                        failures.push(format!("{state}: {overflow}"));
                    }
                    for (what, orientation, limit, threshold) in [
                        ("width", Horizontal, width, 120),
                        ("height", Vertical, height, 40),
                    ] {
                        let min = min_size(&root, orientation);
                        report.push_str(&format!(
                            "== {state}: minimum {what} {min} px (limit {limit})\n{}\n",
                            min_size_report(&root, orientation, threshold)
                        ));
                        if min > limit {
                            failures.push(format!("{state}: minimum {what} {min} px > {limit}"));
                        }
                    }
                }
            }
        }
        // Long; also kept in a file, since a display runner may keep only the tail of stderr.
        let path = std::env::temp_dir().join("agent-terminal-small-window.txt");
        if std::fs::write(&path, &report).is_ok() {
            eprintln!("size report: {}", path.display());
        }
        eprintln!("{report}");
        window.destroy();
        assert_eq!(
            mode_picks.get(),
            0,
            "layout changes must not change permission mode"
        );
        assert!(failures.is_empty(), "{}", failures.join("; "));
    }

    /// The text scale is the whole app's: the sidebar and the Settings dialog take it live, as
    /// threads do, with no thread open; the zoom keys move it, and it is kept in the config.
    #[test]
    #[ignore = "presents the window and Settings; run on a private display"]
    fn the_text_scale_reaches_the_sidebar_and_settings() {
        init_gtk();
        crate::testutil::adw_init().expect("adw init");
        crate::icons::register();
        crate::load_css();
        let app = crate::window::imp::test_support::test_app("org.test.TextScale", false);
        let window = super::super::AgentTerminalWindow::new(&app);
        let imp = window.imp();
        for p in imp.config.borrow_mut().profiles.iter_mut() {
            p.command = format!("/nonexistent/{}", p.command);
        }
        let ctx = glib::MainContext::default();
        crate::testutil::pump_until(&ctx, 20, || !imp.detecting.get());
        imp.finish_shell(None);
        imp.reveal_shell();
        window.set_default_size(1200, 800);
        window.present();
        imp.split_view
            .borrow()
            .as_ref()
            .expect("the split view")
            .set_show_sidebar(true);
        crate::testutil::settle(&ctx);
        let size = |w: &gtk4::Widget| w.pango_context().font_description().map_or(0, |d| d.size());
        let labelled = |root: &gtk4::Widget, text: &str| -> gtk4::Widget {
            crate::testutil::descendants(root)
                .into_iter()
                .find(|w| {
                    w.downcast_ref::<gtk4::Label>()
                        .is_some_and(|l| l.text() == text)
                })
                .unwrap_or_else(|| panic!("a label reading {text}"))
        };
        let sidebar: gtk4::Widget = imp.sidebar.borrow().as_ref().unwrap().root.clone().upcast();
        let archived = labelled(&sidebar, "Show Archived");
        let before = size(&archived);
        assert!(before > 0);

        imp.set_font_scale(2.0);
        crate::testutil::settle(&ctx);
        let doubled = size(&archived);
        assert!(
            (doubled - 2 * before).abs() <= 2 * gtk4::pango::SCALE,
            "sidebar text {before} → {doubled}"
        );
        assert_eq!(imp.config.borrow().font_scale, 2.0);
        assert!((crate::style::text_scale() - 2.0).abs() < 1e-9);

        // Settings opens at the scale, and follows a zoom while open.
        imp.show_preferences();
        crate::testutil::settle(&ctx);
        let dialog: gtk4::Widget = window
            .visible_dialog()
            .expect("the Settings dialog")
            .upcast();
        let row_title = labelled(&dialog, "Text Scale");
        let at_two = size(&row_title);
        gtk4::gio::prelude::ActionGroupExt::activate_action(&window, "zoom-reset", None);
        crate::testutil::settle(&ctx);
        let at_one = size(&row_title);
        assert!(
            (at_two - 2 * at_one).abs() <= 2 * gtk4::pango::SCALE,
            "Settings text {at_two} at 2.0, {at_one} at 1.0"
        );
        assert_eq!(imp.config.borrow().font_scale, 1.0);
        assert!(
            (size(&archived) - before).abs() <= gtk4::pango::SCALE,
            "the sidebar back at its size"
        );
        window.destroy();
    }

    /// Every button in the window is named for assistive technology and is a usable target:
    /// the sidebar, header, thread (header, shelves, composer, transcript), the diff panel (beside
    /// the thread and popped out), every popover's contents and the Settings dialog with all its
    /// pages. An icon with no text carries an explicit accessible label (a tooltip is no name).
    /// This is a gate: it has no allowlist.
    #[test]
    #[ignore = "presents the window and Settings; run on a private display"]
    fn every_button_in_the_window_is_named_and_sized() {
        use agent_core::adapter::Driver;
        init_gtk();
        crate::testutil::adw_init().expect("adw init");
        crate::icons::register();
        crate::load_css();
        let app = crate::window::imp::test_support::test_app("org.test.ButtonAudit", false);
        let window = super::super::AgentTerminalWindow::new(&app);
        let imp = window.imp();
        for p in imp.config.borrow_mut().profiles.iter_mut() {
            p.command = format!("/nonexistent/{}", p.command);
        }
        let ctx = glib::MainContext::default();
        crate::testutil::pump_until(&ctx, 20, || !imp.detecting.get());
        imp.finish_shell(None);
        imp.reveal_shell();
        let dir = tempfile::tempdir().unwrap();
        // A diff tool, so each file row's "Open in" button is shown.
        crate::diff_tool::DiffTools::shared().set(Some(agent_kit::difftool::DiffTool {
            name: "Audit tool".into(),
            argv: vec!["meld".into(), "{old}".into(), "{new}".into()],
        }));
        // A status indicator in the header.
        let indicator_file = dir.path().join("indicator");
        std::fs::write(&indicator_file, "").unwrap();
        imp.config
            .borrow_mut()
            .indicators
            .push(crate::config::Indicator {
                label: "Audit indicator".into(),
                source: crate::config::IndicatorSource::File {
                    path: indicator_file.to_string_lossy().into_owned(),
                },
                refresh_secs: None,
                icon_ok: "at-security-high-symbolic".into(),
                icon_warn: "at-dialog-warning-symbolic".into(),
                icon_unknown: "at-dialog-question-symbolic".into(),
                action: Default::default(),
            });
        let header = imp.header.borrow().clone().expect("the header bar");
        imp.add_status_indicators(&header);
        // A repository with an edited file, so the diff panel has rows and controls to audit.
        let run = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .status()
                .is_ok_and(|s| s.success())
        };
        let repo = run(&["init", "-q"]);
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();
        let _ = run(&["add", "."]) && run(&["commit", "-qm", "first"]);
        std::fs::write(dir.path().join("a.txt"), "one\nthree\nfour\n").unwrap();
        imp.new_chat_thread(
            Some(Driver::Claude),
            Some(dir.path().to_string_lossy().into_owned()),
            None,
        );
        let built = crate::testutil::pump_until(&ctx, 30, || {
            imp.tabs
                .borrow()
                .iter()
                .any(|t| t.chat.as_ref().is_some_and(|c| c.view.is_some()))
        });
        assert!(built, "the thread's view was built");
        let view = imp
            .tabs
            .borrow()
            .iter()
            .find_map(|t| t.chat.as_ref().and_then(|c| c.view.clone()))
            .expect("a thread view");
        view.replay(&crate::chat::view::demo::DemoBackend::script_envelopes());
        let availability = crate::availability::AgentAvailability::shared();
        crate::testutil::pump_until(&ctx, 20, || !availability.any_detecting());
        for driver in [Driver::Claude, Driver::Agy] {
            availability.set(
                driver,
                crate::availability::Availability::Ready("/bin/true".into()),
            );
        }
        crate::chat::view::demo::observe_demo_quota(&crate::account_status::AccountStatus::shared());
        window.set_default_size(1200, 800);
        window.present();
        imp.split_view
            .borrow()
            .as_ref()
            .expect("the split view")
            .set_show_sidebar(true);
        imp.toggle_diff_panel();
        if repo {
            crate::testutil::pump_until(&ctx, 10, || false);
        }
        crate::testutil::settle(&ctx);

        let mut problems = Vec::new();
        let mut audit = |what: &str, root: &gtk4::Widget| {
            let buttons = crate::testutil::audited_buttons(root).len();
            eprintln!("{what}: {buttons} buttons audited");
            for p in crate::testutil::button_problems(root, 24)
                .into_iter()
                .chain(crate::testutil::icon_only_without_label(root))
            {
                problems.push(format!("{what}: {p}"));
            }
            buttons
        };
        let root: gtk4::Widget = window.clone().upcast();
        // The walk saw the surfaces it guards: a floor, so an emptied tree cannot pass.
        assert!(
            audit("window", &root) > 20,
            "the window's buttons were walked"
        );
        // The states that hide a button by default are on: the diff tool's "Open in" buttons
        // and the header's status indicator are audited, not skipped as hidden.
        let tooltips: Vec<String> = crate::testutil::audited_buttons(&root)
            .iter()
            .filter_map(|b| b.tooltip_text().map(|t| t.to_string()))
            .collect();
        assert!(
            tooltips.iter().any(|t| t.starts_with("Open in")),
            "a file row's Open in button is audited: {tooltips:?}"
        );
        assert!(
            tooltips.iter().any(|t| t.starts_with("Audit indicator")),
            "the status indicator is audited: {tooltips:?}"
        );

        // The diff panel popped out into its own window, and docked again.
        let panel = imp
            .tabs
            .borrow()
            .iter()
            .find_map(|t| t.chat.as_ref().map(|_| t.diff_panel.clone()))
            .expect("a thread's diff panel");
        // A worktree tab's merge bar, shown, so its button is audited too.
        let generation = panel.begin();
        panel.show_merge(
            generation,
            Some(super::super::diff_panel::MergeOffer {
                branch: "feat/audit".into(),
                base: Some("main".into()),
            }),
        );
        panel.pop_out(window.upcast_ref(), "Button audit");
        crate::testutil::settle(&ctx);
        assert!(panel.is_detached(), "the panel is in its own window");
        assert!(
            audit("popped-out diff panel", panel.content.upcast_ref()) > 0,
            "the popped-out panel's buttons were walked"
        );
        assert!(
            crate::testutil::audited_buttons(panel.content.upcast_ref())
                .iter()
                .any(|b| b
                    .tooltip_text()
                    .is_some_and(|t| t.starts_with("Preview merging"))),
            "the merge bar's button is audited"
        );
        panel.dock();
        crate::testutil::settle(&ctx);

        // Settings, every page of it (pages that are not current are built too).
        imp.show_preferences();
        crate::testutil::pump_until(&ctx, 5, || window.visible_dialog().is_some());
        crate::testutil::settle(&ctx);
        let dialog = window.visible_dialog().expect("Settings is open");
        // An entry row that offers Apply shows its button once its text has been edited, which
        // libadwaita counts only while the row's text has focus: the focus-within flag stands in
        // for a focused window, so no key event or wait is needed.
        let rows = crate::testutil::find_all::<adw::EntryRow>(dialog.upcast_ref());
        let row = rows
            .iter()
            .find(|r| r.shows_apply_button())
            .expect("an entry row with an apply button");
        let text = row
            .delegate()
            .and_then(|d| d.dynamic_cast::<gtk4::Widget>().ok())
            .expect("the entry row's text");
        text.set_state_flags(gtk4::StateFlags::FOCUS_WITHIN, false);
        row.set_text("changed");
        let settings_buttons = audit("settings", dialog.upcast_ref());
        let applies = crate::testutil::audited_buttons(dialog.upcast_ref())
            .iter()
            .filter(|b| crate::a11y::is_apply_button(b))
            .count();
        eprintln!("settings: {applies} of them apply buttons");
        assert!(
            applies > 0,
            "a shown apply button is audited (an apply button appears only once its row's text \
             was edited)"
        );
        // No page goes unaudited: each is shown (a hidden one would be skipped), and what the
        // pages hold apart from apply buttons does not depend on the libadwaita version.
        for page in crate::testutil::find_all::<adw::PreferencesPage>(dialog.upcast_ref()) {
            assert!(
                crate::testutil::shown_or_in_popover(page.upcast_ref()),
                "Settings page {:?} is hidden, so its buttons are not audited",
                adw::prelude::PreferencesPageExt::title(&page)
            );
        }
        assert!(
            settings_buttons - applies > 30,
            "Settings' buttons were walked ({settings_buttons}, {applies} of them apply buttons)"
        );
        dialog.close();
        crate::testutil::settle(&ctx);

        // Rules, seeded in the test home: the saved tool rules' list (a dialog) and the
        // always-allowed rows (a Settings group), each with a delete button per rule.
        let rules_path = dir.path().join("rules.json");
        let rules = crate::always_allow::AlwaysRules {
            rules: vec![crate::always_allow::Rule::new("*", "Bash", "ls*").expect("a rule")],
        };
        rules.save(&rules_path).expect("the rules file is saved");
        let always = super::agents_prefs::always_allowed_rows_at(Some(rules_path.clone()));
        assert!(
            audit("always-allowed rows", always.upcast_ref()) > 0,
            "the remove button of a remembered rule was walked"
        );
        imp.present_rules_dialog_for_test(window.upcast_ref(), rules_path, rules);
        crate::testutil::pump_until(&ctx, 5, || window.visible_dialog().is_some());
        crate::testutil::settle(&ctx);
        let dialog = window.visible_dialog().expect("the rules list is open");
        assert!(
            audit("tool rules", dialog.upcast_ref()) > 0,
            "the delete button of a saved rule was walked"
        );
        dialog.close();
        crate::testutil::settle(&ctx);

        // The set-up walkthrough, which Settings re-runs.
        imp.show_setup();
        crate::testutil::pump_until(&ctx, 5, || window.visible_dialog().is_some());
        crate::testutil::settle(&ctx);
        let dialog = window.visible_dialog().expect("the walkthrough is open");
        assert!(
            audit("set-up walkthrough", dialog.upcast_ref()) > 0,
            "the walkthrough's buttons were walked"
        );
        dialog.close();
        crate::testutil::settle(&ctx);

        // Spending…, once its report is read.
        let dialog = imp.show_spending();
        crate::testutil::pump_until(&ctx, 20, || {
            crate::testutil::find_first::<gtk4::ScrolledWindow>(dialog.upcast_ref())
                .is_some_and(|s| s.is_mapped())
        });
        assert!(
            audit("spending", dialog.upcast_ref()) > 0,
            "the spending dialog's period buttons were walked"
        );
        dialog.force_close();
        crate::testutil::settle(&ctx);

        window.destroy();
        problems.sort();
        problems.dedup();
        assert!(problems.is_empty(), "button problems: {problems:#?}");
    }

    /// The chat-first shell, without a main loop: nothing is resolved or spawned (the agent
    /// commands point nowhere anyway), only the pages, the registry and the sidebar.
    fn chat_shell_opens_threads_and_lists_them(window: &super::super::AgentTerminalWindow) {
        use agent_core::adapter::Driver;
        let imp = window.imp();
        for p in imp.config.borrow_mut().profiles.iter_mut() {
            p.command = format!("/nonexistent/{}", p.command);
        }
        // The shell exists from construction (built behind the splash); detection's end makes
        // it live.
        assert!(
            imp.tab_view.borrow().is_some(),
            "the shell is built before detection ends"
        );
        imp.finish_shell(None);
        assert!(imp.shell_ready.get());
        imp.reveal_shell();
        assert!(
            window
                .lookup_action("new-tab")
                .is_some_and(|a| a.is_enabled()),
            "the shell's actions are on once it is shown"
        );
        assert!(window.lookup_action("preferences").is_some());
        assert!(window.lookup_action("shortcuts").is_some());
        assert!(window.lookup_action("checkpoint-now").is_some());
        assert!(window.lookup_action("new-tab-folder").is_some());
        assert!(window.lookup_action("new-remote-terminal").is_some());
        assert!(window.lookup_action("new-thread-agent").is_some());
        assert!(window.lookup_action("new-thread-agent-folder").is_some());
        assert!(window.lookup_action("resume-session").is_some());
        assert!(window.lookup_action("toggle-pin").is_some());
        assert_eq!(
            imp.tabs.borrow().len(),
            0,
            "nothing restored, no blank thread"
        );

        let dir = tempfile::tempdir().unwrap();
        let dir_s = dir.path().to_string_lossy().into_owned();
        imp.new_chat_thread(Some(Driver::Agy), Some(dir_s.clone()), None);
        imp.new_chat_thread(Some(Driver::Claude), Some(dir_s.clone()), None);
        let tabs = imp.tabs.borrow();
        assert_eq!(tabs.len(), 2);
        assert!(tabs.iter().all(|t| t.chat.is_some() && t.dir == dir_s));
        assert_eq!(tabs[0].chat.as_ref().map(|c| c.driver), Some(Driver::Agy));
        drop(tabs);
        let rows = imp.sidebar_rows();
        assert_eq!(rows.len(), 2);
        assert!(rows
            .iter()
            .all(|r| r.open == crate::window::sidebar_model::OpenState::Here && r.folder == dir_s));

        // When sidebar is collapsed and a background thread is unread, toggle gets .has-unread
        if let Some(split) = imp.split_view.borrow().as_ref() {
            split.set_show_sidebar(false);
        }
        if let Some(tab) = imp.tabs.borrow_mut().get_mut(0) {
            if let Some(chat) = tab.chat.as_mut() {
                chat.unread = true;
            }
        }
        imp.update_sidebar_toggle_attention();
        let toggle = imp.sidebar_toggle.borrow().clone().expect("toggle");
        assert!(toggle.has_css_class("has-unread"));
        assert!(!toggle.has_css_class("needs-attention"));

        // When a background thread needs approval, toggle gets .needs-attention
        if let Some(tab) = imp.tabs.borrow_mut().get_mut(0) {
            if let Some(chat) = tab.chat.as_mut() {
                chat.approval = true;
            }
        }
        imp.update_sidebar_toggle_attention();
        assert!(toggle.has_css_class("needs-attention"));
        assert!(!toggle.has_css_class("has-unread"));

        // When sidebar is reopened, classes on toggle are cleared
        if let Some(split) = imp.split_view.borrow().as_ref() {
            split.set_show_sidebar(true);
        }
        imp.update_sidebar_toggle_attention();
        assert!(!toggle.has_css_class("has-unread"));
        assert!(!toggle.has_css_class("needs-attention"));

        threads::tests::sidebar_focus_survives_refresh(window);
        threads::tests::sidebar_updates_in_place(window);
        threads::tests::a_changed_row_is_redrawn_in_its_widget(window);
        threads::tests::sidebar_refresh_cost(window);
        threads::tests::a_roots_unread_reports_badge_is_drawn(window);

        // Archive and delete go through the store; the sidebar follows the loaded list.
        let ids: Vec<String> = rows
            .iter()
            .filter_map(|r| match &r.key {
                crate::window::sidebar_model::RowKey::Thread(id) => Some(id.clone()),
                crate::window::sidebar_model::RowKey::Terminal(_) => None,
            })
            .collect();
        let store = threads::app_store();
        store.set_archived(&ids[0], true).expect("archive");
        imp.reload_summaries();
        let rows = imp.sidebar_rows();
        assert_eq!(rows.iter().filter(|r| r.archived).count(), 1);
        let hidden = crate::window::sidebar_model::group_rows(rows, &Default::default(), false);
        assert_eq!(
            hidden.iter().map(|(_, r)| r.len()).sum::<usize>(),
            2,
            "an archived thread that is open in the window stays listed"
        );
        store.delete_thread(&ids[0]).expect("delete");
        imp.reload_summaries();
        assert_eq!(
            imp.sidebar_rows().len(),
            1,
            "the deleted thread left the list"
        );
        assert!(imp.summary_of(&ids[0]).is_none());
        thread_menu::tests::actions_carry_out_each_choice(window);
        threads::tests::a_thread_page_runs_a_real_session(window);
        diff_prefs::tests::the_diff_tool_group_saves_only_what_is_valid(window);
        editor_prefs::tests::the_group_saves_only_what_is_valid_and_applies_live(window);
        remote::tests::the_remote_machines_group_saves_only_valid_aliases(window);
        prompts_prefs::tests::the_saved_prompts_group_saves_only_what_is_valid(window);
        threads::message_search::tests::message_search_finds_and_opens_a_hit(window);
        spending::tests::the_spending_dialog_shows_and_keeps_what_turns_cost(window);
        spending::tests::the_spending_group_saves_only_valid_amounts(window);
        spending::tests::a_metered_turn_warns_once_through_the_window(window);
        schedules::tests::gtk_checks(window);
        fork_compare::tests::a_fork_is_linked_and_compared_side_by_side(window);
        fork_compare::tests::a_forks_files_are_compared_against_its_baseline(window);
        fork_compare::tests::a_fork_in_a_worktree_is_kept_and_its_pair_archived(window);
        fork_compare::tests::a_worktree_left_behind_is_named_when_no_thread_opens(window);
    }

    /// A folder outside any repository keeps its Changes toggle and shortcut: the panel opens
    /// and says why it has nothing to show, rather than the toggle vanishing.
    fn changes_toggle_needs_a_repository(window: &super::super::AgentTerminalWindow) {
        let imp = window.imp();
        let plain = tempfile::tempdir().unwrap();
        let plain_s = plain.path().to_string_lossy().into_owned();
        imp.new_chat_thread(
            Some(agent_core::adapter::Driver::Claude),
            Some(plain_s.clone()),
            None,
        );
        let learnt = crate::testutil::pump_until(&glib::MainContext::default(), 10, || {
            imp.tabs
                .borrow()
                .iter()
                .any(|t| t.dir == plain_s && t.in_repo == Some(false))
        });
        assert!(learnt, "the thread learnt it is outside a repository");
        // The toggle itself is on show, not only its action: it used to stay hidden for good.
        assert!(
            imp.diff_toggle
                .borrow()
                .as_ref()
                .is_some_and(|t| t.get_visible()),
            "the Changes toggle shows with a page open"
        );
        assert!(window
            .lookup_action("toggle-diff")
            .is_some_and(|a| a.is_enabled()));
        let panel = imp
            .tabs
            .borrow()
            .iter()
            .find(|t| t.dir == plain_s)
            .map(|t| t.diff_panel.clone())
            .unwrap();
        if !panel.is_shown() && !panel.is_detached() {
            imp.toggle_diff_panel();
        }
        let explained = crate::testutil::pump_until(&glib::MainContext::default(), 10, || {
            panel.visible_state().1 == "Not a git repository"
        });
        assert!(explained, "the panel says why it is empty");
        // Put back as it was for the checks after this one.
        if panel.is_detached() {
            panel.dock();
        }
        panel.set_shown(false);
    }

    #[test]
    fn a_thread_subtitle_names_its_branch_only_in_a_github_repository() {
        use agent_kit::github::{GithubRepo, PrOutcome, PrState, PushState};
        let mut state = PrState {
            branch: "feat/x".into(),
            remote: "origin".into(),
            remote_branch: "feat/x".into(),
            base: Some("master".into()),
            github: Some(GithubRepo {
                host: "github.com".into(),
                owner: "o".into(),
                name: "r".into(),
            }),
            push: PushState::NoUpstream,
            uncommitted: true,
        };
        assert_eq!(
            thread_subtitle("~/git/r", Some(&Ok(PrOutcome::Ready(state.clone())))),
            (
                "~/git/r · feat/x".to_owned(),
                Some("On branch feat/x of o/r on GitHub".to_owned())
            )
        );
        let folder = ("~/git/r".to_owned(), None);
        assert_eq!(thread_subtitle("~/git/r", None), folder, "not a repository");
        assert_eq!(
            thread_subtitle(
                "~/git/r",
                Some(&Ok(PrOutcome::Unavailable("detached".into())))
            ),
            folder
        );
        assert_eq!(
            thread_subtitle("~/git/r", Some(&Err("git failed".into()))),
            folder
        );
        state.github = None;
        assert_eq!(
            thread_subtitle("~/git/r", Some(&Ok(PrOutcome::Ready(state)))),
            folder,
            "another host"
        );
    }

    fn diff_panel_shows_each_outcome() {
        use crate::git::{DiffOutcome, TabDiff};
        let panel = DiffPanel::new(&Theme::diff_colours(Default::default()));

        let generation = panel.begin();
        panel.show(generation, Err("fatal: <bad>".into()));
        let (page, title, ..) = panel.visible_state();
        assert_eq!((page.as_str(), title.as_str()), ("status", "Git failed"));

        let generation = panel.begin();
        panel.show(generation, Ok(DiffOutcome::NotRepo));
        assert_eq!(panel.visible_state().1, "Not a git repository");

        let generation = panel.begin();
        panel.show(
            generation,
            Ok(DiffOutcome::Ready(TabDiff {
                stats: Vec::new(),
                text: String::new(),
                omitted_lines: 0,
                too_large: false,
                undo_to: None,
                from: String::new(),
                to_checkpoint: None,
            })),
        );
        assert_eq!(panel.visible_state().1, "No changes");
        assert!(!panel.undo_offered());

        let text = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new\n";
        let generation = panel.begin();
        panel.show(
            generation,
            Ok(DiffOutcome::Ready(TabDiff {
                stats: crate::diff::parse_numstat(b"1\t1\tx\0"),
                text: text.into(),
                omitted_lines: 3,
                too_large: false,
                undo_to: Some("c0ffee".into()),
                from: "c0ffee".into(),
                to_checkpoint: None,
            })),
        );
        assert!(panel.undo_offered());
        let (page, _, summary, shown, rows) = panel.visible_state();
        assert_eq!(page, "diff");
        assert_eq!(summary, "1 file, +1 −1");
        assert!(shown.starts_with(text));
        assert!(shown.ends_with("3 more lines not shown"), "{shown}");
        assert_eq!(rows, 1);

        // Files sit under a header per folder, collapsed; expanding one builds its own diff, and
        // a file past where the diff was cut short says so instead of showing another's text.
        let a = "diff --git a/src/a.rs b/src/a.rs\n@@ -1 +1 @@\n-x\n+y\n";
        let root = "diff --git a/README.md b/README.md\n@@ -1 +1 @@\n-p\n+q\n";
        let generation = panel.begin();
        panel.show(
            generation,
            Ok(DiffOutcome::Ready(TabDiff {
                // git's order: chunk i is stats[i]'s; src/b.rs is past the cut.
                stats: crate::diff::parse_numstat(
                    b"1\t1\tsrc/a.rs\x001\t1\tREADME.md\x002\t0\tsrc/b.rs\0",
                ),
                text: format!("{a}{root}"),
                omitted_lines: 9,
                too_large: false,
                undo_to: None,
                from: "c0ffee".into(),
                to_checkpoint: None,
            })),
        );
        assert_eq!(panel.folder_headers(), ["Repository root", "src/"]);
        let files = panel.file_expanders();
        assert_eq!(files.len(), 3);
        assert!(files
            .iter()
            .all(|f| !f.is_expanded() && f.child().is_none()));
        // Order under the headers: README.md, then src/a.rs, src/b.rs.
        files[1].set_expanded(true);
        // The view, above the list of its comments.
        let view = files[1]
            .child()
            .and_then(|c| crate::testutil::find_first::<gtk4::TextView>(&c))
            .expect("a.rs's diff view");
        let buffer = view.buffer();
        let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
        assert_eq!(format!("{text}\n"), a, "only a.rs's own diff");
        assert!(files[0].child().is_none(), "README.md stays unbuilt");
        // The row last expanded is the file in focus (a saved prompt's {file}).
        assert_eq!(panel.focused_file().as_deref(), Some("src/a.rs"));
        files[2].set_expanded(true);
        assert_eq!(panel.focused_file().as_deref(), Some("src/b.rs"));
        let hidden = files[2]
            .child()
            .and_then(|c| c.downcast::<gtk4::Label>().ok())
            .expect("a note, not a diff");
        assert!(hidden.text().contains("cut short"), "{}", hidden.text());

        panel.set_shown(false);
        assert_eq!(
            panel.focused_file(),
            None,
            "a hidden panel has no file in focus"
        );
        panel.set_shown(true);
        assert_eq!(panel.focused_file().as_deref(), Some("src/b.rs"));

        // A slow refresh finishing after a newer one started is dropped.
        let stale = panel.begin();
        let current = panel.begin();
        panel.show(stale, Ok(DiffOutcome::NotRepo));
        assert_eq!(panel.visible_state().0, "diff");
        panel.show(current, Ok(DiffOutcome::NotRepo));
        assert_eq!(panel.visible_state().0, "status");
        assert_eq!(panel.focused_file(), None, "no diff, no file in focus");
    }
}
