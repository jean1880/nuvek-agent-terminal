//! The chat-first shell: thread pages (a [`ChatView`] over a [`ChatSession`]) inside the hidden
//! tab view, the thread sidebar, the terminal drawer, and the 2.x features re-homed onto them.
//!
//! A thread page is an ordinary [`TabState`] with `chat: Some(..)`, so the registry, the diff
//! panel, checkpoints, worktrees and attention keep working through one code path. Its
//! `terminal` is the drawer's shell, spawned the first time the drawer opens.
//!
//! Re-entrancy: a session may call its sink (and so [`AgentTerminalWindow::on_thread_envelope`])
//! from inside any call into it, so no `tabs` borrow is ever held across a call into a session
//! or a view.

use std::collections::HashMap;
use std::rc::Rc;

mod delegation;
pub(super) mod message_search;

use agent_core::adapter::{Adapter, Control, Driver, Mode, OpenSession};
use agent_core::catalog::{model_notice, ModelNotice};
use agent_core::event::{BackgroundTask, Decision, Envelope, Event, ItemKind};
use agent_kit::store::{pending_prompt_key, Store};
use agent_kit::store_writer::{Shutdown, StoreHandle, StoreWriter, WORKER_FLUSH_WAIT};

use super::diffs::ThreadDiffs;
use super::*;
use crate::account_status::AccountStatus;
use crate::agent_proc::AgentEnv;
use crate::availability::{
    classify, probe_targets, unavailable_banner, AgentAvailability, Availability,
};
use crate::chat::session::ContinueOutcome;
use crate::chat::session::{
    build_handoff, retired_notice, AgentLaunch, Approval, ChatSession, RetiredModel,
};
use crate::chat::view::model::{reset_clock, reset_epoch};
use crate::chat::view::usage::UsageIndicator;
use crate::chat::view::{ChatView, Replayed, ViewAction};
use crate::chat::{ChatBackend, EnvelopeSink, SessionStatus};
use crate::config::{profile_driver, Profile};
use crate::model_catalog::{retirement_banner, ModelCatalog};
use crate::window::sidebar_model::{
    badge_for, badge_text, busy_reason, continue_label, display_title, fold_groups,
    forbids_unasked_edits, held_finish_due, is_busy, limit_over, needs_attention, parse_driver,
    react, redraw_for, relative_time, resume_as, row_tooltip, safe_handoff_target,
    sidebar_sections, stop_heading, stored_model, thread_title, turn_finishes_thread, Attention,
    Badge, ChildAsks, FolderGroup, OpenState, Redraw, ResumeAs, RowKey, SidebarModel, SidebarRow,
    SidebarSections,
};
use crate::window::sidebar_model::{
    empty_sidebar_text, image_title, limit_wait_text, reopen_offer, row_tags, sessions_added_toast,
    shown_chips, tags_text, thread_activity, with_tag_term, SearchQuery, ThreadActivity,
};
use agent_core::limit_wait::{LimitRecord, LimitWait, Step, Window as LimitWindow};

/// Removes every row of `list`, and only rows: an open thread menu is also the list's child, and
/// `remove` refuses it, so walking `first_child` would never end.
fn clear_rows(list: &gtk4::ListBox) {
    while let Some(row) = list.row_at_index(0) {
        list.remove(&row);
    }
}

/// An agent's quota windows as a usage-limit wait reads them, keyed by group and label.
fn limit_windows(windows: &[agent_core::event::QuotaWindow]) -> Vec<LimitWindow> {
    windows
        .iter()
        .map(|w| LimitWindow {
            key: format!("{}\u{1f}{}", w.group.as_deref().unwrap_or(""), w.label),
            used: w.used,
            resets_at: w.resets_at.as_deref().and_then(reset_epoch),
        })
        .collect()
}

/// Whose usage limit a thread's events on `driver` come from: the agent, on the model server its
/// running process was launched on ([`ChatSession::launched_server`]), never the server the live
/// configuration now gives its profile. No session yet: the vendor's.
fn limit_source(
    driver: Driver,
    session: Option<&ChatSession>,
) -> agent_core::limit_wait::AgentSource {
    agent_core::limit_wait::AgentSource {
        driver,
        server: session.and_then(ChatSession::launched_server),
    }
}

/// When the limit a refusal reports resets (epoch seconds), when it says: only a rate limit
/// names a time.
fn limit_reset_of(event: &Event) -> Option<i64> {
    match event {
        Event::RateLimited { resets_at, .. } => resets_at.as_deref().and_then(reset_epoch),
        _ => None,
    }
}

/// The store key holding each window's layout and the legacy merged open-thread list.
const OPEN_THREADS_KEY: &str = "open_threads";

/// A successful load still waits for the scan's answer; a failed load drops a parked switch.
fn keep_pending_switch(read_ok: bool, own: &Availability) -> bool {
    read_ok && matches!(own, Availability::Detecting)
}

/// How an in-place agent switch reaches a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SwitchRoute {
    /// Its session switches itself (a stopped or suspended one too: it restarts on the new one).
    Live,
    /// Kept in `pending_switch` until the session starting on the thread's own agent, or the
    /// build in flight, settles; applied then.
    Park,
    /// No session will start on the thread's own agent: the thread moves to the new one now.
    Rebind,
}

/// [`SwitchRoute`] for a thread with or without a session, its page `building` or not, and its
/// own agent `own`. A build in flight read the thread for its old agent, so a rebind waits for
/// it (the build applies the parked switch when it finds the agent unavailable).
pub(super) fn switch_route(has_session: bool, building: bool, own: &Availability) -> SwitchRoute {
    match (has_session, own) {
        (true, _) => SwitchRoute::Live,
        (false, Availability::Detecting) => SwitchRoute::Park,
        (false, _) if building => SwitchRoute::Park,
        (false, _) => SwitchRoute::Rebind,
    }
}

/// Moves `thread`, which no session runs, from `from` to `target` in the store, in one
/// transaction: a new provider thread for `target` with no native session and `model` (else the
/// agent's default), made active, then the thread's budgeted, redacted handoff
/// ([`build_handoff`]) and its notice ([`crate::chat::session::switched_handoff_events`]), for
/// the new agent's session to re-arm. Another agent's native id or model is never carried.
/// Returns the handoff (carrying nothing for a thread with no messages).
fn rebind_thread(
    store: &Store,
    thread: &str,
    from: Driver,
    target: Driver,
    model: Option<&str>,
) -> agent_kit::store::Result<crate::chat::session::Handoff> {
    let messages = store.transcript_messages(thread)?;
    let handoff = build_handoff(&messages, &format!("{} thread {thread}", from.info().label));
    store.atomically(|s| {
        let pt = s.add_provider_thread(thread, target.info().key, model.unwrap_or("default"))?;
        s.set_active_provider_thread(thread, &pt)?;
        s.set_thread_profile(thread, None)?;
        for env in crate::chat::session::switched_handoff_events(&handoff, target) {
            s.append_event(thread, Some(&pt), &env)?;
        }
        Ok(())
    })?;
    Ok(handoff)
}

fn scan_is_current(generation: u64) -> bool {
    SCAN_GENERATION.with(|current| generation == current.get())
}

#[cfg(test)]
pub(super) fn scan_generation_for_test() -> u64 {
    SCAN_GENERATION.with(std::cell::Cell::get)
}

/// Resolve weak owners and discard expired entries rather than retaining a dead window.
fn registry_owner<W, O>(
    registry: &mut HashMap<String, W>,
    thread: &str,
    upgrade: impl FnOnce(&W) -> Option<O>,
) -> Option<O> {
    let owner = registry.get(thread).and_then(upgrade);
    if owner.is_none() {
        registry.remove(thread);
    }
    owner
}

/// A thread's saved prompts, read from the settings at every look (so a hand edit of the file
/// applies at once), and its diff panel's focused file.
struct ThreadPrompts {
    thread: String,
}

impl crate::chat::PromptSource for ThreadPrompts {
    fn saved_prompts(
        &self,
        dir: Option<&std::path::Path>,
    ) -> Vec<agent_core::saved_prompts::SavedPrompt> {
        let config = SharedConfig::default();
        let config = config.borrow();
        agent_core::saved_prompts::offered(
            &config.saved_prompts,
            agent_core::commands::builtins(),
            dir,
            crate::utils::expand_tilde,
        )
        .into_iter()
        .cloned()
        .collect()
    }

    fn focused_file(&self) -> Option<String> {
        thread_owner(&self.thread)?
            .imp()
            .with_thread_tab(&self.thread, |tab| tab.diff_panel.focused_file())
            .flatten()
    }
}

/// Every image of a thread and its workers, read from the store.
struct ThreadImageSource {
    thread: String,
}

impl crate::chat::ImageSource for ThreadImageSource {
    fn read(&self) -> crate::chat::ImagesRead {
        let thread = self.thread.clone();
        std::boxed::Box::pin(async move {
            match store_job(move |s| s.thread_images(&thread)).await {
                Some(Ok(images)) => Ok(images),
                Some(Err(e)) => {
                    warn!("Cannot read a thread's images: {e}");
                    Err("the thread store could not be read".to_owned())
                }
                None => Err("the thread store did not answer".to_owned()),
            }
        })
    }

    fn around(
        &self,
        place: &agent_kit::store::ImagePlace,
        run: Option<&agent_kit::store::ImageRun>,
    ) -> crate::chat::AroundRead {
        let (place, run) = (place.clone(), run.cloned());
        std::boxed::Box::pin(async move {
            match store_job(move |s| s.events_around(&place, run.as_ref())).await {
                Some(Ok(events)) => Ok(events),
                Some(Err(e)) => {
                    warn!("Cannot read the conversation around an image: {e}");
                    Err("the thread store could not be read".to_owned())
                }
                None => Err("the thread store did not answer".to_owned()),
            }
        })
    }
}

pub(super) fn thread_owner(thread: &str) -> Option<super::super::AgentTerminalWindow> {
    OPEN_THREADS.with(|registry| {
        registry_owner(&mut registry.borrow_mut(), thread, |weak| {
            weak.upgrade()
                .filter(|window| window.imp().page_of_thread(thread).is_some())
        })
    })
}

pub(super) fn save_pending_prompt(
    store: &Store,
    thread: &str,
    prompt: &str,
) -> agent_kit::store::Result<()> {
    store.set_pending_prompt(thread, prompt)
}

#[derive(Default)]
struct LatestLayout {
    pending: Option<String>,
    queued: bool,
}

impl LatestLayout {
    fn offer(&mut self, value: String) -> bool {
        self.pending = Some(value);
        !std::mem::replace(&mut self.queued, true)
    }

    fn take(&mut self) -> Option<String> {
        self.queued = false;
        self.pending.take()
    }
}

type LayoutWrites = std::sync::Arc<std::sync::Mutex<LatestLayout>>;

struct LayoutTicket {
    writes: LayoutWrites,
    captured: bool,
}

impl Drop for LayoutTicket {
    fn drop(&mut self) {
        if !self.captured {
            // A rejected enqueue or failed batch can discard the placeholder before it runs.
            self.writes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .queued = false;
        }
    }
}

fn write_latest_layout(writes: &LayoutWrites, store: &Store) -> agent_kit::store::Result<()> {
    let value = writes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(value) = value {
        store.set_meta(OPEN_THREADS_KEY, &value)?;
    }
    Ok(())
}

/// The queued placeholder captures the newest value on the writer, so a close barrier always
/// includes it. No main-loop completion callback or blocking waiter submits a later snapshot.
fn queue_open_layout(
    writer: &StoreWriter,
    writes: &LayoutWrites,
    value: String,
) -> agent_kit::store::Result<()> {
    if !writes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .offer(value)
    {
        return Ok(());
    }
    let mut ticket = LayoutTicket {
        writes: writes.clone(),
        captured: false,
    };
    writer.write("record the open threads", None, move |store| {
        ticket.captured = true;
        write_latest_layout(&ticket.writes, store)
    })
}

fn window_layout(
    closing: bool,
    any_live_window: bool,
    open: Vec<String>,
    selected: Option<String>,
) -> Option<serde_json::Value> {
    // An individual close leaves only surviving windows in the reopen list. At quit, retain
    // every remaining window's layout while its pages still exist, even though all are closing.
    // This includes a previously closed window still waiting for its agents when the last closes.
    (!closing || !any_live_window).then(|| serde_json::json!({"open": open, "selected": selected}))
}

/// Shows only the selected page's content. `AdwTabView` merely unmaps an unselected page, and
/// GTK still restyles unmapped widgets on every window-wide change (focus in and out, a monitor
/// or scale change while resizing); invisible ones it skips. Profiled on a resize: 74% of the
/// main thread restyling every open thread's widgets. Measured on focus changes with 8 threads:
/// 35 ms a frame, 16 ms with the hidden ones invisible (`idle_cost_of_open_threads`).
///
/// An invisible page also measures nothing, so the window's minimum size is the shown page's,
/// not the largest of every open page's.
fn show_only_selected(view: &adw::TabView) {
    let selected = view.selected_page();
    for i in 0..view.n_pages() {
        let page = view.nth_page(i);
        page.child().set_visible(selected.as_ref() == Some(&page));
    }
}

/// Each page's focused widget when it was last left, for [`wire_page_visibility`].
type LastFocus = Rc<RefCell<Vec<(glib::WeakRef<adw::TabPage>, glib::WeakRef<gtk4::Widget>)>>>;

/// Whether `widget` is `page`'s content or inside it.
fn in_page(widget: &gtk4::Widget, page: &adw::TabPage) -> bool {
    let child = page.child();
    widget == &child || widget.is_ancestor(&child)
}

/// Keeps only the selected page visible ([`show_only_selected`]): on selection, and on a page
/// attached (new, or dragged in from another window, hidden there as an unselected page).
///
/// It also does what `AdwTabView` does for focus, which a hidden page defeats. `AdwTabView`
/// moves focus into a newly selected page before it notifies the selection, while that page is
/// still invisible, so the move fails; hiding the page left then drops its focus, and GTK moves
/// it to the window's first focusable widget (a header button, the sidebar). So when focus was
/// in the page left, it is remembered for that page, and the page shown gets back the widget it
/// last had (or its first focusable one) once laid out. A page that refocuses itself on show (a
/// thread's composer) is left alone, as is focus outside the pages (the sidebar a page was
/// picked from).
fn wire_page_visibility(tab_view: &adw::TabView) {
    tab_view.connect_page_attached(|view, _, _| show_only_selected(view));
    let memory = LastFocus::default();
    tab_view.connect_selected_page_notify(move |view| {
        let selected = view.selected_page();
        let before = view.root().and_then(|root| root.focus());
        let left = before.as_ref().and_then(|focus| {
            (0..view.n_pages())
                .map(|i| view.nth_page(i))
                .find(|page| Some(page) != selected.as_ref() && in_page(focus, page))
        });
        {
            let mut memory = memory.borrow_mut();
            memory.retain(|(page, _)| page.upgrade().is_some());
            if let (Some(page), Some(focus)) = (&left, &before) {
                memory.retain(|(p, _)| p.upgrade().as_ref() != Some(page));
                memory.push((page.downgrade(), focus.downgrade()));
            }
        }
        show_only_selected(view);
        let (Some(page), Some(_)) = (selected, left) else {
            return;
        };
        let target = memory
            .borrow()
            .iter()
            .find(|(p, _)| p.upgrade().as_ref() == Some(&page))
            .and_then(|(_, w)| w.upgrade())
            .filter(|w| in_page(w, &page));
        let page = page.downgrade();
        // After the page's first layout: the focus chain skips widgets with no allocation.
        glib::idle_add_local_once(move || {
            let Some(page) = page.upgrade() else {
                return;
            };
            let child = page.child();
            if !child.is_mapped() {
                return;
            }
            let focus = child.root().and_then(|root| root.focus());
            if focus.is_some_and(|f| in_page(&f, &page)) {
                return;
            }
            if !target.is_some_and(|w| w.grab_focus()) {
                child.child_focus(gtk4::DirectionType::TabForward);
            }
        });
    });
}

/// Both shapes are written so an older build can still reopen every thread.
fn saved_open_threads(
    windows: &[serde_json::Value],
    selected: Option<String>,
) -> serde_json::Value {
    let mut open = Vec::new();
    for window in windows {
        if let Some(ids) = window["open"].as_array() {
            for id in ids {
                if id.is_string() && !open.contains(id) {
                    open.push(id.clone());
                }
            }
        }
    }
    let selected = selected.filter(|id| open.iter().any(|v| v.as_str() == Some(id)));
    serde_json::json!({"windows": windows, "open": open, "selected": selected})
}
/// Most events replayed into a thread's view when it opens.
const REPLAY_LIMIT: usize = 50_000;
/// How often the account/usage indicator refreshes while the window is focused.
const ACCOUNT_REFRESH: std::time::Duration = std::time::Duration::from_secs(600);
/// At or below this window width the sidebar is overlaid on the thread rather than beside it.
/// Drive it from the allocated window width: `AdwApplicationWindow` breakpoints do not reliably
/// re-evaluate after a live Broadway/native resize, which can otherwise leave both panes side by
/// side and push the thread out of view.
pub(super) const SIDEBAR_COLLAPSE_SP: f64 = 720.0;

/// The "stop and switch?" question: its heading and body, for a thread titled `title` moving to
/// `driver` while work would be cut short.
pub(super) fn switch_warning(title: &str, driver: Driver) -> (String, String) {
    let agent = driver.info().label;
    let subject = thread_subject(title);
    (
        format!("Stop the Running Work and Switch to {agent}?"),
        format!(
            "{subject} is working, waiting for you, or has sub-agents running. Switching to \
             {agent} stops the agent and every sub-agent of this thread before they finish; \
             other threads are not touched. Edits already made stay on disk."
        ),
    )
}

/// What closing a thread page would lose (the row's X, archive, the window): its running work
/// ([`ChatTab::busy`]), its unsent draft, or both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CloseReasons {
    pub(super) busy: bool,
    pub(super) draft: bool,
}

/// Why closing a thread must ask first; `None` when nothing would be lost. A draft is its own
/// reason, beside `busy`, which stays about work alone (idle suspension reads it).
pub(super) fn close_reasons(busy: bool, draft: bool) -> Option<CloseReasons> {
    (busy || draft).then_some(CloseReasons { busy, draft })
}

/// Whether a thread has a message the user wrote that no agent got: the composer's draft, or
/// messages held for a switch (`held`), which an empty composer does not show.
fn unsent_message(draft: bool, held: bool) -> bool {
    draft || held
}

/// `“title”`, or "This thread" for an untitled one.
fn thread_subject(title: &str) -> String {
    if title.is_empty() {
        "This thread".to_owned()
    } else {
        format!("“{title}”")
    }
}

/// The question before closing (or archiving) one thread: its heading, body and the label of the
/// destructive answer.
pub(super) fn close_question(title: &str, reasons: CloseReasons) -> (String, String, &'static str) {
    let subject = thread_subject(title);
    match (reasons.busy, reasons.draft) {
        (true, true) => (
            "Stop the Running Turn and Close?".to_owned(),
            format!(
                "{subject} is working or waiting for you, and has an unsent message. Closing it \
                 stops the agent, and any sub-agents, before it finishes, and discards the \
                 message. Edits already made stay on disk."
            ),
            "Stop and Close",
        ),
        (true, false) => (
            "Stop the Running Turn and Close?".to_owned(),
            format!(
                "{subject} is working or waiting for you. Closing it stops the agent, and any \
                 sub-agents, before it finishes. Edits already made stay on disk."
            ),
            "Stop and Close",
        ),
        (false, _) => (
            "Discard the Unsent Message?".to_owned(),
            format!("{subject} has an unsent message. Closing the thread discards it."),
            "Discard and Close",
        ),
    }
}

/// The window-close question for the threads that would lose something, as (title, reasons):
/// its heading, body and the label of the destructive answer. `None` when the list is empty.
pub(super) fn window_close_question(
    threads: &[(String, CloseReasons)],
) -> Option<(String, String, &'static str)> {
    if threads.is_empty() {
        return None;
    }
    let busy = threads.iter().filter(|(_, r)| r.busy).count();
    let lines = threads
        .iter()
        .map(|(title, r)| {
            let title = display_title(title);
            if r.draft {
                format!("• {title} has an unsent message")
            } else {
                format!("• {title}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    Some(if busy > 0 {
        (
            stop_heading(busy),
            format!(
                "Closing stops the agent, and any sub-agents, before they finish, and discards \
                 unsent messages:\n\n{lines}\n\nEdits already made stay on disk."
            ),
            "Stop and Close",
        )
    } else {
        (
            if threads.len() == 1 {
                "Discard the Unsent Message?".to_owned()
            } else {
                "Discard the Unsent Messages?".to_owned()
            },
            format!("Closing discards what has not been sent:\n\n{lines}"),
            "Discard and Close",
        )
    })
}

/// What a discarded blank thread is recreated from (its toast's Undo), fixed when it was
/// discarded: its agent, folder, profile, worktree, model, effort and mode (never dangerous
/// permissive mode, which ends with its agent).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct DiscardedThread {
    driver: Driver,
    dir: String,
    profile_id: Option<String>,
    worktree: Option<crate::worktree::WorktreeInfo>,
    model: Option<String>,
    effort: Option<String>,
    mode: Option<Mode>,
}

impl DiscardedThread {
    /// The thread to create again: the same folder (refused if it is gone, never replaced) and
    /// the same choices, through the ordinary creation path.
    pub(super) fn new_thread(&self) -> NewThread {
        NewThread {
            dir: Some(self.dir.clone()),
            model: self.model.clone(),
            effort: self.effort.clone(),
            mode: self.mode.map(Mode::session_safe),
            profile_id: self.profile_id.clone(),
            worktree: self.worktree.clone(),
            ..NewThread::new(self.driver)
        }
    }
}

/// What a blank thread was stored with, read in the job that deletes it.
#[derive(Debug, Clone, Default)]
pub(super) struct StoredChoices {
    pub(super) model: Option<String>,
    pub(super) attributes: agent_kit::store::ThreadAttributes,
    pub(super) mode: Option<Mode>,
}

impl DiscardedThread {
    /// Fills in from the store what the page could not say. `live`: the page had a session, so
    /// its model is the session's (`None` meaning the agent's own) and is kept. Without one the
    /// model is the stored one, and a profile, worktree or mode the page does not know yet (it
    /// closed before it was built) is the stored one too.
    pub(super) fn with_stored(mut self, stored: StoredChoices, live: bool) -> Self {
        if live {
            return self;
        }
        self.model = stored_model(stored.model.as_deref());
        self.profile_id = self.profile_id.or(stored.attributes.profile_id);
        self.worktree = self.worktree.or(stored.attributes.worktree);
        self.mode = self.mode.or(stored.mode).map(Mode::session_safe);
        self
    }
}

/// The [`DiscardedThread`] a blank thread page leaves: what its session runs with, else what
/// the page knows; `true` with it when it had a session. What the page cannot say is read from
/// the store as the thread is deleted ([`DiscardedThread::with_stored`]).
fn discarded_thread(tab: &TabState, chat: &ChatTab) -> (DiscardedThread, bool) {
    let session = chat.slot.get();
    let spec = DiscardedThread {
        driver: chat.driver,
        dir: tab.dir.clone(),
        profile_id: chat.profile_id.clone(),
        worktree: tab.worktree.clone(),
        model: session.as_ref().and_then(|s| s.selected_model()),
        effort: session
            .as_ref()
            .map_or_else(|| chat.pending_effort.clone(), |s| s.selected_effort()),
        mode: session
            .as_ref()
            .map(|s| s.wanted_mode())
            .or(chat.chosen_mode)
            .map(Mode::session_safe),
    };
    (spec, session.is_some())
}

/// What the user is told once a store write behind a thread action has answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum WriteNotice {
    /// A toast; `undo` offers the action's Undo.
    Toast { text: String, undo: bool },
    /// A dialog: the write did not land.
    Failure { heading: &'static str, body: String },
}

/// The error text of a store write that did not answer in time.
const STORE_LATE: &str = "the thread store did not answer in time (it may still be saved)";

/// The notice for an archive (`archived`) or its undo, once written. `stopped`: archiving closed
/// the thread mid-turn, which Undo cannot resume, so the toast says so (and Undo only brings the
/// thread back into the list).
pub(super) fn archive_notice(
    archived: bool,
    stopped: bool,
    outcome: Option<Result<(), String>>,
) -> WriteNotice {
    match (outcome, archived) {
        (Some(Ok(())), true) => WriteNotice::Toast {
            text: if stopped {
                "Archived; its running turn was stopped".to_owned()
            } else {
                "Thread archived".to_owned()
            },
            undo: true,
        },
        (Some(Ok(())), false) => WriteNotice::Toast {
            text: "Thread restored".to_owned(),
            undo: false,
        },
        (failed, archived) => {
            let error = failed
                .and_then(Result::err)
                .unwrap_or_else(|| STORE_LATE.to_owned());
            WriteNotice::Failure {
                heading: if archived {
                    "Could Not Archive the Thread"
                } else {
                    "Could Not Restore the Thread"
                },
                body: match (archived, stopped) {
                    (true, true) => format!(
                        "The agent was stopped, but the thread could not be archived: {error}"
                    ),
                    (true, false) => format!("The thread could not be archived: {error}"),
                    (false, _) => format!("The thread could not be restored: {error}"),
                },
            }
        }
    }
}

/// The notice for a delete, once written. `stopped`: the thread's page was open, so its agent
/// was stopped before the write, whatever became of it.
pub(super) fn delete_notice(stopped: bool, outcome: Option<Result<(), String>>) -> WriteNotice {
    match outcome {
        Some(Ok(())) => WriteNotice::Toast {
            text: "Thread deleted".to_owned(),
            undo: false,
        },
        failed => {
            let error = failed
                .and_then(Result::err)
                .unwrap_or_else(|| STORE_LATE.to_owned());
            WriteNotice::Failure {
                heading: "Could Not Delete the Thread",
                body: if stopped {
                    format!("The agent was stopped, but the thread could not be deleted: {error}")
                } else {
                    format!("The thread could not be deleted: {error}")
                },
            }
        }
    }
}

/// The folder a thread's sidebar row groups under, and whether it is on another machine: a
/// remote thread's `alias:/path`, a local one's folder. A stored `ssh://` value that cannot be
/// read is shown as stored, still as remote: it is never taken for a local folder.
pub(super) fn thread_folder_label(cwd: &str) -> (String, bool) {
    match agent_core::remote::ThreadFolder::parse(cwd) {
        Ok(agent_core::remote::ThreadFolder::Remote(folder)) => (folder.title(), true),
        Ok(agent_core::remote::ThreadFolder::Local(dir)) => (dir, false),
        Err(_) => (cwd.to_owned(), true),
    }
}

/// What a thread with no session yet says of itself: its agent's own capabilities, less what
/// another machine takes away when `remote` (Codex's images: [`agent_core::remote::takes_images`]).
pub(super) fn unstarted_status(
    driver: Driver,
    model: Option<String>,
    mode: Mode,
    remote: bool,
) -> SessionStatus {
    let mut capabilities = agent_core::caps::Capabilities::of(driver);
    let images_refused = remote
        .then(|| agent_core::remote::takes_images(driver).err())
        .flatten();
    if images_refused.is_some() {
        capabilities.image_input = false;
    }
    SessionStatus {
        driver,
        model,
        pending_model: None,
        effort: None,
        mode,
        running_turn: false,
        alive: false,
        capabilities,
        commands: Default::default(),
        images_refused,
        remote,
    }
}

/// The desktop notification id for a thread waiting on an approval or a question.
fn approval_notification_id(thread: &str) -> String {
    format!("approval-{thread}")
}

/// The desktop notification id for a thread whose turn finished (one per thread, so two
/// threads finishing never collapse into a notification that opens only the last).
fn turn_notification_id(thread: &str) -> String {
    format!("turn-{thread}")
}

/// Every window's thread pages as the Running Agents window lists them.
pub(in crate::window) fn all_agent_roots() -> Vec<super::super::agents_model::Root> {
    delegation::every_window()
        .iter()
        .flat_map(|window| window.imp().agent_roots())
        .collect()
}

/// Whether the idle sweep stops a thread's agent now: suspension on (`minutes` > 0), the
/// thread out of sight, nothing holding it ([`ChatTab::holds_suspension`]), and unseen and
/// unheard from for at least `minutes`. The session still has the last word
/// ([`ChatSession::suspend_if_idle`]).
fn suspension_due(minutes: u32, idle: std::time::Duration, shown: bool, held: bool) -> bool {
    minutes > 0
        && !shown
        && !held
        && idle >= std::time::Duration::from_secs(u64::from(minutes) * 60)
}

impl ChatTab {
    pub(super) fn answer_preparing(&self) -> bool {
        self.building
            || self.starting
            || self.rebinding
            || self.slot.get().is_some_and(|s| s.lifecycle().starting)
    }

    pub(super) fn answer_source_blocked(&self) -> bool {
        self.holds_suspension()
    }
    /// Whether closing this thread would cut work short. The one place the close question
    /// (the row's X, archive, the window) decides; extend it for background work.
    pub(super) fn busy(&self) -> bool {
        is_busy(
            self.running,
            self.background_work(false),
            self.waiting_on_user(),
        ) || crate::delegation::supervisor().is_some_and(|s| s.root_busy(&self.thread))
    }

    /// Whether anything this thread's agent started still runs behind its turn: background
    /// tasks, provider sub-agents (Codex workers) or, as `delegated` says, delegated workers
    /// ([`Supervisor::root_busy`]).
    pub(super) fn background_work(&self, delegated: bool) -> bool {
        !self.background.is_empty() || self.workers_active > 0 || delegated
    }

    /// Whether the thread waits for the user: its own approval or question, or one a delegated
    /// sub-agent raised.
    pub(super) fn waiting_on_user(&self) -> bool {
        self.approval || self.child_asks.any()
    }

    /// What closing this thread's page would lose: its work ([`Self::busy`]) or its unsent
    /// draft, which includes messages held for a switch ([`ChatSession::has_unsent_held`]) or
    /// waiting on a remote retry (`pending_prompt`). `None`: nothing, so no question is asked.
    pub(super) fn closing_loses(&self) -> Option<CloseReasons> {
        close_reasons(
            self.busy(),
            unsent_message(
                self.view.as_ref().is_some_and(ChatView::has_draft)
                    || self.pending_prompt.is_some(),
                self.slot.get().is_some_and(|s| s.has_unsent_held()),
            ),
        )
    }
}

/// One chat thread page's state, beside its [`TabState`].
impl ChatTab {
    /// The profile the thread runs on now: the one its running process was launched on by a move
    /// that has not started yet, else the one it is bound to. What "this thread's" profile means
    /// to the picker, a pick, a restart's preparation and a fork, so a pick made while a move is
    /// still starting is judged against where the thread is going, not where it was.
    pub(super) fn running_profile_id(&self) -> Option<String> {
        self.slot
            .get()
            .and_then(|s| s.launched_profile())
            .or_else(|| self.profile_id.clone())
    }
}

pub(super) struct ChatTab {
    pub(super) thread: String,
    /// The newest top-level item the thread's agent started (a queued prompt aside): at a turn's
    /// end, its last, which its changes summary is shown after.
    turn_tail: Option<String>,
    /// The agent when the page was opened, until the session reports its own.
    pub(super) driver: Driver,
    pub(super) title: String,
    /// Holds the chat view once built (the page is built the first time it is shown).
    holder: gtk4::Box,
    pub(super) slot: Rc<SessionSlot>,
    pub(super) view: Option<ChatView>,
    building: bool,
    /// The drawer: the paned's end child, hidden until toggled.
    pub(super) drawer: gtk4::Box,
    drawer_paned: gtk4::Paned,
    drawer_started: bool,
    rate_banner: adw::Banner,
    /// Shown while [`Self::limit_wait`] runs: when the thread continues, and "Don't Continue".
    wait_banner: adw::Banner,
    /// The thread's agent hit its usage limit and the thread continues once it resets
    /// (`continue_after_limit`); `None` when it does not wait.
    limit_wait: Option<agent_core::limit_wait::LimitWait>,
    /// When a rate limit inside the running turn said the limit resets: the wait its failure
    /// starts uses it.
    limit_reset_seen: Option<i64>,
    /// Whether the usage limit stopped the thread, waiting or not; outlives each wait.
    limit: LimitRecord,
    /// Shown when the thread's model is no longer offered by its agent.
    model_banner: adw::Banner,
    /// Shown while the thread's agent is installed but no one is signed in to it.
    sign_in_banner: adw::Banner,
    running: bool,
    /// When the running turn started (stale once `running` is false).
    turn_since: Option<std::time::Instant>,
    /// Background work still going (sub-agents, background commands), as the agent last listed
    /// it. The thread is finished only when this is empty and no turn runs.
    background: Vec<BackgroundTask>,
    /// The last turn ended while background work still ran, so its finish (unread mark,
    /// notification) waits for that work: released by the next turn's end or, with no turn
    /// following, once the list empties (`release_held_finish`).
    finish_held: bool,
    pub(super) approval: bool,
    /// Provider sub-agents (Codex workers) the agent's registry lists as still active.
    workers_active: usize,
    /// What delegated sub-agents wait on the user for, shown on this thread as its own.
    child_asks: ChildAsks,
    rate_limited: bool,
    pub(super) unread: bool,
    /// Whether the thread's work ended on an error: the store's mark when the page was made, then
    /// kept live from its events; cleared by Dismiss Error.
    pub(super) error: agent_core::thread_error::ErrorMark,
    /// A "stop and close?" question is already on screen for this thread.
    pub(super) confirming_close: bool,
    /// A "stop and switch?" question is already on screen for this thread.
    confirming_switch: bool,
    /// The user message item awaiting its text, for the title of an untitled thread.
    title_item: Option<String>,
    /// The title stands for an image-only first message ("Image"): the first message with text
    /// replaces it.
    title_provisional: bool,
    /// Sent once the session exists (Continue In from a terminal page); also saved as redacted
    /// unsent metadata so closing during a build does not lose it.
    pending_prompt: Option<String>,
    /// Queued scheduled prompts waiting for this page's session to start.
    pub(super) pending_scheduled: Vec<super::schedules::PendingScheduled>,
    /// A message-search hit opened before the thread was built: the item its build brings into
    /// view once the history is replayed.
    pending_jump: Option<String>,
    /// A sub-agent asked for before the thread was built, opened by its build.
    pending_inspect: Option<String>,
    /// The thread was created carrying a handoff (fork, compact-by-handoff) its session has not
    /// started with yet. The handoff itself is stored with the thread and re-armed from history
    /// (`stored_handoff`); this only keeps an unstarted fork from looking blank.
    pending_handoff: bool,
    /// The profile the thread was opened with (its id), from its page's creation or its store
    /// read; honoured while that profile runs the thread's agent
    /// ([`crate::config::TerminalConfig::thread_profile`]).
    pub(super) profile_id: Option<String>,
    /// A handoff found stored and undelivered when the thread was built: re-armed (not seeded
    /// again) in whichever session starts first.
    stored_handoff: Option<crate::chat::session::Handoff>,
    /// The mode the user last chose in this thread, from its stored history: what its session
    /// starts from, before the agent's profile default.
    chosen_mode: Option<Mode>,
    /// The reasoning effort the session starts with, overriding the profile's default (a thread
    /// continued in another agent at a chosen effort).
    pending_effort: Option<String>,
    /// A switch (agent, model, effort) to apply once the session exists (the thread menu's
    /// "Switch this thread to" on a thread that is not built yet).
    pub(super) pending_switch: Option<(Driver, Option<String>, Option<String>)>,
    /// An in-place switch of a thread no session runs is being written (its new provider
    /// thread and handoff): no build starts, and no other switch is taken, until it lands.
    rebinding: bool,
    /// The banner is showing because the thread's agent is missing or off (not a rate limit).
    unavailable: bool,
    /// A session start is in flight for a view that was built without one (its agent was not
    /// Ready); stops a second availability change from starting it twice.
    starting: bool,
    /// The thread's pre-turn baselines and the source of its file-change cards' diffs.
    pub(super) diffs: Rc<ThreadDiffs>,
    /// When the thread was last shown, left or heard from: idle suspension counts from here.
    /// A cell, so the selection handlers stamp it under a shared borrow of the registry: a
    /// mutable one there can meet a borrow held up the stack, and panicking in a signal
    /// handler aborts the app.
    last_seen: std::cell::Cell<std::time::Instant>,
}

impl ChatTab {
    /// The thread no longer waits for its usage limit: its session may be woken by sub-agent
    /// news again.
    fn end_limit_wait(&mut self) {
        self.limit_wait = None;
        self.wait_banner.set_revealed(false);
        if let Some(session) = self.slot.get() {
            session.set_limit_wait(false);
        }
    }

    /// Says on the wait banner when the thread continues.
    fn show_limit_wait(&self, now: i64) {
        let Some(wait) = &self.limit_wait else {
            return;
        };
        let clock = wait.reset().and_then(|at| reset_clock(at, now));
        self.wait_banner
            .set_title(&limit_wait_text(self.driver, clock.as_deref()));
        self.wait_banner.set_revealed(true);
    }

    /// Whether stopping the agent to free its memory must wait: [`Self::busy`] (a turn,
    /// background work, a question, delegated workers), or anything about to happen (a build or
    /// start, a close or switch question on screen, something waiting to be sent or applied).
    fn holds_suspension(&self) -> bool {
        self.busy()
            || self.finish_held
            || self.building
            || self.starting
            || self.confirming_close
            || self.confirming_switch
            || self.pending_prompt.is_some()
            || self.pending_handoff
            || self.pending_switch.is_some()
            || self.rebinding
    }

    /// Whether a merge into the checkout this thread works in must wait for it: anything that
    /// holds suspension ([`Self::holds_suspension`]: work, a start, a prompt, handoff or switch
    /// waiting), or its session starting.
    pub(super) fn holds_merge(&self) -> bool {
        self.holds_suspension() || self.slot.get().is_some_and(|s| s.lifecycle().starting)
    }

    /// Where this thread's agent process is, for its sidebar row ([`thread_activity`]): the page
    /// being built or its session started count as starting.
    fn activity(&self) -> Option<ThreadActivity> {
        let life = self.slot.get().map(|s| s.lifecycle()).unwrap_or_default();
        thread_activity(
            self.building || self.starting,
            life.alive,
            life.starting,
            life.suspended,
        )
    }

    pub(super) fn reset_transfer_preparation(&mut self) {
        if self.view.is_none() {
            self.building = false;
        }
        if self.slot.get().is_none() {
            self.starting = false;
        }
    }

    /// Nothing on the page the user would miss: no title, nothing waiting to be sent or applied,
    /// no draft. The store has the last word ([`agent_kit::store::Store::delete_if_blank`]).
    pub(super) fn looks_blank(&self) -> bool {
        self.title.is_empty()
            && self.title_item.is_none()
            && self.pending_prompt.is_none()
            && !self.pending_handoff
            && self.pending_switch.is_none()
            && !self.rebinding
            && !self.view.as_ref().is_some_and(ChatView::has_draft)
    }
}

// ---------------------------------------------------------------------------------------------
// The backend the view is built with, before its session exists
// ---------------------------------------------------------------------------------------------

/// The view needs a backend at construction and the session needs the view's sink, so the view
/// gets this slot, which forwards to the session once it is set.
pub(super) struct SessionSlot {
    thread: Option<String>,
    switch_serial: Rc<std::cell::Cell<u64>>,
    start_attempt: std::cell::Cell<u64>,
    worker_subscriber: RefCell<Option<Rc<dyn crate::delegation::seam::WorkerSubscriber>>>,
    /// The diffs of each worker's latest runs, oldest first ([`delegation::keep_diffs`]).
    worker_diffs: RefCell<Vec<(agent_core::delegation::scope::Scope, Rc<ThreadDiffs>)>>,
    session: RefCell<Option<Rc<ChatSession>>>,
    /// The view, to tell the user when a prompt cannot go anywhere yet (the thread's agent is
    /// not Ready, so no session exists). Weak: the view owns this slot.
    view: RefCell<Option<glib::WeakRef<ChatView>>>,
    /// Counts what the session has said, so a view rebuilt from the store knows whether it said
    /// more while the store was being read.
    heard: std::cell::Cell<u64>,
    /// The thread's agent while no session runs it: moved by an in-place switch made before
    /// any session started ([`AgentTerminalWindow::rebind_unstarted`]).
    driver: std::cell::Cell<Driver>,
    model: Option<String>,
    mode: Mode,
    /// The thread's folder is on another machine: fixed for the slot's life, and said by its
    /// status before any session exists (no images for Codex there, no dangerous permissive
    /// mode, web links only).
    remote: bool,
}

impl SessionSlot {
    /// "Stop and Switch": the running turn is stopped as Stop stops it (sub-agents included), but
    /// the thread is not marked stopped by the user: its work goes on in the new agent, and its
    /// limit wait ends only once that agent is up.
    pub(super) fn stop_for_switch(&self) {
        self.switch_serial
            .set(self.switch_serial.get().wrapping_add(1));
        if let Some((supervisor, thread)) =
            crate::delegation::supervisor().zip(self.thread.as_deref())
        {
            supervisor.root_stop_for_switch(thread);
        }
        if let Some(s) = self.get() {
            s.interrupt_for_switch();
        }
    }
    pub(super) fn invalidate_pending_switch(&self) {
        self.switch_serial
            .set(self.switch_serial.get().wrapping_add(1));
    }
    pub(super) fn get(&self) -> Option<Rc<ChatSession>> {
        self.session.borrow().clone()
    }

    /// The session's sink to whichever view the thread has: none while the view is let go
    /// ([`AgentTerminalWindow::release_suspended_views`]), which the store makes good.
    fn show(&self, envelope: &Envelope) {
        self.heard.set(self.heard.get().wrapping_add(1));
        let view = self.view.borrow().as_ref().and_then(|v| v.upgrade());
        if let Some(view) = view {
            view.apply(envelope);
        }
    }

    /// Says `why` in the thread's view (shown, not stored): a choice it refused.
    fn notify_refusal(&self, why: &str) {
        let view = self.view.borrow().as_ref().and_then(|v| v.upgrade());
        if let Some(view) = view {
            view.apply(&Envelope::new(Event::Notice {
                text: why.to_owned(),
            }));
        }
    }

    pub(super) fn driver(&self) -> Driver {
        match self.get() {
            Some(s) => s.status().driver,
            None => self.driver.get(),
        }
    }

    /// A message to a thread on another machine with no session: the user's asking to try its
    /// start again ([`AgentTerminalWindow::retry_remote_with_message`], deferred until the view's
    /// handlers return), the message kept to be sent once the agent is up. One with images is
    /// not kept (the kept message is text), and the thread says so.
    fn retry_remote(&self, input: &crate::chat::PromptInput) {
        let Some(thread) = self.thread.clone() else {
            return;
        };
        let view = self.view.borrow().as_ref().and_then(|v| v.upgrade());
        let say = move |text: String| {
            if let Some(view) = &view {
                view.apply(&Envelope::new(Event::Notice { text }));
            }
        };
        let label = self.driver.get().info().label;
        if !input.images.is_empty() {
            say(format!(
                "{label} is not running on the other machine, so the message with images was \
                 not sent. Send a message without images to start it again."
            ));
            return;
        }
        let text = input.text.clone();
        glib::idle_add_local_once(move || {
            let outcome = thread_owner(&thread)
                .map(|obj| obj.imp().retry_remote_with_message(&thread, text.clone()));
            match outcome {
                Some(RetryRemote::Kept) => say(format!(
                    "Starting {label} on the other machine; the message is sent once it is up."
                )),
                Some(RetryRemote::Ready(session)) => {
                    deliver_slot_prompt(&thread, &session, &text);
                }
                Some(RetryRemote::Refused) | None => say(format!(
                    "{label} is not running on the other machine, so the message was not sent."
                )),
            }
        });
    }
}

/// What [`AgentTerminalWindow::retry_remote_with_message`] did with the message.
pub(super) enum RetryRemote {
    /// Kept to be sent once the remote agent is up (and started a retry if none was running).
    Kept,
    /// A session started meanwhile and is ready to take the message directly.
    Ready(Rc<ChatSession>),
    /// Could not retry (tab closed or not remote).
    Refused,
}

/// Sends `text` to `session`, deferring when a delegated worker holds the root turn.
fn deliver_slot_prompt(thread: &str, session: &ChatSession, text: &str) {
    let deferred = crate::delegation::supervisor().is_some_and(|supervisor| {
        matches!(
            supervisor.before_root_turn(thread),
            crate::delegation::supervisor::RootTurnGate::Deferred
        )
    });
    let input = crate::chat::PromptInput::text(text);
    if deferred {
        session.queue_input(&input);
    } else {
        session.send_input(&input);
    }
}

impl ChatBackend for SessionSlot {
    fn launch_source(&self) -> Option<String> {
        self.get().and_then(|s| s.launch_source())
    }
    fn worker_scope(
        &self,
        worker: &agent_core::delegation::WorkerId,
    ) -> Option<agent_core::delegation::scope::Scope> {
        crate::delegation::supervisor()?.worker_scope(self.thread.as_deref()?, worker)
    }
    fn worker_action(&self, action: crate::chat::WorkerAction) -> bool {
        delegation::worker_action(self, action)
    }
    fn worker_process(
        &self,
        worker: &agent_core::delegation::WorkerId,
    ) -> Option<agent_core::delegation::ProcessGeneration> {
        let (_, generation) = delegation::running_worker(self, worker)?;
        Some(generation)
    }
    fn worker_task_output(
        &self,
        worker: &agent_core::delegation::WorkerId,
        generation: agent_core::delegation::ProcessGeneration,
        task: &str,
        reply: crate::chat::ControlReply,
    ) -> bool {
        delegation::running_worker(self, worker)
            .filter(|(_, running)| *running == generation)
            .is_some_and(|(session, _)| session.read_task_output(task, reply))
    }
    fn worker_history(
        &self,
        scope: &agent_core::delegation::scope::Scope,
    ) -> Option<crate::chat::RunRead> {
        let scope = scope.clone();
        Some(std::boxed::Box::pin(async move {
            let read = move |s: &Store| crate::delegation::supervisor::run_events(s, &scope);
            match store_job(read).await {
                Some(Ok(events)) => Ok(events),
                Some(Err(e)) => {
                    warn!("Cannot read a worker's run: {e}");
                    Err("the thread store could not be read".to_owned())
                }
                None => Err("the thread store did not answer".to_owned()),
            }
        }))
    }
    fn worker_diff_source(
        &self,
        scope: &agent_core::delegation::scope::Scope,
    ) -> Option<Rc<dyn crate::chat::DiffSource>> {
        delegation::worker_diffs(self, scope)
            .map(|source| source as Rc<dyn crate::chat::DiffSource>)
    }
    fn send_prompt(&self, text: &str) {
        self.send_input(&crate::chat::PromptInput::text(text));
    }
    fn send_refusal(&self) -> Option<String> {
        // A thread on another machine with no session (its start failed, or is on its way)
        // takes a message: it starts the agent there again, and is sent once it is up.
        if self.remote && self.thread.is_some() {
            return None;
        }
        self.get().is_none().then(|| {
            format!(
                "{} is not running for this thread yet",
                self.driver.get().info().label
            )
        })
    }
    fn send_input(&self, input: &crate::chat::PromptInput) {
        match self.get() {
            Some(s) => {
                let deferred = self.thread.as_deref().is_some_and(|thread| {
                    crate::delegation::supervisor().is_some_and(|supervisor| {
                        matches!(
                            supervisor.before_root_turn(thread),
                            crate::delegation::supervisor::RootTurnGate::Deferred
                        )
                    })
                });
                if deferred {
                    s.queue_input(input);
                } else {
                    s.send_input(input);
                }
            }
            None => {
                if self.remote {
                    self.retry_remote(input);
                    return;
                }
                warn!("a prompt arrived before the thread's session started");
                let view = self.view.borrow().as_ref().and_then(|v| v.upgrade());
                if let Some(view) = view {
                    view.apply(&Envelope::new(Event::Error {
                        message: format!(
                            "{} is not running for this thread yet, so the message was not sent.",
                            self.driver.get().info().label
                        ),
                    }));
                }
            }
        }
    }
    fn queue_prompt(&self, text: &str) {
        self.queue_input(&crate::chat::PromptInput::text(text));
    }
    fn queue_input(&self, input: &crate::chat::PromptInput) {
        match self.get() {
            Some(s) => s.queue_input(input),
            None => self.send_input(input),
        }
    }
    fn steer_input(&self, input: &crate::chat::PromptInput) {
        self.queue_input(input);
    }
    fn interrupt(&self) {
        self.switch_serial
            .set(self.switch_serial.get().wrapping_add(1));
        if let Some((supervisor, thread)) =
            crate::delegation::supervisor().zip(self.thread.as_deref())
        {
            supervisor.root_stop(thread);
        }
        if let Some(s) = self.get() {
            s.interrupt();
        }
        // A stopped thread does not continue on its own after its usage limit: its wait ends now
        // (the session refuses the continuation until the user speaks again either way).
        if let Some((window, thread)) = self
            .thread
            .as_deref()
            .and_then(|thread| Some((thread_owner(thread)?, thread)))
        {
            window.imp().cancel_limit_wait(thread);
        }
    }
    fn respond_approval(&self, request: &str, decision: Decision) {
        if let Some(s) = self.get() {
            s.respond_approval(request, decision);
        }
    }
    fn respond_approval_with_rule(
        &self,
        request: &str,
        decision: Decision,
        custom_rule: Option<crate::always_allow::Rule>,
    ) {
        if let Some(s) = self.get() {
            s.respond_approval_with_rule(request, decision, custom_rule);
        }
    }
    fn answer_questions(&self, request: &str, answers: serde_json::Value) {
        if let Some(s) = self.get() {
            s.answer_questions(request, answers);
        }
    }
    fn respond_form(
        &self,
        request: &str,
        action: agent_core::form::FormAction,
        content: Option<serde_json::Value>,
    ) -> bool {
        self.get()
            .is_some_and(|s| s.respond_form(request, action, content))
    }
    fn switch(&self, driver: Driver, model: Option<String>, effort: Option<String>) {
        // Another agent ends this thread's running work and its sub-agents: its window asks
        // first. The same agent (another model or effort) never does.
        let window = self
            .thread
            .as_deref()
            .filter(|_| driver != self.status().driver)
            .and_then(|thread| Some((thread_owner(thread)?, thread.to_owned())));
        match window {
            Some((window, thread)) => window
                .imp()
                .switch_agent_confirmed(&thread, driver, model, effort, None),
            None => delegation::switch(self, driver, model, effort, None),
        }
    }
    fn switch_profile(
        &self,
        driver: Driver,
        profile: String,
        model: Option<String>,
        effort: Option<String>,
    ) {
        // A thread on another machine runs on no profile: a pick from another profile's group
        // is refused, never a new process on this machine's profile or model server.
        if self.remote {
            self.notify_refusal(REMOTE_KEEPS_AGENT);
            return;
        }
        let Some((window, thread)) = self
            .thread
            .as_deref()
            .and_then(|thread| Some((thread_owner(thread)?, thread.to_owned())))
        else {
            self.switch(driver, model, effort);
            return;
        };
        // The profile the thread would run `driver` on anyway: an ordinary switch.
        if window.imp().thread_profile(&thread, driver).id == profile {
            self.switch(driver, model, effort);
            return;
        }
        let label = switch_label(&SharedConfig::default().borrow(), &profile, driver);
        let target = crate::chat::session::SwitchTarget { profile, label };
        // A new process on another profile ends this one's work like an agent switch: its window
        // asks first when that would cut work short.
        window
            .imp()
            .switch_agent_confirmed(&thread, driver, model, effort, Some(target));
    }
    fn reload_session(&self) {
        // A thread on another machine reloads as its own session does (stop, then start its
        // agent there again, its machine checked first): never a switch through this machine's
        // launch.
        if self.remote {
            if let Some(s) = self.get() {
                crate::chat::ChatBackend::reload_session(&*s);
            }
            return;
        }
        if let Some(s) = self.get() {
            let status = s.status();
            s.rebind_stop();
            delegation::switch(self, status.driver, status.model, status.effort, None);
        }
    }
    fn set_mode(&self, mode: Mode) {
        if let Some(s) = self.get() {
            let next = agent_core::delegation::authority::ceiling(mode);
            if agent_core::delegation::authority::ceiling(s.effective_mode())
                .iter()
                .any(|task_mode| !next.contains(task_mode))
            {
                self.invalidate_pending_switch();
            }
            s.set_mode(mode);
        }
    }
    fn control(&self, control: Control) -> String {
        match self.get() {
            Some(s) => s.control(control),
            None => "ctl-unstarted".to_owned(),
        }
    }
    fn status(&self) -> SessionStatus {
        match self.get() {
            Some(s) => s.status(),
            None => unstarted_status(
                self.driver.get(),
                self.model.clone(),
                self.mode,
                self.remote,
            ),
        }
    }
    fn lifecycle(&self) -> crate::chat::Lifecycle {
        self.get().map(|s| s.lifecycle()).unwrap_or_default()
    }
    fn pop_queued_prompt(&self) -> Option<(String, String)> {
        self.get().and_then(|s| s.pop_queued_prompt())
    }
    fn pop_queued_input(&self) -> Option<(String, crate::chat::PromptInput)> {
        self.get().and_then(|s| s.pop_queued_input())
    }
}

// ---------------------------------------------------------------------------------------------
// App-wide state: the store and the resolved agent binaries
// ---------------------------------------------------------------------------------------------

/// Settings carried to a new thread. Bypass is always reduced to its safe mode.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct CarriedSettings {
    pub(super) model: Option<String>,
    pub(super) effort: Option<String>,
    pub(super) mode: Option<Mode>,
}

fn carried_settings(
    model: Option<String>,
    effort: Option<String>,
    mode: Option<Mode>,
) -> CarriedSettings {
    CarriedSettings {
        model,
        effort,
        mode: mode.map(Mode::session_safe),
    }
}

/// [`carried_settings`] with what the live thread did not say taken from its store: the provider
/// thread's model and the mode last chosen in its history.
pub(super) fn carried_with_stored(
    model: Option<String>,
    effort: Option<String>,
    mode: Option<Mode>,
    loaded: &LoadedThread,
) -> CarriedSettings {
    carried_settings(
        model.or_else(|| {
            loaded
                .provider
                .as_ref()
                .and_then(|p| stored_model(Some(&p.model)))
        }),
        effort,
        mode.or_else(|| crate::chat::session::chosen_mode(loaded.history.iter().map(|(_, e)| e))),
    )
}

/// A chat agent's binary and its profile's environment, resolved off the main thread.
#[derive(Debug, Clone, Default)]
pub(super) struct ResolvedAgent {
    /// `None`: not found by any probe (the command name is then tried as-is).
    pub(super) program: Option<String>,
    pub(super) env: Vec<(String, String)>,
    /// Binding a delegation credential must never silently fall back after an env-file error.
    pub(super) env_failed: bool,
}

thread_local! {
    static ANSWER_SOURCES: RefCell<std::collections::HashSet<String>> = RefCell::new(std::collections::HashSet::new());
    static STORE: RefCell<Option<Rc<Store>>> = const { RefCell::new(None) };
    /// Where the app's store lives, once it opened a file one. `None` (memory only, tests): there
    /// is nothing a second connection could open, so store jobs run in place.
    static STORE_PATH: RefCell<Option<std::path::PathBuf>> = const { RefCell::new(None) };
    /// The store writer, once a file store opened: every write of the app goes through it, and
    /// `STORE` is then only read. `None` (memory only, tests): writes run in place.
    static WRITER: RefCell<Option<StoreWriter>> = const { RefCell::new(None) };
    /// The search backfill's delayed start, until it fires.
    static SEARCH_BACKFILL_TIMER: RefCell<Option<glib::SourceId>> = const { RefCell::new(None) };
    /// The search backfill, once started: stopped before the writer shuts down.
    static SEARCH_BACKFILL: RefCell<Option<agent_kit::search_backfill::Backfill>> =
        const { RefCell::new(None) };
    /// Store write failures already shown to the user (the writer's count).
    static FAILURES_SHOWN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// What went wrong with the store itself (it could not be opened, or its writer could not
    /// start), until a window has said so.
    static WRITER_START_ERROR: RefCell<Option<StoreNotice>> = const { RefCell::new(None) };
    /// Keyed by (command, env file): a profile edit is a new key, so nothing goes stale.
    static RESOLVED: RefCell<HashMap<(String, Option<String>), ResolvedAgent>> =
        RefCell::new(HashMap::new());
    static OPEN_THREADS: RefCell<HashMap<String, glib::WeakRef<super::super::AgentTerminalWindow>>> = RefCell::new(HashMap::new());
    static OPEN_LAYOUT_WRITES: LayoutWrites = LayoutWrites::default();
    static SCAN_GENERATION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static CHAT_RESTORED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Threads whose page is closing for a delete or an archive: their detach discards nothing
    /// and offers no Undo ([`AgentTerminalWindow::close_row_without_discard`]).
    static NO_DISCARD: RefCell<std::collections::HashSet<String>> =
        RefCell::new(std::collections::HashSet::new());
    /// Threads whose page is closing for a Keep This One: their detach offers no removal of
    /// their worktree, since the Keep makes its own offer, which its Undo can take back
    /// ([`AgentTerminalWindow::close_row_for_keep`]).
    static NO_WORKTREE_OFFER: RefCell<std::collections::HashSet<String>> =
        RefCell::new(std::collections::HashSet::new());
    /// The last session's open threads, as `restore_open_threads` read them before any page
    /// opened, while the empty state offers to reopen them. `None` once reopened or when there
    /// is nothing to offer.
    static LAST_SESSION: RefCell<Option<LastSession>> = const { RefCell::new(None) };
}

/// A source identity, including a closed thread, cannot acquire a new session while a Keep
/// or its Undo reads and commits. Live sessions additionally reserve prompt delivery.
pub(super) struct AnswerSourceReservation {
    thread: String,
}
pub(super) fn reserve_answer_source(thread: &str) -> Option<AnswerSourceReservation> {
    ANSWER_SOURCES
        .with(|sources| sources.borrow_mut().insert(thread.to_owned()))
        .then(|| AnswerSourceReservation {
            thread: thread.to_owned(),
        })
}
pub(super) fn answer_source_reserved(thread: &str) -> bool {
    ANSWER_SOURCES.with(|sources| sources.borrow().contains(thread))
}
impl Drop for AnswerSourceReservation {
    fn drop(&mut self) {
        ANSWER_SOURCES.with(|sources| sources.borrow_mut().remove(&self.thread));
        if let Some(owner) = thread_owner(&self.thread).filter(|w| !w.imp().is_closing()) {
            if owner.imp().current_thread().as_deref() == Some(&self.thread) {
                if let Some(page) = owner.imp().page_of_thread(&self.thread) {
                    owner.imp().ensure_built(&page);
                }
            }
            owner.imp().start_pending_sessions();
        }
    }
}

/// The scan that may still link its sessions. Read on the writer too, so a scan waiting in its
/// queue is cancelled just like one still reading files.
static SESSION_SCAN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Starts a scan of the agents' own sessions: its generation. Any earlier scan is superseded.
fn begin_session_scan() -> u64 {
    SESSION_SCAN
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        .wrapping_add(1)
}

/// "Show Sessions Started Outside Agent Terminal" went off: no scan in flight may link.
fn cancel_session_scans() {
    SESSION_SCAN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the scan begun as `scan` may link its sessions now: the setting is still on
/// (`enabled`) and no newer scan or cancellation came since.
fn session_scan_wanted(scan: u64, enabled: bool) -> bool {
    enabled && SESSION_SCAN.load(std::sync::atomic::Ordering::Relaxed) == scan
}

/// The open-thread layout the last session left, and how many of its threads still exist.
struct LastSession {
    /// The stored layout ([`OPEN_THREADS_KEY`]), as read before this run recorded its own.
    saved: String,
    /// Its threads that still existed when it was read ([`restorable`]).
    count: usize,
}

/// How many threads of the stored layout `saved` could be reopened against the stored thread
/// ids `known` (archived and deleted ones drop out): what the empty state's offer counts.
fn last_session_count(saved: Option<&str>, known: &[String]) -> usize {
    saved
        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
        .map_or(0, |value| {
            restorable(&value, known, crate::config::SessionState::MAX_TABS).len()
        })
}

/// The app's one thread store, opened on first use. A store that cannot be opened falls back
/// to memory (threads then last for this run), and says so in the log.
pub(super) fn app_store() -> Rc<Store> {
    match try_app_store() {
        Ok(store) => store,
        // Unreachable in practice: `setup_shell` calls `try_app_store` first and puts a dialog up
        // when even the in-memory store cannot open, before anything else asks for it.
        Err(e) => {
            error!("SQLite is unusable: {e}");
            std::process::exit(70)
        }
    }
}

/// How long after start-up the image sweep waits, so it never competes with opening threads.
#[cfg_attr(test, allow(dead_code))]
const IMAGE_SWEEP_DELAY_S: u32 = 30;
/// How old an unreferenced image must be before the sweep removes it: one just pasted and not
/// yet sent (or one an agent showed a moment ago, its event still queued) is kept.
const IMAGE_SWEEP_GRACE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Removes stored images no thread refers to any more (older than [`IMAGE_SWEEP_GRACE`]), off
/// the main thread. Runs only against the file store (`STORE_PATH`): with none (the in-memory
/// fallback, demo threads, tests) it does nothing, and a failed read of the refs removes nothing.
pub(super) fn sweep_images() {
    if STORE_PATH.with(|p| p.borrow().is_none()) {
        return;
    }
    glib::spawn_future_local(async {
        let Some(Ok(referenced)) = store_job(|s| s.attachment_ids()).await else {
            warn!("The image sweep could not read which images are in use; nothing was removed");
            return;
        };
        let Some(blobs) = crate::attachments::blob_store() else {
            return;
        };
        match gtk4::gio::spawn_blocking(move || blobs.sweep(&referenced, IMAGE_SWEEP_GRACE)).await {
            Ok(Ok(report)) if report.removed > 0 => {
                info!(
                    removed = report.removed,
                    kept = report.kept,
                    "removed unused images"
                );
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => warn!("The image sweep failed: {e}"),
            Err(_) => warn!("The image sweep panicked"),
        }
    });
}

/// How long after start-up the store check waits: the window is up by then.
#[cfg_attr(test, allow(dead_code))]
const QUICK_CHECK_DELAY_S: u32 = 15;

/// Once a day, has SQLite check the file store, off the main thread.
#[cfg_attr(test, allow(dead_code))]
fn check_store_health() {
    let Some(path) = STORE_PATH.with(|p| p.borrow().clone()) else {
        return;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    // A late, missing or orphaned reply is harmless: it touches no view, only a global notice
    // and, through the handle, one meta row.
    glib::spawn_future_local(async move {
        let checked = path.clone();
        let outcome = off_main("the store check", move || {
            agent_kit::store::daily_quick_check(&checked, now).map_err(|e| e.to_string())
        })
        .await;
        match outcome {
            Ok(result) => finish_store_check(&app_handle(), &path, now, result),
            Err(e) => warn!("Could not check the thread store: {e}"),
        }
    });
}

/// Records that the check ran, and keeps a failed one for a window to say.
fn finish_store_check(
    store: &StoreHandle,
    path: &std::path::Path,
    now: u64,
    result: agent_kit::store::QuickCheck,
) {
    use agent_kit::store::QuickCheck;
    if result == QuickCheck::NotDue {
        return;
    }
    if let Err(e) = store.write("record the store check", None, move |s| {
        s.set_meta(agent_kit::store::LAST_QUICK_CHECK_KEY, &now.to_string())
    }) {
        warn!("Could not record the store check: {e}");
    }
    let QuickCheck::Damaged { found, backup } = result else {
        return;
    };
    error!("The thread store failed its check: {found}");
    let backup = backup.map_or_else(
        || "There is no intact backup of it.".to_owned(),
        |b| {
            format!(
                "The newest intact backup, taken before an upgrade and so without what came \
                 after, is {}.",
                b.display()
            )
        },
    );
    set_store_notice(StoreNotice {
        heading: Some("The Thread Store Is Damaged"),
        text: format!(
            "SQLite's check of {} failed: {found}.\n\nNothing was moved or deleted. {backup}",
            path.display()
        ),
    });
}

/// How long after start-up the search backfill waits, so it never competes with opening threads.
#[cfg_attr(test, allow(dead_code))]
const SEARCH_BACKFILL_DELAY_S: u32 = 10;

/// Indexes for search, on a thread of its own and through the store writer, every thread the
/// index has not taken yet (`agent_kit::search_backfill`). Only with a file store and its writer.
#[cfg_attr(test, allow(dead_code))]
fn start_search_backfill() {
    // It has fired: a once source removes itself, so there is nothing left to cancel.
    SEARCH_BACKFILL_TIMER.with(|t| t.borrow_mut().take());
    let Some(writer) = WRITER.with(|w| w.borrow().clone()) else {
        return;
    };
    match agent_kit::search_backfill::spawn(writer) {
        Ok(backfill) => SEARCH_BACKFILL.with(|b| *b.borrow_mut() = Some(backfill)),
        Err(e) => warn!("Could not start indexing threads for search: {e}"),
    }
}

/// How long quitting waits for the search backfill to finish the job it has queued.
const SEARCH_BACKFILL_STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Cancels the search backfill's delayed start and stops a running backfill, waiting for the
/// job it has queued: called before the writer shuts down, so it never queues a job the closed
/// writer would refuse.
fn stop_search_backfill() {
    if let Some(timer) = SEARCH_BACKFILL_TIMER.with(|t| t.borrow_mut().take()) {
        timer.remove();
    }
    if let Some(backfill) = SEARCH_BACKFILL.with(|b| b.borrow_mut().take()) {
        if !backfill.stop_and_wait(SEARCH_BACKFILL_STOP_WAIT) {
            warn!("shutdown: the search backfill did not stop in time");
        }
    }
}

/// [`app_store`], reporting the one failure it cannot recover from: no SQLite at all.
pub(super) fn try_app_store() -> Result<Rc<Store>, String> {
    if let Some(store) = STORE.with(|s| s.borrow().clone()) {
        return Ok(store);
    }
    let store = open_store()?;
    STORE.with(|s| *s.borrow_mut() = Some(store.clone()));
    Ok(store)
}

#[cfg(not(test))]
fn open_store() -> Result<Rc<Store>, String> {
    // Screenshots: demo threads in memory. Never the real store, and (being in memory) never the
    // agents' own sessions either: see `list_recent_sessions`.
    if crate::chat::view::demo::demo_threads_requested() {
        warn!("AGENT_TERMINAL_DEMO_THREADS is set: showing demo threads, nothing is saved");
        let store = in_memory_store()?;
        let home = env::var("HOME").unwrap_or_default();
        if let Err(e) = crate::chat::view::demo::seed_demo_threads(&store, &home) {
            error!("Could not seed the demo threads: {e}");
        }
        return Ok(store);
    }
    let path = agent_kit::store::default_path(
        env::var("XDG_STATE_HOME").ok().as_deref(),
        env::var("HOME").ok().as_deref(),
    );
    match path {
        Some(path) => {
            if let Some(store) = open_file_store(&path) {
                // The writer opens its own connection (the schema is already migrated, so this
                // is one quick open). If it cannot start, the app keeps saving the way it always
                // did, on this connection: losing every write would be worse. That is an error,
                // and the user is told (`take_store_failure`).
                match StoreWriter::spawn(&path) {
                    Ok(writer) => {
                        let _ = PANIC_WRITER.set(writer.clone());
                        WRITER.with(|w| *w.borrow_mut() = Some(writer));
                        let timer = glib::timeout_add_seconds_local_once(
                            SEARCH_BACKFILL_DELAY_S,
                            start_search_backfill,
                        );
                        SEARCH_BACKFILL_TIMER.with(|t| *t.borrow_mut() = Some(timer));
                    }
                    Err(e) => {
                        error!("Cannot start the store writer; saving on the main thread: {e}");
                        set_store_notice(StoreNotice {
                            heading: None,
                            text: format!(
                                "Threads are saved more slowly: the store writer could not \
                                 start ({e})"
                            ),
                        });
                    }
                }
                STORE_PATH.with(|p| *p.borrow_mut() = Some(path));
                // Only here, on the real store: a fallback or demo store knows no thread's
                // images, and sweeping against it would remove them all.
                glib::timeout_add_seconds_local_once(IMAGE_SWEEP_DELAY_S, sweep_images);
                glib::timeout_add_seconds_local_once(QUICK_CHECK_DELAY_S, check_store_health);
                return Ok(Rc::new(store));
            }
        }
        None => set_store_notice(StoreNotice {
            heading: Some(NOT_SAVED_HEADING),
            text: "There is nowhere to store threads: neither XDG_STATE_HOME nor HOME is set. \
                   Threads are kept in memory and will be lost when Agent Terminal quits."
                .to_owned(),
        }),
    }
    warn!("Threads are kept in memory for this run only");
    in_memory_store()
}

/// The heading of the dialog saying this run's threads are kept in memory only.
const NOT_SAVED_HEADING: &str = "Threads Are Not Being Saved";

/// Something about the store the user must be told.
pub(super) struct StoreNotice {
    /// A lasting problem, said in a dialog under this heading; `None` is a toast.
    pub(super) heading: Option<&'static str>,
    pub(super) text: String,
}

fn set_store_notice(notice: StoreNotice) {
    WRITER_START_ERROR.with(|s| *s.borrow_mut() = Some(notice));
}

/// Opens the file store at `path`. When it cannot, the file is left exactly as it is and why is
/// kept for the first window to say (`take_store_failure`).
fn open_file_store(path: &std::path::Path) -> Option<Store> {
    match Store::open(path) {
        Ok(store) => Some(store),
        Err(e) => {
            error!("Cannot open the thread store at {}: {e}", path.display());
            set_store_notice(StoreNotice {
                heading: Some(NOT_SAVED_HEADING),
                text: store_open_failure(path, &e),
            });
            None
        }
    }
}

/// What the user is told when the store at `path` could not be opened.
fn store_open_failure(path: &std::path::Path, error: &agent_kit::store::StoreError) -> String {
    let path = path.display();
    let why = if let agent_kit::store::StoreError::SchemaTooNew { found, supported } = error {
        format!(
            "A newer version of Agent Terminal made the thread store at {path} (schema \
             v{found}; this version reads up to v{supported}). Update the app to see your threads."
        )
    } else if error.is_corrupt() {
        format!("The thread store at {path} is damaged or is not a database: {error}.")
    } else if error.is_busy() {
        format!("The thread store at {path} is in use by another program: {error}.")
    } else {
        format!("The thread store at {path} could not be opened: {error}.")
    };
    format!(
        "{why}\n\nThe file was left in place. Threads are kept in memory and will be lost when \
         Agent Terminal quits."
    )
}

/// Whether [`store_job`] really leaves the main thread (a file store); false for the in-memory
/// fallback and under test, where it runs the job in place.
fn store_is_async() -> bool {
    STORE_PATH.with(|p| p.borrow().is_some())
}

/// The store writer, when there is one (a file store).
pub(super) fn store_writer() -> Option<StoreWriter> {
    // Opened with the store.
    let _ = try_app_store();
    WRITER.with(|w| w.borrow().clone())
}

/// How the main thread reaches the store: writes queued to the writer and reads on the app's
/// connection, or (memory only, tests, no writer) one store that runs writes in place.
pub(super) fn app_handle() -> StoreHandle {
    let reader = app_store();
    match WRITER.with(|w| w.borrow().clone()) {
        Some(writer) => StoreHandle::Queued { reader, writer },
        None => StoreHandle::Inline(reader),
    }
}

/// Runs `job` off the main thread and returns its answer, or `panicked` if it panicked.
pub(super) async fn blocking_or<T: Send + 'static>(
    job: impl FnOnce() -> T + Send + 'static,
    panicked: T,
) -> T {
    gtk4::gio::spawn_blocking(job).await.unwrap_or(panicked)
}

/// [`blocking_or`] for a job that can fail: a panic is the error "`what` panicked".
pub(super) async fn off_main<T: Send + 'static>(
    what: &'static str,
    job: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    gtk4::gio::spawn_blocking(job)
        .await
        .unwrap_or_else(|_| Err(format!("{what} panicked")))
}

/// Runs `job` against the thread store off the main thread, on a connection of its own (SQLite
/// connections are not `Send`; WAL lets it run beside the main one), and returns its result.
/// It first waits (on the worker) for every write queued before it to be committed, so it reads
/// the app's own writes. For reading: a job that writes goes through [`write_job`].
/// `None`: the writer did not catch up in time (nothing is read then), or the worker could not
/// open the store or panicked; already logged. With no file store
/// the job runs in place on the app's.
pub(super) async fn store_job<T: Send + 'static>(
    job: impl FnOnce(&Store) -> T + Send + 'static,
) -> Option<T> {
    let Some(path) = STORE_PATH.with(|p| p.borrow().clone()) else {
        return Some(job(&app_store()));
    };
    let barrier = store_writer().map(|w| w.barrier());
    gtk4::gio::spawn_blocking(move || {
        if let Some(barrier) = barrier {
            // Never read stale rows: a page built from them could start a second session.
            if barrier.recv_timeout(WORKER_FLUSH_WAIT).is_err() {
                error!("The store writer did not catch up; a store read was not made");
                return None;
            }
        }
        match Store::with_pooled(&path, job) {
            Ok(found) => Some(found),
            Err(e) => {
                warn!("Cannot open the thread store on a worker: {e}");
                None
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        error!("A store job panicked on the worker thread");
        None
    })
}

/// Runs `job` on the store writer, in order after every write queued before it, and returns
/// its result once its batch is committed: for jobs that write (and may read their own writes
/// back). A job that returns `Err` leaves nothing behind (its savepoint is rolled back) and the
/// error comes back for the caller to show. `None`: the writer is gone, far behind, or the job
/// panicked; already logged. Without a writer it runs as [`store_job`] does, atomically.
pub(super) async fn write_job<T: Send + 'static>(
    what: &'static str,
    job: impl FnOnce(&Store) -> agent_kit::store::Result<T> + Send + 'static,
) -> Option<agent_kit::store::Result<T>> {
    write_job_or_late(what, job, || {}).await
}

/// [`write_job`], and when it does not answer in time, `late` runs on the main thread once the
/// writer does run it (however long that takes): what a caller does to show a write that lands
/// late (reload the thread list), never relying on a guess at when it will.
pub(super) async fn write_job_or_late<T: Send + 'static>(
    what: &'static str,
    job: impl FnOnce(&Store) -> agent_kit::store::Result<T> + Send + 'static,
    late: impl FnOnce() + 'static,
) -> Option<agent_kit::store::Result<T>> {
    use std::sync::mpsc::RecvTimeoutError;
    let Some(writer) = store_writer() else {
        // All of it or none of it, as on the writer.
        return store_job(move |s| s.atomically(job)).await;
    };
    let answer = writer.call_result(what, job);
    let waited = gtk4::gio::spawn_blocking(move || match answer.recv_timeout(WORKER_FLUSH_WAIT) {
        Ok(result) => Ok(Some(result)),
        Err(RecvTimeoutError::Timeout) => Err(answer),
        Err(RecvTimeoutError::Disconnected) => Ok(None),
    })
    .await;
    match waited {
        Ok(Ok(Some(result))) => Some(result),
        Ok(Err(answer)) => {
            error!(
                "A store write job did not answer in time (the writer is far behind); it may \
                 still be saved"
            );
            glib::MainContext::default().spawn_local(async move {
                let answered = gtk4::gio::spawn_blocking(move || answer.recv().is_ok())
                    .await
                    .unwrap_or(false);
                if answered {
                    info!("A late store write job finished");
                    late();
                }
            });
            None
        }
        Ok(Ok(None)) | Err(_) => {
            error!("A store write job did not answer (the writer stopped, or the job panicked)");
            None
        }
    }
}

/// Shows (once per failure) that the store writer could not save something: a toast naming the
/// last failure, which the journal has in full. Polled by every window; the first to see a new
/// failure shows it.
pub(super) fn take_store_failure() -> Option<StoreNotice> {
    if let Some(start) = WRITER_START_ERROR.with(|s| s.borrow_mut().take()) {
        return Some(start);
    }
    let writer = WRITER.with(|w| w.borrow().clone())?;
    let (count, last) = writer.failures();
    if count <= FAILURES_SHOWN.with(std::cell::Cell::get) {
        return None;
    }
    FAILURES_SHOWN.with(|s| s.set(count));
    Some(StoreNotice {
        heading: None,
        text: last.unwrap_or_else(|| "Could not save part of a thread".to_owned()),
    })
}

/// Writes still queued for the store (0 with no writer).
pub(super) fn store_writes_pending() -> usize {
    WRITER.with(|w| w.borrow().as_ref().map_or(0, StoreWriter::pending))
}

/// Drains the store writer and closes its connection, waiting at most `wait` (the app is
/// quitting: the windows are gone, so nothing is left on screen to freeze).
pub(crate) fn close_store_writer(wait: std::time::Duration) {
    stop_search_backfill();
    let Some(writer) = WRITER.with(|w| w.borrow_mut().take()) else {
        return;
    };
    let started = std::time::Instant::now();
    let pending = writer.pending();
    match writer.shutdown(wait) {
        Shutdown::Drained => debug!(
            pending,
            ms = started.elapsed().as_millis(),
            "shutdown: store writer drained"
        ),
        Shutdown::TimedOut => error!(
            pending = writer.pending(),
            "shutdown: the store writer did not finish in time; its last writes may be lost"
        ),
        Shutdown::WriterGone => error!(
            pending = writer.pending(),
            "shutdown: the store writer had already stopped; writes still queued are lost"
        ),
    }
}

/// Set once with the writer: the panic hook may run on any thread, and the writer's
/// thread-local handle lives on the main one.
static PANIC_WRITER: std::sync::OnceLock<StoreWriter> = std::sync::OnceLock::new();

/// From the panic hook: give the store writer up to `wait` to commit what is queued before the
/// process goes down. Not on the writer's own thread (it cannot answer itself).
pub(crate) fn flush_store_for_panic(wait: std::time::Duration) {
    if std::thread::current().name() == Some("store-writer") {
        return;
    }
    if let Some(writer) = PANIC_WRITER.get() {
        let _ = writer.flush(wait);
    }
}

/// Stores a NEW thread in `cwd` on `driver`/`model`, with its provider thread active and `mode`
/// recorded as the user's choice when one is carried over (a continued or forked thread keeps
/// its source's mode rather than the profile's). Only the new thread is written: the source of
/// a fork is never touched. All or nothing: the agent record failing fails the whole create.
/// (The app queues [`record_new_thread_as`] to the store writer instead.)
#[cfg(test)]
fn record_new_thread(
    store: &Store,
    cwd: &str,
    title: Option<&str>,
    driver: Driver,
    model: Option<&str>,
    mode: Option<Mode>,
) -> agent_kit::store::Result<String> {
    let ids = NewThreadIds {
        thread: store.new_id()?,
        provider: store.new_id()?,
    };
    let spec = NewThreadSpec {
        title: title.map(str::to_owned),
        model: model.map(str::to_owned),
        mode,
        ..NewThreadSpec::new(cwd, driver)
    };
    record_new_thread_as(store, &ids, &spec)?;
    Ok(ids.thread)
}

/// The ids a new thread and its provider thread are created under, made before the write is
/// queued (so the page can open on the thread at once).
pub(super) struct NewThreadIds {
    pub(super) thread: String,
    pub(super) provider: String,
}

/// What a new chat thread is stored with ([`record_new_thread_as`]).
pub(super) struct NewThreadSpec {
    pub(super) cwd: String,
    pub(super) title: Option<String>,
    pub(super) driver: Driver,
    /// `None`: the agent's own default.
    pub(super) model: Option<String>,
    /// Recorded as the user's choice when one is carried over (a continued or forked thread
    /// keeps its source's mode rather than the profile's).
    pub(super) mode: Option<Mode>,
    /// A budgeted, fenced and redacted handoff, with where it came from: stored as the thread's
    /// first events, so the session re-arms it from history whenever it starts.
    pub(super) handoff: Option<(crate::chat::session::Handoff, String)>,
    pub(super) attributes: agent_kit::store::ThreadAttributes,
}

impl NewThreadSpec {
    pub(super) fn new(cwd: &str, driver: Driver) -> Self {
        Self {
            cwd: cwd.to_owned(),
            title: None,
            driver,
            model: None,
            mode: None,
            handoff: None,
            attributes: agent_kit::store::ThreadAttributes::default(),
        }
    }
}

/// What a thread made by `create_chat_thread` carries into its page once it is stored.
pub(super) enum CreationNotice {
    New,
    /// A fork, and where it came from (also kept with the thread): its toast offers Compare.
    Fork {
        link: agent_core::fork_compare::ForkLink,
        /// The working tree its baseline was taken in, where the baseline's ref goes once the
        /// thread is stored.
        baseline_in: Option<std::path::PathBuf>,
    },
    Compact(String),
}

pub(super) struct CreatedThread {
    pub(super) notice: Option<CreationNotice>,
    pub(super) driver: Driver,
    pub(super) prompt: Option<String>,
    pub(super) effort: Option<String>,
    /// It carries a handoff (stored with it): the page is not blank before its session starts.
    pub(super) handoff: bool,
    pub(super) title: Option<String>,
    pub(super) profile_id: Option<String>,
    pub(super) worktree: Option<crate::worktree::WorktreeInfo>,
    /// The mode it was created in (stored as its choice), known before its page is built.
    pub(super) mode: Option<Mode>,
}

/// Stores a NEW thread from `spec` under ids made beforehand (what the store writer runs): the
/// thread, its provider thread made active, the mode carried over, the handoff it carries and the
/// profile and worktree it was opened with, all through [`Store::create_thread_record`]. Only the
/// new thread is written: the source of a fork is never touched. All or nothing: a thread
/// without its agent would start a session on whatever the profile says, not on what was chosen.
pub(super) fn record_new_thread_as(
    store: &Store,
    ids: &NewThreadIds,
    spec: &NewThreadSpec,
) -> agent_kit::store::Result<()> {
    let mut events = Vec::new();
    if let Some(mode) = spec.mode {
        events.push(Envelope::new(Event::ModeChosen { mode }));
    }
    if let Some((handoff, source)) = &spec.handoff {
        events.extend(crate::chat::session::seeded_handoff_events(handoff, source));
    }
    store.create_thread_record(&agent_kit::store::ThreadRecord {
        title: spec.title.as_deref(),
        provider: Some(agent_kit::store::ProviderRecord {
            id: Some(&ids.provider),
            driver: spec.driver.info().key,
            model: spec.model.as_deref(),
            native_id: None,
        }),
        events,
        attributes: spec.attributes.clone(),
        ..agent_kit::store::ThreadRecord::new(&ids.thread, &spec.cwd)
    })
}

/// The profile a thread made from another (a fork, a continuation) is opened with: the
/// source's while it stays on the source's agent, else the target agent's own (`None`).
fn carried_profile(
    source_driver: Option<Driver>,
    source_profile: Option<String>,
    target: Driver,
) -> Option<String> {
    source_profile.filter(|_| source_driver == Some(target))
}

/// A closed source has no page attributes: its stored provider must identify the target agent
/// before its profile can be inherited. Missing or foreign providers carry no profile.
fn carried_stored_profile(loaded: &LoadedThread, target: Driver) -> Option<String> {
    carried_profile(
        loaded
            .provider
            .as_ref()
            .and_then(|p| Driver::from_key(&p.driver)),
        loaded.attributes.profile_id.clone(),
        target,
    )
}

/// Whether a thread's profile ends with `event`, from its agent `driver`. `profile_runs` is the
/// agent the thread's profile runs (`None`: no profile; `Some(None)`: one that is gone, which
/// [`crate::config::TerminalConfig::thread_profile`] already passes over). Only another agent
/// reporting its session started ends it: the events a switch emits before its agent starts do
/// not, since a switch whose agent never starts rolls back to the old one, on its own profile.
fn profile_outlived(profile_runs: Option<Option<Driver>>, driver: Driver, event: &Event) -> bool {
    matches!(event, Event::SessionStarted { .. })
        && matches!(profile_runs, Some(Some(runs)) if runs != driver)
}

/// The folders a new thread could start in, owned, so they can be checked off the main thread
/// ([`crate::utils::resolve_new_thread_dir`]).
struct ThreadFolders {
    explicit: Option<String>,
    chosen_profile: Option<String>,
    current: Option<String>,
    agent_profile: Option<String>,
    starting: String,
    home: String,
}

impl ThreadFolders {
    /// Blocking: stats the disk.
    fn resolve(&self) -> Result<crate::utils::NewThreadDir, String> {
        let dirs = crate::utils::NewThreadDirs {
            explicit: self.explicit.as_deref(),
            chosen_profile: self.chosen_profile.as_deref(),
            current: self.current.as_deref(),
            agent_profile: self.agent_profile.as_deref(),
            starting: &self.starting,
        };
        crate::utils::resolve_new_thread_dir(&dirs, &self.home, |d| {
            std::path::Path::new(d).is_dir()
        })
    }
}

/// A new thread asked for while the agents were still being detected: made once the default
/// agent is known ([`AgentTerminalWindow::new_chat_thread_with`]).
pub(super) type PendingNewThread = std::boxed::Box<dyn FnOnce(Driver) -> NewThread>;

/// A thread to create (see [`AgentTerminalWindow::create_chat_thread`]). Its folder is
/// [`crate::utils::resolve_new_thread_dir`]'s: `dir`, else the chosen profile's, else `here`,
/// else the agent's profile's, else the starting directory.
pub(super) struct NewThread {
    pub(super) notice: Option<CreationNotice>,
    pub(super) driver: Driver,
    /// A folder the user picked for this thread (a picker, a worktree, a folder's row, the
    /// thread forked): refused if it no longer exists, never replaced.
    pub(super) dir: Option<String>,
    /// The folder of the page in view, when no folder was picked.
    pub(super) here: Option<String>,
    /// Sent once the session has started.
    pub(super) prompt: Option<String>,
    pub(super) model: Option<String>,
    pub(super) effort: Option<String>,
    pub(super) title: Option<String>,
    /// A budgeted, fenced and redacted handoff, with where it came from, stored with the thread.
    pub(super) handoff: Option<(crate::chat::session::Handoff, String)>,
    /// The mode to start in, when the thread carries one over from another (a continued thread
    /// keeps its mode rather than adopting the profile default). `None`: the profile default.
    pub(super) mode: Option<Mode>,
    /// The profile the user chose for the thread (its id), when it is not simply the agent's
    /// own. Kept with the thread, and honoured while that profile runs the thread's agent.
    pub(super) profile_id: Option<String>,
    /// The worktree the thread opens in (New Thread in Isolated Git Worktree), kept with it.
    pub(super) worktree: Option<crate::worktree::WorktreeInfo>,
    /// Where a fork came from (Fork thread, `/fork`), kept with it; `None` for anything else.
    pub(super) fork: Option<agent_core::fork_compare::ForkLink>,
    /// What was made for the thread that stays if it never opens (a fork's worktree and
    /// branch): said with any failure shown, and logged on every path that drops it.
    pub(super) left_behind: LeftBehind,
}

/// What was made for a new thread that stays if the thread never opens (a fork's worktree and
/// branch). Every failure shown says it ([`Self::said`]), and a guard still armed when dropped
/// logs it, so no path that ends early (the window closing, the folder refused, the store
/// failing or answering late) loses it; [`Self::disarm`] once the thread opens.
#[derive(Default)]
pub(super) struct LeftBehind(Option<String>);

impl LeftBehind {
    /// What a fork's worktree `info` leaves behind when no thread comes of it.
    pub(super) fn fork_worktree(info: &crate::worktree::WorktreeInfo) -> Self {
        Self(Some(format!(
            "The fork's worktree {} on branch {} was made and is left as it is; remove it with \
             `git worktree remove` if you do not want it (the branch stays until you delete it).",
            info.path.display(),
            info.branch
        )))
    }

    pub(super) fn note(&self) -> Option<&str> {
        self.0.as_deref()
    }

    /// `text`, then what is left behind.
    pub(super) fn said(&self, text: &str) -> String {
        match &self.0 {
            Some(left) => format!("{text}\n\n{left}"),
            None => text.to_owned(),
        }
    }

    /// The thread opened: nothing was left behind.
    pub(super) fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for LeftBehind {
    fn drop(&mut self) {
        if let Some(left) = self.0.take() {
            warn!("A new thread did not open. {left}");
        }
    }
}

impl NewThread {
    pub(super) fn new(driver: Driver) -> Self {
        Self {
            driver,
            left_behind: LeftBehind::default(),
            notice: None,
            dir: None,
            here: None,
            prompt: None,
            model: None,
            effort: None,
            title: None,
            handoff: None,
            mode: None,
            profile_id: None,
            worktree: None,
            fork: None,
        }
    }
}

/// `model` and `effort` as they should be started: unchanged unless the agent's list, fetched in
/// this run, no longer has `model`, then its replacement (and the record of the move).
fn decide_live_model(
    models: &[agent_core::catalog::CatalogModel],
    fresh: bool,
    model: Option<String>,
    effort: Option<String>,
) -> (Option<String>, Option<String>, Option<RetiredModel>) {
    match model_notice(models, fresh, model.as_deref(), effort.as_deref()) {
        ModelNotice::Retired {
            model: old,
            replacement: Some(replacement),
        } => (
            Some(replacement.model.clone()),
            replacement.effort.clone().or(effort),
            Some(RetiredModel {
                model: old,
                replacement,
            }),
        ),
        _ => (model, effort, None),
    }
}

/// [`decide_live_model`] against the list of `source`, the model server (or, `None`, the vendor)
/// the thread's profile runs `driver` on ([`profile_source`]): a thread is only ever judged by a
/// list it can use.
pub(super) fn live_model(
    driver: Driver,
    source: Option<&crate::model_catalog::ServerSource>,
    model: Option<String>,
    effort: Option<String>,
) -> (Option<String>, Option<String>, Option<RetiredModel>) {
    let catalog = ModelCatalog::shared();
    decide_live_model(
        &catalog.models_for(driver, source),
        catalog.is_fresh_for(driver, source),
        model,
        effort,
    )
}

/// The model server `profile` runs `driver` on (`None`: the vendor's own; agy never runs on one).
pub(super) fn own_source(
    profile: &Profile,
    driver: Driver,
) -> Option<crate::model_catalog::ServerSource> {
    profile
        .provider
        .clone()
        .filter(|_| agent_core::provider::supports(driver))
        .map(|provider| crate::model_catalog::ServerSource::new(provider, profile))
}

/// Why a thread or worker on a model server cannot start: it has no model (the profile names
/// none and the server listed none yet). Claude or Codex left without one start on their own
/// setting, which names a vendor model; so nothing starts.
pub(super) fn no_model_reason(source: &crate::model_catalog::ServerSource) -> String {
    format!(
        "Cannot start on {}: it has listed no model yet. Pick a Default Model for this profile, \
         or try again once its models are listed.",
        source.kind.label()
    )
}

/// The model a thread or worker on `profile` starts `driver` on when nothing else names one. On
/// its vendor: the profile's default, else the CLI's own setting. On a model server: the
/// profile's default, else the first chat model the server lists; never the CLI's own setting,
/// which names a vendor model (`opus`) the server does not have.
pub(super) fn start_model(profile: &Profile, driver: Driver) -> Option<String> {
    match launch_source(profile, driver) {
        None => profile.effective_default_model(None),
        Some(source) => profile.default_model.clone().or_else(|| {
            let listed = ModelCatalog::shared().models_for(driver, Some(&source));
            if driver.is_built_in() {
                // Its list is already only what the server says can chat: trust that over names.
                listed.first().map(|m| m.id.clone())
            } else {
                agent_core::provider::first_chat_model(listed.iter().map(|m| m.id.as_str()))
                    .map(str::to_owned)
            }
        }),
    }
}

/// The sources other enabled profiles of each agent run it on than the agent's own profile
/// (`agents`: each agent's own), once each, with a profile that uses it (whose environment holds
/// the server's key): what the catalogue lists for those profiles' threads.
fn other_profile_sources(
    agents: &[(Driver, Profile)],
    all: &[Profile],
) -> Vec<(Driver, Option<crate::model_catalog::ServerSource>, Profile)> {
    // Keyed with the profile's environment file: one holding another key is another source.
    let source = |driver: Driver, p: &Profile| crate::model_catalog::ServerSource::of(p, driver);
    let mut out: Vec<(Driver, Option<crate::model_catalog::ServerSource>, Profile)> = Vec::new();
    for (driver, own) in agents.iter().filter(|(_, own)| !own.disabled) {
        let own_source = source(*driver, own);
        for profile in all.iter().filter(|p| {
            !p.disabled && p.id != own.id && crate::config::profile_driver(p) == Some(*driver)
        }) {
            let other = source(*driver, profile);
            if other != own_source && !out.iter().any(|(d, s, _)| d == driver && *s == other) {
                out.push((*driver, other, profile.clone()));
            }
        }
    }
    out
}

/// The model server a thread opened with `profile_id` runs `driver` on; `None`: the vendor's
/// own. agy never runs on one.
pub(super) fn profile_source(
    config: &crate::config::TerminalConfig,
    profile_id: Option<&str>,
    driver: Driver,
) -> Option<crate::model_catalog::ServerSource> {
    // The same resolution as the launch's (`agent_launch`), so the picker lists the server the
    // thread runs on.
    launch_source(&thread_profile_or_new(config, profile_id, driver), driver)
}

/// The model server a process started on `profile` runs `driver` on (`None`: the vendor's own):
/// what [`profile_launch`] starts it with. A start judges its model by this, on the profile it
/// launches with, never on the live configuration, which may have changed since.
pub(super) fn launch_source(
    profile: &Profile,
    driver: Driver,
) -> Option<crate::model_catalog::ServerSource> {
    crate::model_catalog::ServerSource::of(profile, driver)
}

/// The model picker's one group for a thread on another machine running `current`: its own
/// agent, on no profile (a pick changes the model on that agent, never moves it to a profile,
/// another agent or a model server here).
pub(super) fn remote_picker_specs(current: Driver) -> Vec<crate::model_catalog::PickerSpec> {
    vec![crate::model_catalog::PickerSpec {
        driver: current,
        profile: None,
        name: current.info().long_label.to_owned(),
        detail: Some("On another machine".to_owned()),
        source: None,
        current: true,
    }]
}

/// The model picker's groups for a thread opened with `profile_id` that runs `current` now: for
/// each agent, its vendor (the thread's own profile on it, else the first enabled one on it) and
/// each enabled profile on a model server, every server its own group. The profile the thread
/// runs on is always listed, even switched off since. The Local agent has servers only.
pub(super) fn picker_specs(
    config: &crate::config::TerminalConfig,
    profile_id: Option<&str>,
    current: Driver,
) -> Vec<crate::model_catalog::PickerSpec> {
    use crate::model_catalog::PickerSpec;
    let mut out = Vec::new();
    for driver in Driver::ALL {
        let info = driver.info();
        let source = |p: &Profile| crate::model_catalog::ServerSource::of(p, driver);
        // The profile a pick in this agent's vendor group would keep, and the one it runs now.
        let own = thread_profile_or_new(config, profile_id, driver);
        let runs = |p: &Profile| driver == current && p.id == own.id;
        let profiles: Vec<&Profile> = config
            .profiles
            .iter()
            .filter(|p| profile_driver(p) == Some(driver) && (!p.disabled || runs(p)))
            .collect();
        if !agent_core::provider::required(driver) {
            let vendor = if source(&own).is_none() {
                Some(own.clone())
            } else {
                profiles
                    .iter()
                    .find(|p| source(p).is_none())
                    .map(|p| (*p).clone())
            };
            if let Some(vendor) = vendor {
                out.push(PickerSpec {
                    driver,
                    // A bare profile (none set up) is no profile a switch could name.
                    profile: config.profile_by_id(&vendor.id).map(|p| p.id.clone()),
                    name: info.long_label.to_owned(),
                    // Another profile than the agent's usual one says which.
                    detail: Some(vendor.name.clone()).filter(|n| n != info.profile_name),
                    source: None,
                    current: runs(&vendor),
                });
            }
        }
        for profile in profiles {
            let Some(provider) = source(profile) else {
                continue;
            };
            let address = provider
                .base()
                .unwrap_or_else(|_| provider.kind.default_base_url().to_owned());
            // The Local agent's group is its server: the agent goes without saying.
            let detail = if driver.is_built_in() {
                format!("{} · {address}", provider.kind.label())
            } else {
                format!(
                    "{} · {} · {address}",
                    info.long_label,
                    provider.kind.label()
                )
            };
            out.push(PickerSpec {
                driver,
                profile: Some(profile.id.clone()),
                name: profile.name.clone(),
                detail: Some(detail),
                current: runs(profile),
                source: Some(provider),
            });
        }
    }
    out
}

/// What starting a built thread's session needs.
struct StartJob {
    thread: String,
    driver: Driver,
    dir: String,
    profile: Profile,
    resolved: ResolvedAgent,
    /// The active provider thread (its native session id and model), to resume.
    provider: Option<agent_kit::store::ProviderThread>,
    /// agy's hook verdict (always `Ok` for the others).
    hook: Result<(), String>,
}

/// Why a thread on another machine is never switched to another agent or profile.
pub(super) const REMOTE_KEEPS_AGENT: &str = crate::chat::session::REMOTE_SWITCH_REFUSED;

/// What a thread on another machine's start needs: its agent, its machine and folder there, and
/// its active provider thread (to resume).
struct RemoteStart {
    thread: String,
    driver: Driver,
    remote: super::RemoteTab,
    provider: Option<agent_kit::store::ProviderThread>,
}

/// What a thread on another machine starts its agent from, built from nothing of a profile:
/// the agent's own adapter, run as `cli` (the probed path replaces it in the command line), no
/// profile arguments, model or effort, no approval socket, and the app's environment minus
/// `clear` only. A switch to another agent or profile is refused: the probe found this agent's
/// CLI, and a profile's environment and model server are this machine's.
/// How a thread on another machine whose agent did not start is started again: never by showing
/// it, only by the user's next message.
const REMOTE_RETRY_HINT: &str = "Send a message to try again.";

fn remote_agent_launch(
    own: Driver,
    asked: Driver,
    profile: Option<&str>,
    clear: &[String],
) -> Result<AgentLaunch, String> {
    if asked != own || profile.is_some() {
        return Err(REMOTE_KEEPS_AGENT.to_owned());
    }
    let cli = agent_core::remote::chat_cli(own)?;
    Ok(AgentLaunch {
        adapter: make_adapter(own, cli),
        program: cli.to_owned(),
        extra_args: Vec::new(),
        default_model: None,
        default_effort: None,
        env: agent_env(Vec::new(), clear),
        approval: Err(None),
        profile: None,
        server: None,
        free: false,
    })
}

#[cfg(test)]
thread_local! {
    /// Run once, as the next build's history is being reduced (tests).
    static WHILE_REDUCING: RefCell<Option<std::boxed::Box<dyn FnOnce()>>> = RefCell::default();
}

/// What a thread page needs from the store to be built, read in one off-thread job.
#[derive(Default)]
pub(super) struct LoadedThread {
    pending_prompt: Option<String>,
    /// Stored events, each with the agent that produced it when the store knows.
    history: Vec<(Option<Driver>, Envelope)>,
    /// The active provider thread (its native session id and model), to resume.
    provider: Option<agent_kit::store::ProviderThread>,
    /// The profile and worktree the thread was opened with.
    attributes: agent_kit::store::ThreadAttributes,
}

fn load_provider(
    store: &Store,
    thread: &str,
) -> agent_kit::store::Result<Option<agent_kit::store::ProviderThread>> {
    let Some(id) = store.active_provider_thread(thread)? else {
        return Ok(None);
    };
    Ok(store
        .provider_threads(thread)?
        .into_iter()
        .find(|p| p.id == id))
}

/// Reads a thread for its page. A thread that points at an agent's own session but holds no
/// events yet (a resumed session, or one listed from the agent's history) first gets that
/// session's transcript imported, so the conversation shows. Runs on a store worker.
///
/// A store error fails the whole load: a thread read as empty with no provider would start a
/// fresh session and re-point the thread at it, losing the one it had.
#[cfg_attr(not(test), allow(dead_code))] // the app goes through `load_thread_with`
pub(super) fn load_thread(
    store: &Store,
    thread: &str,
    home: Option<&std::path::Path>,
) -> agent_kit::store::Result<LoadedThread> {
    load_thread_with(store, thread, home, None)
}

/// [`load_thread`], storing an import through the store `writer` when there is one (the
/// history is read here, on the worker; only the insert runs on the writer).
fn load_thread_with(
    store: &Store,
    thread: &str,
    home: Option<&std::path::Path>,
    writer: Option<&StoreWriter>,
) -> agent_kit::store::Result<LoadedThread> {
    let provider = load_provider(store, thread)?;
    let mut history = read_history(store, thread)?;
    if history.is_empty() {
        if let (Some(home), Some(pt)) = (home, provider.as_ref()) {
            let imported = match writer {
                None => import_native_history(store, thread, pt, home),
                Some(writer) => native_history_of(pt, home).is_some_and(|(driver, envs)| {
                    let (thread, pt) = (thread.to_owned(), pt.id.clone());
                    writer
                        .call("import a session's history", move |s| {
                            store_imported(s, &thread, &pt, driver, &envs)
                        })
                        .recv_timeout(WORKER_FLUSH_WAIT)
                        .unwrap_or(false)
                }),
            };
            if imported {
                history = read_history(store, thread)?;
                // What the earlier conversation said is searchable too.
                match writer {
                    Some(writer) => writer.index_for_search(thread),
                    None => {
                        if let Err(e) = store.index_thread(thread, agent_kit::store::INDEX_BUDGET) {
                            warn!("Could not index an imported history for search: {e}");
                        }
                    }
                }
            }
        }
    }
    let pending_prompt = store
        .meta(&pending_prompt_key(thread))?
        .filter(|s| !s.is_empty());
    // A close inside the send's sink can precede its metadata clear. The sent message is
    // already queued then; never dispatch the same first prompt again on reopen.
    let pending_prompt = if store.has_messages(thread)? {
        None
    } else {
        pending_prompt
    };
    Ok(LoadedThread {
        history,
        provider,
        pending_prompt,
        attributes: store.thread_attributes(thread)?,
    })
}

/// How many of the agents' own recent sessions are listed as threads.
const RECENT_SESSIONS: usize = 20;

/// Gives each recent native session a thread, unless one already holds it or the user deleted
/// that thread. The thread is dated with the session's time and titled after it; its history is
/// imported when it is first opened ([`load_thread`]). Returns the agent of each one added.
fn link_recent_sessions(
    store: &Store,
    sessions: &[agent_kit::native::NativeSession],
    fallback_cwd: &str,
) -> Vec<Driver> {
    let mut added = Vec::new();
    for s in sessions {
        let key = s.driver.info().key;
        let known = store
            .thread_with_native_id(key, &s.native_id)
            .map(|t| t.is_some())
            .unwrap_or(true);
        let dismissed = store.native_dismissed(key, &s.native_id).unwrap_or(true);
        if known || dismissed {
            continue;
        }
        let cwd = s.cwd.as_deref().unwrap_or(fallback_cwd);
        let made = store.link_native_thread(
            cwd,
            s.title.as_deref(),
            s.modified.saturating_mul(1000),
            key,
            &s.native_id,
        );
        match made {
            Ok(_) => added.push(s.driver),
            Err(e) => warn!("Cannot list a {} session: {e}", s.driver.info().label),
        }
    }
    added
}

/// Imports `pt`'s native session into the store; whether anything was stored. A transcript that
/// cannot be read leaves a notice instead (so it is not retried on every open).
fn import_native_history(
    store: &Store,
    thread: &str,
    pt: &agent_kit::store::ProviderThread,
    home: &std::path::Path,
) -> bool {
    native_history_of(pt, home)
        .is_some_and(|(driver, envs)| store_imported(store, thread, &pt.id, driver, &envs))
}

/// `pt`'s native session history (read from the agent's own files): what
/// [`import_native_history`] stores. `None`: nothing to import.
fn native_history_of(
    pt: &agent_kit::store::ProviderThread,
    home: &std::path::Path,
) -> Option<(Driver, Vec<Envelope>)> {
    let (Some(native_id), Some(driver)) = (pt.native_id.clone(), Driver::from_key(&pt.driver))
    else {
        return None;
    };
    let session = agent_kit::native::NativeSession {
        driver,
        native_id,
        cwd: None,
        title: None,
        modified: 0,
    };
    let envs = match agent_kit::native::read_native_history(home, &session) {
        Ok(envs) => envs,
        Err(e) => {
            warn!("Cannot import {} session history: {e}", driver.info().label);
            vec![Envelope::new(Event::Notice {
                text: format!("The earlier conversation could not be loaded: {e}"),
            })]
        }
    };
    (!envs.is_empty()).then_some((driver, envs))
}

/// Stores an imported history; whether anything was stored.
fn store_imported(
    store: &Store,
    thread: &str,
    provider_thread: &str,
    driver: Driver,
    envs: &[Envelope],
) -> bool {
    match store.import_events(thread, Some(provider_thread), envs) {
        Ok(n) => {
            info!("Imported {n} events of a {} session", driver.info().label);
            true
        }
        Err(e) => {
            warn!("Cannot store the imported history: {e}");
            false
        }
    }
}

/// Which background probes [`AgentTerminalWindow::refresh_agent_data`] runs after its scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Probes {
    /// Only what the catalogue's and the account status's clocks say is due.
    IfDue,
    /// Every ready agent: its profile changed, or the user asked to check again.
    Force,
}

/// How long a session start waits for its agent's model list to be fetched in this run, so a
/// model the agent retired is ported before it reaches argv. A slow probe does not hold a thread
/// hostage: after this it starts, and the later `set_retired` path still catches the model.
const CATALOG_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Polls `done` every `step` until it holds or `limit` passes; whether it held.
pub(super) async fn wait_until(
    limit: std::time::Duration,
    step: std::time::Duration,
    done: impl Fn() -> bool,
) -> bool {
    let started = std::time::Instant::now();
    while !done() {
        if started.elapsed() >= limit {
            return false;
        }
        glib::timeout_future(step).await;
    }
    true
}

/// Waits (at most [`CATALOG_WAIT`]) for `driver`'s model list to be fresh, or for its fetch to
/// have failed: a failed probe (offline, signed out) must not cost every thread open 3 s. Only a
/// fetch in this run settles it, never the cache's age: argv decisions use the same predicate.
/// The one start-up fetch per ready agent makes the wait rare after the first seconds.
/// `source` is the model server the thread's profile runs it on (`None`: the vendor): the list
/// waited for is that one, which a profile on a server with no model of its own starts from.
async fn wait_for_fresh_catalog(
    driver: Driver,
    source: Option<crate::model_catalog::ServerSource>,
) {
    let catalog = ModelCatalog::shared();
    wait_for_catalog_source(&catalog, driver, source.as_ref(), CATALOG_WAIT).await;
    if !catalog.is_fresh_for(driver, source.as_ref()) {
        info!(
            "{} model list not fresh after {:?}; starting on the stored model",
            driver.info().label,
            CATALOG_WAIT
        );
    }
}

/// Waits at most `limit` for `catalog`'s fetch of `driver` in this run to settle; whether it did.
#[cfg(test)]
async fn wait_for_catalog(
    catalog: &ModelCatalog,
    driver: Driver,
    limit: std::time::Duration,
) -> bool {
    wait_for_catalog_source(catalog, driver, None, limit).await
}

/// Waits at most `limit` for the fetch in this run of the list a profile on `source` sees.
async fn wait_for_catalog_source(
    catalog: &ModelCatalog,
    driver: Driver,
    source: Option<&crate::model_catalog::ServerSource>,
    limit: std::time::Duration,
) -> bool {
    wait_until(limit, std::time::Duration::from_millis(100), || {
        catalog.is_settled_for(driver, source)
    })
    .await
}

/// Everything [`AgentTerminalWindow::build_thread`] needs once the agent is resolved and the
/// thread read.
struct BuildJob {
    thread: String,
    driver: Driver,
    dir: String,
    profile: Profile,
    resolved: ResolvedAgent,
    loaded: LoadedThread,
    /// `loaded`'s history, reduced for the view.
    replayed: Replayed,
    /// agy's hook verdict (always `Ok` for the others, which do not use the hook).
    hook: Result<(), String>,
}

/// The saved open-thread ids that still exist (archived or deleted ones drop out), at most `max`.
fn restorable(saved: &serde_json::Value, known: &[String], max: usize) -> Vec<String> {
    let layouts = saved["windows"]
        .as_array()
        .cloned()
        .unwrap_or_else(|| vec![saved.clone()]);
    let mut open = Vec::new();
    for layout in layouts {
        for id in layout["open"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
        {
            if open.len() < max && known.iter().any(|k| k == id) && !open.iter().any(|o| o == id) {
                open.push(id.to_owned());
            }
        }
    }
    open
}

/// The thread to bring into view: the saved selection when it is among those reopened, else the
/// first of them.
fn selected_to_restore(saved: &serde_json::Value, open: &[String]) -> Option<String> {
    saved["selected"]
        .as_str()
        .filter(|id| open.iter().any(|o| o == id))
        .or_else(|| {
            saved["windows"].as_array()?.iter().find_map(|w| {
                w["selected"]
                    .as_str()
                    .filter(|id| open.iter().any(|o| o == id))
            })
        })
        .or(open.first().map(String::as_str))
        .map(str::to_owned)
}

/// The thread's history for the view, oldest first (read in batches): all of it, or for a very
/// long thread its newest [`REPLAY_LIMIT`] events, cut to start at a turn so no step arrives
/// without its start, behind a notice saying earlier messages are not shown. (Reading the oldest
/// window showed a long thread's beginning and none of its recent turns.)
fn read_history(
    store: &Store,
    thread: &str,
) -> agent_kit::store::Result<Vec<(Option<Driver>, Envelope)>> {
    read_history_within(store, thread, REPLAY_LIMIT)
}

/// [`read_history`] with its own limit. Each event comes with the agent that produced it (the
/// provider thread it was stored under), so a thread that switched agents replays each reply
/// under its own agent; `None` when the store does not know.
fn read_history_within(
    store: &Store,
    thread: &str,
    limit: usize,
) -> agent_kit::store::Result<Vec<(Option<Driver>, Envelope)>> {
    let start = store.tail_after(thread, limit)?;
    let mut history = Vec::new();
    let mut after = start;
    loop {
        let batch = store.events_by_agent(thread, after, 2_000)?;
        let Some(last) = batch.last() else {
            break;
        };
        after = Some(last.seq);
        history.extend(batch.into_iter().map(|e| {
            let driver = e.driver.as_deref().and_then(Driver::from_key);
            (driver, e.envelope)
        }));
        if history.len() >= limit {
            break;
        }
    }
    if start.is_some() {
        // The first whole turn starts at its prompt, which is stored before the agent's
        // `TurnStarted`: cut at the last user message before that, else at the turn itself. A
        // window holding no turn start (one turn longer than the limit) starts at its first
        // prompt, or as it is when it has none.
        let prompt = |(_, e): &(Option<Driver>, Envelope)| {
            matches!(
                e.event,
                Event::ItemStarted {
                    kind: ItemKind::UserMessage,
                    ..
                }
            )
        };
        let cut = match history
            .iter()
            .position(|(_, e)| matches!(e.event, Event::TurnStarted { .. }))
        {
            Some(turn) => history[..turn].iter().rposition(prompt).unwrap_or(turn),
            None => history.iter().position(prompt).unwrap_or(0),
        };
        history.drain(..cut);
        history.insert(
            0,
            (
                None,
                Envelope::new(Event::Notice {
                    text: "This thread is long: only its most recent part is shown here."
                        .to_owned(),
                }),
            ),
        );
    }
    Ok(history)
}

/// Tests never touch the real `~/.local/state`.
#[cfg(test)]
fn open_store() -> Result<Rc<Store>, String> {
    in_memory_store()
}

fn in_memory_store() -> Result<Rc<Store>, String> {
    // An in-memory SQLite that cannot open means no SQLite at all.
    let store = Store::open_in_memory().map_err(|e| e.to_string())?;
    // With no writer to make it, the full-text index is made here, so message search works on
    // this store too; without it, search says it is unavailable.
    match store.ensure_search_fts() {
        Ok(agent_kit::store::SearchIndex::Ready) => {}
        Ok(agent_kit::store::SearchIndex::Unavailable(why)) => {
            warn!("Message search is unavailable: {why}");
        }
        Err(e) => warn!("Could not make the message search index: {e}"),
    }
    Ok(Rc::new(store))
}

/// The cached resolution of `profile`'s command and env file, if done.
pub(super) fn cached_agent(profile: &Profile) -> Option<ResolvedAgent> {
    let key = (profile.command.clone(), profile.env_file.clone());
    RESOLVED.with(|r| r.borrow().get(&key).cloned())
}

/// Resolves `profile`'s binary (the same probes as detection) and sources its env file, off
/// the main thread. Cached per (command, env file).
pub(super) async fn resolve_agent(profile: Profile) -> ResolvedAgent {
    if let Some(found) = cached_agent(&profile) {
        return found;
    }
    // Tests never find this machine's agents: only what a test seeded resolves, so no test can
    // start a real agent on PATH (one once did, through a profile it could not place).
    if cfg!(test) {
        return ResolvedAgent::default();
    }
    let (path, home, shell) = env_triplet();
    // The app runs the Local agent itself: its program is this binary, never one on PATH.
    let built_in = crate::config::profile_driver(&profile).is_some_and(Driver::is_built_in);
    let command = profile.command.clone();
    let env_file = profile.env_file.clone();
    // The patterns the launch will clear: an export of one of those variables equal to its
    // inherited value must be kept, since the launch unsets the inherited one first. A change to
    // them empties this cache ([`forget_resolutions`]).
    let clear = SharedConfig::default().borrow().clear_env.clone();
    let read_with = clear.clone();
    let resolved = gtk4::gio::spawn_blocking(move || {
        let program = if built_in {
            crate::utils::own_program()
        } else {
            crate::utils::SystemProbe::new(path, home, shell).locate(&command)
        };
        let sourced = env_file
            .as_deref()
            .filter(|f| !f.trim().is_empty())
            .map(|f| crate::utils::load_env_file_for_profile(f, &clear))
            .unwrap_or_else(|| Ok(Vec::new()));
        let env_failed = sourced.is_err();
        ResolvedAgent {
            program,
            env: sourced.unwrap_or_default(),
            env_failed,
        }
    })
    .await
    .unwrap_or_else(|_| {
        error!("Agent resolution panicked on the worker thread");
        ResolvedAgent::default()
    });
    crate::utils::cache_command_available(&profile.command, resolved.program.is_some());
    // Read against patterns a reload has since replaced: used by this caller, never cached, so
    // the rescan that reload started reads it again.
    if SharedConfig::default().borrow().clear_env == read_with {
        RESOLVED.with(|r| {
            r.borrow_mut().insert(
                (profile.command.clone(), profile.env_file.clone()),
                resolved.clone(),
            )
        });
    }
    resolved
}

/// Whether the Local server `server` lists a chat model, with the key its threads would use (its
/// env file, less `clear`). A key variable named but unset is not ready.
pub(super) async fn scan_local_server(server: &Profile, driver: Driver, clear: &[String]) -> bool {
    let Some(provider) = crate::config::profile_provider(server, driver) else {
        return false;
    };
    let key = match provider.key_env() {
        Ok(Some(name)) => {
            let resolved = resolve_agent(server.clone()).await;
            match agent_env(resolved.env, clear).lookup(name) {
                Some(value) => Some(value),
                None => return false,
            }
        }
        Ok(None) => None,
        Err(_) => return false,
    };
    server_has_chat_model(&provider, key).await
}

/// Whether `provider` lists a model a conversation can run on (not only embedding models), read
/// off the main thread. An unreachable server, or one listing none, is not ready: never assumed.
async fn server_has_chat_model(
    provider: &agent_core::provider::ModelProvider,
    key: Option<String>,
) -> bool {
    // What the server says each model can do, as the catalogue reads it: a server is ready by the
    // same judgement that lists its models.
    let provider = provider.clone();
    let listed = gtk4::gio::spawn_blocking(move || {
        agent_kit::provider_models::fetch_info(
            &provider,
            key.as_deref(),
            crate::model_catalog::USER_AGENT,
        )
    })
    .await
    .unwrap_or_else(|_| Err("the model list fetch panicked".to_owned()));
    match listed {
        Ok(models) => models.iter().any(|m| m.chat),
        Err(why) => {
            warn!(%why, "the Local agent's model server is not ready");
            false
        }
    }
}

/// The profile a thread bound to `bound` is bound to by one event of its session, whose running
/// process a switch launched on `launched` ([`ChatSession::launched_profile`]; `None`: the
/// thread's own): that process's `SessionStarted` binds it (returned), once. The binding lives
/// with the process, not beside it: a launch that is refused installs nothing and so changes
/// nothing, a rollback installs the thread's own, and the outgoing agent's closing events are
/// not a start. So no process ever binds the thread to a profile it was not started on.
fn launched_binding(bound: Option<&str>, launched: Option<&str>, event: &Event) -> Option<String> {
    let starts = matches!(event, Event::SessionStarted { .. });
    launched
        .filter(|id| starts && bound != Some(*id))
        .map(str::to_owned)
}

/// The Local server an action that names none runs on: the first switched on whose last scan
/// found a chat model. `None` while none has.
pub(super) fn ready_local_server(config: &crate::config::TerminalConfig) -> Option<Profile> {
    let availability = AgentAvailability::shared();
    config
        .local_servers()
        .into_iter()
        .find(|p| !p.disabled && availability.server_ready(&p.id))
        .cloned()
}

/// `driver`'s own profile in `config`, or a bare one for an agent with none. For the Local
/// agent, a server that is ready comes first: the first one switched on may be offline.
pub(super) fn agent_profile_or_new(
    config: &crate::config::TerminalConfig,
    driver: Driver,
) -> Profile {
    driver
        .is_built_in()
        .then(|| ready_local_server(config))
        .flatten()
        .or_else(|| config.agent_profile(driver).cloned())
        .unwrap_or_else(|| crate::config::new_agent_profile(driver))
}

/// The profile a thread opened with `profile_id` runs on `driver` with
/// ([`crate::config::TerminalConfig::thread_profile`]), or a bare one for an agent with none. A
/// thread keeps the Local server it was opened on, even offline; one with none of its own (a
/// switch to Local) gets a ready one.
pub(super) fn thread_profile_or_new(
    config: &crate::config::TerminalConfig,
    profile_id: Option<&str>,
    driver: Driver,
) -> Profile {
    let own = profile_id
        .and_then(|id| config.profile_by_id(id))
        .filter(|p| crate::config::profile_driver(p) == Some(driver));
    if own.is_none() && driver.is_built_in() {
        if let Some(ready) = ready_local_server(config) {
            return ready;
        }
    }
    config
        .thread_profile(profile_id, driver)
        .cloned()
        .unwrap_or_else(|| crate::config::new_agent_profile(driver))
}

/// The environment an agent process (or its hooks check) gets: `env` from its profile, with
/// `clear` and the app's own variables removed ([`unset_list`]).
pub(super) fn agent_env(env: Vec<(String, String)>, clear: &[String]) -> AgentEnv {
    AgentEnv {
        env,
        unset: unset_list(clear),
    }
}

/// The arguments and environment an agent on `profile` starts with: the profile's own (`env` is
/// its sourced env file, `clear` the configured `clear_env`), then its model provider's, which
/// win over the env file. An `Err` refuses the start with the reason: a profile on a provider
/// never falls back to its vendor's own models.
pub(super) fn profile_launch(
    profile: &Profile,
    driver: Driver,
    env: Vec<(String, String)>,
    clear: &[String],
) -> Result<(Vec<String>, AgentEnv), String> {
    let mut agent = agent_env(env, clear);
    let Some(provider) = &crate::config::profile_provider(profile, driver) else {
        return Ok((profile.args.clone(), agent));
    };
    let key = provider
        .key_env()
        .ok()
        .flatten()
        .and_then(|name| agent.lookup(name));
    let launch = provider
        .launch(driver, key.as_deref())
        .map_err(|why| format!("Cannot start on {}: {why}.", provider.kind.label()))?;
    // A `--settings` of the profile's own is merged under Claude's overlay, never dropped.
    let args = agent_core::provider::with_profile_settings(&profile.args, launch.args)
        .map_err(|why| format!("Cannot start on {}: {why}", provider.kind.label()))?;
    agent.env.retain(|(name, _)| !launch.unset.contains(name));
    for name in launch.unset {
        if !agent.unset.contains(&name) {
            agent.unset.push(name);
        }
    }
    agent.env.extend(launch.env);
    Ok((args, agent))
}

/// What the app removes from an agent's environment: the configured `clear_env` (a launching
/// agent session's markers) and any inherited approval socket, which only the app may set.
pub(super) fn unset_list(patterns: &[String]) -> Vec<String> {
    // `vars_os`, lossy: one non-UTF-8 variable in the user's environment must not panic here.
    let env: Vec<String> = std::env::vars_os()
        .map(|(k, v)| format!("{}={}", k.to_string_lossy(), v.to_string_lossy()))
        .collect();
    unset_list_from(env, patterns)
}

/// [`unset_list`] of the environment `env` (`NAME=value` entries) in place of this process's.
fn unset_list_from(mut env: Vec<String>, patterns: &[String]) -> Vec<String> {
    let mut names = crate::utils::strip_env(&mut env, patterns);
    for own in [
        agent_core::approval::ENV_SOCKET,
        crate::approval_server::ENV_HOOK_BIN,
    ] {
        if !names.iter().any(|n| n == own) {
            names.push(own.to_owned());
        }
    }
    for own in agent_core::delegation::env::STRIP_ON_SPAWN {
        if !names.iter().any(|n| n == own) {
            names.push(own.to_owned());
        }
    }
    names
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Builds the adapter, its approval socket and environment for `driver` from the config, using
/// the cached resolution (a switch cannot wait). An agent that is not Ready (missing, switched
/// off, still being detected) or has no resolved binary is refused with the reason: nothing is
/// ever spawned from a guessed command name.
fn agent_launch(
    driver: Driver,
    thread: &str,
    cwd: &str,
    requested: Option<&str>,
) -> Result<AgentLaunch, String> {
    // The profile a switch named (the picker's group); otherwise the thread's own while it runs
    // `driver` (a restart or a roll back), and on a switch to another agent that agent's own.
    let owner = thread_owner(thread);
    let mut profile_id = owner.as_ref().and_then(|window| {
        window
            .imp()
            .with_chat(thread, |c| c.profile_id.clone())
            .flatten()
    });
    // A switch onto a named profile, or a thread switched to the Local agent without a server of
    // its own (which launches on a ready one), launches on it and says so (`AgentLaunch::profile`):
    // once that process reports it started, the thread is bound to it (`launched_binding`), so its
    // picker, its retirement checks and its resumes read the same server. A switch that is
    // refused, fails or is rolled back never touches the thread's profile.
    let config = SharedConfig::default();
    let chosen = match requested {
        Some(id) => Some(requested_profile(&config.borrow(), id, driver)?),
        None if driver.is_built_in() => {
            Some(thread_profile_or_new(&config.borrow(), profile_id.as_deref(), driver).id)
        }
        None => None,
    };
    let mut moved_to = None;
    if let Some(chosen) = chosen {
        let bound = profile_id.as_deref() == Some(chosen.as_str());
        let known = config.borrow().profile_by_id(&chosen).is_some();
        if !bound && known {
            moved_to = Some(chosen.clone());
            profile_id = Some(chosen);
        }
    }
    agent_launch_with(
        &AgentAvailability::shared().get(driver),
        driver,
        thread,
        cwd,
        profile_id.as_deref(),
    )
    .map(|mut launch| {
        // Carried by the process: only its own start binds the thread to it.
        launch.profile = moved_to;
        launch
    })
}

/// What a thread's notice calls profile `id` of `driver` it moved to: the agent and the server
/// (`Local Model Server on NAS`), or just the agent on its vendor.
fn switch_label(config: &crate::config::TerminalConfig, id: &str, driver: Driver) -> String {
    let agent = driver.info().long_label;
    match config.profile_by_id(id) {
        Some(p) if crate::config::profile_provider(p, driver).is_some() => {
            format!("{agent} on {}", p.name)
        }
        _ => agent.to_owned(),
    }
}

/// The profile `id` a switch named for `driver`, or why it cannot be used: it was removed,
/// switched off, or runs another agent since the picker listed it.
fn requested_profile(
    config: &crate::config::TerminalConfig,
    id: &str,
    driver: Driver,
) -> Result<String, String> {
    match config.profile_by_id(id) {
        Some(p) if p.disabled => Err(format!("{} is switched off in Settings.", p.name)),
        Some(p) if profile_driver(p) == Some(driver) => Ok(p.id.clone()),
        Some(p) => Err(format!(
            "{} no longer runs {}.",
            p.name,
            driver.info().long_label
        )),
        None => Err("That profile no longer exists. Choose a model again.".to_owned()),
    }
}

/// [`agent_launch`] against an explicit availability.
fn agent_launch_with(
    state: &Availability,
    driver: Driver,
    thread: &str,
    cwd: &str,
    profile_id: Option<&str>,
) -> Result<AgentLaunch, String> {
    if !state.is_ready() {
        return Err(not_ready_reason(driver, state));
    }
    let config = SharedConfig::default();
    let (profile, clear) = {
        let c = config.borrow();
        (
            thread_profile_or_new(&c, profile_id, driver),
            c.clear_env.clone(),
        )
    };
    let resolved = cached_agent(&profile).unwrap_or_default();
    let Some(program) = resolved.program.clone() else {
        return Err(not_ready_reason(driver, &Availability::Missing));
    };
    let (extra_args, env) = profile_launch(&profile, driver, resolved.env, &clear)?;
    let adapter = configured_adapter(driver, &program, &config.borrow(), &profile)?;
    let approval = match driver {
        // Claude, Codex and the Local runner raise approvals over their own protocol, not the
        // hook socket.
        Driver::Claude | Driver::Codex | Driver::Local => Err(None),
        Driver::Agy => {
            let target = crate::hook_config::HookTarget::new(&env, Some(cwd.into()));
            let verdict = cached_hook_verdict(&target);
            // A switch cannot await I/O. Its missing proof is checked explicitly for the next launch.
            if HOOK_VERDICTS.with(|cache| cache.borrow().needs_check(&target)) {
                // The thread's own context (the default one on the app's main thread), so a test
                // on its own loop never contends for the global default.
                glib::spawn_future_local(async move {
                    let _ = check_hook(target).await;
                });
            }
            bind_approval(
                verdict,
                thread,
                cwd,
                profile.default_mode.unwrap_or_default(),
            )
        }
    };
    Ok(AgentLaunch {
        profile: None,
        server: launch_source(&profile, driver).map(|source| source.provider),
        free: crate::config::profile_is_free(&profile, driver),
        adapter,
        program,
        extra_args,
        default_model: start_model(&profile, driver),
        default_effort: profile.default_effort.clone(),
        env,
        approval,
    })
}

/// The mode a thread's session starts in: the user's own choice in the thread first (a carried
/// mode is recorded as one, see `create_chat_thread`), else the mode its history last ran in,
/// else the profile's default, else Ask.
fn start_mode(chosen: Option<Mode>, replayed: Option<Mode>, profile_default: Option<Mode>) -> Mode {
    chosen.or(replayed).or(profile_default).unwrap_or_default()
}

/// Why `driver` cannot be started in `state`, as the thread says it.
fn not_ready_reason(driver: Driver, state: &Availability) -> String {
    let why = match state {
        Availability::Disabled => "is switched off",
        Availability::Detecting => "is still being detected",
        Availability::Missing | Availability::Ready(_) => "is not available",
    };
    format!("{} {why}.", driver.info().label)
}

fn configured_adapter(
    driver: Driver,
    program: &str,
    config: &crate::config::TerminalConfig,
    profile: &Profile,
) -> Result<std::boxed::Box<dyn Adapter>, String> {
    if driver == Driver::Local {
        let context = config.local_defaults.launch(&profile.local)?;
        Ok(std::boxed::Box::new(
            agent_core::local_agent::LocalAdapter::new().with_context(context),
        ))
    } else {
        Ok(make_adapter(driver, program))
    }
}

impl AgentTerminalWindow {
    pub(super) fn refresh_local_contexts(&self) {
        self.for_each_window(|window| {
            let updates: Vec<_> = {
                let config = window.config.borrow();
                window
                    .tabs
                    .borrow()
                    .iter()
                    .filter_map(|tab| {
                        let chat = tab.chat.as_ref()?;
                        let session = chat.slot.get()?;
                        if session.status().driver != Driver::Local {
                            return None;
                        }
                        let profile = thread_profile_or_new(
                            &config,
                            chat.running_profile_id().as_deref(),
                            Driver::Local,
                        );
                        Some((session, config.local_defaults.launch(&profile.local)))
                    })
                    .collect()
            };
            for (session, context) in updates {
                session.stage_local_context(context);
            }
        });
    }
}

/// The adapter for `driver`. Codex reports this app's version in `initialize`'s `clientInfo`.
fn make_adapter(driver: Driver, program: &str) -> std::boxed::Box<dyn Adapter> {
    match driver {
        Driver::Claude => std::boxed::Box::new(agent_core::claude::ClaudeAdapter::new()),
        Driver::Agy => std::boxed::Box::new(agent_core::agy::AgyAdapter::new(program.to_owned())),
        Driver::Codex => std::boxed::Box::new(
            agent_core::codex::CodexAdapter::new().client_version(env!("CARGO_PKG_VERSION")),
        ),
        Driver::Local => std::boxed::Box::new(agent_core::local_agent::LocalAdapter::new()),
    }
}

/// agy's approval socket: never. agy runs only in dangerous permissive mode (the skip flag, no
/// hook asking anything), shown as such in its thread; the session's forced state says why.
fn bind_approval(_hook: Result<(), String>, _thread: &str, _cwd: &str, _mode: Mode) -> Approval {
    Err(Some(crate::chat::session::AGY_PERMISSIVE_ONLY.to_owned()))
}

thread_local! {
    /// Independent launch proofs for the most recently checked home/directory pairs.
    static HOOK_VERDICTS: RefCell<crate::hook_config::HookCache> = RefCell::new(crate::hook_config::HookCache::default());
}

/// The fresh hooks check a launch of `driver` in `dir` waits for ([`check_hook`]), with the
/// profile's `env` less `clear`: agy's is read off the main thread now, never taken from the
/// cache; the other agents have none.
async fn launch_hook_verdict(
    driver: Driver,
    env: &[(String, String)],
    clear: &[String],
    dir: &str,
) -> Result<(), String> {
    match driver {
        Driver::Agy => {
            let hook_env = agent_env(env.to_vec(), clear);
            check_hook(crate::hook_config::HookTarget::new(
                &hook_env,
                Some(dir.to_owned().into()),
            ))
            .await
        }
        Driver::Claude | Driver::Codex | Driver::Local => Ok(()),
    }
}

/// Reads agy's hooks file off the main thread and remembers the verdict. A thread being built
/// awaits this; a switch to agy (which cannot wait) uses [`cached_hook_verdict`].
pub(super) async fn check_hook(target: crate::hook_config::HookTarget) -> Result<(), String> {
    let checked = target.clone();
    let verdict = off_main("the hooks check", move || {
        crate::hook_config::check_target(&target)
    })
    .await;
    HOOK_VERDICTS.with(|cache| cache.borrow_mut().remember(&checked, verdict.clone()));
    verdict
}

/// Seeds test proofs through the same cache write as the asynchronous launch check.
#[cfg(test)]
fn remember_hook_probe(
    target: crate::hook_config::HookTarget,
    probe: &crate::hook_config::HookProbe,
) {
    HOOK_VERDICTS.with(|cache| {
        cache
            .borrow_mut()
            .remember(&target, crate::hook_config::probe_verdict(probe))
    });
}

/// The last [`check_hook`] verdict. Fail-closed: before any check has finished it is an `Err`, so
/// agy starts without the skip flag rather than guess. An `Ok` only binds the socket and drives
/// the UI: it never passes the flag by itself, because the session proves the hook sources again,
/// off the main thread, right before every agy process it starts with the flag
/// (`ChatSession`'s `start_process`), and starts it hookless if that fails.
fn cached_hook_verdict(target: &crate::hook_config::HookTarget) -> Result<(), String> {
    HOOK_VERDICTS.with(|cache| cache.borrow().lookup(target))
}

/// A completed check is useful only if the launch still has the same proven sources.
fn hook_for_launch(checked: Result<(), String>, env: &AgentEnv, cwd: &str) -> Result<(), String> {
    cached_hook_verdict(&crate::hook_config::HookTarget::new(env, Some(cwd.into()))).and(checked)
}

/// The current agy profile's hook sources from the same cached resolution a switch uses. An
/// unresolved profile is not a reason to guess the app's home.
fn cached_agy_hook_target(
    cwd: Option<std::path::PathBuf>,
) -> Option<crate::hook_config::HookTarget> {
    let config = SharedConfig::default();
    let config = config.borrow();
    let profile = agent_profile_or_new(&config, Driver::Agy);
    let resolved = cached_agent(&profile)?;
    Some(agy_target_from(resolved, &config.clear_env, cwd))
}

/// The hook sources an agy process resolved as `resolved` (with `clear` removed from its
/// environment) reads in `cwd`. Says where to look; never a verdict.
fn agy_target_from(
    resolved: ResolvedAgent,
    clear: &[String],
    cwd: Option<std::path::PathBuf>,
) -> crate::hook_config::HookTarget {
    crate::hook_config::HookTarget::new(&agent_env(resolved.env, clear), cwd)
}

/// Whether a switch to agy in `cwd` would get its approval hook now, from the cached proof the
/// switch itself uses. Only for saying so beforehand: no check runs and nothing is bound.
fn agy_hook_ready(cwd: &str) -> bool {
    cached_agy_hook_target(Some(cwd.into())).is_some_and(|t| cached_hook_verdict(&t).is_ok())
}

/// Resolves the profile off the main thread before a refresh or Settings checks its hook.
pub(super) async fn agy_hook_target(
    cwd: Option<std::path::PathBuf>,
) -> crate::hook_config::HookTarget {
    let config = SharedConfig::default();
    let (profile, clear) = {
        let config = config.borrow();
        (
            agent_profile_or_new(&config, Driver::Agy),
            config.clear_env.clone(),
        )
    };
    let resolved = resolve_agent(profile).await;
    agy_target_from(resolved, &clear, cwd)
}

/// Every active agy environment and every possible switch target, without retaining env values.
fn hook_refresh_targets(
    directories: Vec<std::path::PathBuf>,
    mut active: Vec<crate::hook_config::HookTarget>,
    profile: crate::hook_config::HookTarget,
) -> Vec<crate::hook_config::HookTarget> {
    active.extend(directories.into_iter().map(|cwd| {
        let mut target = profile.clone();
        target.cwd = Some(cwd);
        target
    }));
    let mut seen = std::collections::HashSet::new();
    active.retain(|target| seen.insert(target.clone()));
    active
}

/// Explicitly checks each open thread's sources (window start, focus, the periodic refresh).
fn refresh_hook_verdict(
    directories: Vec<std::path::PathBuf>,
    active: Vec<crate::hook_config::HookTarget>,
) {
    glib::MainContext::default().spawn_local(async move {
        let profile = agy_hook_target(None).await;
        let targets = hook_refresh_targets(directories, active, profile);
        HOOK_VERDICTS.with(|cache| cache.borrow_mut().set_refresh_size(targets.len()));
        for target in targets {
            let _ = check_hook(target).await;
        }
    });
}

// ---------------------------------------------------------------------------------------------
// The sidebar
// ---------------------------------------------------------------------------------------------

/// A row's widget and the label holding its age, kept to update them without a rebuild.
struct DrawnRow {
    row: gtk4::ListBoxRow,
    age: Label,
}

impl DrawnRow {
    fn new(row: &gtk4::ListBoxRow) -> Self {
        let mut child = row.child().and_then(|line| line.first_child());
        let mut age = None;
        while let Some(widget) = child {
            child = widget.next_sibling();
            if widget.has_css_class("thread-age") {
                age = widget.downcast::<Label>().ok();
            }
        }
        Self {
            row: row.clone(),
            // Every row has one (`sidebar_row_widget`); a detached label keeps this total.
            age: age.unwrap_or_default(),
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Moves the sidebar's clock, so a test can age the rows.
    static CLOCK_SKEW_MS: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// The time the sidebar draws ages against.
fn sidebar_now() -> i64 {
    #[cfg(test)]
    {
        now_ms() + CLOCK_SKEW_MS.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        now_ms()
    }
}

/// How many times the sidebar was asked to refresh (the debug timing log numbers them).
static SIDEBAR_REFRESHES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(super) struct Sidebar {
    pub(super) root: gtk4::Box,
    pub(super) list: gtk4::ListBox,
    search: gtk4::SearchEntry,
    /// Row index → what it opens (`None` for a folder header).
    pub(super) keys: RefCell<Vec<Option<RowKey>>>,
    /// The folder groups the user expanded; every other one is drawn collapsed.
    expanded: RefCell<std::collections::HashSet<String>>,
    /// Set while the list is rebuilt, so selecting the current row is not taken as a click.
    rebuilding: std::cell::Cell<bool>,
    /// What the list on screen shows (`None`: nothing drawn yet), to skip or shrink a redraw.
    drawn: RefCell<Option<SidebarModel>>,
    /// The widgets of the rows in `drawn`, in the order [`SidebarModel::rows`] lists them.
    drawn_rows: RefCell<Vec<DrawnRow>>,
    /// The thread list has not loaded yet, so the list shows skeleton rows (its placeholder).
    loading: std::cell::Cell<bool>,
    /// Those skeleton rows.
    placeholder: gtk4::Widget,
    /// The list's placeholder once loaded: what an empty list or a search with no match says.
    empty: gtk4::Box,
    empty_title: Label,
    empty_hint: Label,
    /// The "In Messages" section and its toggle beside the search entry.
    messages: message_search::MessageSearch,
    /// Held for the sidebar's lifetime: the footer's usage indicator.
    _usage: Rc<UsageIndicator>,
}

/// The sidebar toggle's tooltip, and its accessible name: the same words without the F9 hint,
/// which a screen reader would speak as part of the name. Both follow the counts it reports.
fn set_toggle_words(toggle: &gtk4::ToggleButton, tooltip: &str) {
    toggle.set_tooltip_text(Some(tooltip));
    toggle.update_property(&[gtk4::accessible::Property::Label(&toggle_name(tooltip))]);
}

/// A sidebar toggle tooltip without its key hint (" (F9)" or " · F9").
fn toggle_name(tooltip: &str) -> String {
    tooltip.replace(" (F9)", "").replace(" · F9", "")
}

#[cfg(test)]
mod toggle_name_tests {
    use super::toggle_name;

    #[test]
    fn the_name_keeps_the_words_and_drops_the_key_hint() {
        assert_eq!(
            toggle_name("Show or Hide Threads (F9)"),
            "Show or Hide Threads"
        );
        assert_eq!(
            toggle_name("Show Threads (2 unread threads · F9)"),
            "Show Threads (2 unread threads)"
        );
    }
}

/// The row's own state: its error class, accessible name and description.
fn describe_row(widget: &gtk4::ListBoxRow, row: &SidebarRow, now: i64) {
    if row.badge == Some(Badge::Failed) {
        widget.add_css_class("thread-failed");
    } else {
        widget.remove_css_class("thread-failed");
    }
    let mut state = badge_text(row).unwrap_or_else(|| row.open.description().to_owned());
    if let Some(activity) = row
        .activity
        .filter(|a| matches!(a, ThreadActivity::Starting | ThreadActivity::Paused))
    {
        state = format!("{state}, {}", activity.tooltip());
    }
    if !row.tags.is_empty() {
        state = format!("{state}, tagged {}", tags_text(&row.tags));
    }
    if row.compare_source.is_some() {
        state.push_str(", comparison participant");
    }
    if let Some(schedule) = row.schedule {
        state = format!(
            "{state}, {}",
            crate::window::schedule_model::schedule_badge_description(schedule, now / 1000)
        );
    }
    widget.update_property(&[
        gtk4::accessible::Property::Label(&row.title),
        gtk4::accessible::Property::Description(&format!("{}, {state}", row.folder)),
    ]);
}

/// Moves what `fresh` draws into `row` and puts the focus back on the button that had it.
fn replace_row_contents(row: &gtk4::ListBoxRow, fresh: &gtk4::ListBoxRow) {
    let focused = row
        .root()
        .and_then(|root| root.focus())
        .filter(|focus| focus != row && focus.is_ancestor(row))
        .map(|focus| (focus.css_classes(), button_label(&focus)));
    let line = fresh.child();
    fresh.set_child(None::<&gtk4::Widget>);
    row.set_child(line.as_ref());
    if let Some((classes, label)) = focused {
        let same = |w: &gtk4::Widget| {
            button_label(w) == label
                && ["thread-close", "thread-delete", "tag-chip"]
                    .iter()
                    .any(|c| w.has_css_class(c) && classes.iter().any(|had| had == c))
        };
        let mut child = line
            .and_then(|line| line.first_child())
            .map(|w| w.upcast::<gtk4::Widget>());
        while let Some(widget) = child {
            if same(&widget) && widget.grab_focus() {
                return;
            }
            child = widget.next_sibling();
        }
        row.grab_focus();
    }
}

fn button_label(widget: &gtk4::Widget) -> Option<glib::GString> {
    widget.downcast_ref::<Button>().and_then(Button::label)
}

fn sidebar_focus_target(
    sidebar: &Sidebar,
    focus: &gtk4::Widget,
) -> Option<(RowKey, Option<&'static str>)> {
    let mut widget = Some(focus.clone());
    let mut control = None;
    while let Some(current) = widget {
        for class in ["thread-close", "thread-delete"] {
            if current.has_css_class(class) {
                control = Some(class);
            }
        }
        if let Some(row) = current.downcast_ref::<gtk4::ListBoxRow>() {
            if row.parent().as_ref() == Some(sidebar.list.upcast_ref()) {
                let index = usize::try_from(row.index()).ok()?;
                let key = sidebar.keys.borrow().get(index)?.clone()?;
                return Some((key, control));
            }
        }
        widget = current.parent();
    }
    None
}

impl AgentTerminalWindow {
    /// Builds the chat-first shell into `container`: the sidebar beside the (tab-bar-less) tab
    /// view, with an empty state when no page is open.
    pub(super) fn setup_shell(&self, container: &Box, tab_view: &adw::TabView) {
        let obj = self.obj();
        // Threads need a store; if not even an in-memory SQLite opens there is nothing to show.
        if let Err(e) = try_app_store() {
            let dialog = adw::AlertDialog::new(
                Some("Threads Are Unavailable"),
                Some(&format!(
                    "Agent Terminal cannot use SQLite on this system, so it cannot keep \
                     threads.\n\n{e}"
                )),
            );
            dialog.add_response("quit", "Quit");
            dialog.set_default_response(Some("quit"));
            dialog.set_close_response("quit");
            dialog.connect_response(
                None,
                glib::clone!(
                    #[weak]
                    obj,
                    move |_, _| {
                        if let Some(app) = obj.application() {
                            app.quit();
                        }
                    }
                ),
            );
            dialog.present(Some(obj.upcast_ref::<gtk4::Widget>()));
            return;
        }
        self.start_delegation();
        let split = adw::OverlaySplitView::new();
        split.set_vexpand(true);
        self.threads_width().apply(&split);
        // Dragging its inner edge sizes the sidebar.
        panel_resize::make_resizable(
            &split,
            glib::clone!(
                #[weak]
                obj,
                #[upgrade_or]
                THREADS_WIDTH,
                move || obj.imp().threads_width()
            ),
            PAGE_MIN_BESIDE_THREADS,
            glib::clone!(
                #[weak]
                obj,
                move |width| obj.imp().remember_threads_width(width)
            ),
        );
        let shown = !self.config.borrow().sidebar_collapsed;
        split.set_show_sidebar(shown);
        panel_resize::keep_shown_through_collapse(&split, shown);

        self.setup_thread_menu_actions();
        let sidebar = self.build_sidebar();
        split.set_sidebar(Some(&sidebar.root));

        let toast_overlay = adw::ToastOverlay::new();
        let pages = gtk4::Stack::new();
        pages.add_named(tab_view, Some("threads"));
        pages.add_named(&self.build_empty_state(&split), Some("empty"));
        // Threads from the last session are about to reopen: hold their space with a thread's
        // skeleton rather than flash the empty state first. Only for as long as that lasts
        // (`settle_pages` removes it): a stack is as large as its largest page.
        pages.set_transition_type(gtk4::StackTransitionType::Crossfade);
        pages.set_transition_duration(loading::CROSSFADE_MS);
        self.restoring_threads
            .set(!CHAT_RESTORED.with(std::cell::Cell::get));
        if self.restoring_threads.get() {
            pages.add_named(&loading::chat(), Some("loading"));
            pages.set_visible_child_name("loading");
        } else {
            pages.set_visible_child_name("empty");
        }
        toast_overlay.set_child(Some(&pages));
        toast_overlay.set_vexpand(true);
        split.set_content(Some(&toast_overlay));
        container.append(&split);
        *self.toast_overlay.borrow_mut() = Some(toast_overlay);
        *self.pages_stack.borrow_mut() = Some(pages);

        // Narrow windows overlay the sidebar instead of squeezing the thread.
        let breakpoint = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
            adw::BreakpointConditionLengthType::MaxWidth,
            SIDEBAR_COLLAPSE_SP,
            adw::LengthUnit::Px,
        ));
        breakpoint.add_setter(&split, "collapsed", Some(&true.to_value()));
        obj.add_breakpoint(breakpoint);

        // Keep this in step with an actual resize as well as the declarative breakpoint above.
        // In particular this covers a restored or Broadway-hosted window, where the window-level
        // breakpoint can retain its initial state after the allocation changes.
        let update_collapsed = {
            let split = split.downgrade();
            let obj = obj.downgrade();
            move || {
                // Not allocated yet: leave the breakpoint's state alone rather than force 0 px.
                if let (Some(split), Some(obj)) =
                    (split.upgrade(), obj.upgrade().filter(|o| o.width() > 0))
                {
                    split.set_collapsed(obj.width() as f64 <= SIDEBAR_COLLAPSE_SP);
                }
            }
        };
        update_collapsed();
        on_window_resized(obj.upcast_ref(), update_collapsed);

        if let Some(header) = self.header.borrow().as_ref() {
            let toggle = gtk4::ToggleButton::builder()
                .icon_name("at-sidebar-show-symbolic")
                .tooltip_text("Show or Hide Threads (F9)")
                .active(split.shows_sidebar())
                .build();
            set_toggle_words(&toggle, "Show or Hide Threads (F9)");
            split
                .bind_property("show-sidebar", &toggle, "active")
                .bidirectional()
                .build();
            // Shown or hidden, the sidebar changes the room a page has beside the Changes panel.
            split.connect_notify_local(
                Some("show-sidebar"),
                glib::clone!(
                    #[weak]
                    obj,
                    move |_, _| {
                        let imp = obj.imp();
                        imp.update_sidebar_toggle_attention();
                        imp.sync_diff_toggle();
                    }
                ),
            );
            // Only a user's toggle beside the pages is remembered: not the narrow-width overlay
            // closing itself, nor a click while it is laid over the page (as F9).
            toggle.connect_clicked(glib::clone!(
                #[weak]
                obj,
                move |t| {
                    let imp = obj.imp();
                    let overlaid = imp
                        .split_view
                        .borrow()
                        .as_ref()
                        .is_some_and(adw::OverlaySplitView::is_collapsed);
                    if !overlaid {
                        imp.remember_sidebar(t.is_active());
                    }
                    imp.update_sidebar_toggle_attention();
                }
            ));
            // The count while the sidebar is hidden, as the Changes toggle has; clicks go through.
            let badge = gtk4::Label::builder()
                .halign(gtk4::Align::End)
                .valign(gtk4::Align::Start)
                .can_target(false)
                .visible(false)
                .css_classes(["panel-count-badge"])
                .accessible_role(gtk4::AccessibleRole::Presentation)
                .build();
            let overlay = gtk4::Overlay::builder().child(&toggle).build();
            overlay.add_overlay(&badge);
            *self.sidebar_badge.borrow_mut() = Some(badge);
            match self.sidebar_slot.borrow().as_ref() {
                Some(slot) => slot.append(&overlay),
                None => header.pack_start(&overlay),
            }
            self.shell_controls
                .borrow_mut()
                .push(toggle.clone().upcast());
            *self.sidebar_toggle.borrow_mut() = Some(toggle);
        }
        *self.split_view.borrow_mut() = Some(split);
        *self.sidebar.borrow_mut() = Some(sidebar);

        self.wire_thread_pages(tab_view);
        self.watch_availability();
        self.watch_account_status();
        self.refresh_sidebar();
        // Relative times age; a minute is their resolution. Nobody sees them while the window is
        // hidden or minimised; a visible window keeps them current even unfocused, and regaining
        // focus refreshes once (`watch_availability`). Idle agents are stopped on the same minute,
        // hidden window or not.
        glib::timeout_add_seconds_local(
            60,
            glib::clone!(
                #[weak]
                obj,
                #[upgrade_or]
                glib::ControlFlow::Break,
                move || {
                    if obj.is_mapped() {
                        obj.imp().refresh_sidebar();
                    }
                    obj.imp().suspend_idle_threads();
                    obj.imp().continue_after_limits();
                    glib::ControlFlow::Continue
                }
            ),
        );
    }

    /// Stops the agent of every thread here that has been out of sight and idle for
    /// `idle_suspend_minutes`, to free its memory (hundreds of MB each). Its conversation
    /// resumes with the next prompt. Nothing is stored or added to its transcript; its row says
    /// "Paused" and its header "Paused: resumes when you send".
    pub(super) fn suspend_idle_threads(&self) {
        let minutes = self.config.borrow().idle_suspend_minutes;
        if minutes == 0 || self.is_closing() {
            return;
        }
        // Delegated workers idle as long give their process slots back the same way.
        if let Some(sup) = crate::delegation::supervisor() {
            sup.stop_idle_children(minutes);
        }
        let shown = self.shown_thread.borrow().clone();
        let now = std::time::Instant::now();
        // Collected first: a session stopping must not find the registry borrowed.
        type Due = (String, Rc<ChatSession>, Option<ChatView>);
        let due: Vec<Due> = self
            .tabs
            .borrow()
            .iter()
            .filter_map(|t| t.chat.as_ref())
            .filter(|c| {
                suspension_due(
                    minutes,
                    now.saturating_duration_since(c.last_seen.get()),
                    shown.as_deref() == Some(c.thread.as_str()),
                    c.holds_suspension(),
                )
            })
            .filter_map(|c| c.slot.get().map(|s| (c.thread.clone(), s, c.view.clone())))
            .collect();
        let mut paused = false;
        for (thread, session, view) in due {
            if session.suspend_if_idle() {
                info!(
                    "Stopped the idle agent of thread {thread} ({minutes} min out of sight); it resumes with the next prompt"
                );
                paused = true;
                // The suspension is silent (no event reaches the view): its header is told.
                if let Some(view) = view {
                    view.refresh_status();
                }
            }
        }
        if paused {
            self.refresh_sidebar();
        }
        self.release_suspended_views();
    }

    /// Lets go of the view, and with it the model, of each thread whose agent is suspended, that
    /// is out of sight and has nothing pending. The session stays; showing the page builds the
    /// view again from the store ([`Self::ensure_built`]).
    pub(super) fn release_suspended_views(&self) {
        if self.is_closing() || self.obj().visible_dialog().is_some() {
            return;
        }
        let shown = self.shown_thread.borrow().clone();
        // The thread terminal text is sent to.
        let target = self.last_chat_key.get();
        let due: Vec<adw::TabPage> = self
            .tabs
            .borrow()
            .iter()
            .filter(|t| target != Some(t.key) && t.remote.is_none())
            .filter(|t| !t.diff_panel.holds_pending())
            .filter(|t| {
                t.chat.as_ref().is_some_and(|c| {
                    c.view.as_ref().is_some_and(|v| !v.holds_unsaved())
                        && shown.as_deref() != Some(c.thread.as_str())
                        && !c.holds_suspension()
                        && c.limit_wait.is_none()
                        && c.pending_scheduled.is_empty()
                        && c.pending_jump.is_none()
                        && c.slot.get().is_some_and(|s| s.lifecycle().suspended)
                })
            })
            .map(|t| t.page.clone())
            .collect();
        for page in due {
            let Some(panel) = self.with_page_tab(&page, |t| t.diff_panel.clone()) else {
                continue;
            };
            let released = self.with_page_chat_mut(&page, |chat| {
                *chat.slot.view.borrow_mut() = None;
                (chat.view.take(), chat.holder.clone())
            });
            let Some((Some(view), holder)) = released else {
                continue;
            };
            panel.clear_thread_pages();
            holder.remove(&view);
            let skeleton = loading::chat();
            loading::settle(&skeleton);
            holder.append(&skeleton);
        }
    }

    /// The usage reading a limit wait of `chat` reads: its vendor's, kept per agent
    /// ([`AccountStatus`]). `None` when its process was launched with no vendor quota (on a model
    /// server, the Local agent): another thread's reading of the vendor says nothing of it, so its
    /// wait ends on its back-off alone. Settings moving the profile since change nothing for that
    /// process.
    fn limit_snapshot(&self, chat: &ChatTab) -> Option<crate::account_status::Snapshot> {
        limit_source(chat.driver, chat.slot.get().as_deref())
            .has_vendor_quota()
            .then(|| AccountStatus::shared().snapshot(chat.driver))
    }

    /// `thread`'s agent refused its work over its usage limit
    /// ([`agent_core::limit_wait::limit_refused`]); `reset`: when it said the limit resets.
    /// Unless Settings turned it off or the thread is a delegated worker, the thread waits for
    /// the limit to be over and continues
    /// ([`Self::continue_after_limits`]). A wait already running learns a later reset time from
    /// another refusal only: a quota reading may name a window the thread does not use.
    fn arm_limit_wait(&self, thread: &str, reset: Option<i64>) {
        if !self.config.borrow().continue_after_limit {
            return;
        }
        let session = self
            .tabs
            .borrow()
            .iter()
            .filter_map(|t| t.chat.as_ref())
            .find(|c| c.thread == thread)
            .and_then(|c| c.slot.get());
        // A thread on another machine does not wait: this machine's usage readings say nothing
        // of the account there, and its continuation would start the agent there unasked. The
        // user's next message continues it.
        if session.is_none_or(|s| s.is_delegated_child() || s.is_remote()) {
            return;
        }
        let now = crate::freshness::now_epoch();
        let mut tabs = self.tabs.borrow_mut();
        let Some(chat) = tabs
            .iter_mut()
            .filter_map(|t| t.chat.as_mut())
            .find(|c| c.thread == thread)
        else {
            return;
        };
        // What the agent's windows hold now names what stopped the thread, and which stale copies
        // this refusal disproves.
        let held = self
            .limit_snapshot(chat)
            .map(|snap| limit_windows(&snap.windows))
            .unwrap_or_default();
        // A refused continuation holds the thread longer each time, whatever its windows say:
        // the record outlives the wait it ended.
        let gap = chat.limit.backoff();
        let wait = match chat.limit_wait.take() {
            Some(mut wait) => {
                wait.learn(reset, now, &held);
                wait
            }
            None => {
                info!(
                    "thread {thread} waits for its usage limit to reset (reset time known: {}, \
                     back-off: {gap} s)",
                    reset.is_some()
                );
                LimitWait::new(reset, now, &held)
            }
        };
        let wait = chat.limit_wait.insert(wait);
        wait.back_off(now, gap);
        chat.show_limit_wait(now);
        // Sub-agent news waits too: the limit would refuse the turn it started.
        if let Some(session) = chat.slot.get() {
            session.set_limit_wait(true);
        }
    }

    /// "Don't Continue": `thread` stops waiting for its usage limit (until it hits it again).
    pub(super) fn cancel_limit_wait(&self, thread: &str) {
        let mut tabs = self.tabs.borrow_mut();
        if let Some(chat) = tabs
            .iter_mut()
            .filter_map(|t| t.chat.as_mut())
            .find(|c| c.thread == thread && c.limit_wait.is_some())
        {
            chat.end_limit_wait();
            info!("thread {thread} will not continue on its own after its usage limit");
        }
    }

    /// Settings turned continuing after a usage limit off: no thread here waits any more.
    pub(super) fn cancel_limit_waits(&self) {
        for chat in self
            .tabs
            .borrow_mut()
            .iter_mut()
            .filter_map(|t| t.chat.as_mut())
        {
            chat.end_limit_wait();
        }
    }

    /// The minute's check of the threads waiting for a usage limit: one whose limit is over
    /// continues (its agent is started again if it is gone); one with no reset time asks for a
    /// prompt-less usage reading now and then. A thread that cannot take the prompt now (a turn,
    /// a prompt or an approval in the way) is tried again on the next minute.
    pub(super) fn continue_after_limits(&self) {
        if !self.config.borrow().continue_after_limit || self.is_closing() {
            return;
        }
        let now = crate::freshness::now_epoch();
        let status = AccountStatus::shared();
        let mut probe: Vec<Driver> = Vec::new();
        let mut due: Vec<(String, Rc<ChatSession>)> = Vec::new();
        for chat in self
            .tabs
            .borrow_mut()
            .iter_mut()
            .filter_map(|t| t.chat.as_mut())
        {
            let driver = chat.driver;
            if chat.limit_wait.is_none() {
                continue;
            }
            // None for a thread with no vendor quota: never probed, its wait ends on its back-off.
            let snap = self.limit_snapshot(chat);
            let windows = snap
                .as_ref()
                .map(|s| limit_windows(&s.windows))
                .unwrap_or_default();
            // When quota windows last arrived: an account-only update moves `read_at`, not this.
            let reading = snap
                .as_ref()
                .and_then(|s| s.updated_at)
                .map(|at| (at, windows.as_slice()));
            let Some(wait) = chat.limit_wait.as_mut() else {
                continue;
            };
            match wait.step(now, reading) {
                Step::Wait => {}
                Step::Probe if snap.is_some() && !probe.contains(&driver) => probe.push(driver),
                Step::Probe => {}
                Step::Continue => {
                    if let Some(session) = chat.slot.get() {
                        due.push((chat.thread.clone(), session));
                    }
                }
            }
            chat.show_limit_wait(now);
        }
        if !probe.is_empty() {
            let known = ModelCatalog::shared().last_targets();
            // An agent on a model server has no vendor quota to read: never probed for one.
            let targets = crate::probe::ProbeTargets::new(
                probe
                    .into_iter()
                    .filter(|d| known.provider(*d).is_none())
                    .filter_map(|d| known.get(d).map(|t| (d, t.clone())))
                    .collect(),
            );
            status.refresh_if_older_than(&targets, 60, now);
        }
        // No borrow is held: a session may call back into the window.
        for (thread, session) in due {
            match session.continue_after_limit() {
                ContinueOutcome::Started => {
                    info!("thread {thread} continues: its usage limit has reset");
                    // A refusal before the agent works again is one of this continuation.
                    self.with_chat_mut(&thread, |c| c.limit.continued());
                    self.end_limit_wait_of(&thread);
                }
                ContinueOutcome::Busy => {}
                ContinueOutcome::Refused => self.end_limit_wait_of(&thread),
            }
        }
    }

    fn end_limit_wait_of(&self, thread: &str) {
        if let Some(chat) = self
            .tabs
            .borrow_mut()
            .iter_mut()
            .filter_map(|t| t.chat.as_mut())
            .find(|c| c.thread == thread)
        {
            chat.end_limit_wait();
        }
    }

    fn remember_sidebar(&self, shown: bool) {
        if self.config.borrow().sidebar_collapsed == !shown {
            return;
        }
        self.config.borrow_mut().sidebar_collapsed = !shown;
        self.schedule_config_save();
    }

    /// F9.
    pub(super) fn toggle_sidebar(&self) {
        let split = self.split_view.borrow().clone();
        if let Some(split) = split {
            let shown = !split.shows_sidebar();
            split.set_show_sidebar(shown);
            // Collapsed (narrow) mode overlays it; that is not a preference to keep.
            if !split.is_collapsed() {
                self.remember_sidebar(shown);
            }
        }
    }

    /// When the sidebar is collapsed or hidden, updates the toggle button's attention state
    /// (pulsing amber glow for blocking approvals/questions, or unread accent for completed turns).
    pub(super) fn update_sidebar_toggle_attention(&self) {
        let Some(toggle) = self.sidebar_toggle.borrow().clone() else {
            return;
        };
        let sidebar_shown = self
            .split_view
            .borrow()
            .as_ref()
            .is_some_and(|s| s.shows_sidebar());
        let counts = (!sidebar_shown).then(|| self.sidebar_attention_counts());
        if let Some(badge) = self.sidebar_badge.borrow().as_ref() {
            let (needs, unread) = counts.unwrap_or((0, 0));
            match super::sidebar_badge(sidebar_shown, needs, unread) {
                Some((text, attention)) => {
                    badge.set_text(&text);
                    if attention {
                        badge.add_css_class("attention");
                    } else {
                        badge.remove_css_class("attention");
                    }
                    badge.set_visible(true);
                }
                None => badge.set_visible(false),
            }
        }
        if sidebar_shown {
            toggle.remove_css_class("needs-attention");
            toggle.remove_css_class("has-unread");
            set_toggle_words(&toggle, "Show or Hide Threads (F9)");
            return;
        }
        let (needs_attn, unread) = counts.unwrap_or((0, 0));

        if needs_attn > 0 {
            toggle.add_css_class("needs-attention");
            toggle.remove_css_class("has-unread");
            let text = match needs_attn {
                1 => "Show Threads (1 thread needs approval · F9)".to_string(),
                n => format!("Show Threads ({n} threads need approval · F9)"),
            };
            set_toggle_words(&toggle, &text);
        } else if unread > 0 {
            toggle.remove_css_class("needs-attention");
            toggle.add_css_class("has-unread");
            let text = match unread {
                1 => "Show Threads (1 unread thread · F9)".to_string(),
                n => format!("Show Threads ({n} unread threads · F9)"),
            };
            set_toggle_words(&toggle, &text);
        } else {
            toggle.remove_css_class("needs-attention");
            toggle.remove_css_class("has-unread");
            set_toggle_words(&toggle, "Show or Hide Threads (F9)");
        }
    }

    /// Threads other than the one on show that need approval, and that are unread.
    fn sidebar_attention_counts(&self) -> (usize, usize) {
        let rows = self.sidebar_rows();
        let selected = self.selected_row_key();
        let focused = self.obj().is_active();
        let needs = rows
            .iter()
            .filter(|r| needs_attention(r, selected.as_ref(), focused))
            .count();
        let unread = rows
            .iter()
            .filter(|r| Some(&r.key) != selected.as_ref() && r.badge == Some(Badge::Unread))
            .count();
        (needs, unread)
    }

    fn build_empty_state(&self, split: &adw::OverlaySplitView) -> gtk4::Widget {
        let obj = self.obj();
        let page = adw::StatusPage::builder()
            .title("No thread open")
            .description(
                "Start a new thread, or pick one from the sidebar.\n\
                 Ctrl+Shift+T new thread · Ctrl+Shift+G new thread in an isolated worktree · F9 threads",
            )
            .vexpand(true)
            .build();
        page.set_paintable(Some(&crate::icons::hero_paintable(
            crate::icons::APP_ART,
            128,
            &page,
        )));
        let new = Button::builder()
            .label("New Thread")
            .halign(Align::Center)
            .css_classes(["suggested-action", "pill"])
            .build();
        new.connect_clicked(glib::clone!(
            #[weak]
            obj,
            move |_| obj.imp().new_tab()
        ));
        let actions = Box::new(gtk4::Orientation::Vertical, 8);
        actions.append(&new);
        let show = Button::builder()
            .label("Show Threads")
            .halign(Align::Center)
            .tooltip_text("Show existing threads (F9, Ctrl+Shift+B)")
            .build();
        split
            .bind_property("show-sidebar", &show, "visible")
            .invert_boolean()
            .sync_create()
            .build();
        show.connect_clicked(glib::clone!(
            #[weak]
            obj,
            #[weak]
            split,
            move |_| {
                split.set_show_sidebar(true);
                if !split.is_collapsed() {
                    obj.imp().remember_sidebar(true);
                }
                if let Some(sidebar) = obj.imp().sidebar.borrow().as_ref() {
                    sidebar.search.grab_focus();
                }
            }
        ));
        actions.append(&show);
        // Shown once the last session's open threads are known, and only when there are some
        // that "Reopen Last Thread" (off) did not reopen.
        let reopen = Button::builder()
            .halign(Align::Center)
            .css_classes(["pill"])
            .tooltip_text("Open the threads that were open when Agent Terminal last closed")
            .visible(false)
            .build();
        reopen.connect_clicked(glib::clone!(
            #[weak]
            obj,
            move |_| obj.imp().reopen_last_session()
        ));
        actions.insert_child_after(&reopen, Some(&new));
        *self.reopen_button.borrow_mut() = Some(reopen);
        self.update_reopen_offer();
        page.set_child(Some(&actions));
        page.upcast()
    }

    /// Shows the empty state's reopen offer while the last session left threads to reopen
    /// ([`LAST_SESSION`]), and hides it otherwise.
    fn update_reopen_offer(&self) {
        let Some(button) = self.reopen_button.borrow().clone() else {
            return;
        };
        let offer = LAST_SESSION.with(|s| s.borrow().as_ref().and_then(|l| reopen_offer(l.count)));
        match offer {
            Some(label) => {
                button.set_label(&label);
                button.set_visible(true);
            }
            None => button.set_visible(false),
        }
    }

    /// The empty state's "Reopen N threads from your last session": reopens the saved layout
    /// (whatever "Reopen Last Thread" says) against the threads that still exist now, read off
    /// the main thread. Offered once: the snapshot is spent.
    fn reopen_last_session(&self) {
        let Some(last) = LAST_SESSION.with(|s| s.borrow_mut().take()) else {
            return;
        };
        self.for_each_window(|window| window.update_reopen_offer());
        let obj = self.obj().downgrade();
        let before = self.thread_pages();
        glib::MainContext::default().spawn_local(async move {
            let threads = store_job(|store| store.list_threads(false)).await;
            let Some(obj) = obj.upgrade() else { return };
            let imp = obj.imp();
            match threads {
                Some(Ok(threads)) => {
                    if !imp.reopen_saved(Some(last.saved), threads, before, true) {
                        imp.show_toast("Those threads are no longer in the list");
                    }
                }
                failed => {
                    if let Some(Err(e)) = failed {
                        warn!("Cannot list threads to reopen: {e}");
                    }
                    // Nothing was reopened: the offer stands.
                    LAST_SESSION.with(|s| *s.borrow_mut() = Some(last));
                    imp.for_each_window(|window| window.update_reopen_offer());
                    imp.show_toast("Could not read the thread list. Try again.");
                }
            }
            imp.settle_pages();
        });
    }

    fn build_sidebar(&self) -> Rc<Sidebar> {
        let obj = self.obj();
        // A landmark a screen reader can jump to (F6 cycles to it too).
        let root = Box::builder()
            .orientation(Orientation::Vertical)
            .css_classes(["thread-sidebar"])
            .accessible_role(gtk4::AccessibleRole::Navigation)
            .build();
        root.update_property(&[gtk4::accessible::Property::Label("Threads")]);
        let top = Box::builder()
            .orientation(Orientation::Horizontal)
            .spacing(6)
            .margin_top(8)
            .margin_bottom(6)
            .margin_start(8)
            .margin_end(8)
            .build();
        let search = gtk4::SearchEntry::builder()
            .placeholder_text("Search threads")
            .hexpand(true)
            .build();
        // New Thread is the header's "+", visible whether or not the sidebar is.
        top.append(&search);
        let messages = message_search::MessageSearch::new();
        top.append(&messages.toggle);
        root.append(&top);

        let list = gtk4::ListBox::builder()
            .selection_mode(gtk4::SelectionMode::Single)
            .css_classes(["navigation-sidebar", "thread-list"])
            .build();
        list.update_property(&[gtk4::accessible::Property::Label("Thread list")]);
        // Until the first load lands (`refresh_sidebar`), rows in the shape of the real ones.
        let placeholder = loading::sidebar_rows();
        list.set_placeholder(Some(&placeholder));
        // The thread rows, then (while messages are searched too) the hits in what was said.
        let content = Box::builder().orientation(Orientation::Vertical).build();
        content.append(&list);
        content.append(&messages.section);
        let scrolled = ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vexpand(true)
            .child(&content)
            .build();
        root.append(&scrolled);

        let footer = Box::builder()
            .orientation(Orientation::Vertical)
            .css_classes(["sidebar-footer"])
            .build();
        let archived = gtk4::ToggleButton::builder()
            .label("Show Archived")
            .tooltip_text("Also list archived threads")
            .css_classes(["flat", "caption"])
            .halign(Align::Start)
            .build();
        archived.connect_toggled(glib::clone!(
            #[weak]
            obj,
            move |button| {
                let imp = obj.imp();
                imp.show_archived.set(button.is_active());
                imp.refresh_sidebar();
                imp.message_search_changed();
            }
        ));
        footer.append(&archived);
        // Every agent's usage and account, updated on every turn.
        let usage = UsageIndicator::new(AccountStatus::shared(), None);
        // Side by side, two agents' meters made the sidebar wider than its maximum.
        usage.stack_agents();
        footer.append(usage.widget());
        root.append(&footer);

        let empty_title = Label::builder()
            .wrap(true)
            .justify(gtk4::Justification::Center)
            .css_classes(["heading"])
            .build();
        let empty_hint = Label::builder()
            .wrap(true)
            .justify(gtk4::Justification::Center)
            .css_classes(["dim-label", "caption"])
            .build();
        let empty = Box::builder()
            .orientation(Orientation::Vertical)
            .spacing(4)
            .margin_top(24)
            .margin_start(12)
            .margin_end(12)
            .build();
        empty.append(&empty_title);
        empty.append(&empty_hint);
        let sidebar = Rc::new(Sidebar {
            root,
            list: list.clone(),
            search: search.clone(),
            keys: RefCell::new(Vec::new()),
            expanded: RefCell::new(std::collections::HashSet::new()),
            rebuilding: std::cell::Cell::new(false),
            drawn: RefCell::new(None),
            drawn_rows: RefCell::new(Vec::new()),
            loading: std::cell::Cell::new(true),
            placeholder,
            empty,
            empty_title,
            empty_hint,
            messages,
            _usage: usage,
        });
        self.connect_message_search(&sidebar.messages);
        search.connect_search_changed(glib::clone!(
            #[weak]
            obj,
            move |_| {
                let imp = obj.imp();
                imp.refresh_sidebar();
                imp.message_search_changed();
            }
        ));
        let weak_sidebar = Rc::downgrade(&sidebar);
        list.connect_row_activated(glib::clone!(
            #[weak]
            obj,
            move |_, row| {
                let Some(sidebar) = weak_sidebar.upgrade() else {
                    return;
                };
                if sidebar.rebuilding.get() {
                    return;
                }
                let key = usize::try_from(row.index())
                    .ok()
                    .and_then(|i| sidebar.keys.borrow().get(i).cloned().flatten());
                if let Some(key) = key {
                    obj.imp().open_row(&key);
                }
            }
        ));
        self.install_thread_menu_triggers(&sidebar);
        sidebar
    }

    /// Opens (or shows) what a sidebar row stands for.
    fn open_row(&self, key: &RowKey) {
        match key {
            RowKey::Thread(id) => {
                self.open_thread(id, true);
            }
            RowKey::Terminal(key) => {
                self.show_tab(*key);
            }
        }
        // In the narrow overlay mode, picking a thread is done with the sidebar.
        if let Some(split) = self.split_view.borrow().as_ref() {
            if split.is_collapsed() {
                split.set_show_sidebar(false);
            }
        }
    }

    /// The rows the sidebar shows: every stored thread, with the live state of the open ones,
    /// and the open terminal pages.
    pub(super) fn sidebar_rows(&self) -> Vec<SidebarRow> {
        // From the last load: the sidebar never reads the store on the main thread.
        let summaries = self.summaries.borrow().clone().unwrap_or_default();
        let colours = self.tag_colours.borrow();
        let tabs = self.tabs.borrow();
        // Looked up once per summary, not scanned for: the first open tab of a thread wins.
        let mut open: HashMap<&str, &TabState> = HashMap::new();
        for tab in tabs.iter() {
            if let Some(chat) = tab.chat.as_ref() {
                open.entry(chat.thread.as_str()).or_insert(tab);
            }
        }
        let mut rows: Vec<SidebarRow> = summaries
            .into_iter()
            .map(|s| {
                let tab = open.get(s.id.as_str()).copied();
                let chat = tab.and_then(|t| t.chat.as_ref());
                // An open thread's own mark is live; a closed one's is the store's.
                let error = chat.map_or(&s.error, |c| &c.error).reason();
                let badge = match chat {
                    Some(c) => badge_for(
                        c.running,
                        c.background_work(
                            crate::delegation::supervisor().is_some_and(|s| s.root_busy(&c.thread)),
                        ),
                        c.waiting_on_user(),
                        c.rate_limited,
                        error.is_some(),
                        c.unread,
                    ),
                    // A closed thread with events nobody has seen.
                    None => badge_for(
                        false,
                        false,
                        false,
                        false,
                        error.is_some(),
                        s.unread && s.updated_at > 0,
                    ),
                };
                let title = match chat {
                    Some(c) if !c.title.is_empty() => c.title.clone(),
                    _ => display_title(&s.title).to_owned(),
                };
                // A thread on another machine groups under `alias:/path`, never a local folder.
                let (folder, remote) = thread_folder_label(&s.cwd);
                SidebarRow {
                    key: RowKey::Thread(s.id.clone()),
                    title,
                    folder,
                    updated_ms: s.updated_at,
                    driver: chat
                        .map(|c| c.driver)
                        .or_else(|| s.driver.as_deref().and_then(parse_driver)),
                    badge,
                    schedule: if remote {
                        None
                    } else {
                        self.schedule_badges
                            .borrow()
                            .as_ref()
                            .map(|badges| badges.get(&s.id).copied())
                            .unwrap_or(Some(crate::window::sidebar_model::ScheduleBadge::Unknown))
                    },
                    activity: chat.and_then(ChatTab::activity),
                    background: chat
                        .map(|c| {
                            c.background
                                .iter()
                                .map(|t| t.description.clone().unwrap_or_default())
                                .collect()
                        })
                        .unwrap_or_default(),
                    open: if tab.is_some() {
                        OpenState::Here
                    } else if thread_owner(&s.id).is_some() {
                        OpenState::Elsewhere
                    } else {
                        OpenState::Closed
                    },
                    archived: s.archived,
                    pin_rank: s.pin_rank,
                    remote,
                    tags: row_tags(&s.tags, &colours),
                    compare_source: self.compare_sources.borrow().get(&s.id).cloned(),
                    changed_files: tab
                        .and_then(|t| t.session_stat)
                        .map_or(0, |stat| stat.files),
                    error,
                }
            })
            .collect();
        for tab in tabs.iter().filter(|t| t.chat.is_none()) {
            rows.push(SidebarRow {
                key: RowKey::Terminal(tab.key),
                title: tab.page.title().to_string(),
                // A remote page groups under its machine and folder there, never a local one.
                folder: tab
                    .remote
                    .as_ref()
                    .map_or_else(|| tab.dir.clone(), super::RemoteTab::title),
                updated_ms: tab
                    .started_at
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0),
                driver: None,
                badge: tab.page.needs_attention().then_some(Badge::Unread),
                schedule: None,
                activity: None,
                background: Vec::new(),
                open: OpenState::Here,
                archived: false,
                pin_rank: None,
                remote: tab.remote.is_some(),
                tags: Vec::new(),
                compare_source: None,
                changed_files: tab.session_stat.map_or(0, |stat| stat.files),
                error: None,
            });
        }
        rows
    }

    /// The thread list changed in the store (a thread made, renamed, archived, deleted, or its
    /// events moved it): load it again, off the main thread, and redraw when it lands. Bursts
    /// coalesce into one more load. With no file store (memory, tests) it loads in place.
    pub(super) fn reload_summaries(&self) {
        if !store_is_async() {
            let store = app_store();
            let list = store.list_threads(true).unwrap_or_else(|e| {
                warn!("Cannot list threads: {e}");
                Vec::new()
            });
            *self.tag_colours.borrow_mut() = store.tag_colours().unwrap_or_else(|e| {
                warn!("Cannot read the tag colours: {e}");
                Default::default()
            });
            *self.summaries.borrow_mut() = Some(list);
            *self.compare_sources.borrow_mut() = store.compare_sources().unwrap_or_else(|e| {
                warn!("Cannot read comparison groups: {e}");
                Default::default()
            });
            self.refresh_sidebar();
            self.message_search_threads_changed();
            self.refresh_schedule_status();
            return;
        }
        if self.summaries_loading.replace(true) {
            self.summaries_stale.set(true);
            return;
        }
        let obj = self.obj().downgrade();
        glib::MainContext::default().spawn_local(async move {
            loop {
                let loaded = store_job(|store| -> agent_kit::store::Result<_> {
                    let list = store.list_threads(true)?;
                    // Cosmetic: an unreadable value draws every tag plain, never fails the list.
                    let colours = store.tag_colours().unwrap_or_else(|e| {
                        warn!("Cannot read the tag colours: {e}");
                        Default::default()
                    });
                    let comparisons = store.compare_sources().unwrap_or_else(|e| {
                        warn!("Cannot read comparison groups: {e}");
                        Default::default()
                    });
                    Ok((list, colours, comparisons))
                })
                .await;
                let Some(obj) = obj.upgrade() else { return };
                let imp = obj.imp();
                match loaded {
                    Some(Ok((list, colours, comparisons))) => {
                        *imp.tag_colours.borrow_mut() = colours;
                        *imp.summaries.borrow_mut() = Some(list);
                        *imp.compare_sources.borrow_mut() = comparisons;
                    }
                    Some(Err(e)) => {
                        warn!("Cannot list threads: {e}");
                        // Nothing is on its way: the skeleton rows hold still.
                        if let Some(sidebar) = imp.sidebar.borrow().as_ref() {
                            loading::settle(&sidebar.placeholder);
                        }
                    }
                    None => {}
                }
                if imp.summaries_stale.replace(false) {
                    continue;
                }
                imp.summaries_loading.set(false);
                imp.refresh_sidebar();
                imp.message_search_threads_changed();
                imp.refresh_schedule_status();
                return;
            }
        });
    }

    /// Runs a store write on the store writer (in order with the threads' own writes), logs a
    /// failure, then reloads the thread list.
    pub(super) fn write_store(
        &self,
        what: &'static str,
        job: impl FnOnce(&Store) -> agent_kit::store::Result<()> + Send + 'static,
    ) {
        self.write_store_then(what, job, |_, _| {});
    }

    /// [`Self::write_store`], then `answered` with the writer's receipt once it has one: what a
    /// caller shows only once the write has landed (or failed). `None`: the writer is gone or
    /// far behind (the write may still land; the list reloads if it does). A failure is logged
    /// and the thread list reloaded before `answered` runs, which it does only while the window
    /// is still there.
    pub(super) fn write_store_then<T: Send + 'static>(
        &self,
        what: &'static str,
        job: impl FnOnce(&Store) -> agent_kit::store::Result<T> + Send + 'static,
        answered: impl FnOnce(&Self, Option<agent_kit::store::Result<T>>) + 'static,
    ) {
        let obj = self.obj().downgrade();
        glib::MainContext::default().spawn_local(async move {
            let reload = obj.clone();
            let late = move || {
                if let Some(obj) = reload.upgrade() {
                    obj.imp().reload_summaries();
                }
            };
            let outcome = write_job_or_late(what, job, late).await;
            if let Some(Err(e)) = &outcome {
                warn!("Cannot {what}: {e}");
            }
            if let Some(obj) = obj.upgrade() {
                let imp = obj.imp();
                imp.reload_summaries();
                answered(imp, outcome);
            }
        });
    }

    /// A stored thread's summary: from the loaded list, else (a thread made a moment ago) a
    /// one-row read, after the store writer has committed what is queued (the thread's creation
    /// may still be on its way).
    /// Whether `thread`'s folder is on another machine (an unreadable `ssh://` one included), as
    /// its open page or the cached list knows it.
    pub(super) fn thread_is_remote(&self, thread: &str) -> bool {
        self.with_thread_tab(thread, |t| t.remote.is_some())
            .unwrap_or(false)
            || self.summaries.borrow().as_ref().is_some_and(|list| {
                list.iter()
                    .any(|s| s.id == thread && agent_core::remote::is_remote_cwd(&s.cwd))
            })
    }

    /// Refuses, with a toast saying why, a switch of `thread` to another agent or profile (or a
    /// continuation in one) when the thread is on another machine: the probe found its own
    /// agent's CLI there, and a profile's environment and model server are this machine's. True
    /// when refused; nothing (no stop, no store write) has happened then.
    pub(super) fn refuse_remote_switch(&self, thread: &str) -> bool {
        if !self.thread_is_remote(thread) {
            return false;
        }
        self.show_toast(REMOTE_KEEPS_AGENT);
        true
    }

    pub(super) fn summary_of(&self, thread: &str) -> Option<agent_kit::store::ThreadSummary> {
        let cached = self
            .summaries
            .borrow()
            .as_ref()
            .and_then(|l| l.iter().find(|s| s.id == thread).cloned());
        cached.or_else(|| {
            app_handle()
                .read(|s| s.thread_summary(thread))
                .ok()
                .and_then(Result::ok)
                .flatten()
        })
    }

    /// Redraws the sidebar from what is loaded, with the live state of the open pages. Cheap: a
    /// few dozen rows, rebuilt on state changes. Nothing loaded yet: asks for the load.
    pub(super) fn refresh_sidebar(&self) {
        let started = std::time::Instant::now();
        self.redraw_sidebar();
        self.refresh_compare_strips();
        super::super::agents::changed();
        let calls = SIDEBAR_REFRESHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let rows = self
            .sidebar
            .borrow()
            .as_ref()
            .map_or(0, |s| s.drawn_rows.borrow().len());
        debug!(
            "sidebar refresh #{calls}: {rows} rows in {:.2} ms",
            started.elapsed().as_secs_f64() * 1000.0
        );
    }

    /// Does the work of [`Self::refresh_sidebar`].
    fn redraw_sidebar(&self) {
        let Some(sidebar) = self.sidebar.borrow().clone() else {
            return;
        };
        if self.summaries.borrow().is_none() {
            // The load redraws when it lands (at once when there is no file store).
            self.reload_summaries();
            return;
        }
        if sidebar.loading.replace(false) {
            sidebar.list.set_placeholder(Some(&sidebar.empty));
            loading::reveal(&sidebar.list);
        }
        let rows = self.sidebar_rows();
        let selected = self.selected_row_key();
        let focused = self.obj().is_active();
        let query = sidebar.search.text().to_string();
        let parsed = SearchQuery::parse(&query);
        let (title, hint) = empty_sidebar_text(&parsed);
        sidebar.empty_title.set_text(title);
        sidebar.empty_hint.set_text(hint);
        let sections = sidebar_sections(rows, &parsed, self.show_archived.get());
        let pinned_active = sections.pinned_active();
        let SidebarSections {
            pinned,
            active,
            groups,
        } = sections;
        let groups = fold_groups(
            groups,
            &sidebar.expanded.borrow(),
            !parsed.is_empty(),
            selected.as_ref(),
        );
        let model = SidebarModel {
            pinned,
            pinned_active,
            active,
            groups,
            selected,
            focused,
            query,
        };
        let now = sidebar_now();
        // Widgets that already show these rows are kept: a redraw replaces nothing the user may
        // be holding (focus, a press, an open menu, a rename), and costs a few label writes.
        let redraw = redraw_for(sidebar.drawn.borrow().as_ref(), &model);
        if redraw != Redraw::Rebuild {
            self.update_sidebar_in_place(&sidebar, &model, redraw, now);
            return;
        }
        let SidebarModel {
            pinned,
            pinned_active,
            active,
            groups,
            selected,
            focused,
            ..
        } = model.clone();
        let mut drawn_rows: Vec<DrawnRow> = Vec::new();
        let home = env::var("HOME").unwrap_or_default();

        // A refresh replaces widgets, but it must not replace the keyboard user's place.
        // Remember the thread identity and trailing control before removing the old rows.
        let sidebar_focus = gtk4::prelude::GtkWindowExt::focus(&*self.obj())
            .and_then(|focus| sidebar_focus_target(&sidebar, &focus));

        sidebar.rebuilding.set(true);
        clear_rows(&sidebar.list);
        let mut keys = Vec::new();
        let mut select = None;
        // The pinned threads first, in the user's order, then live work, each in a section of its
        // own: each row names its folder (there is no folder header above it), and a full divider
        // separates it from the rest.
        let has_groups = !groups.is_empty();
        let has_active = !active.is_empty();
        let sections = [
            (
                "Pinned",
                "Threads you pinned, in the order you chose",
                "pinned-section",
                pinned,
                has_active || has_groups,
            ),
            (
                "Active",
                "Threads working, waiting for you, or rate limited",
                "active-section",
                active,
                has_groups,
            ),
        ];
        for (label, tooltip, class, rows, divide) in sections {
            if rows.is_empty() {
                continue;
            }
            let header = gtk4::ListBoxRow::builder()
                .activatable(false)
                .selectable(false)
                .css_classes(["folder-row", class])
                .build();
            // Pinned threads that are active are listed under Pinned only; say so here.
            let counted = class == "active-section" && pinned_active > 0;
            let text = if counted {
                format!("{label} (+{pinned_active} pinned)")
            } else {
                label.to_owned()
            };
            let tooltip = if counted {
                "Threads working, waiting for you, or rate limited. The pinned ones that are \
                 too are listed under Pinned."
            } else {
                tooltip
            };
            header.set_child(Some(
                &Label::builder()
                    .label(&text)
                    .xalign(0.0)
                    .css_classes(["folder-label", "caption-heading"])
                    .tooltip_text(tooltip)
                    .build(),
            ));
            sidebar.list.append(&header);
            keys.push(None);
            for row in rows {
                let widget = self.section_row_widget(&row, now, &home);
                if needs_attention(&row, selected.as_ref(), focused) {
                    widget.add_css_class("needs-attention");
                }
                sidebar.list.append(&widget);
                if Some(&row.key) == selected.as_ref() {
                    select = Some(widget.clone());
                }
                drawn_rows.push(DrawnRow::new(&widget));
                keys.push(Some(row.key));
            }
            if divide {
                let divider = gtk4::ListBoxRow::builder()
                    .activatable(false)
                    .selectable(false)
                    .focusable(false)
                    .css_classes(["active-divider"])
                    .child(&gtk4::Separator::new(Orientation::Horizontal))
                    .build();
                sidebar.list.append(&divider);
                keys.push(None);
            }
        }
        for group in groups {
            sidebar
                .list
                .append(&self.folder_header(&sidebar, &group, &home));
            keys.push(None);
            for row in group.rows {
                let widget = self.sidebar_row_widget(&row, now);
                if needs_attention(&row, selected.as_ref(), focused) {
                    widget.add_css_class("needs-attention");
                }
                sidebar.list.append(&widget);
                if Some(&row.key) == selected.as_ref() {
                    select = Some(widget.clone());
                }
                drawn_rows.push(DrawnRow::new(&widget));
                keys.push(Some(row.key));
            }
        }
        *sidebar.keys.borrow_mut() = keys;
        *sidebar.drawn_rows.borrow_mut() = drawn_rows;
        *sidebar.drawn.borrow_mut() = Some(model);
        sidebar.list.select_row(select.as_ref());
        sidebar.rebuilding.set(false);
        if let Some((key, control)) = sidebar_focus {
            let index = sidebar
                .keys
                .borrow()
                .iter()
                .position(|k| k.as_ref() == Some(&key));
            let row = index
                .and_then(|i| i32::try_from(i).ok())
                .and_then(|i| sidebar.list.row_at_index(i));
            if let Some(row) = row {
                let target = control.and_then(|class| {
                    let line = row.child()?;
                    let mut child = line.first_child();
                    while let Some(widget) = child {
                        child = widget.next_sibling();
                        if widget.has_css_class(class) {
                            return Some(widget);
                        }
                    }
                    None
                });
                target.unwrap_or_else(|| row.upcast()).grab_focus();
            } else if let Some(row) = sidebar.list.selected_row() {
                row.grab_focus();
            } else {
                sidebar.search.grab_focus();
            }
        }
        self.update_sidebar_toggle_attention();
    }

    /// A folder group's header: a toggle that expands or collapses the group (with a count of
    /// what a collapsed one hides) and a button that starts a new thread in the folder.
    fn folder_header(
        &self,
        sidebar: &Rc<Sidebar>,
        group: &FolderGroup,
        home: &str,
    ) -> gtk4::ListBoxRow {
        let obj = self.obj();
        let folder = group.folder.clone();
        let header = gtk4::ListBoxRow::builder()
            .activatable(false)
            .selectable(false)
            .css_classes(["folder-row"])
            .build();
        let line = Box::builder()
            .orientation(Orientation::Horizontal)
            .spacing(2)
            .build();
        let inner = Box::builder()
            .orientation(Orientation::Horizontal)
            .spacing(4)
            .build();
        inner.append(&gtk4::Image::from_icon_name(if group.expanded {
            "at-pan-down-symbolic"
        } else {
            "at-pan-end-symbolic"
        }));
        inner.append(
            &Label::builder()
                .label(crate::utils::tildify(&folder, home))
                .xalign(0.0)
                .hexpand(true)
                .ellipsize(gtk4::pango::EllipsizeMode::Start)
                .css_classes(["folder-label", "caption-heading"])
                .build(),
        );
        if group.hidden > 0 {
            inner.append(
                &Label::builder()
                    .label(group.hidden.to_string())
                    .css_classes(["folder-count", "dim-label", "caption"])
                    .build(),
            );
        }
        // The label may be cut and the count is a bare number: the tooltip and the accessible
        // name say both in full.
        let shown = crate::utils::tildify(&folder, home);
        let name = match group.hidden {
            0 => shown,
            1 => format!("{shown} · 1 thread hidden"),
            n => format!("{shown} · {n} threads hidden"),
        };
        let toggle = Button::builder()
            .child(&inner)
            .hexpand(true)
            .tooltip_text(&name)
            .css_classes(["flat", "folder-toggle"])
            .build();
        toggle.update_property(&[gtk4::accessible::Property::Label(&name)]);
        toggle.update_state(&[gtk4::accessible::State::Expanded(Some(group.expanded))]);
        let weak_sidebar = Rc::downgrade(sidebar);
        toggle.connect_clicked(glib::clone!(
            #[weak]
            obj,
            #[strong]
            folder,
            move |_| {
                let Some(sidebar) = weak_sidebar.upgrade() else {
                    return;
                };
                {
                    let mut expanded = sidebar.expanded.borrow_mut();
                    if !expanded.remove(&folder) {
                        expanded.insert(folder.clone());
                    }
                }
                obj.imp().refresh_sidebar();
                // The rebuild replaced the header: keep the keyboard on the new one.
                let mut row = sidebar.list.first_child();
                while let Some(widget) = row {
                    row = widget.next_sibling();
                    if widget.widget_name() == folder.as_str() {
                        if let Some(toggle) = widget.first_child().and_then(|l| l.first_child()) {
                            toggle.grab_focus();
                        }
                        break;
                    }
                }
            }
        ));
        // A remote page's group is `alias:folder`, not a local folder: its button opens another
        // page there instead.
        // A thread on another machine's group (`alias:/path`) makes another thread there.
        let remote_thread = self.summaries.borrow().as_ref().and_then(|list| {
            list.iter()
                .filter_map(|s| agent_core::remote::ThreadFolder::parse(&s.cwd).ok())
                .filter_map(|f| f.remote().cloned())
                .find(|f| f.title() == folder)
        });
        let remote = self
            .tabs
            .borrow()
            .iter()
            .filter(|t| t.chat.is_none())
            .filter_map(|t| t.remote.clone())
            .find(|r| r.title() == folder)
            .filter(|_| remote_thread.is_none());
        let new_label = if remote.is_some() {
            "New Terminal Thread in This Folder"
        } else {
            "New Thread in This Folder"
        };
        let new = Button::builder()
            .icon_name("at-list-add-symbolic")
            .tooltip_text(new_label)
            .valign(Align::Center)
            .css_classes(["flat", "folder-new-thread"])
            .build();
        new.update_property(&[gtk4::accessible::Property::Label(if remote.is_some() {
            "New terminal thread in this folder"
        } else {
            "New thread in this folder"
        })]);
        new.connect_clicked(glib::clone!(
            #[weak]
            obj,
            #[strong]
            folder,
            move |_| match (&remote, &remote_thread) {
                (_, Some(there)) => obj.imp().new_remote_chat_thread(None, there.clone()),
                (Some(remote), None) => obj.imp().add_remote_terminal_tab(remote.clone()),
                (None, None) => obj.imp().new_chat_thread(None, Some(folder.clone()), None),
            }
        ));
        line.append(&toggle);
        line.append(&new);
        header.set_widget_name(&folder);
        header.set_child(Some(&line));
        header
    }

    /// The cheap redraw: the rows are the ones on screen, so only what follows the clock or the
    /// window changes, written onto the existing widgets. Nothing is removed or re-added, so
    /// focus, the selection's scroll position, a press in progress, an open menu and a rename
    /// all stay as they are.
    fn update_sidebar_in_place(
        &self,
        sidebar: &Sidebar,
        model: &SidebarModel,
        redraw: Redraw,
        now: i64,
    ) {
        if redraw == Redraw::Update {
            self.update_changed_rows(sidebar, model, now);
        }
        let widgets = sidebar.drawn_rows.borrow();
        if redraw != Redraw::InPlace {
            for (row, drawn) in model.rows().zip(widgets.iter()) {
                if needs_attention(row, model.selected.as_ref(), model.focused) {
                    drawn.row.add_css_class("needs-attention");
                } else {
                    drawn.row.remove_css_class("needs-attention");
                }
            }
            let selected = model
                .rows()
                .zip(widgets.iter())
                .find(|(row, _)| Some(&row.key) == model.selected.as_ref())
                .map(|(_, drawn)| drawn.row.clone());
            if sidebar.list.selected_row() != selected {
                // Selecting is not a click on the row.
                sidebar.rebuilding.set(true);
                sidebar.list.select_row(selected.as_ref());
                sidebar.rebuilding.set(false);
            }
        }
        for (row, drawn) in model.rows().zip(widgets.iter()) {
            let age = relative_time(now, row.updated_ms);
            if drawn.age.label() != age {
                drawn.age.set_label(&age);
            }
        }
        drop(widgets);
        *sidebar.drawn.borrow_mut() = Some(model.clone());
        self.update_sidebar_toggle_attention();
    }

    /// A row of the Pinned or Active section, which has no folder header: it names its folder.
    fn section_row_widget(&self, row: &SidebarRow, now: i64, home: &str) -> gtk4::ListBoxRow {
        let widget = self.sidebar_row_widget(row, now);
        if let Some(line) = widget.child().and_then(|c| c.downcast::<Box>().ok()) {
            let folder = Label::builder()
                .label(crate::utils::tildify(&row.folder, home))
                .ellipsize(gtk4::pango::EllipsizeMode::Start)
                .max_width_chars(16)
                .css_classes(["thread-folder", "dim-label", "caption"])
                .tooltip_text(&row.folder)
                .build();
            // After the title (and the pin), before the badge and age.
            let mut anchor = line.first_child().and_then(|dot| dot.next_sibling());
            if let Some(next) = anchor
                .as_ref()
                .and_then(|title| title.next_sibling())
                .filter(|n| n.has_css_class("thread-pin"))
            {
                anchor = Some(next);
            }
            if let Some(anchor) = anchor {
                line.insert_child_after(&folder, Some(&anchor));
            }
        }
        widget
    }

    /// Redraws, inside their widgets, the rows that no longer show what the drawn model did: the
    /// `ListBoxRow` stays, so the focus, the selection and the scroll position do.
    fn update_changed_rows(&self, sidebar: &Sidebar, model: &SidebarModel, now: i64) {
        let drawn = sidebar.drawn.borrow();
        let Some(old) = drawn.as_ref() else { return };
        // A comparison participant's tooltip names its source.
        let renamed: std::collections::HashSet<&str> = old
            .rows()
            .zip(model.rows())
            .filter_map(|(a, b)| match &b.key {
                RowKey::Thread(id) if a.title != b.title => Some(id.as_str()),
                _ => None,
            })
            .collect();
        let home = env::var("HOME").unwrap_or_default();
        let sectioned = model.pinned.len() + model.active.len();
        let mut widgets = sidebar.drawn_rows.borrow_mut();
        let rows = old.rows().zip(model.rows()).zip(widgets.iter_mut());
        for (index, ((before, row), widget)) in rows.enumerate() {
            let source_renamed = row
                .compare_source
                .as_deref()
                .is_some_and(|source| renamed.contains(source));
            if before.looks_like(row) && !source_renamed {
                continue;
            }
            let fresh = if index < sectioned {
                self.section_row_widget(row, now, &home)
            } else {
                self.sidebar_row_widget(row, now)
            };
            replace_row_contents(&widget.row, &fresh);
            describe_row(&widget.row, row, now);
            *widget = DrawnRow::new(&widget.row);
        }
    }

    fn sidebar_row_widget(&self, row: &SidebarRow, now: i64) -> gtk4::ListBoxRow {
        let obj = self.obj();
        let line = Box::builder()
            .orientation(Orientation::Horizontal)
            .spacing(8)
            .css_classes(["thread-row"])
            .build();
        match row.driver {
            Some(driver) => {
                let dot = Image::from_gicon(&crate::icons::driver_icon(driver));
                dot.set_pixel_size(14);
                dot.add_css_class("thread-dot");
                dot.add_css_class(&format!("dot-{}", driver.info().key));
                dot.set_tooltip_text(Some(driver.info().label));
                line.append(&dot);
                if row.remote {
                    let icon = Image::from_icon_name(super::REMOTE_ICON);
                    icon.set_pixel_size(12);
                    icon.set_tooltip_text(Some("Thread on another machine"));
                    icon.update_property(&[gtk4::accessible::Property::Label(
                        "On another machine",
                    )]);
                    icon.add_css_class("thread-term");
                    line.append(&icon);
                }
            }
            None if row.remote => {
                let icon = Image::from_icon_name(super::REMOTE_ICON);
                icon.set_tooltip_text(Some("Terminal thread on another machine"));
                icon.add_css_class("thread-term");
                line.append(&icon);
            }
            None => {
                let icon = Image::from_icon_name("at-utilities-terminal-symbolic");
                icon.set_tooltip_text(Some("Terminal thread"));
                icon.add_css_class("thread-term");
                line.append(&icon);
            }
        }
        let title = Label::builder()
            .label(&row.title)
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .css_classes(if row.open != OpenState::Closed {
                vec!["thread-title", "open"]
            } else {
                vec!["thread-title"]
            })
            .tooltip_text(&row.title)
            .build();
        line.append(&title);
        if let Some(source) = &row.compare_source {
            line.set_margin_start(12);
            let marker = Label::builder()
                .label("Compare")
                .css_classes(["caption", "dim-label"])
                .tooltip_text("Participant in an agent comparison")
                .build();
            marker.update_property(&[gtk4::accessible::Property::Label("Comparison participant")]);
            line.append(&marker);
            if let Some(summary) = self
                .summaries
                .borrow()
                .as_ref()
                .and_then(|rows| rows.iter().find(|s| &s.id == source))
            {
                marker.set_tooltip_text(Some(&format!(
                    "Comparison for {}",
                    display_title(&summary.title)
                )));
            }
        }
        if let Some((text, description)) =
            crate::window::sidebar_model::changes_marker(row.changed_files)
        {
            let marker = Label::builder()
                .label(&text)
                .css_classes(["caption", "thread-changes"])
                .tooltip_text(&description)
                .build();
            marker.update_property(&[gtk4::accessible::Property::Label(&description)]);
            line.append(&marker);
        }
        if let Some(schedule) = row.schedule {
            let description =
                crate::window::schedule_model::schedule_badge_description(schedule, now / 1000);
            let clock = Image::from_icon_name("at-document-open-recent-symbolic");
            clock.set_pixel_size(14);
            clock.add_css_class("thread-schedule");
            clock.set_tooltip_text(Some(&description));
            clock.update_property(&[gtk4::accessible::Property::Label(&description)]);
            line.append(&clock);
        }
        if row.pin_rank.is_some() {
            let pin = Image::from_icon_name(crate::icons::PIN_ICON);
            pin.set_pixel_size(12);
            pin.add_css_class("thread-pin");
            pin.add_css_class("dim-label");
            pin.set_tooltip_text(Some("Pinned"));
            pin.update_property(&[gtk4::accessible::Property::Label("Pinned")]);
            line.append(&pin);
        }
        let (chips, more) = shown_chips(&row.tags);
        for tag in chips {
            line.append(&self.tag_chip(tag));
        }
        if more > 0 {
            let rest = Label::builder()
                .label(format!("+{more}"))
                .css_classes(["tag-more", "dim-label", "caption"])
                .tooltip_text(tags_text(&row.tags))
                .build();
            line.append(&rest);
        }
        if row.open == OpenState::Elsewhere {
            let mark = Label::builder()
                .label("↗")
                .tooltip_text(row.open.description())
                .build();
            line.append(&mark);
        }
        let spins = row
            .badge
            .is_some_and(|b| matches!(b, Badge::Running | Badge::Background));
        match row.activity {
            // The agent is starting: the row spins, unless its badge already does.
            Some(ThreadActivity::Starting) if !spins => {
                let spinner = gtk4::Spinner::builder().spinning(true).build();
                spinner.add_css_class("thread-starting");
                spinner.set_tooltip_text(Some(ThreadActivity::Starting.tooltip()));
                line.append(&spinner);
            }
            Some(ThreadActivity::Paused) => {
                let paused = Label::builder()
                    .label("Paused")
                    .css_classes(["thread-paused", "caption"])
                    .tooltip_text(ThreadActivity::Paused.tooltip())
                    .build();
                line.append(&paused);
            }
            _ => {}
        }
        if let Some(badge) = row.badge {
            // Spinning means not finished: the main agent working, or background work (sub-agents,
            // background commands) it is still waiting on, which spins in its own colour.
            if matches!(badge, Badge::Running | Badge::Background) {
                let spinner = gtk4::Spinner::builder().spinning(true).build();
                if badge == Badge::Background {
                    spinner.add_css_class("thread-background");
                }
                spinner.set_tooltip_text(Some(&row_tooltip(badge, &row.background)));
                line.append(&spinner);
            } else if badge == Badge::Failed {
                // Words, not only a colour: an error must read as one in any theme.
                let mark = Label::builder()
                    .label("Error")
                    .css_classes(["thread-badge", badge.css_class(), "caption"])
                    .tooltip_text(badge_text(row).unwrap_or_default())
                    .build();
                line.append(&mark);
            } else {
                let mark = Label::builder()
                    .label("●")
                    .css_classes(["thread-badge", badge.css_class()])
                    .tooltip_text(badge.tooltip())
                    .build();
                line.append(&mark);
            }
        }
        let age = Label::builder()
            .label(relative_time(now, row.updated_ms))
            .css_classes(["thread-age", "dim-label", "caption"])
            .build();
        line.append(&age);
        // One trailing button per row: an open row closes, a closed one deletes (shown on hover).
        // An open thread is deleted from its menu or with the Delete key.
        if let (RowKey::Thread(thread_id), OpenState::Closed) = (&row.key, row.open) {
            let delete = Button::builder()
                .icon_name("at-user-trash-symbolic")
                .tooltip_text("Delete Thread…")
                .css_classes(["flat", "circular", "thread-delete"])
                .valign(Align::Center)
                .build();
            delete.update_property(&[gtk4::accessible::Property::Label("Delete thread")]);
            let thread = thread_id.clone();
            delete.connect_clicked(glib::clone!(
                #[weak]
                obj,
                move |_| obj.imp().confirm_delete(&thread)
            ));
            line.append(&delete);
        }
        if row.open == OpenState::Here {
            let close = Button::builder()
                .icon_name("at-window-close-symbolic")
                .tooltip_text("Close Thread (it stays in the list; a running turn is stopped)")
                .css_classes(["flat", "circular", "thread-close"])
                .valign(Align::Center)
                .build();
            close.update_property(&[gtk4::accessible::Property::Label("Close thread")]);
            let key = row.key.clone();
            close.connect_clicked(glib::clone!(
                #[weak]
                obj,
                move |_| obj.imp().close_row(&key)
            ));
            line.append(&close);
        }
        let widget = gtk4::ListBoxRow::builder().child(&line).build();
        describe_row(&widget, row, now);
        widget
    }

    /// A row's chip for `tag`: its name, in its colour (a theme token's class, never a literal
    /// colour), and a click that filters the sidebar by it.
    fn tag_chip(&self, tag: &crate::window::sidebar_model::RowTag) -> Button {
        let mut classes = vec!["flat".to_owned(), "tag-chip".to_owned()];
        if let Some(colour) = tag.colour {
            classes.push(format!("tag-{}", colour.key()));
        }
        let chip = Button::builder()
            .label(&tag.name)
            .valign(Align::Center)
            .tooltip_text(format!("Show threads tagged #{}", tag.name))
            .css_classes(classes)
            .build();
        chip.update_property(&[gtk4::accessible::Property::Label(&format!(
            "Filter by tag {}",
            tag.name
        ))]);
        let obj = self.obj();
        let name = tag.name.clone();
        chip.connect_clicked(glib::clone!(
            #[weak]
            obj,
            move |_| obj.imp().filter_by_tag(&name)
        ));
        chip
    }

    /// Adds `#tag` to the sidebar's search ([`with_tag_term`]), which filters the list by it,
    /// and moves the keyboard there, its cursor at the end: the chip pressed goes away with the
    /// list's rebuild, and the search now holds the filter to read, change or clear.
    pub(super) fn filter_by_tag(&self, tag: &str) {
        let Some(sidebar) = self.sidebar.borrow().clone() else {
            return;
        };
        let text = with_tag_term(&sidebar.search.text(), tag);
        if text != sidebar.search.text().as_str() {
            sidebar.search.set_text(&text);
        }
        sidebar.search.grab_focus();
        // Focusing selects the text; typing then would replace the filter.
        sidebar.search.select_region(-1, -1);
        sidebar.search.set_position(-1);
    }

    /// Whether closing `key` would cut a turn short: a thread running or awaiting an answer.
    pub(super) fn row_is_busy(&self, key: &RowKey) -> bool {
        let RowKey::Thread(id) = key else {
            return false;
        };
        self.with_chat(id, ChatTab::busy).unwrap_or(false)
    }

    /// What closing `key`'s page would lose ([`ChatTab::closing_loses`]); `None` for a terminal
    /// page or a thread with nothing to lose.
    pub(super) fn row_close_reasons(&self, key: &RowKey) -> Option<CloseReasons> {
        let RowKey::Thread(id) = key else {
            return None;
        };
        self.with_chat(id, ChatTab::closing_loses).flatten()
    }

    /// On a window close request: when any thread is busy or holds an unsent message, asks once
    /// and returns true (the close is held back). "Stop and Close" lets the next close request
    /// through, which stops every session; Cancel leaves the window open. False when nothing
    /// would be lost.
    pub(super) fn confirm_close_busy(&self) -> bool {
        let threads: Vec<(String, CloseReasons)> = self
            .tabs
            .borrow()
            .iter()
            .filter_map(|t| t.chat.as_ref())
            .filter_map(|c| Some((c.title.clone(), c.closing_loses()?)))
            .collect();
        let Some((heading, body, confirm)) = window_close_question(&threads) else {
            return false;
        };
        if self.close_prompt_open.replace(true) {
            return true; // one question at a time
        }
        let dialog = confirm_dialog(
            &heading,
            &body,
            ("cancel", "Cancel"),
            ("stop", confirm),
            adw::ResponseAppearance::Destructive,
            false,
        );
        self.ask(dialog, "stop", |imp, stop| {
            imp.close_prompt_open.set(false);
            if stop {
                imp.close_confirmed.set(true);
                imp.obj().close();
                // Still here: the close was refused somewhere else. Ask again next time.
                imp.close_confirmed.set(false);
            }
        });
        true
    }

    /// Runs `then` once the user agrees to lose what `reasons` says closing `thread` loses (its
    /// running turn, its unsent message: closing or archiving ends its session and its page).
    /// Cancelling does nothing.
    pub(super) fn confirm_stop_then(
        &self,
        thread: &str,
        reasons: CloseReasons,
        then: impl FnOnce(&Self) + 'static,
    ) {
        // At most one question per thread: a second click on X while it is open does nothing.
        let first = self
            .with_chat_mut(thread, |c| {
                !std::mem::replace(&mut c.confirming_close, true)
            })
            .unwrap_or(false);
        if !first {
            return;
        }
        let (heading, body, confirm) = close_question(&self.thread_title_of(thread), reasons);
        let dialog = confirm_dialog(
            &heading,
            &body,
            ("cancel", "Cancel"),
            ("stop", confirm),
            adw::ResponseAppearance::Destructive,
            false,
        );
        let thread = thread.to_owned();
        self.ask(dialog, "stop", move |imp, stop| {
            // Reopened for a later close; the tab may be gone already.
            imp.with_chat_mut(&thread, |c| c.confirming_close = false);
            if stop {
                then(imp);
            }
        });
    }

    /// Whether changing this thread's agent would cut something short: a turn, an approval, a
    /// background task, or any of its sub-agents, working or idle (every one ends).
    pub(super) fn switch_would_stop_work(&self, thread: &str) -> bool {
        self.row_is_busy(&RowKey::Thread(thread.to_owned()))
            || crate::delegation::supervisor().is_some_and(|s| s.root_has_live_children(thread))
    }

    /// Moves `thread` to `driver`. When that would cut work short, asks first: Stop and Switch
    /// interrupts the turn and ends every sub-agent of this thread (no other thread's), then
    /// switches; Cancel changes nothing. With nothing running it switches at once.
    pub(super) fn switch_agent_confirmed(
        &self,
        thread: &str,
        driver: Driver,
        model: Option<String>,
        effort: Option<String>,
        target: Option<crate::chat::session::SwitchTarget>,
    ) {
        let Some(slot) = self.slot_of(thread) else {
            return;
        };
        // Refused before anything stops or reads this machine's environment: a thread on another
        // machine changes only its model, on its own agent.
        if (driver != slot.driver() || target.is_some()) && self.refuse_remote_switch(thread) {
            return;
        }
        if !self.switch_would_stop_work(thread) {
            delegation::switch(&slot, driver, model, effort, target);
            return;
        }
        // At most one question per thread: another pick while it is open does nothing.
        let first = self
            .with_chat_mut(thread, |c| {
                !std::mem::replace(&mut c.confirming_switch, true)
            })
            .unwrap_or(false);
        if !first {
            return;
        }
        let (heading, body) = switch_warning(&self.thread_title_of(thread), driver);
        let dialog = confirm_dialog(
            &heading,
            &body,
            ("cancel", "Cancel"),
            ("stop", "Stop and Switch"),
            adw::ResponseAppearance::Destructive,
            false,
        );
        let thread = thread.to_owned();
        self.ask(dialog, "stop", move |imp, stop| {
            imp.with_chat_mut(&thread, |c| c.confirming_switch = false);
            if !stop {
                // Not switching: a "Continue in" asked for this switch goes with it.
                if let Some(session) = imp.slot_of(&thread).and_then(|s| s.get()) {
                    session.forget_continue_after_switch(None);
                }
                return;
            }
            // The slot again: the page may have closed while the question was open.
            if let Some(slot) = imp.slot_of(&thread) {
                slot.stop_for_switch();
                delegation::switch(&slot, driver, model, effort, target);
            }
        });
    }

    /// Closes the row's page, asking first when that would cut a turn short.
    pub(super) fn close_row(&self, key: &RowKey) {
        if let RowKey::Thread(thread) = key {
            if let Some(owner) = thread_owner(thread).filter(|w| w != &*self.obj()) {
                owner.imp().close_row(key);
                return;
            }
        }
        if let (Some(reasons), RowKey::Thread(thread)) = (self.row_close_reasons(key), key) {
            let key = key.clone();
            self.confirm_stop_then(thread, reasons, move |imp| imp.close_row_now(&key));
        } else {
            self.close_row_now(key);
        }
    }

    /// Closes the row's page with no question (a thread being deleted was already confirmed).
    pub(super) fn close_row_now(&self, key: &RowKey) {
        if matches!(key, RowKey::Thread(_)) {
            self.for_each_window(|window| window.close_local_row_now(key));
        } else {
            self.close_local_row_now(key);
        }
    }

    fn close_local_row_now(&self, key: &RowKey) {
        let page = self.tabs.borrow().iter().find_map(|t| {
            let matches = match key {
                RowKey::Thread(id) => t.chat.as_ref().is_some_and(|c| &c.thread == id),
                RowKey::Terminal(k) => t.chat.is_none() && t.key == *k,
            };
            matches.then(|| t.page.clone())
        });
        let view = self.tab_view.borrow().clone();
        if let (Some(page), Some(view)) = (page, view) {
            view.close_page(&page);
        }
    }

    pub(super) fn selected_row_key(&self) -> Option<RowKey> {
        let page = self.selected_page()?;
        self.with_page_tab(&page, |tab| match &tab.chat {
            Some(c) => RowKey::Thread(c.thread.clone()),
            None => RowKey::Terminal(tab.key),
        })
    }

    // -----------------------------------------------------------------------------------------
    // Page lifecycle
    // -----------------------------------------------------------------------------------------

    /// Selection, removal and the empty state, for every page kind.
    fn wire_thread_pages(&self, tab_view: &adw::TabView) {
        let obj = self.obj();
        // First, so a page is visible before anything below builds or focuses it.
        wire_page_visibility(tab_view);
        tab_view.connect_selected_page_notify(glib::clone!(
            #[weak]
            obj,
            move |view| {
                let imp = obj.imp();
                imp.leave_shown_thread(view.selected_page().as_ref());
                if let Some(page) = view.selected_page() {
                    imp.page_shown(&page);
                }
                imp.save_open_threads();
                imp.refresh_sidebar();
            }
        ));
        tab_view.connect_notify_local(
            Some("n-pages"),
            glib::clone!(
                #[weak]
                obj,
                move |view, _| {
                    let imp = obj.imp();
                    imp.settle_pages();
                    if view.n_pages() == 0 {
                        imp.sync_diff_toggle();
                        if let Some(title) = imp.window_title.borrow().as_ref() {
                            title.set_title("Agent Terminal");
                            title.set_subtitle("");
                            title.set_tooltip_text(None);
                        }
                        obj.set_title(Some("Agent Terminal"));
                    }
                }
            ),
        );
        // After the registry dropped the page (the 2.x handler runs first).
        tab_view.connect_page_detached(glib::clone!(
            #[weak]
            obj,
            move |view, _, _| {
                if view.is_transferring_page() {
                    return;
                }
                let imp = obj.imp();
                imp.save_open_threads();
                imp.for_each_window(|window| window.refresh_sidebar());
            }
        ));
    }

    /// Another page (or none) came into view: the thread page that was shown, left blank, is
    /// closed, and its page's detach discards it ([`Self::discard_if_blank`]).
    fn leave_shown_thread(&self, now: Option<&adw::TabPage>) {
        let now_thread = now.and_then(|page| {
            self.with_page_tab(page, |t| t.chat.as_ref().map(|c| c.thread.clone()))
                .flatten()
        });
        let Some(left) = self
            .shown_thread
            .replace(now_thread.clone())
            .filter(|t| Some(t) != now_thread.as_ref())
        else {
            return;
        };
        // Idle suspension counts from the moment it went out of sight. A shared borrow: this
        // runs inside the selection change, which a caller holding the registry can trigger.
        self.with_chat(&left, |chat| chat.last_seen.set(std::time::Instant::now()));
        if !self.thread_page_looks_blank(&left) {
            return;
        }
        // Not from inside the selection change: once it has settled, and only if still blank
        // and still not in view.
        let obj = self.obj().downgrade();
        glib::idle_add_local_once(move || {
            let Some(obj) = obj.upgrade() else { return };
            let imp = obj.imp();
            let key = RowKey::Thread(left.clone());
            if imp.selected_row_key().as_ref() != Some(&key) && imp.thread_page_looks_blank(&left) {
                debug!("Closing blank thread {left}");
                imp.close_local_row_now(&key);
            }
        });
    }

    /// The thread has a page in this window that [`ChatTab::looks_blank`] and runs nothing.
    fn thread_page_looks_blank(&self, thread: &str) -> bool {
        // Pages reopened from the last session change the selection without the user leaving.
        if self.is_closing() || self.restoring_threads.get() {
            return false;
        }
        let blank = self
            .with_chat(thread, ChatTab::looks_blank)
            .unwrap_or(false);
        blank && !self.row_is_busy(&RowKey::Thread(thread.to_owned()))
    }

    /// A thread page that looked blank was closed: deletes the thread if the store agrees it
    /// holds nothing (checked behind every write already queued for it). Once it is deleted, a
    /// toast offers Undo, which creates the thread again as it was (see [`DiscardedThread`]).
    pub(super) fn discard_if_blank(&self, tab: &TabState) {
        let Some(chat) = tab.chat.as_ref() else {
            return;
        };
        if self.is_closing()
            || !chat.looks_blank()
            || NO_DISCARD.with(|d| d.borrow().contains(&chat.thread))
        {
            return;
        }
        let (spec, live) = discarded_thread(tab, chat);
        let id = chat.thread.clone();
        let thread = id.clone();
        self.write_store_then(
            "discard a blank thread",
            // What it was stored with, once deleted; None when the store found something in it.
            move |s| {
                let baseline = super::fork_compare::stored_baseline(s, &id);
                let stored = StoredChoices {
                    model: s.thread_summary(&id)?.and_then(|t| t.model),
                    attributes: s.thread_attributes(&id)?,
                    mode: crate::chat::session::chosen_mode(
                        s.events(&id, None, REPLAY_LIMIT)?.iter().map(|(_, e)| e),
                    ),
                };
                Ok(s.delete_if_blank(&id)?.then_some((stored, baseline)))
            },
            move |imp, outcome| {
                if let Some(Ok(Some((stored, baseline)))) = outcome {
                    info!("Discarded blank thread {thread}");
                    if let Some((cwd, commit)) = baseline {
                        super::fork_compare::drop_fork_baseline(cwd, thread, commit);
                    }
                    imp.offer_undo_discard(spec.with_stored(stored, live));
                }
            },
        );
    }

    /// Closes `thread`'s page, in whichever window has it, for a delete or an archive: that
    /// write decides the thread's fate, so its page's detach discards nothing (a discard racing
    /// an archive could delete the thread archived) and never offers to undo a discard.
    pub(super) fn close_row_without_discard(&self, thread: &str) {
        NO_DISCARD.with(|d| d.borrow_mut().insert(thread.to_owned()));
        // The page closes (and detaches) in place: `close-page` finishes at once.
        self.close_row_now(&RowKey::Thread(thread.to_owned()));
        NO_DISCARD.with(|d| d.borrow_mut().remove(thread));
    }

    /// [`Self::close_row_without_discard`] for a Keep This One: the detach makes no offer to
    /// remove the thread's worktree either, so the Keep's own offer is the only one.
    pub(super) fn close_row_for_keep(&self, thread: &str) {
        NO_WORKTREE_OFFER.with(|d| d.borrow_mut().insert(thread.to_owned()));
        self.close_row_without_discard(thread);
        NO_WORKTREE_OFFER.with(|d| d.borrow_mut().remove(thread));
    }

    /// Whether the page of `thread`, detaching now, must not offer to remove its worktree.
    pub(super) fn worktree_offer_suppressed(thread: &str) -> bool {
        NO_WORKTREE_OFFER.with(|d| d.borrow().contains(thread))
    }

    /// The "Empty thread discarded" toast, whose Undo creates the thread again from `spec`.
    fn offer_undo_discard(&self, spec: DiscardedThread) {
        self.action_toast(
            "Empty thread discarded",
            "Undo",
            10,
            adw::ToastPriority::Normal,
            move |imp| {
                imp.undo_discard(&spec);
            },
        );
    }

    /// Creates a discarded blank thread again, through the ordinary creation path: a folder that
    /// is gone is refused there, and a failed write says so there.
    pub(super) fn undo_discard(&self, spec: &DiscardedThread) -> Option<adw::TabPage> {
        info!("Recreating a discarded blank thread");
        self.create_chat_thread(spec.new_thread())
    }

    /// Shows the open pages, or the empty state when there are none. While the last session's
    /// threads are still being reopened, nothing open yet keeps the loading skeleton.
    fn settle_pages(&self) {
        let open = self
            .tab_view
            .borrow()
            .as_ref()
            .is_some_and(|v| v.n_pages() > 0);
        let restoring = self.restoring_threads.get();
        if let Some(stack) = self.pages_stack.borrow().as_ref() {
            let name = match (open, restoring) {
                (true, _) => "threads",
                (false, true) => "loading",
                (false, false) => "empty",
            };
            stack.set_visible_child_name(name);
            if !restoring {
                if let Some(skeleton) = stack.child_by_name("loading") {
                    // After the crossfade away from it, so it fades rather than vanishes.
                    let stack = stack.downgrade();
                    glib::timeout_add_local_once(
                        std::time::Duration::from_millis(u64::from(loading::CROSSFADE_MS) + 50),
                        move || {
                            // Settling again before this ran queued a second removal.
                            if let Some(stack) = stack
                                .upgrade()
                                .filter(|s| skeleton.parent().as_ref() == Some(s.upcast_ref()))
                            {
                                stack.remove(&skeleton);
                            }
                        },
                    );
                }
            }
        }
    }

    /// A page came into view: build a thread on first show, clear its unread state, and put
    /// its title and folder in the header.
    pub(super) fn page_shown(&self, page: &adw::TabPage) {
        self.refresh_schedule_status();
        let Some(info) = self.with_page_tab_mut(page, |tab| {
            let dir = tab.dir.clone();
            let key = tab.key;
            tab.chat.as_mut().map(|chat| {
                chat.unread = false;
                chat.last_seen.set(std::time::Instant::now());
                (chat.thread.clone(), chat.title.clone(), dir, key)
            })
        }) else {
            return;
        };
        // The thread last shown is where a terminal page's "Send … to Thread" goes.
        if let Some((.., key)) = &info {
            self.last_chat_key.set(Some(*key));
        }
        let info = info.map(|(thread, title, dir, _)| (thread, title, dir));
        // Also here: a first page is selected before it is registered, then shown directly.
        *self.shown_thread.borrow_mut() = info.as_ref().map(|(thread, ..)| thread.clone());
        self.refresh_repo_presence(page);
        let Some((thread, title, dir)) = info else {
            // A terminal page: the 2.x handler puts its terminal title in the subtitle. A
            // remote page's is always its machine and folder.
            let remote = self
                .with_page_tab(page, |t| t.remote.as_ref().map(super::RemoteTab::title))
                .flatten();
            if let Some(window_title) = self.window_title.borrow().as_ref() {
                window_title.set_title("Terminal");
                window_title.set_tooltip_text(None);
                if let Some(remote) = &remote {
                    window_title.set_subtitle(remote);
                }
            }
            if let Some(remote) = &remote {
                self.obj()
                    .set_title(Some(&format!("Agent Terminal — {remote}")));
            }
            return;
        };
        let id = thread.clone();
        self.write_store("mark the thread read", move |s| s.mark_read(&id));
        // Shown in a focused window means seen; an unfocused one is withdrawn on focus.
        if self.obj().is_active() {
            self.withdraw_thread_notifications(&thread);
        }
        let home = env::var("HOME").unwrap_or_default();
        // A thread on another machine names its machine and folder there, never a local one.
        let remote = self
            .with_page_tab(page, |t| t.remote.as_ref().map(super::RemoteTab::title))
            .flatten();
        if let Some(window_title) = self.window_title.borrow().as_ref() {
            window_title.set_title(display_title(&title));
            match &remote {
                Some(there) => {
                    window_title.set_subtitle(there);
                    window_title.set_tooltip_text(Some(&format!("On another machine: {there}")));
                }
                None => {
                    window_title.set_subtitle(&crate::utils::tildify(&dir, &home));
                    window_title.set_tooltip_text(None);
                }
            }
        }
        // The branch joins the folder once read (in a repository on GitHub).
        self.refresh_branch(page);
        self.ensure_built(page);
    }

    /// Records the open threads (and the one in view) so the next launch reopens them.
    pub(super) fn save_open_threads(&self) {
        // Selection and detach callbacks during teardown must not shrink the closing snapshot.
        if self.is_closing() {
            return;
        }
        self.record_open_threads();
    }

    /// The close path's one snapshot, taken before agents stop or pages are detached.
    pub(super) fn save_open_threads_at_close(&self) {
        self.record_open_threads();
    }

    fn record_open_threads(&self) {
        // Nothing to record before the shell exists or the previous layout has been restored.
        if self.tab_view.borrow().is_none() || !CHAT_RESTORED.with(std::cell::Cell::get) {
            return;
        }
        let windows = RefCell::new(Vec::new());
        let focused = RefCell::new(None);
        let any_live_window = std::cell::Cell::new(false);
        self.for_each_window(|window| {
            if !window.is_closing() {
                any_live_window.set(true);
            }
        });
        self.for_each_window(|window| {
            // A thread on another machine is never reopened at launch (its agent would connect
            // with nobody asking): it is left out, and so is its selection.
            let remote: Vec<String> = window
                .tabs
                .borrow()
                .iter()
                .filter(|t| t.remote.is_some())
                .filter_map(|t| t.chat.as_ref().map(|c| c.thread.clone()))
                .collect();
            let selected = match window.selected_row_key() {
                Some(RowKey::Thread(id)) if !remote.contains(&id) => Some(id),
                _ => None,
            };
            let open: Vec<String> = window
                .tabs
                .borrow()
                .iter()
                .filter(|t| t.remote.is_none())
                .filter_map(|t| t.chat.as_ref().map(|c| c.thread.clone()))
                .collect();
            if let Some(layout) = window_layout(
                window.is_closing(),
                any_live_window.get(),
                open,
                selected.clone(),
            ) {
                if window.obj().is_active() {
                    *focused.borrow_mut() = Some(selected);
                }
                windows.borrow_mut().push(layout);
            }
        });
        let selected = focused
            .into_inner()
            .unwrap_or_else(|| match self.selected_row_key() {
                Some(RowKey::Thread(id)) if !self.thread_is_remote(&id) => Some(id),
                _ => None,
            });
        let value = saved_open_threads(&windows.into_inner(), selected).to_string();
        OPEN_LAYOUT_WRITES.with(|writes| {
            if let Some(writer) = store_writer() {
                if let Err(e) = queue_open_layout(&writer, writes, value) {
                    warn!("Cannot record the open threads: {e}");
                }
            } else {
                writes
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .offer(value);
                if let Err(e) = app_store().atomically(|store| write_latest_layout(writes, store)) {
                    warn!("Cannot record the open threads: {e}");
                }
            }
        });
    }

    /// Reopens the threads open when the app last closed (first window of a launch only, and
    /// only with `reopen_last_thread`). Only the one in view is built now; the rest are built
    /// when first shown.
    ///
    /// The stored list is read off the main thread, so the reopening lands a moment later. The
    /// saved selection is then applied only when nothing else has been put in view meanwhile (a
    /// resume the window was opened for).
    pub(super) fn restore_open_threads(&self) {
        if CHAT_RESTORED.with(|done| done.replace(true)) || try_app_store().is_err() {
            return;
        }
        self.list_recent_sessions();
        let obj = self.obj().downgrade();
        let before = self.thread_pages();
        glib::MainContext::default().spawn_local(async move {
            let loaded = store_job(|store| {
                (
                    store.meta(OPEN_THREADS_KEY).ok().flatten(),
                    store.list_threads(false).unwrap_or_default(),
                )
            })
            .await;
            let Some(obj) = obj.upgrade() else { return };
            let imp = obj.imp();
            if let Some((saved, threads)) = loaded {
                // With "Reopen Last Thread" off, the empty state offers what it would reopen.
                if !imp.config.borrow().reopen_last_thread {
                    // A thread on another machine is never reopened, so never counted as one.
                    let known: Vec<String> = threads
                        .iter()
                        .filter(|s| !agent_core::remote::is_remote_cwd(&s.cwd))
                        .map(|s| s.id.clone())
                        .collect();
                    let count = last_session_count(saved.as_deref(), &known);
                    if let Some(saved) = saved.clone().filter(|_| count > 0) {
                        LAST_SESSION.with(|s| *s.borrow_mut() = Some(LastSession { saved, count }));
                    }
                    imp.for_each_window(|window| window.update_reopen_offer());
                }
                imp.reopen_saved(saved, threads, before, false);
            }
            // Whatever reopened (or nothing did): the loading skeleton gives way.
            imp.restoring_threads.set(false);
            imp.settle_pages();
        });
    }

    /// How many thread pages are open.
    fn thread_pages(&self) -> usize {
        self.tabs
            .borrow()
            .iter()
            .filter(|t| t.chat.is_some())
            .count()
    }

    /// Reopens the saved open-thread list `saved` against the stored `threads`. `before` is how
    /// many thread pages were open when the restore began. `asked`: the user asked for it (the
    /// empty state's offer), so "Reopen Last Thread" being off does not stop it. Whether any
    /// thread was reopened.
    fn reopen_saved(
        &self,
        saved: Option<String>,
        threads: Vec<agent_kit::store::ThreadSummary>,
        before: usize,
        asked: bool,
    ) -> bool {
        // Off (the default), the window starts on no thread; the list is still recorded, so
        // turning it on later picks up where the last run left off.
        if !asked && !self.config.borrow().reopen_last_thread {
            return false;
        }
        let Some(value) = saved.and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        else {
            return false;
        };
        // A thread on another machine is never reopened: opening it would connect unasked.
        let known: Vec<String> = threads
            .into_iter()
            .filter(|s| !agent_core::remote::is_remote_cwd(&s.cwd))
            .map(|s| s.id)
            .collect();
        let open = restorable(&value, &known, crate::config::SessionState::MAX_TABS);
        if open.is_empty() {
            return false;
        }
        // Something else put in view since the restore began (a resume, a thread the user
        // opened) stays there. The 2.x terminal pages, which reopen once detection is done,
        // do not count: the saved thread is shown over them, as it always was. Asked for, the
        // reopened selection is what the user wants to see.
        let others_in_view = !asked && (self.resume_opened.get() || self.thread_pages() > before);
        info!("Reopening {} thread(s) from the last session", open.len());
        for id in &open {
            self.open_thread(id, false);
        }
        if others_in_view {
            return true;
        }
        if let Some(id) = selected_to_restore(&value, &open) {
            if self.open_thread(&id, true).is_some() && !asked {
                self.thread_selected_by_restore.set(true);
            }
        }
        true
    }

    /// Lists the agents' own recent sessions (Claude Code and agy, newest [`RECENT_SESSIONS`])
    /// as threads in the sidebar: once per run at startup, and when "Show Sessions Started
    /// Outside Agent Terminal" is turned on. The scan reads only file metadata and the tail of
    /// each transcript, off the main thread; a session's history is imported when opened. Any
    /// added are announced with a toast. With the setting off, nothing is scanned.
    fn list_recent_sessions(&self) {
        if !self.config.borrow().list_outside_sessions {
            return;
        }
        // Tests never read the real home's agent histories (`link_recent_sessions` is tested on
        // its own).
        // Nor does the memory-only fallback store: its jobs run in place on the main thread,
        // and what it would list is gone at exit anyway.
        if cfg!(test) || !store_is_async() {
            return;
        }
        let Some(home) = env::var_os("HOME").map(std::path::PathBuf::from) else {
            return;
        };
        let obj = self.obj().downgrade();
        let scan = begin_session_scan();
        glib::MainContext::default().spawn_local(async move {
            // The scan reads the agents' files on a worker; only linking runs on the writer.
            let scan_home = home.clone();
            let sessions = gtk4::gio::spawn_blocking(move || {
                agent_kit::native::recent_native_sessions(&scan_home, RECENT_SESSIONS)
            })
            .await
            .unwrap_or_default();
            // Turned off (or turned off and on again: a newer scan) while the files were read:
            // nothing is linked or announced.
            let enabled = obj
                .upgrade()
                .is_some_and(|o| o.imp().config.borrow().list_outside_sessions);
            if !session_scan_wanted(scan, enabled) {
                info!("A scan of recent agent sessions was dropped: the setting changed");
                return;
            }
            let added = write_job("list recent sessions as threads", move |store| {
                // The setting may have changed while this job waited behind other writes.
                if !session_scan_wanted(scan, true) {
                    return Ok(Vec::new());
                }
                Ok(link_recent_sessions(
                    store,
                    &sessions,
                    &home.to_string_lossy(),
                ))
            })
            .await
            .and_then(Result::ok)
            .unwrap_or_default();
            if let Some(toast) = sessions_added_toast(&added) {
                info!("Listed {} recent agent session(s) as threads", added.len());
                // New rows in the store: the list loaded meanwhile does not have them.
                if let Some(obj) = obj.upgrade() {
                    let imp = obj.imp();
                    imp.reload_summaries();
                    imp.show_toast(&toast);
                }
            }
        });
    }

    /// Settings → General → Threads → "Show Sessions Started Outside Agent Terminal". Applies at once:
    /// on, the scan runs now; off, it never runs (threads already listed stay).
    pub(super) fn set_list_outside_sessions(&self, on: bool) {
        if self.config.borrow().list_outside_sessions == on {
            return;
        }
        self.config.borrow_mut().list_outside_sessions = on;
        self.schedule_config_save();
        if on {
            self.list_recent_sessions();
        } else {
            // A scan still reading files must not link what it finds.
            cancel_session_scans();
        }
    }

    /// This window's thread pages as the Running Agents window lists them.
    pub(in crate::window) fn agent_roots(&self) -> Vec<super::super::agents_model::Root> {
        use super::super::agents_model::{Agent, AgentState, Root};
        self.tabs
            .borrow()
            .iter()
            .filter_map(|tab| {
                let chat = tab.chat.as_ref()?;
                let session = chat.slot.get();
                let life = session.as_ref().map(|s| s.lifecycle()).unwrap_or_default();
                let background = chat.background_work(false);
                let state = if chat.approval {
                    AgentState::Waiting
                } else if chat.running {
                    AgentState::Running
                } else if chat.building || chat.starting || life.starting {
                    AgentState::Starting
                } else if background {
                    AgentState::Background
                } else {
                    AgentState::Idle
                };
                let driver = session.as_ref().map_or(chat.driver, |_| chat.slot.driver());
                Some(Root {
                    thread: chat.thread.clone(),
                    folder: thread_folder_label(&tab.dir).0,
                    live: life.alive || state != AgentState::Idle,
                    agent: Agent {
                        name: if chat.title.is_empty() {
                            "Untitled thread".to_owned()
                        } else {
                            chat.title.clone()
                        },
                        agent: driver.info().label.to_owned(),
                        model: session.and_then(|s| s.status().model),
                        state,
                        since: chat.turn_since.filter(|_| chat.running),
                    },
                })
            })
            .collect()
    }

    /// Brings `thread`'s window and page forward, and with `worker` opens that sub-agent in the
    /// thread's inspector.
    pub(in crate::window) fn show_agent(&self, thread: &str, worker: Option<&str>) {
        let Some(page) = self.open_thread(thread, true) else {
            return;
        };
        let Some(owner) = thread_owner(thread) else {
            return;
        };
        owner.present();
        let Some(worker) = worker.map(str::to_owned) else {
            return;
        };
        let weak = owner.downgrade();
        // After what showing the page queued, which moves the focus to the composer.
        glib::idle_add_local_once(move || {
            let Some(owner) = weak.upgrade() else {
                return;
            };
            let view = owner.imp().with_page_chat_mut(&page, |chat| {
                chat.pending_inspect = chat.view.is_none().then(|| worker.clone());
                chat.view.clone()
            });
            if let Some(view) = view.flatten() {
                view.inspect_worker(&worker);
            }
        });
    }

    /// Shows the thread's page, adding it if it is not open. `select` brings it into view (and
    /// so builds it).
    pub(super) fn open_thread(&self, thread: &str, select: bool) -> Option<adw::TabPage> {
        if answer_source_reserved(thread) {
            self.show_toast(
                "Wait for the comparison answer to finish saving before opening its source",
            );
            return None;
        }
        if let Some(owner) = thread_owner(thread).filter(|w| w != &*self.obj()) {
            if owner.imp().is_closing() {
                self.show_toast("This thread is closing in another window");
                return None;
            }
            let page = owner.imp().open_thread(thread, true);
            owner.present();
            return page;
        }
        if self.is_closing() {
            return None;
        }
        let page = match self.page_of_thread(thread) {
            Some(page) => page,
            None => self.add_thread_page(thread)?,
        };
        if select {
            let view = self.tab_view.borrow().clone();
            if let Some(view) = view {
                if view.selected_page().as_ref() == Some(&page) {
                    self.page_shown(&page);
                } else {
                    view.set_selected_page(&page);
                }
            }
        }
        Some(page)
    }

    pub(super) fn register_thread(&self, thread: &str) {
        OPEN_THREADS.with(|registry| {
            registry
                .borrow_mut()
                .insert(thread.to_owned(), self.obj().downgrade());
        });
    }

    pub(super) fn unregister_thread(&self, thread: &str) {
        super::super::agents::changed();
        OPEN_THREADS.with(|registry| {
            let mut registry = registry.borrow_mut();
            if registry
                .get(thread)
                .and_then(glib::WeakRef::upgrade)
                .as_ref()
                == Some(&*self.obj())
            {
                registry.remove(thread);
            }
        });
    }

    fn session_start_allowed(&self) -> bool {
        !self.is_closing()
    }

    /// Adds an (unbuilt) page for a stored thread.
    fn add_thread_page(&self, thread: &str) -> Option<adw::TabPage> {
        let summary = self.summary_of(thread)?;
        // A folder on another machine: the page is a remote one (no checkpoints, diff panel,
        // hand-off or local folder), and its `dir` is only where the drawer's local `ssh` starts.
        // An `ssh://` folder that cannot be read opens nothing, rather than run anything here.
        let remote = match agent_core::remote::ThreadFolder::parse(&summary.cwd) {
            Ok(folder) => folder.remote().map(|f| super::RemoteTab {
                alias: f.alias().to_owned(),
                dir: f.dir().to_owned(),
            }),
            Err(why) => {
                warn!("Thread {thread} has a remote folder that cannot be read");
                self.show_toast(&format!(
                    "This thread's folder on another machine cannot be read: {why}"
                ));
                return None;
            }
        };
        // A remote page's `dir` is its `ssh://` folder, never a local one: anything that takes it
        // for a local path is refused by `is_remote_cwd`, and only the drawer's local `ssh`
        // starts in `$HOME` (`toggle_drawer`).
        let page_dir = summary.cwd.clone();
        let driver = summary
            .driver
            .as_deref()
            .and_then(parse_driver)
            .or_else(|| self.default_agent())
            .unwrap_or(Driver::Claude);
        let tab_view = self.tab_view.borrow().clone()?;
        let config = self.config.borrow().clone();
        let mode = config
            .agent_profile(driver)
            .and_then(|p| p.default_mode)
            .unwrap_or_default();

        let terminal = Terminal::new();
        let stack = Stack::builder()
            .vexpand(true)
            .transition_type(gtk4::StackTransitionType::Crossfade)
            .transition_duration(loading::CROSSFADE_MS)
            .build();
        let scrolled = ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vscrollbar_policy(gtk4::PolicyType::Automatic)
            .child(&terminal)
            .css_classes(["terminal-container"])
            .build();
        stack.add_named(&build_loading_box(), Some("loading"));
        stack.add_named(&scrolled, Some("terminal"));
        stack.set_visible_child_name("loading");
        let (search_bar, search_entry) = build_search_bar(&terminal);
        let (exit_bar, exit_label, _, _) = build_exit_bar();
        let drawer = Box::builder()
            .orientation(Orientation::Vertical)
            .visible(false)
            .css_classes(["terminal-drawer"])
            .accessible_role(gtk4::AccessibleRole::Region)
            .build();
        drawer.update_property(&[gtk4::accessible::Property::Label("Terminal drawer")]);
        drawer.append(&search_bar);
        drawer.append(&stack);

        let holder = Box::builder()
            .orientation(Orientation::Vertical)
            .vexpand(true)
            .build();
        // Its only child until `build_thread` puts the view in its place. Still until the page is
        // first shown: nothing loads before then (`ensure_built` starts the pulse). An infinite
        // CSS animation anywhere in the window makes GTK walk every style node of the window on
        // every frame, so each restored thread not yet looked at kept the whole window ticking
        // (profiled: 31% of an idle main thread in `gtk_css_node_invalidate_timestamp`). Not
        // left to `show_only_selected` hiding the page: a pulse with nothing loading should not
        // run at all, and the walk it triggers covers the whole window, visible or not.
        let skeleton = loading::chat();
        loading::settle(&skeleton);
        holder.append(&skeleton);
        let drawer_paned = gtk4::Paned::builder()
            .orientation(Orientation::Vertical)
            .start_child(&holder)
            .end_child(&drawer)
            .resize_start_child(true)
            .shrink_end_child(false)
            .vexpand(true)
            .build();

        let diff_panel = DiffPanel::new(&Theme::diff_colours(config.theme));
        // A thread opens on what its session changed (its own baseline, checkpoints or not).
        diff_panel.select_base(crate::diff::DiffBase::ThisTab);
        // A remote thread has no local repository to diff. The panel sits at the page's end as
        // the Threads sidebar sits at the window's start, laid over the page when it is narrow.
        let paned = self.changes_split(
            &drawer_paned,
            &diff_panel,
            config.diff_panel_visible && remote.is_none(),
        );
        self.wire_diff_panel(&diff_panel);

        let rate_banner = adw::Banner::builder().use_markup(false).build();
        let thread_id = thread.to_owned();
        rate_banner.connect_button_clicked(glib::clone!(
            #[weak(rename_to = banner)]
            rate_banner,
            move |b| {
                if let Some(obj) = window_of(b) {
                    obj.imp().continue_rate_limited(&thread_id);
                }
                banner.set_revealed(false);
            }
        ));
        // Under it while the thread waits for its usage limit to reset: "Don't Continue" ends
        // that wait (the hand-off above stays offered).
        let wait_banner = adw::Banner::builder()
            .use_markup(false)
            .button_label("Don't Continue")
            .build();
        let thread_id = thread.to_owned();
        wait_banner.connect_button_clicked(move |b| {
            if let Some(obj) = window_of(b) {
                obj.imp().cancel_limit_wait(&thread_id);
            }
        });
        // Another banner for a model its agent no longer offers: "Choose…" opens the picker.
        let model_banner = adw::Banner::builder()
            .use_markup(false)
            .button_label("Choose…")
            .build();
        let thread_id = thread.to_owned();
        model_banner.connect_button_clicked(move |b| {
            if let Some(obj) = window_of(b) {
                obj.imp().choose_model(&thread_id);
            }
        });
        // And one for an agent nobody is signed in to: "Sign In…" opens its login in a terminal
        // tab, then "Check Again" looks once more.
        let sign_in_banner = adw::Banner::builder().use_markup(false).build();
        let thread_id = thread.to_owned();
        sign_in_banner.connect_button_clicked(move |b| {
            if let Some(obj) = window_of(b) {
                obj.imp().sign_in_from_thread(&thread_id);
            }
        });
        let content = Box::builder().orientation(Orientation::Vertical).build();
        content.append(&sign_in_banner);
        content.append(&rate_banner);
        content.append(&wait_banner);
        content.append(&model_banner);
        content.append(&paned);

        let page = tab_view.append(&content);
        let title = display_title(&summary.title).to_owned();
        page.set_title(&title);

        self.configure_terminal(&terminal);
        // A remote thread's drawer is on the other machine: it opens only web links.
        self.wire_input_controllers(&terminal, true, remote.is_some());
        // The drawer's shell exiting just closes the drawer; it never takes the thread.
        terminal.connect_child_exited(glib::clone!(
            #[weak]
            page,
            move |terminal, _| {
                if let Some(obj) = window_of(terminal) {
                    obj.imp().drawer_exited(&page);
                }
            }
        ));

        let slot = Rc::new(SessionSlot {
            thread: Some(summary.id.clone()),
            switch_serial: Rc::new(std::cell::Cell::new(0)),
            start_attempt: std::cell::Cell::new(0),
            worker_subscriber: RefCell::new(None),
            worker_diffs: RefCell::new(Vec::new()),
            session: RefCell::new(None),
            view: RefCell::new(None),
            heard: Default::default(),
            driver: std::cell::Cell::new(driver),
            model: None,
            mode,
            remote: remote.is_some(),
        });
        let key = next_tab_key();
        let diffs = {
            let holder = holder.downgrade();
            ThreadDiffs::new(
                &summary.cwd,
                key,
                driver.info().label,
                Rc::new(move |text: &str| {
                    if let Some(window) = holder.upgrade().as_ref().and_then(window_of) {
                        window.imp().show_toast(text);
                    }
                }),
            )
        };
        self.tabs.borrow_mut().push(TabState {
            page: page.clone(),
            terminal: terminal.clone(),
            dir: page_dir,
            stack,
            exit_bar,
            exit_label,
            spawned_at: std::time::Instant::now(),
            search_bar,
            search_entry,
            profile: None,
            session_id: None,
            pinned_id: None,
            started_at: std::time::SystemTime::now(),
            quota_banner: adw::Banner::new(""),
            quota: QuotaState::Unknown,
            screen_dirty: std::rc::Rc::new(std::cell::Cell::new(false)),
            key,
            quota_notified: false,
            bell_pending: false,
            last_output: std::rc::Rc::new(std::cell::Cell::new(std::time::Instant::now())),
            // The drawer's shell: its output alone, apart from the turn's end in `last_output`.
            terminal_output: super::watch_terminal_output(&terminal),
            checkpoint: CheckpointTrack::default(),
            diff_panel: diff_panel.clone(),
            worktree: None,
            chat: Some(ChatTab {
                thread: thread.to_owned(),
                turn_tail: None,
                driver,
                title: summary.title.clone(),
                holder,
                slot,
                view: None,
                building: false,
                drawer,
                drawer_paned,
                drawer_started: false,
                rate_banner,
                wait_banner,
                limit_wait: None,
                limit_reset_seen: None,
                limit: LimitRecord::default(),
                model_banner,
                sign_in_banner,
                running: false,
                turn_since: None,
                background: Vec::new(),
                finish_held: false,
                approval: false,
                workers_active: 0,
                child_asks: ChildAsks::default(),
                rate_limited: false,
                // A restored thread that was never shown keeps the store's unread mark. Same
                // rule as a closed row in `sidebar_rows`: an empty thread (updated_at 0) has
                // nothing to read.
                unread: summary.unread && summary.updated_at > 0,
                error: summary.error.clone(),
                confirming_close: false,
                confirming_switch: false,
                title_item: None,
                title_provisional: false,
                pending_prompt: None,
                pending_scheduled: Vec::new(),
                pending_jump: None,
                pending_inspect: None,
                pending_handoff: false,
                profile_id: None,
                stored_handoff: None,
                chosen_mode: None,
                pending_effort: None,
                pending_switch: None,
                rebinding: false,
                unavailable: false,
                starting: false,
                diffs,
                last_seen: std::cell::Cell::new(std::time::Instant::now()),
            }),
            discovered_repo: None,
            // A remote thread's Changes toggle is shown insensitive (`sync_diff_toggle`).
            in_repo: None,
            session_stat: None,
            panel_choice: None,
            session_gen: 0,
            remote,
        });
        if diff_panel.is_shown() {
            self.refresh_diff(&page);
        }
        self.register_thread(thread);
        self.save_open_threads();
        self.update_sign_in_banners();
        self.for_each_window(|window| window.refresh_sidebar());
        Some(page)
    }

    /// Builds a thread's view and starts its session, the first time its page is shown.
    pub(super) fn ensure_built(&self, page: &adw::TabPage) {
        if self
            .with_page_chat(page, |c| answer_source_reserved(&c.thread))
            .unwrap_or(false)
        {
            return;
        }
        if self.is_closing() {
            return;
        }
        let job = {
            let mut tabs = self.tabs.borrow_mut();
            let Some(tab) = tabs.iter_mut().find(|t| &t.page == page) else {
                return;
            };
            let dir = tab.dir.clone();
            let remote = tab.remote.is_some();
            let Some(chat) = tab.chat.as_mut() else {
                return;
            };
            if chat.view.is_some() || chat.building {
                // A built thread on another machine whose start failed (unreachable, not
                // listed, no agent there) is not started again by being shown, a page selected
                // by the app included: only the user's next message tries again
                // (`Self::retry_remote_with_message`), so no ssh runs unasked.
                if let Some(view) = &chat.view {
                    let view = view.clone();
                    // A message-search hit being opened goes to its message instead.
                    let jump = chat.pending_jump.take();
                    // A jump asked for while the page was out of sight is still waiting for its
                    // row: it, not the newest messages, is shown. Read now, as the page shows:
                    // by the time the idle runs, its layout may have placed it already.
                    let waiting = view.jump_pending();
                    // Selecting a thread shows its newest messages, wherever it was left.
                    glib::idle_add_local_once(move || {
                        match jump {
                            Some(item) => message_search::jump_to_hit(&view, &item),
                            None if waiting => {}
                            None => view.scroll_to_end(),
                        }
                        view.focus_composer();
                    });
                }
                return;
            }
            // An in-place switch is being written: the build reads the thread once it has
            // landed (`finish_rebind` builds it then), never the agent it is leaving.
            if chat.rebinding {
                return;
            }
            chat.building = true;
            // A retry after a failed read: the skeleton pulses again.
            if let Some(skeleton) = chat.holder.first_child() {
                loading::unsettle(&skeleton);
            }
            (
                chat.thread.clone(),
                chat.driver,
                dir,
                remote,
                chat.slot.clone(),
            )
        };
        let (thread, driver, dir, remote, slot) = job;
        // Its agent is on its way: the row spins.
        self.refresh_sidebar();
        let obj = self.obj();
        let page = page.clone();
        let hook_clear = self.config.borrow().clear_env.clone();
        glib::MainContext::default().spawn_local(glib::clone!(
            #[weak]
            obj,
            async move {
                // A view let go while its agent was suspended: the session is still there.
                let retained = slot.get().is_some();
                let driver = if retained { slot.driver() } else { driver };
                let mut reads = 0;
                let (loaded, replayed) = loop {
                    reads += 1;
                    let heard = slot.heard.get();
                    // A long thread's history is read (and decoded) off the main thread. Its
                    // profile and worktree come in the same read, behind the writer's barrier,
                    // so the profile is chosen after it.
                    let loaded = store_job({
                        let thread = thread.clone();
                        // Importing reads the agent's transcript; only where store jobs really
                        // run off the main thread (never with the memory-only fallback, or under
                        // test). A remote thread's transcript is on the other machine: nothing
                        // is imported.
                        let home = (store_is_async() && !cfg!(test) && !remote)
                            .then(|| env::var_os("HOME").map(std::path::PathBuf::from))
                            .flatten();
                        let writer = store_writer();
                        move |store| {
                            load_thread_with(store, &thread, home.as_deref(), writer.as_ref())
                        }
                    })
                    .await;
                    if !obj.imp().session_start_allowed() {
                        return;
                    }
                    // A thread that cannot be read is not built (an empty one would start a
                    // fresh session and re-point the thread at it); selecting it again retries.
                    let loaded = match loaded {
                        Some(Ok(loaded)) => loaded,
                        failed => {
                            if let Some(Err(e)) = failed {
                                warn!("Cannot read thread {thread}: {e}");
                            }
                            obj.imp().thread_load_failed(&page);
                            return;
                        }
                    };
                    // A long history takes a while to reduce too: off the main thread, so the
                    // window keeps painting the skeleton. A page closed meanwhile drops it.
                    let alive = slot.get().is_some_and(|s| s.status().alive);
                    let reducing = gtk4::gio::spawn_blocking(move || {
                        let replayed = Replayed::reduce(&loaded.history, driver, alive);
                        (loaded, replayed)
                    });
                    #[cfg(test)]
                    if let Some(hook) = WHILE_REDUCING.with(std::cell::RefCell::take) {
                        hook();
                    }
                    let Ok(reduced) = reducing.await else {
                        obj.imp().thread_load_failed(&page);
                        return;
                    };
                    // A kept session that spoke meanwhile may have said what the read missed.
                    // Bounded, for an agent that does not stop talking.
                    if !retained || slot.heard.get() == heard || reads == 3 {
                        break reduced;
                    }
                };
                if !obj.imp().session_start_allowed() {
                    return;
                }
                // A thread on another machine needs nothing of this machine's agent, profile,
                // hooks or model list: built at once, its agent probed there by its own start.
                // Nor does one whose session is still there.
                if remote || retained {
                    obj.imp().build_thread(
                        &page,
                        BuildJob {
                            thread,
                            driver,
                            dir,
                            profile: crate::config::new_agent_profile(driver),
                            resolved: ResolvedAgent::default(),
                            loaded,
                            replayed,
                            hook: Ok(()),
                        },
                    );
                    return;
                }
                let profile = obj
                    .imp()
                    .thread_profile_for(loaded.attributes.profile_id.as_deref(), driver);
                let resolved = resolve_agent(profile.clone()).await;
                if !obj.imp().session_start_allowed() {
                    return;
                }
                // agy's hooks file is read off the main thread too; the verdict gates the socket.
                let hook = launch_hook_verdict(driver, &resolved.env, &hook_clear, &dir).await;
                if !obj.imp().session_start_allowed() {
                    return;
                }
                // A session that will start now waits (briefly) for a fresh model list, so a
                // retired model is ported before it reaches argv.
                if AgentAvailability::shared().is_ready(driver) {
                    wait_for_fresh_catalog(driver, own_source(&profile, driver)).await;
                    if !obj.imp().session_start_allowed() {
                        return;
                    }
                }
                obj.imp().build_thread(
                    &page,
                    BuildJob {
                        thread,
                        driver,
                        dir,
                        profile,
                        resolved,
                        loaded,
                        replayed,
                        hook,
                    },
                );
            }
        ));
    }

    /// A thread's page whose store read failed: left unbuilt, so showing it again retries.
    fn thread_load_failed(&self, page: &adw::TabPage) {
        let sched = self
            .with_page_chat_mut(page, |chat| {
                chat.building = false;
                chat.pending_switch = None;
                chat.pending_jump = None;
                // Not loading any more: the skeleton holds still until a retry.
                if let Some(skeleton) = chat.holder.first_child() {
                    loading::settle(&skeleton);
                }
                std::mem::take(&mut chat.pending_scheduled)
            })
            .unwrap_or_default();
        for sched in sched {
            super::schedules::mark_dispatch_failed(&self.obj(), sched);
        }
        // Not starting any more: the row stops spinning.
        self.refresh_sidebar();
        self.show_toast("Could not read this thread from the store. Select it again to retry.");
    }

    fn fail_pending_scheduled(&self, page: &adw::TabPage) {
        let failed = self
            .with_page_chat_mut(page, |chat| std::mem::take(&mut chat.pending_scheduled))
            .unwrap_or_default();
        for sched in failed {
            super::schedules::mark_dispatch_failed(&self.obj(), sched);
        }
    }

    fn build_thread(&self, page: &adw::TabPage, job: BuildJob) {
        if answer_source_reserved(&job.thread) {
            self.release_answer_preparation(page, &job.thread, job.driver, true);
            return;
        }
        if !self.session_start_allowed() {
            return;
        }
        let BuildJob {
            thread,
            driver,
            dir,
            profile,
            resolved,
            loaded,
            replayed,
            hook,
        } = job;
        let Some((slot, holder, diffs)) = self.with_page_chat(page, |c| {
            (c.slot.clone(), c.holder.clone(), c.diffs.clone())
        }) else {
            return; // closed while resolving
        };
        let history = loaded.history;
        // A view let go and built again: its session, and what it was built with, are kept.
        let retained = slot.get().is_some();

        // The demo window (`AGENT_TERMINAL_DEMO_THREADS`): the view runs on the scripted backend.
        #[cfg(not(test))]
        let demo = crate::chat::view::demo::demo_thread_backend();
        #[cfg(test)]
        let demo: Option<Rc<crate::chat::view::demo::DemoBackend>> = None;

        // The view first, so no envelope of the session's start is lost. It is built from the
        // store whatever the agent's state: history is readable without the agent.
        let backend: Rc<dyn ChatBackend> = match &demo {
            Some(demo) => demo.clone(),
            None => slot.clone(),
        };
        let view = ChatView::new(backend);
        view.set_text_scale(self.config.borrow().font_scale);
        // Before the history replays, so a reopened thread is judged against the same point.
        view.set_context_warning(self.config.borrow().context_warning);
        view.set_vexpand(true);
        // The thread's own profile decides each agent's list (its model server or the vendor),
        // read at every look: a reopened thread gets its stored profile after this, and a switch
        // to another agent changes it.
        let picker_thread = thread.clone();
        let thread_profile_id = move || {
            thread_owner(&picker_thread).and_then(|window| {
                window
                    .imp()
                    .with_chat(&picker_thread, ChatTab::running_profile_id)
                    .flatten()
            })
        };
        let specs_thread = thread.clone();
        let specs_profile_id = thread_profile_id.clone();
        view.set_model_source(crate::model_catalog::ProfileModels::grouped(
            ModelCatalog::shared(),
            Rc::new(move |d| {
                profile_source(
                    &SharedConfig::default().borrow(),
                    thread_profile_id().as_deref(),
                    d,
                )
            }),
            // Every agent as each of its profiles runs it: every model server its own group.
            Rc::new(move || {
                let Some((driver, remote)) = thread_owner(&specs_thread).and_then(|w| {
                    let imp = w.imp();
                    imp.with_chat(&specs_thread, |c| c.driver)
                        .map(|d| (d, imp.thread_is_remote(&specs_thread)))
                }) else {
                    return Vec::new();
                };
                if remote {
                    return remote_picker_specs(driver);
                }
                picker_specs(
                    &SharedConfig::default().borrow(),
                    specs_profile_id().as_deref(),
                    driver,
                )
            }),
        ));
        view.set_account_status(AccountStatus::shared());
        self.attach_compare_strip(&thread, &view);
        // The Changes panel's Activity page summarises what this thread did.
        if let (Some(summary), Some(panel)) = (
            view.activity_summary(),
            self.with_page_tab(page, |t| t.diff_panel.clone()),
        ) {
            panel.set_activity(&summary);
        }
        // And its Images page gathers the thread's images.
        if let (Some(gallery), Some(panel)) = (
            view.image_gallery(),
            self.with_page_tab(page, |t| t.diff_panel.clone()),
        ) {
            panel.set_images(&gallery);
        }
        view.set_diff_source(diffs);
        view.set_prompt_source(Rc::new(ThreadPrompts {
            thread: thread.clone(),
        }));
        // A thread on another machine has no workspace here: the composer indexes no local
        // folder for it (its page's `dir` is only where the drawer's `ssh` starts).
        let remote = self.with_page_tab(page, |t| t.remote.clone()).flatten();
        if remote.is_none() {
            view.set_workspace(std::path::Path::new(&dir));
        }
        if demo.is_some() {
            // Its script is never stored: the view lists the images it holds itself.
            crate::chat::view::demo::configure_demo_view(&view);
        } else {
            view.set_image_source(Rc::new(ThreadImageSource {
                thread: thread.clone(),
            }));
        }
        view.show_replayed(replayed);
        // The loading skeleton (see `add_thread_page`) gives way to the view.
        if let Some(skeleton) = holder.first_child() {
            holder.remove(&skeleton);
        }
        loading::reveal(&view);
        holder.append(&view);
        *slot.view.borrow_mut() = Some(view.downgrade());
        self.attach_worker_view(&thread, &slot, &view);
        if let Some(worker) = self
            .with_page_chat_mut(page, |c| c.pending_inspect.take())
            .flatten()
        {
            view.inspect_worker(&worker);
        }
        // A message-search hit opened while the thread was being built.
        if let Some(item) = self
            .with_page_chat_mut(page, |c| c.pending_jump.take())
            .flatten()
        {
            message_search::jump_to_hit(&view, &item);
        }

        let thread_id = thread.clone();
        view.connect_action(move |action| {
            if let Some(obj) = thread_owner(&thread_id) {
                obj.imp().view_action(&thread_id, action);
            }
        });
        let worktree_branch = self
            .with_page_tab_mut(page, |tab| {
                // A reopened worktree thread is one again: its tooltip, and the removal offer
                // when it closes (checked as still registered first: `offer_worktree_removal`).
                if tab.worktree.is_some() {
                    return None;
                }
                let info = loaded.attributes.worktree.clone()?;
                let branch = info.branch.clone();
                tab.worktree = Some(info);
                Some(branch)
            })
            .flatten();
        if let Some(branch) = worktree_branch {
            page.set_tooltip(&tab_tooltip(Some(&branch), None));
            // The page's first refresh ran before it knew its worktree: an open panel shows its
            // merge bar now.
            self.refresh_diff(page);
        }
        self.with_page_chat_mut(page, |chat| {
            chat.view = Some(view.clone());
            chat.building = false;
            if retained {
                return;
            }
            chat.profile_id = loaded.attributes.profile_id.clone();
            if chat.pending_prompt.is_none() {
                chat.pending_prompt = loaded.pending_prompt;
            }
            // A switch whose handoff never reached the new agent (a restart, or it died on its
            // first turn): the session re-arms it once it starts. Ceiling: only the replayed
            // window is scanned, so a handoff more than the replay limit of events back, with no
            // completed turn since, is not re-armed (it would take that many events without one).
            chat.stored_handoff =
                crate::chat::session::undelivered_handoff(history.iter().map(|(_, env)| env));
            chat.chosen_mode =
                crate::chat::session::chosen_mode(history.iter().map(|(_, env)| env));
        });
        self.refresh_schedule_status();
        if retained {
            view.refresh_status();
            self.refresh_sidebar();
            if self.is_selected(page) {
                view.focus_composer();
            }
            return;
        }

        // The demo window starts no agent session (see `start_session`): the script plays.
        if let Some(demo) = demo {
            crate::chat::view::demo::play_demo(demo, view.sink());
            return;
        }

        // No session unless the agent is Ready (found and switched on): a missing or disabled
        // agent is never spawned from its command name. The banner says so and offers to continue
        // elsewhere; the session starts by itself if the agent becomes Ready while this thread
        // is open (`start_pending_sessions`).
        // A thread on another machine needs nothing of this machine's agent: it starts its own
        // there (probed first), as the user opened it.
        if let Some(remote) = remote {
            self.start_remote_session(
                page,
                RemoteStart {
                    thread,
                    driver,
                    remote,
                    provider: loaded.provider,
                },
            );
            return;
        }
        let ready = AgentAvailability::shared().is_ready(driver) && resolved.program.is_some();
        if ready {
            self.start_session(
                page,
                StartJob {
                    thread,
                    driver,
                    dir,
                    profile,
                    resolved,
                    provider: loaded.provider,
                    hook,
                },
            );
        } else {
            info!(
                "Thread {thread} opened without a session: {} is not ready",
                driver.info().label
            );
            let failed_scheds = self
                .with_page_chat_mut(page, |chat| std::mem::take(&mut chat.pending_scheduled))
                .unwrap_or_default();
            for sched in failed_scheds {
                super::schedules::mark_dispatch_failed(&self.obj(), sched);
            }
            // A switch parked while the thread was being built: its own agent will not start
            // it (still being detected excepted), so the thread moves to the new agent now.
            let parked = self
                .with_page_chat_mut(page, |chat| {
                    if keep_pending_switch(true, &AgentAvailability::shared().get(driver)) {
                        None
                    } else {
                        chat.pending_switch.take()
                    }
                })
                .flatten();
            if let Some((target, model, effort)) = parked {
                self.switch_in_place_with(&thread, target, model, effort);
            }
            self.update_unavailable_banners();
            // Built, with no agent to start: the row stops spinning.
            self.refresh_sidebar();
            if self.is_selected(page) {
                view.focus_composer();
            }
        }
    }

    /// Reserves the first asynchronous start before delegation preparation can yield. A switch
    /// must wait for that start just as it waits for a pending retry, rather than replacing the
    /// provider while the old start still owns its launch data.
    fn prepare_session_start(
        &self,
        thread: &str,
        slot: &Rc<SessionSlot>,
    ) -> delegation::PendingStart {
        self.with_chat_mut(thread, |chat| {
            if Rc::ptr_eq(&chat.slot, slot) {
                chat.starting = true;
            }
        });
        delegation::PendingStart::new(slot)
    }

    /// A comparison invalidates this preparation's snapshot. Release only its page/driver's
    /// spinner so release of the reservation can re-read and retry; never clear a replacement.
    fn release_answer_preparation(
        &self,
        page: &adw::TabPage,
        thread: &str,
        driver: Driver,
        building: bool,
    ) {
        self.with_page_chat_mut(page, |chat| {
            let unstarted = chat.slot.get().is_none();
            // A rebuild of a released view has its session already.
            let waiting = if building {
                chat.view.is_none()
            } else {
                unstarted
            };
            if chat.thread == thread && chat.slot.driver() == driver && waiting {
                if building {
                    chat.building = false;
                } else {
                    chat.starting = false;
                }
            }
        });
    }

    /// Starts the session of a thread whose view is built, and applies what was waiting for it.
    fn start_session(&self, page: &adw::TabPage, job: StartJob) {
        if answer_source_reserved(&job.thread) {
            self.release_answer_preparation(page, &job.thread, job.driver, false);
            return;
        }
        // A page on another machine never starts this machine's agent, whatever asked (an agent
        // becoming ready here included): only its own remote start does.
        if self.page_is_remote(page) {
            return;
        }
        if !job.profile.available_for_delegation || cfg!(test) {
            self.start_session_bound(page, job, None);
            return;
        }
        let weak = self.obj().downgrade();
        let Some(slot) = self.slot_of(&job.thread) else {
            return;
        };
        let pending = self.prepare_session_start(&job.thread, &slot);
        let page = page.clone();
        glib::MainContext::default().spawn_local(async move {
            let supervisor = crate::delegation::ready().await;
            let current = || {
                weak.upgrade()
                    .is_some_and(|window| pending.current(window.imp(), &job.thread))
            };
            let clear_cancelled = || {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                pending.clear_cancelled(window.imp(), &job.thread);
            };
            if !current() {
                clear_cancelled();
                return;
            }
            // An opted-in agy root whose registration is unusable starts unbound, and says why.
            let mut problem = None;
            let hooks = match supervisor {
                Some(ref supervisor) => {
                    problem = supervisor.agy_root_problem(&job.profile, job.driver).await;
                    if problem.is_some() || !current() {
                        None
                    } else {
                        supervisor
                            .prepare_root(&job.thread, &job.profile, job.driver)
                            .await
                    }
                }
                None => None,
            };
            if !current() {
                clear_cancelled();
                return;
            }
            if let Some(obj) = weak.upgrade() {
                if answer_source_reserved(&job.thread) {
                    pending.clear_cancelled(obj.imp(), &job.thread);
                    return;
                }
                obj.imp().start_session_bound(&page, job, hooks);
                if let (Some(reason), Some(session)) = (problem, slot.get()) {
                    session.note(delegation::unbound_notice(&reason));
                }
            }
        });
    }

    fn start_session_bound(
        &self,
        page: &adw::TabPage,
        job: StartJob,
        hooks: Option<Rc<dyn crate::delegation::seam::DelegationHooks>>,
    ) {
        if answer_source_reserved(&job.thread) {
            self.release_answer_preparation(page, &job.thread, job.driver, false);
            return;
        }
        if !self.session_start_allowed() || self.page_is_remote(page) {
            return;
        }
        // The demo window starts no agent, by any path (`build_thread`, a pending start when an
        // agent becomes ready, a fork): its threads run the demo script.
        #[cfg(not(test))]
        if crate::chat::view::demo::demo_threads_requested() {
            return;
        }
        let StartJob {
            thread,
            driver,
            dir,
            profile,
            resolved,
            provider,
            hook,
        } = job;
        let (thread, dir, profile) = (thread.as_str(), dir.as_str(), &profile);
        let Some((slot, view)) = self
            .with_page_chat_mut(page, |c| {
                c.starting = false;
                Some((c.slot.clone(), c.view.clone()?))
            })
            .flatten()
        else {
            return; // closed while resolving
        };
        if slot.get().is_some() {
            if let Some(session) = slot.get() {
                let queued = self
                    .with_page_chat_mut(page, |chat| std::mem::take(&mut chat.pending_scheduled))
                    .unwrap_or_default();
                for sched in queued {
                    if self.session_start_allowed() {
                        super::schedules::dispatch_on_session(&self.obj(), &session, sched);
                    } else {
                        super::schedules::mark_dispatch_failed(&self.obj(), sched);
                    }
                }
            }
            return; // already running
        }
        let clear = self.config.borrow().clear_env.clone();
        let (extra_args, launch_env) =
            match profile_launch(profile, driver, resolved.env.clone(), &clear) {
                Ok(launch) => launch,
                Err(why) => {
                    // Shown, not stored: fixing the profile and reopening the thread starts it.
                    warn!(thread, "a thread's model provider refused its start");
                    view.apply(&Envelope::new(Event::Error { message: why }));
                    self.fail_pending_scheduled(page);
                    return;
                }
            };
        // The provider was read off the main thread, behind the writer's barrier: the session
        // does not read it again here.
        let store = crate::chat::session::SessionStore {
            handle: app_handle(),
            provider: Some(provider.as_ref().map(|p| p.id.clone())),
        };

        let thread_id = thread.to_owned();
        let weak_slot = Rc::downgrade(&slot);
        let sink: EnvelopeSink = Rc::new(move |env: &Envelope| {
            let slot = weak_slot.upgrade();
            if let Some(slot) = &slot {
                slot.show(env);
            }
            let driver = slot.map_or(driver, |s| s.driver());
            if let Some(obj) = thread_owner(&thread_id) {
                obj.imp().on_thread_envelope(&thread_id, driver, env);
            }
        });

        // Resume the active provider thread's native session, on its model.
        let resume = provider.as_ref().and_then(|p| p.native_id.clone());
        // An effort chosen for this thread (continued in another agent) beats the profile's.
        let effort = self
            .with_page_chat_mut(page, |c| c.pending_effort.take())
            .flatten()
            .or_else(|| profile.default_effort.clone());
        // A model its agent no longer offers (judged on a list fetched in this run) is never
        // started: the thread resumes on the replacement, and says so. Judged on the profile the
        // launch above was built from, so the check and the launch agree on the server.
        let source = launch_source(profile, driver);
        let (model, effort, ported) = live_model(
            driver,
            source.as_ref(),
            provider
                .as_ref()
                .and_then(|p| stored_model(Some(&p.model)))
                .or_else(|| start_model(profile, driver)),
            effort,
        );
        // On a model server with no model known, nothing starts: the CLI would take its own
        // setting, a vendor model. Shown, not stored; reopening once a model is listed starts it.
        if let (Some(source), None) = (&source, &model) {
            warn!(
                thread,
                "a thread on a model server has no model to start on"
            );
            view.apply(&Envelope::new(Event::Error {
                message: no_model_reason(source),
            }));
            self.fail_pending_scheduled(page);
            return;
        }
        // The mode the user chose in this thread first (the session then runs what this agent
        // can honour of it), else the thread's own last running mode (what its picker shows),
        // else the profile's: starting in the profile's left the picker showing one mode while
        // the agent ran in another, and could reopen a switched thread in a laxer mode. A mode the
        // agent moved to on its own (Claude entering plan mode) is not a choice: the user's own
        // last choice wins on reopen.
        let chosen = self.with_page_chat(page, |c| c.chosen_mode).flatten();
        let mode = start_mode(chosen, view.replayed_mode(), profile.default_mode);
        let program = resolved.program.unwrap_or_else(|| profile.command.clone());
        let open = OpenSession {
            program: program.clone(),
            extra_args,
            cwd: dir.to_owned(),
            model,
            effort,
            mode,
            new_session_id: (resume.is_none() && matches!(driver, Driver::Claude | Driver::Local))
                .then(|| glib::uuid_string_random().to_string()),
            resume,
            approval_hook: false,
            forced_permissive: false,
            delegation: None,
        };
        let adapter = match configured_adapter(driver, &program, &self.config.borrow(), profile) {
            Ok(adapter) => adapter,
            Err(why) => {
                view.apply(&Envelope::new(Event::Error { message: why }));
                self.fail_pending_scheduled(page);
                return;
            }
        };
        let approval = match driver {
            // These raise approvals over their own protocol, not the hook socket.
            Driver::Claude | Driver::Codex | Driver::Local => Err(None),
            Driver::Agy => {
                // Settings may have changed clear_env while the hook check or catalogue waited.
                bind_approval(hook_for_launch(hook, &launch_env, dir), thread, dir, mode)
            }
        };
        info!(
            "Opening thread {thread} on {} in {dir}",
            driver.info().label
        );
        let session = ChatSession::with_options(
            adapter,
            open,
            store,
            thread.to_owned(),
            sink,
            approval,
            launch_env,
            crate::delegation::seam::SessionOptions {
                generation_base: crate::delegation::supervisor()
                    .map(|s| s.root_generation_base(thread))
                    .unwrap_or_default(),
                hooks,
                child: None,
            },
        );
        if !self.session_start_allowed() {
            session.shutdown(true);
            return;
        }
        // Whose usage limit it hits: the server of the profile it was launched with.
        session.set_launched_server(source.map(|source| source.provider));
        // How its turns are paid for: a profile free to run costs nothing.
        session.set_launched_free(crate::config::profile_is_free(profile, driver));
        let (thread_for, dir_for) = (thread.to_owned(), dir.to_owned());
        session.set_adapter_factory(Rc::new(move |d, profile| {
            agent_launch(d, &thread_for, &dir_for, profile)
        }));
        let dir_for = dir.to_owned();
        session.set_agy_can_ask(Rc::new(move || agy_hook_ready(&dir_for)));
        session.set_lifecycle_listener(Self::lifecycle_listener(thread));
        *slot.session.borrow_mut() = Some(session.clone());
        if let Some(supervisor) = crate::delegation::supervisor() {
            supervisor.attach_root_session(thread, Rc::downgrade(&session));
        }
        view.refresh_status();
        if let Some(moved) = &ported {
            session.note(retired_notice(moved));
            if let Some(pt) = provider.as_ref().map(|p| p.id.clone()) {
                let new_model = moved.replacement.model.clone();
                self.write_store("record the replacement model", move |s| {
                    s.set_provider_model(&pt, &new_model)
                });
            }
        }

        let (prompt, scheduled, switch, stored) = self
            .with_page_chat_mut(page, |chat| {
                // A new thread's own handoff was stored with it: it is in `stored_handoff`.
                chat.pending_handoff = false;
                (
                    chat.pending_prompt.take(),
                    std::mem::take(&mut chat.pending_scheduled),
                    chat.pending_switch.take(),
                    chat.stored_handoff.take(),
                )
            })
            .unwrap_or((None, Vec::new(), None, None));
        if let Some(stored) = stored {
            session.restore_handoff(stored);
        }
        if let Some((driver, model, effort)) = switch {
            delegation::switch(&slot, driver, model, effort, None);
        }
        if let Some(prompt) = prompt.filter(|_| self.session_start_allowed()) {
            session.send_prompt(&prompt);
        }
        if self.session_start_allowed() {
            for sched in scheduled {
                super::schedules::dispatch_on_session(&self.obj(), &session, sched);
            }
        } else {
            for sched in scheduled {
                super::schedules::mark_dispatch_failed(&self.obj(), sched);
            }
        }
        // The thread is built: judge its model against the current catalogue too.
        self.evaluate_models();
        if self.is_selected(page) {
            view.focus_composer();
        }
    }

    /// The user sent `prompt` to a built thread on another machine whose start failed (or has
    /// not finished): it is kept to be sent once the agent there is up (after any message still
    /// waiting, in one message), and the start is tried again unless one is already on its way.
    /// If the session came up before this idle ran, returns [`RetryRemote::Ready`] so the message
    /// goes straight to it instead of being dropped.
    pub(super) fn retry_remote_with_message(&self, thread: &str, prompt: String) -> RetryRemote {
        let Some(page) = self.page_of_thread(thread) else {
            return RetryRemote::Refused;
        };
        if !self.page_is_remote(&page) {
            return RetryRemote::Refused;
        }
        let retry = self.with_page_chat_mut(&page, |chat| {
            if let Some(session) = chat.slot.get() {
                return Ok(session);
            }
            chat.pending_prompt = Some(match chat.pending_prompt.take() {
                Some(earlier) => format!("{earlier}\n\n{prompt}"),
                None => prompt,
            });
            Err((
                !chat.starting && !chat.building && chat.view.is_some(),
                chat.driver,
            ))
        });
        match retry {
            Some(Ok(session)) => RetryRemote::Ready(session),
            Some(Err((start, driver))) => {
                if start && self.session_start_allowed() {
                    self.retry_remote_start(&page, thread.to_owned(), driver);
                }
                RetryRemote::Kept
            }
            None => RetryRemote::Refused,
        }
    }

    /// Starts a built thread on another machine again, the user having sent it a message after
    /// its start failed: its provider thread is read again (to resume it), then the remote start
    /// runs, which sends the kept message once the agent is up.
    fn retry_remote_start(&self, page: &adw::TabPage, thread: String, driver: Driver) {
        let Some(remote) = self.with_page_tab(page, |t| t.remote.clone()).flatten() else {
            return;
        };
        self.with_page_chat_mut(page, |c| c.starting = true);
        let (obj, page) = (self.obj().downgrade(), page.clone());
        glib::MainContext::default().spawn_local(async move {
            let provider = store_job({
                let thread = thread.clone();
                move |store| load_provider(store, &thread)
            })
            .await;
            let Some(obj) = obj.upgrade() else { return };
            let imp = obj.imp();
            imp.with_page_chat_mut(&page, |c| c.starting = false);
            match provider {
                Some(Ok(provider)) if imp.session_start_allowed() => imp.start_remote_session(
                    &page,
                    RemoteStart {
                        thread,
                        driver,
                        remote,
                        provider,
                    },
                ),
                Some(Err(e)) => warn!("Cannot read thread {thread} to start it again: {e}"),
                _ => {}
            }
        });
    }

    /// What still connects to `alias` in any window, named for the user: a remote thread whose
    /// agent is running, a remote thread's open terminal drawer, and every terminal page there.
    /// Settings refuses to remove or rename a machine while this is not empty, so nothing keeps
    /// running on a machine the list no longer names.
    pub(super) fn remote_machine_in_use(&self, alias: &str) -> Vec<String> {
        let uses = RefCell::new(Vec::new());
        self.for_each_window(|window| uses.borrow_mut().extend(window.remote_uses_here(alias)));
        uses.into_inner()
    }

    /// [`Self::remote_machine_in_use`] in this window only.
    fn remote_uses_here(&self, alias: &str) -> Vec<String> {
        let mut uses = Vec::new();
        for tab in self.tabs.borrow().iter() {
            let Some(remote) = tab.remote.as_ref().filter(|r| r.alias == alias) else {
                continue;
            };
            match &tab.chat {
                Some(chat) => {
                    let title = display_title(&chat.title);
                    if chat.starting || chat.slot.get().is_some_and(|s| s.status().alive) {
                        uses.push(format!("the thread “{title}”"));
                    }
                    if chat.drawer_started {
                        uses.push(format!("the terminal drawer of “{title}”"));
                    }
                }
                None => uses.push(format!("the terminal page {}", remote.title())),
            }
        }
        uses
    }

    /// Whether `page` is a page on another machine (a remote thread or terminal page).
    pub(super) fn page_is_remote(&self, page: &adw::TabPage) -> bool {
        self.with_page_tab(page, |t| t.remote.is_some())
            .unwrap_or(false)
    }

    /// Starts a thread on another machine, the user having opened it: its machine must still be
    /// listed and its agent Claude or Codex; the agent is then probed there off the main thread
    /// (once a run per machine and agent) and its session started through `ssh`
    /// ([`ChatSession::remote`]). A failure is said in the thread; one a terminal would get past
    /// (a host key, a password) offers to open one there.
    fn start_remote_session(&self, page: &adw::TabPage, start: RemoteStart) {
        let Some((slot, view)) = self
            .with_page_chat(page, |c| Some((c.slot.clone(), c.view.clone()?)))
            .flatten()
        else {
            return;
        };
        if slot.get().is_some() {
            return;
        }
        let checked = agent_core::remote::RemoteFolder::new(&start.remote.alias, &start.remote.dir)
            .and_then(|folder| {
                super::remote::remote_thread_allowed(&self.config.borrow(), &folder, start.driver)
                    .map(|()| folder)
            });
        let folder = match checked {
            Ok(folder) => folder,
            Err(why) => {
                // Shown, not stored: once the machine is listed again, a message starts it.
                view.apply(&Envelope::new(Event::Error {
                    message: format!("{}. {REMOTE_RETRY_HINT}", why.trim_end_matches('.')),
                }));
                self.refresh_sidebar();
                return;
            }
        };
        let Ok(cli) = agent_core::remote::chat_cli(start.driver) else {
            return;
        };
        self.with_page_chat_mut(page, |c| c.starting = true);
        self.refresh_sidebar();
        let ssh_env = self.ssh_env();
        let (alias, page) = (folder.alias().to_owned(), page.clone());
        let obj = self.obj().downgrade();
        glib::MainContext::default().spawn_local(async move {
            let probed = gtk4::gio::spawn_blocking(move || {
                let Some(program) = glib::find_program_in_path("ssh") else {
                    return Err(agent_kit::remote::RemoteError::Refused(
                        "ssh was not found. Install the OpenSSH client.".to_owned(),
                    ));
                };
                let ssh = agent_kit::remote::Ssh {
                    program: program.to_string_lossy().into_owned(),
                    env: ssh_env,
                };
                agent_kit::remote::probe(&ssh, &alias, cli)
            })
            .await
            .unwrap_or_else(|_| {
                Err(agent_kit::remote::RemoteError::Refused(
                    "the check of the other machine failed".to_owned(),
                ))
            });
            let Some(obj) = obj.upgrade() else { return };
            let imp = obj.imp();
            imp.with_page_chat_mut(&page, |c| c.starting = false);
            if !imp.session_start_allowed() {
                return;
            }
            match probed {
                Ok(probe) => imp.start_remote_session_probed(&page, start, folder, probe),
                Err(failure) => {
                    info!("A thread on another machine could not start its agent");
                    let message = format!(
                        "Could not start {} on {}: {}. {REMOTE_RETRY_HINT}",
                        start.driver.info().label,
                        folder.alias(),
                        failure.reason().trim_end_matches('.')
                    );
                    view.apply(&Envelope::new(Event::Error { message }));
                    if failure.needs_terminal() {
                        imp.offer_remote_terminal(&start.remote.alias, folder.dir());
                    }
                    imp.refresh_sidebar();
                }
            }
        });
    }

    /// [`Self::start_remote_session`] once the agent there is found.
    fn start_remote_session_probed(
        &self,
        page: &adw::TabPage,
        start: RemoteStart,
        folder: agent_core::remote::RemoteFolder,
        probe: agent_core::remote::RemoteProbe,
    ) {
        let RemoteStart {
            thread,
            driver,
            provider,
            ..
        } = start;
        let Some((slot, view)) = self
            .with_page_chat(page, |c| Some((c.slot.clone(), c.view.clone()?)))
            .flatten()
        else {
            return; // closed while probing
        };
        if slot.get().is_some() {
            return;
        }
        let clear = self.config.borrow().clear_env.clone();
        let launch = match remote_agent_launch(driver, driver, None, &clear) {
            Ok(launch) => launch,
            Err(why) => {
                view.apply(&Envelope::new(Event::Error { message: why }));
                return;
            }
        };
        let store = crate::chat::session::SessionStore {
            handle: app_handle(),
            provider: Some(provider.as_ref().map(|p| p.id.clone())),
        };
        let thread_id = thread.clone();
        let weak_slot = Rc::downgrade(&slot);
        let sink: EnvelopeSink = Rc::new(move |env: &Envelope| {
            let slot = weak_slot.upgrade();
            if let Some(slot) = &slot {
                slot.show(env);
            }
            let driver = slot.map_or(driver, |s| s.driver());
            if let Some(obj) = thread_owner(&thread_id) {
                obj.imp().on_thread_envelope(&thread_id, driver, env);
            }
        });
        let resume = provider.as_ref().and_then(|p| p.native_id.clone());
        // The model the thread last ran there; else the agent's own default there.
        let model = provider.as_ref().and_then(|p| stored_model(Some(&p.model)));
        let effort = self
            .with_page_chat_mut(page, |c| c.pending_effort.take())
            .flatten();
        let chosen = self.with_page_chat(page, |c| c.chosen_mode).flatten();
        let open = OpenSession {
            program: launch.program.clone(),
            extra_args: Vec::new(),
            cwd: String::new(),
            model,
            effort,
            mode: start_mode(chosen, view.replayed_mode(), None),
            new_session_id: (resume.is_none() && driver == Driver::Claude)
                .then(|| glib::uuid_string_random().to_string()),
            resume,
            approval_hook: false,
            forced_permissive: false,
            delegation: None,
        };
        info!(
            "Opening thread {thread} on {} on another machine",
            driver.info().label
        );
        let session = ChatSession::remote(
            launch.adapter,
            open,
            store,
            thread.clone(),
            sink,
            launch.env,
            crate::chat::session::RemoteLaunch { folder, probe },
            // Read again before every process: a machine removed from Settings is never reached.
            Rc::new(|alias: &str| {
                agent_core::remote::listed(&SharedConfig::default().borrow().remote_hosts, alias)
            }),
        );
        if !self.session_start_allowed() {
            session.shutdown(true);
            return;
        }
        let clear_for = clear;
        session.set_adapter_factory(Rc::new(move |asked, profile| {
            remote_agent_launch(driver, asked, profile, &clear_for)
        }));
        session.set_lifecycle_listener(Self::lifecycle_listener(&thread));
        *slot.session.borrow_mut() = Some(session.clone());
        view.refresh_status();
        let (prompt, switch, stored) = self
            .with_page_chat_mut(page, |chat| {
                chat.pending_handoff = false;
                (
                    chat.pending_prompt.take(),
                    chat.pending_switch.take(),
                    chat.stored_handoff.take(),
                )
            })
            .unwrap_or((None, None, None));
        if let Some(stored) = stored {
            session.restore_handoff(stored);
        }
        if switch.is_some() {
            session.note(
                "A thread on another machine keeps its agent: the switch asked for was not made."
                    .to_owned(),
            );
        }
        if let Some(prompt) = prompt.filter(|_| self.session_start_allowed()) {
            session.send_prompt(&prompt);
        }
        self.refresh_sidebar();
        if self.is_selected(page) {
            view.focus_composer();
        }
    }

    // -----------------------------------------------------------------------------------------
    // Live thread events
    // -----------------------------------------------------------------------------------------

    /// `thread`'s session says its lifecycle changed (its agent answered, exited, paused or is
    /// starting again), maybe with no event at all: its header, and its row if that now shows
    /// another activity, are brought up to date. Deferred, since the session calls this from
    /// inside itself.
    fn lifecycle_listener(thread: &str) -> crate::chat::LifecycleListener {
        let thread = thread.to_owned();
        Rc::new(move |_| {
            let thread = thread.clone();
            glib::idle_add_local_once(move || {
                let Some(obj) = thread_owner(&thread) else {
                    return;
                };
                let imp = obj.imp();
                let view = imp.with_chat(&thread, |c| c.view.clone()).flatten();
                if let Some(view) = view {
                    view.refresh_status();
                }
                if imp.activity_outdated(&thread) {
                    imp.refresh_sidebar();
                }
            });
        })
    }

    /// Whether `thread`'s agent activity ([`ChatTab::activity`]) differs from what its drawn
    /// sidebar row shows. A row not drawn (folded away, filtered out) is never outdated.
    fn activity_outdated(&self, thread: &str) -> bool {
        let now = self.with_chat(thread, ChatTab::activity).flatten();
        let Some(sidebar) = self.sidebar.borrow().clone() else {
            return false;
        };
        let key = RowKey::Thread(thread.to_owned());
        let drawn = sidebar.drawn.borrow();
        drawn
            .as_ref()
            .and_then(|m| m.rows().find(|r| r.key == key))
            .is_some_and(|r| r.activity != now)
    }

    fn on_thread_envelope(&self, thread: &str, driver: Driver, env: &Envelope) {
        // A remote thread's ssh stopped at a host key or a login: offer a terminal page there,
        // where the user can answer it (once its handlers have returned).
        if matches!(env.event, Event::Error { .. }) {
            let there = self
                .slot_of(thread)
                .and_then(|slot| slot.get())
                .and_then(|session| session.take_remote_needs_terminal());
            if let Some((alias, dir)) = there {
                let weak = self.obj().downgrade();
                glib::idle_add_local_once(move || {
                    if let Some(obj) = weak.upgrade() {
                        obj.imp().offer_remote_terminal(&alias, &dir);
                    }
                });
            }
        }
        if super::spending::moves_real_money(&env.event) {
            self.check_spending_budget();
        }
        if let (
            Event::ItemStarted {
                kind,
                title,
                parent: None,
                ..
            },
            Some(item),
        ) = (&env.event, &env.item)
        {
            let queued = *kind == agent_core::event::ItemKind::UserMessage && title == "queued";
            if !queued {
                self.with_chat_mut(thread, |c| c.turn_tail = Some(item.clone()));
            }
        }
        if matches!(env.event, Event::TurnCompleted { .. }) {
            if let Some(supervisor) = crate::delegation::supervisor() {
                supervisor.on_root_turn_end(thread);
            }
            // Every turn that ends, a failed or rate-limited one included, says what it changed.
            self.record_turn_changes(thread);
        }
        // A model change (the user's pick, a port) may settle or raise a retirement question.
        if matches!(env.event, Event::ModelChanged { .. }) {
            let weak = self.obj().downgrade();
            glib::idle_add_local_once(move || {
                if let Some(obj) = weak.upgrade() {
                    obj.imp().evaluate_models();
                }
            });
        }
        let in_view = self.selected_row_key() == Some(RowKey::Thread(thread.to_owned()));
        let focused = self.obj().is_active();
        let delegated_work = crate::delegation::supervisor().is_some_and(|s| s.root_busy(thread));
        // Background work just ended with a finish held: released after this dispatch (an
        // exiting session empties the list just before its SessionExited, which drops the hold:
        // a close or a switch is not a finish).
        let mut release_held = false;
        // Set by the arms below, acted on after the tab borrow is released.
        let mut ask: Option<(adw::TabPage, bool)> = None; // (page, is a question)
        let mut withdraw_ask = false;
        // For the screen reader: a desktop notification already said it, and a finished turn
        // finishes the thread. The thread's title, as its page shows it.
        let mut notified = false;
        let mut finished_thread = true;
        let title_now: String;
        // Switched in place to another agent, and that agent has started: the profile the thread
        // was opened with is no longer its agent's, so it follows the new agent's default (stored,
        // for a reopen). Not before: a switch whose agent never starts rolls back, and the old
        // agent must restart on its own profile.
        let mut clear_profile = false;
        let mut commit_profile: Option<String> = None;
        // The agent refused the turn over its usage limit ([`LimitRecord::observe`]): may start a wait,
        // with the reset time a rate limit in that turn gave.
        let refused: Option<Option<i64>>;
        enum After {
            Nothing,
            Sidebar,
            TurnDone { page: adw::TabPage, notify: bool },
            Title(String),
            RateLimited(adw::Banner, Driver),
        }
        let after = {
            let mut tabs = self.tabs.borrow_mut();
            let Some(tab) = tabs
                .iter_mut()
                .find(|t| t.chat.as_ref().is_some_and(|c| c.thread == thread))
            else {
                return;
            };
            let page = tab.page.clone();
            title_now = display_title(&page.title()).to_owned();
            let last_output = tab.last_output.clone();
            let Some(chat) = tab.chat.as_mut() else {
                return;
            };
            let switched = chat.driver != driver;
            chat.driver = driver;
            // The running process's own launch: only its start binds what it was launched on.
            let launched = chat.slot.get().and_then(|s| s.launched_profile());
            if let Some(pin) =
                launched_binding(chat.profile_id.as_deref(), launched.as_deref(), &env.event)
            {
                chat.profile_id = Some(pin.clone());
                commit_profile = Some(pin);
            }
            let profile_runs = chat.profile_id.as_deref().map(|id| {
                self.config
                    .borrow()
                    .profile_by_id(id)
                    .and_then(profile_driver)
            });
            if profile_outlived(profile_runs, driver, &env.event) {
                chat.profile_id = None;
                clear_profile = true;
            }
            // Heard from: idle suspension counts from the thread's last event too.
            chat.last_seen.set(std::time::Instant::now());
            // Whether its work ended on an error: the same rule the store's summary reads.
            let was_errored = chat.error.is_set();
            chat.error.observe(&env.event);
            let error_changed = was_errored != chat.error.is_set();
            if chat.rate_limited && limit_over(&env.event) {
                chat.rate_limited = false;
                chat.rate_banner.set_revealed(false);
            }
            // The agent is at work again, or the thread runs another agent now and it is up: the
            // limit it waited out is not this one's any more. A switch only asked for, or one
            // whose agent never starts (it rolls back), keeps the wait. Where the agent runs is
            // the server its process was launched on, never the live Settings (a profile moved
            // onto or off a server since is not a move of this process): a move to a model server
            // of the same agent is another source.
            let source = limit_source(driver, chat.slot.get().as_deref());
            let moved_on = chat.limit.moved_on(&source, &env.event);
            if chat.limit_wait.is_some() && (moved_on || limit_over(&env.event)) {
                chat.end_limit_wait();
            }
            if moved_on {
                chat.limit.forget();
            }
            // Read before the turn's end below closes it.
            if matches!(env.event, Event::TurnStarted { .. }) {
                chat.limit_reset_seen = None;
            }
            if chat.running {
                if let Some(reset) = limit_reset_of(&env.event) {
                    chat.limit_reset_seen = Some(reset);
                }
            }
            refused = chat
                .limit
                .observe(&source, &env.event)
                .then(|| chat.limit_reset_seen.take());
            let after = match &env.event {
                Event::TurnStarted { .. } => {
                    chat.running = true;
                    chat.turn_since = Some(std::time::Instant::now());
                    // This turn finishes the thread (or holds it again) when it ends.
                    chat.finish_held = false;
                    // The state of the files before the turn, for "View diff".
                    chat.diffs.turn_started(self.config.borrow().checkpoints);
                    After::Sidebar
                }
                Event::ItemStarted {
                    kind: ItemKind::FileChange,
                    ..
                } => {
                    if let Some(item) = &env.item {
                        chat.diffs.item_started(item);
                    }
                    After::Nothing
                }
                Event::TurnCompleted { state, error, .. } => {
                    chat.diffs.turn_ended();
                    chat.running = false;
                    chat.approval = false;
                    withdraw_ask = true;
                    if *state == agent_core::event::TurnState::Failed
                        && error
                            .as_deref()
                            .is_some_and(agent_core::quota::is_rate_limit_or_quota)
                    {
                        chat.rate_limited = true;
                    }
                    if chat.rate_limited {
                        // The limit was the news, not a finished reply.
                        finished_thread = false;
                        After::RateLimited(chat.rate_banner.clone(), driver)
                    } else {
                        // With sub-agents or background commands still going the thread is not
                        // finished: no mark and no "finished" yet. Claude runs another turn to read
                        // their results, and that one finishes the thread.
                        let finished = turn_finishes_thread(chat.background_work(delegated_work));
                        let r = react(
                            Attention::TurnDone,
                            in_view,
                            focused,
                            self.config.borrow().notify_on_bell,
                        );
                        // A shown thread in an unfocused window keeps its mark until focus returns.
                        if finished {
                            chat.unread |= r.unread;
                        }
                        // An interrupted turn was stopped on purpose (a close, a quit, the stop
                        // button): there is nothing to announce, now or when the background ends.
                        let stopped = *state == agent_core::event::TurnState::Interrupted;
                        chat.finish_held = !finished && !stopped;
                        // The turn's end is "output went quiet" for the checkpoint bookkeeping.
                        last_output.set(std::time::Instant::now());
                        let notify = finished && r.notify && !stopped;
                        notified = notify;
                        finished_thread = finished;
                        After::TurnDone { page, notify }
                    }
                }
                Event::BackgroundTasks { tasks } => {
                    chat.background = tasks.clone();
                    release_held = held_finish_due(
                        chat.finish_held,
                        chat.running,
                        chat.background_work(delegated_work),
                    );
                    After::Sidebar
                }
                // Provider sub-agents (Codex workers) outlive the main turn like background
                // tasks do: they hold the finish, the close question and idle suspension.
                Event::WorkersUpdated { workers, .. } => {
                    chat.workers_active = workers.iter().filter(|w| w.state.is_active()).count();
                    release_held = held_finish_due(
                        chat.finish_held,
                        chat.running,
                        chat.background_work(delegated_work),
                    );
                    After::Sidebar
                }
                Event::SessionExited { .. } => {
                    chat.diffs.turn_ended();
                    chat.running = false;
                    chat.finish_held = false;
                    // A dead session runs nothing in the background either.
                    chat.background.clear();
                    chat.workers_active = 0;
                    // Its delegated sub-agents' asks stay: they outlive a restart of the root's
                    // process, and the registry drops those of workers that ended.
                    chat.approval = false;
                    withdraw_ask = true;
                    After::Sidebar
                }
                // A reply question is not an interruption: no sidebar ask, no notification.
                ev if is_interruption(ev) => {
                    chat.approval = true;
                    let r = react(Attention::Asked, in_view, focused, false);
                    chat.unread |= r.unread;
                    notified = r.notify;
                    if r.notify {
                        // A tool server's form is a question for the user, not an approval.
                        let question = matches!(
                            env.event,
                            Event::QuestionRequested { .. } | Event::FormRequested { .. }
                        );
                        ask = Some((page, question));
                    }
                    After::Sidebar
                }
                Event::ApprovalExpired => {
                    chat.approval = false;
                    withdraw_ask = true;
                    // The deadline denied it unseen: the sidebar keeps a trace.
                    chat.unread |= react(Attention::Expired, in_view, focused, false).unread;
                    After::Sidebar
                }
                Event::ApprovalResolved { .. }
                | Event::QuestionResolved { .. }
                | Event::FormResolved { .. } => {
                    chat.approval = false;
                    withdraw_ask = true;
                    After::Sidebar
                }
                Event::RateLimited { .. } => {
                    chat.rate_limited = true;
                    After::RateLimited(chat.rate_banner.clone(), driver)
                }
                Event::Error { message } => {
                    if agent_core::quota::is_rate_limit_or_quota(message) {
                        chat.rate_limited = true;
                        After::RateLimited(chat.rate_banner.clone(), driver)
                    } else {
                        After::Sidebar
                    }
                }
                Event::QuotaUpdated { windows, .. } => {
                    if windows.iter().any(|w| w.used >= 1.0) {
                        chat.rate_limited = true;
                        After::RateLimited(chat.rate_banner.clone(), driver)
                    } else {
                        After::Sidebar
                    }
                }
                Event::ItemStarted {
                    kind: ItemKind::UserMessage,
                    input,
                    ..
                } if chat.title.is_empty() || chat.title_provisional => {
                    chat.title_item = env.item.clone();
                    // An image alone names the thread for now; the first words replace it.
                    let refs = agent_core::attachment::refs_in(input.as_ref());
                    match refs.first() {
                        Some(first) if chat.title.is_empty() => {
                            let title = image_title(first);
                            chat.title = title.clone();
                            chat.title_provisional = true;
                            After::Title(title)
                        }
                        _ => After::Nothing,
                    }
                }
                Event::ContentSnapshot { text, .. }
                    if (chat.title.is_empty() || chat.title_provisional)
                        && env.item.is_some()
                        && env.item == chat.title_item =>
                {
                    let title = thread_title(text);
                    if title.is_empty() || title.starts_with('/') {
                        After::Nothing
                    } else {
                        chat.title = title.clone();
                        chat.title_item = None;
                        chat.title_provisional = false;
                        After::Title(title)
                    }
                }
                _ => After::Nothing,
            };
            // The notification is the thread's, its sub-agents' asks included: the agent's own
            // answer or turn end leaves it while a sub-agent still waits on the user.
            withdraw_ask &= !chat.child_asks.any();
            // A switch to the other agent recolours the row; an error mark set or cleared (a
            // process started again) moves it.
            match after {
                After::Nothing if switched || error_changed => After::Sidebar,
                other => other,
            }
        };
        self.announce_event(
            &env.event,
            &title_now,
            in_view && focused,
            notified,
            finished_thread,
        );
        if withdraw_ask {
            if let Some(app) = self.obj().application() {
                app.withdraw_notification(&approval_notification_id(thread));
            }
        }
        if release_held {
            let weak = self.obj().downgrade();
            let thread = thread.to_owned();
            glib::idle_add_local_once(move || {
                if let Some(obj) = weak.upgrade() {
                    obj.imp().release_held_finish(&thread);
                }
            });
        }
        if clear_profile {
            let id = thread.to_owned();
            self.write_store("clear a switched thread's profile", move |s| {
                s.set_thread_profile(&id, None)
            });
        }
        if let Some(pin) = commit_profile {
            let id = thread.to_owned();
            self.write_store("bind a thread to its Local server", move |s| {
                s.set_thread_profile(&id, Some(&pin))
            });
        }
        if let Some((page, question)) = ask {
            let heading = if question {
                "A thread has a question"
            } else {
                "A thread needs approval"
            };
            self.notify_thread(&page, &approval_notification_id(thread), heading);
            self.bump_thread_attention_toast(&page, thread, question);
        }
        match after {
            After::Nothing => {}
            After::Sidebar => self.refresh_sidebar(),
            After::Title(title) => {
                let (id, stored) = (thread.to_owned(), title.clone());
                self.write_store("title the thread", move |s| s.rename_thread(&id, &stored));
                if let Some(page) = self.page_of_thread(thread) {
                    page.set_title(&title);
                    if in_view {
                        if let Some(w) = self.window_title.borrow().as_ref() {
                            w.set_title(&title);
                        }
                    }
                }
                self.refresh_sidebar();
            }
            After::RateLimited(banner, driver) => {
                banner.set_title(&format!("{} hit its rate limit", driver.info().label));
                // With no other usable agent there is nothing to continue in: no button. An agy
                // that would edit unasked is offered only as a last resort, and says so.
                let unasked = self.agy_cannot_ask_for(thread);
                // A thread on another machine keeps its agent: nothing to continue in.
                let remote = self.thread_is_remote(thread);
                match safe_handoff_target(driver, |d| self.agent_usable(d), unasked)
                    .filter(|_| !remote)
                {
                    Some((other, flagged)) => {
                        banner.set_button_label(Some(&continue_label(other, flagged)));
                    }
                    None => banner.set_button_label(None),
                }
                banner.set_revealed(true);
                if let Some(reset) = refused {
                    self.arm_limit_wait(thread, reset);
                }
                self.refresh_sidebar();
            }
            After::TurnDone { page, notify } => {
                if self.config.borrow().checkpoints {
                    self.request_checkpoint(&page, false);
                }
                // The turn may have switched branches, or made the folder a repository.
                if in_view {
                    self.refresh_branch(&page);
                    self.refresh_repo_presence(&page);
                }
                // The turn's events moved the thread in the list (and unread); read it again.
                // Only looking at it reads it: in an unfocused window the mark stays until
                // focus returns (`acknowledge_shown_thread`).
                if in_view && focused {
                    let id = thread.to_owned();
                    self.write_store("mark the thread read", move |s| s.mark_read(&id));
                } else {
                    self.reload_summaries();
                }
                if notify {
                    self.notify_thread(&page, &turn_notification_id(thread), "Thread finished");
                }
                // agy reports no quota per turn: ask for it now, once this turn has unwound.
                if driver == Driver::Agy {
                    if let Some(slot) = self.slot_of(thread) {
                        glib::idle_add_local_once(move || {
                            slot.control(Control::Usage);
                        });
                    }
                }
                self.refresh_sidebar();
            }
        }
    }

    /// Finishes a thread whose last turn ended while background work still ran, once that work
    /// is gone and no turn followed: its unread mark and "Thread finished", as the turn's end
    /// would have given. Re-checked here, after the event that scheduled it.
    fn release_held_finish(&self, thread: &str) {
        if crate::delegation::supervisor().is_some_and(|s| s.root_busy(thread)) {
            return;
        }
        let in_view = self.selected_row_key() == Some(RowKey::Thread(thread.to_owned()));
        let focused = self.obj().is_active();
        let due = self.with_thread_tab_mut(thread, |tab| {
            let page = tab.page.clone();
            let chat = tab.chat.as_mut()?;
            if !held_finish_due(chat.finish_held, chat.running, chat.background_work(false)) {
                return None;
            }
            chat.finish_held = false;
            let r = react(
                Attention::TurnDone,
                in_view,
                focused,
                self.config.borrow().notify_on_bell,
            );
            chat.unread |= r.unread;
            Some((
                display_title(&page.title()).to_owned(),
                r.notify.then_some(page),
            ))
        });
        let Some((title, page)) = due.flatten() else {
            return;
        };
        self.announce_event(
            &agent_core::event::Envelope::turn_completed(
                agent_core::event::TurnState::Completed,
                None,
            )
            .event,
            &title,
            in_view && focused,
            page.is_some(),
            true,
        );
        // The list and the unread mark follow whether or not a notification goes out.
        if in_view && focused {
            let id = thread.to_owned();
            self.write_store("mark the thread read", move |s| s.mark_read(&id));
        } else {
            self.reload_summaries();
        }
        if let Some(page) = page {
            self.notify_thread(&page, &turn_notification_id(thread), "Thread finished");
        }
        self.refresh_sidebar();
    }

    /// Raises a desktop notification for a thread page under its own `id`; clicking it shows
    /// that thread (`app.show-tab`). Unlike the terminal bell it is not a setting: the caller
    /// has already decided it is wanted.
    fn notify_thread(&self, page: &adw::TabPage, id: &str, heading: &str) {
        let Some(app) = self.obj().application() else {
            return;
        };
        let key = self.with_page_tab(page, |t| t.key);
        let notification = gtk4::gio::Notification::new(heading);
        let title = page.title();
        notification.set_body(Some(display_title(&title)));
        notification.set_priority(gtk4::gio::NotificationPriority::High);
        // Without a default action, clicking it activates the app and opens a second window.
        if let Some(key) = key {
            notification
                .set_default_action_and_target_value("app.show-tab", Some(&key.to_variant()));
        }
        // GApplication is called into with no tab borrowed (the borrow above is released).
        app.send_notification(Some(id), &notification);
    }

    /// Shows `toast` over the selected thread's transcript, so it never covers that thread's
    /// shelves or composer; over the whole window when no thread is selected (empty state,
    /// terminal page).
    pub(super) fn add_toast(&self, toast: adw::Toast) {
        #[cfg(test)]
        self.test_toasts.borrow_mut().push(toast.clone());
        let selected = self.selected_page();
        let local = selected.and_then(|page| {
            self.with_page_chat(&page, |chat| chat.view.as_ref()?.toast_overlay())
                .flatten()
        });
        if let Some(overlay) = local.or_else(|| self.toast_overlay.borrow().clone()) {
            overlay.add_toast(toast);
        }
    }

    /// Shows `title` (plain text, never markup) for `timeout` seconds with a `button` that runs
    /// `on_click` on this window, held weakly.
    pub(super) fn action_toast(
        &self,
        title: &str,
        button: &str,
        timeout: u32,
        priority: adw::ToastPriority,
        on_click: impl Fn(&Self) + 'static,
    ) {
        self.held_action_toast(title, button, timeout, priority, on_click);
    }

    /// [`Self::action_toast`], returning the toast, so the caller can dismiss it (shown or still
    /// queued) once what it offers no longer holds.
    pub(super) fn held_action_toast(
        &self,
        title: &str,
        button: &str,
        timeout: u32,
        priority: adw::ToastPriority,
        on_click: impl Fn(&Self) + 'static,
    ) -> adw::Toast {
        let toast = adw::Toast::builder()
            .title(title)
            .use_markup(false)
            .button_label(button)
            .timeout(timeout)
            .priority(priority)
            .build();
        let obj = self.obj().downgrade();
        toast.connect_button_clicked(move |_| {
            if let Some(window) = obj.upgrade() {
                on_click(window.imp());
            }
        });
        self.add_toast(toast.clone());
        toast
    }

    /// Shows `title` (plain text) until the caller dismisses the returned toast: work that
    /// takes a moment says it runs.
    pub(super) fn progress_toast(&self, title: &str) -> adw::Toast {
        let toast = adw::Toast::builder()
            .title(title)
            .use_markup(false)
            .timeout(0)
            .build();
        self.add_toast(toast.clone());
        toast
    }

    /// Bumps an interactive in-app toast when a thread needs attention and the user is away from it.
    fn bump_thread_attention_toast(&self, page: &adw::TabPage, thread: &str, question: bool) {
        let title = page.title();
        let name = if title.is_empty() { "Thread" } else { &title };
        let msg = if question {
            format!("'{name}' has a question")
        } else {
            format!("'{name}' needs approval")
        };
        let thread_id = thread.to_owned();
        self.action_toast(&msg, "Switch", 10, adw::ToastPriority::High, move |imp| {
            imp.open_thread(&thread_id, true);
        });
    }

    /// Withdraws a thread's approval and turn-done notifications.
    pub(super) fn withdraw_thread_notifications(&self, thread: &str) {
        if let Some(app) = self.obj().application() {
            app.withdraw_notification(&approval_notification_id(thread));
            app.withdraw_notification(&turn_notification_id(thread));
        }
    }

    /// Ends every live thread session on purpose (the window is closing), so each thread's
    /// stored history is closed out, and withdraws their notifications. Sessions are collected
    /// first: their envelopes come back through `on_thread_envelope`, which borrows the tabs.
    ///
    /// Returns the agent processes still on their way out (SIGTERM sent, not yet exited), so the
    /// window can wait for them instead of the app blocking on them at quit.
    pub(super) fn shutdown_thread_sessions(&self) -> Vec<super::closing::StopTarget> {
        let (sessions, threads): (Vec<_>, Vec<_>) = self
            .tabs
            .borrow()
            .iter()
            .filter_map(|t| t.chat.as_ref())
            .map(|c| {
                c.slot
                    .switch_serial
                    .set(c.slot.switch_serial.get().wrapping_add(1));
                let label = (c.slot.driver().info().label.to_owned(), c.title.clone());
                ((c.slot.get(), !c.unread, label), c.thread.clone())
            })
            .unzip();
        let mut stopping = Vec::new();
        if let Some(supervisor) = crate::delegation::supervisor() {
            for thread in &threads {
                stopping.extend(
                    supervisor
                        .root_closing(thread)
                        .into_iter()
                        .map(delegation::stop_target),
                );
            }
        }
        for (session, keep_read, (agent, title)) in sessions {
            let Some(session) = session else { continue };
            // Before the shutdown, which drops the process (the watch outlives it).
            let watches = session.exit_watches();
            session.shutdown(keep_read);
            for watch in watches {
                stopping.push(super::closing::StopTarget {
                    agent: agent.clone(),
                    title: title.clone(),
                    watch,
                });
            }
        }
        for thread in threads {
            self.withdraw_thread_notifications(&thread);
        }
        stopping.retain(|t| t.watch.phase() != crate::agent_proc::StopPhase::Exited);
        stopping
    }

    /// The window regained focus: the shown thread is looked at, so its unread mark and its
    /// notifications go.
    pub(super) fn acknowledge_shown_thread(&self) {
        let Some(RowKey::Thread(thread)) = self.selected_row_key() else {
            return;
        };
        let was_unread = self
            .with_chat_mut(&thread, |c| std::mem::take(&mut c.unread))
            .unwrap_or(false);
        self.withdraw_thread_notifications(&thread);
        if was_unread {
            self.write_store("mark the thread read", move |s| s.mark_read(&thread));
        }
    }

    /// Runs `f` on `thread`'s chat page, if it is open here. The registry stays borrowed while
    /// `f` runs, so `f` returns owned data and calls nothing that can re-enter the window (a
    /// setter that notifies, the session, GApplication): the caller does that afterwards.
    /// Reads, off the main thread, what `thread`'s turn changed (from its baseline to the working
    /// tree now) and records it in the thread ([`Event::TurnChanges`]). A turn with no baseline
    /// (no repository, a folder on another machine) records nothing.
    fn record_turn_changes(&self, thread: &str) {
        // The ended turn, held now: a queued turn starting meanwhile has its own, and its
        // baseline is where this one ended.
        let Some((turn, slot, after)) = self
            .with_chat(thread, |c| {
                c.diffs
                    .turn_mark()
                    .map(|m| (m, c.slot.clone(), c.turn_tail.clone()))
            })
            .flatten()
        else {
            return;
        };
        let thread = thread.to_owned();
        glib::MainContext::default().spawn_local(async move {
            let Some(base) = turn.base().await else {
                return;
            };
            let toplevel = base.toplevel.clone();
            let from = base.rev.clone();
            let read = off_main("the turn's changes", move || {
                crate::git::changes_since(&toplevel, &from)
            })
            .await;
            // A turn that started before that read finished may have edited files already: this
            // turn ended at that turn's baseline, so the changes are read up to it instead.
            let read = match turn.next() {
                None => read,
                Some(next) => match next.base().await {
                    Some(end) => {
                        let (toplevel, from) = (base.toplevel.clone(), base.rev.clone());
                        off_main("the turn's changes", move || {
                            crate::git::changes_between(&toplevel, &from, &end.rev)
                        })
                        .await
                    }
                    // Where it ended is not known: no summary rather than one with the next
                    // turn's work in it.
                    None => Ok(None),
                },
            };
            // Looked up now: the page may have moved to another window, or closed. A thread
            // closed meanwhile has closed out its history: nothing is added after it.
            let Some(obj) = thread_owner(&thread) else {
                return;
            };
            let imp = obj.imp();
            // The session's count too, wherever the thread is: a background turn, or a baseline
            // that was still being taken at its first count.
            if let Some(page) = imp.page_of_thread(&thread) {
                imp.refresh_session_stat(&page);
            }
            let stats = match read {
                Ok(Some(stats)) => stats,
                Ok(None) => return,
                Err(err) => {
                    warn!("could not read the turn's changes: {err}");
                    return;
                }
            };
            let still_open = imp
                .with_chat(&thread, |c| Rc::ptr_eq(&c.slot, &slot))
                .unwrap_or(false);
            let Some(session) = still_open.then(|| slot.get()).flatten() else {
                return;
            };
            let (files, added, deleted) = crate::diff::totals(&stats);
            let paths: Vec<String> = stats.iter().map(|s| s.path.clone()).collect();
            session.record_turn_changes(
                u32::try_from(files).unwrap_or(u32::MAX),
                added,
                deleted,
                &paths,
                after,
            );
            // Seen as it lands in the thread being looked at: it leaves the thread read.
            let in_view = imp.selected_row_key() == Some(RowKey::Thread(thread.clone()));
            if in_view && obj.is_active() {
                imp.write_store("mark the thread read", move |s| s.mark_read(&thread));
            }
        });
    }

    pub(super) fn with_chat<R>(&self, thread: &str, f: impl FnOnce(&ChatTab) -> R) -> Option<R> {
        self.tabs
            .borrow()
            .iter()
            .filter_map(|t| t.chat.as_ref())
            .find(|c| c.thread == thread)
            .map(f)
    }

    /// [`Self::with_chat`], mutably.
    pub(super) fn with_chat_mut<R>(
        &self,
        thread: &str,
        f: impl FnOnce(&mut ChatTab) -> R,
    ) -> Option<R> {
        self.tabs
            .borrow_mut()
            .iter_mut()
            .filter_map(|t| t.chat.as_mut())
            .find(|c| c.thread == thread)
            .map(f)
    }

    /// A source built without a session still needs its committed answer when it starts.
    pub(super) fn restore_saved_answer(
        &self,
        thread: &str,
        handoff: crate::chat::session::Handoff,
        notice: &str,
    ) {
        let session = self.slot_of(thread).and_then(|s| s.get());
        let view = self
            .with_chat_mut(thread, |chat| {
                if session.is_none() {
                    chat.stored_handoff = Some(handoff.clone());
                    chat.pending_handoff = true;
                }
                chat.view.clone()
            })
            .flatten();
        if let Some(session) = session {
            session.restore_handoff(handoff);
        }
        if let Some(view) = view {
            view.sink()(&Envelope::new(Event::Notice {
                text: notice.to_owned(),
            }));
        }
    }

    /// Clear only the same still-unstarted answer on a page whose session has not started.
    pub(super) fn withdraw_saved_answer(&self, thread: &str, fence: &str) {
        if self.slot_of(thread).and_then(|s| s.get()).is_some() {
            return;
        }
        let view = self
            .with_chat_mut(thread, |chat| {
                if chat
                    .stored_handoff
                    .as_ref()
                    .is_some_and(|h| h.fence == fence)
                {
                    chat.stored_handoff = None;
                    chat.pending_handoff = false;
                }
                chat.view.clone()
            })
            .flatten();
        if let Some(view) = view {
            view.sink()(&Envelope::new(Event::Notice {
                text: "The chosen comparison context was withdrawn before delivery by Undo.".into(),
            }));
        }
    }

    /// [`Self::with_chat`] on the whole registry entry of `thread`'s page.
    pub(super) fn with_thread_tab<R>(
        &self,
        thread: &str,
        f: impl FnOnce(&TabState) -> R,
    ) -> Option<R> {
        self.tabs
            .borrow()
            .iter()
            .find(|t| t.chat.as_ref().is_some_and(|c| c.thread == thread))
            .map(f)
    }

    /// [`Self::with_thread_tab`], mutably.
    pub(super) fn with_thread_tab_mut<R>(
        &self,
        thread: &str,
        f: impl FnOnce(&mut TabState) -> R,
    ) -> Option<R> {
        self.tabs
            .borrow_mut()
            .iter_mut()
            .find(|t| t.chat.as_ref().is_some_and(|c| c.thread == thread))
            .map(f)
    }

    /// [`Self::with_chat`] on `page`'s thread: `None` for a terminal page or a page not here.
    pub(super) fn with_page_chat<R>(
        &self,
        page: &adw::TabPage,
        f: impl FnOnce(&ChatTab) -> R,
    ) -> Option<R> {
        self.with_page_tab(page, |t| t.chat.as_ref().map(f))
            .flatten()
    }

    /// [`Self::with_page_chat`], mutably.
    pub(super) fn with_page_chat_mut<R>(
        &self,
        page: &adw::TabPage,
        f: impl FnOnce(&mut ChatTab) -> R,
    ) -> Option<R> {
        self.with_page_tab_mut(page, |t| t.chat.as_mut().map(f))
            .flatten()
    }

    pub(super) fn page_of_thread(&self, thread: &str) -> Option<adw::TabPage> {
        self.with_thread_tab(thread, |t| t.page.clone())
    }

    pub(super) fn slot_of(&self, thread: &str) -> Option<Rc<SessionSlot>> {
        self.with_chat(thread, |c| c.slot.clone())
    }

    /// The selected page's thread session, when it is a chat page.
    pub(super) fn current_slot(&self) -> Option<Rc<SessionSlot>> {
        let page = self.selected_page()?;
        self.with_page_chat(&page, |c| c.slot.clone())
    }

    /// Whether handing `thread` to agy would let it edit files unasked: the thread forbids that
    /// ([`forbids_unasked_edits`]: Ask or Plan; no session yet counts as forbidding) and agy's
    /// approval hook is not proven, so it would run without a way to ask. Ceiling: a hook that is
    /// installed but whose socket then fails to bind is only known once agy starts (its notice
    /// says so then).
    fn agy_cannot_ask_for(&self, thread: &str) -> bool {
        let wanted = self
            .slot_of(thread)
            .and_then(|s| s.get())
            .map(|s| s.wanted_mode());
        let cwd = self.with_thread_tab(thread, |t| t.dir.clone().into());
        forbids_unasked_edits(wanted)
            && cached_agy_hook_target(cwd)
                .is_none_or(|target| cached_hook_verdict(&target).is_err())
    }

    /// The banners' "Continue in" button and a bare `/handoff`: hand the thread to the next
    /// usable agent, never silently to an agy that would edit unasked (see
    /// [`safe_handoff_target`]): that one is confirmed first. While the thread is stopped by its
    /// usage limit ([`Self::stopped_by_limit`]), the new agent then continues the work with the
    /// handoff, as a busy switch does; otherwise the handoff waits for the user's next message.
    fn continue_rate_limited(&self, thread: &str) {
        if self.refuse_remote_switch(thread) {
            return;
        }
        let Some(slot) = self.slot_of(thread) else {
            return;
        };
        let target = safe_handoff_target(
            slot.driver(),
            |d| self.agent_usable(d),
            self.agy_cannot_ask_for(thread),
        );
        // Stopped by its limit: the new agent is to continue the work as it stands now.
        let continue_since = self
            .stopped_by_limit(thread)
            .then(|| slot.get().map(|s| s.work_epoch()))
            .flatten();
        match target {
            Some((target, false)) => self.hand_over(thread, target, continue_since),
            Some((target, true)) => self.confirm_unasked_switch(thread, target, continue_since),
            None => self.show_toast("No other agent is installed and enabled"),
        }
    }

    /// Whether `thread` is stopped by its usage limit: it waits for it, or a turn was refused over
    /// it and the agent has not worked since ([`LimitRecord::stopped`]). The rate-limit banner
    /// alone is not: a usage reading or a tool's 429 raises it too.
    fn stopped_by_limit(&self, thread: &str) -> bool {
        self.with_chat(thread, |c| c.limit_wait.is_some() || c.limit.stopped())
            .unwrap_or(false)
    }

    /// Switches `thread` to `target` in place; with `continue_since` (the session's work epoch
    /// when the user asked), its new agent then continues the work
    /// ([`ChatSession::continue_after_switch_to`]), only if the thread is still stopped by its
    /// limit and its agent has not worked since (a question may have been open meanwhile).
    /// Asked for this one switch only: a switch that does not reach the session (a question
    /// cancelled, a preparation that failed) takes it back.
    fn hand_over(&self, thread: &str, target: Driver, continue_since: Option<u64>) {
        if let Some(since) = continue_since.filter(|_| self.stopped_by_limit(thread)) {
            if let Some(session) = self.slot_of(thread).and_then(|s| s.get()) {
                session.continue_after_switch_to(target, since);
            }
        }
        self.switch_in_place(thread, target);
    }

    /// Switches `thread` (open in this window) to `target` in place, on the agent's default model.
    pub(super) fn switch_in_place(&self, thread: &str, target: Driver) {
        self.switch_in_place_with(thread, target, None, None);
    }

    /// Switches `thread` (open in this window) to `target`/`model`/`effort` in place, whatever
    /// state it is in; never by forking it. A live session (stopped or suspended included)
    /// switches itself. Without one, the switch waits for the session or build in flight
    /// ([`switch_route`]), else the thread moves to `target` now ([`Self::rebind_unstarted`]).
    pub(super) fn switch_in_place_with(
        &self,
        thread: &str,
        target: Driver,
        model: Option<String>,
        effort: Option<String>,
    ) {
        let Some(slot) = self.slot_of(thread) else {
            return;
        };
        if target != slot.driver() && self.refuse_remote_switch(thread) {
            return;
        }
        // The old agent's limit wait ends once the new agent is up (`LimitRecord::moved_on`),
        // never before: a switch that fails rolls back to the agent it waits for.
        if slot.get().is_some() {
            slot.switch(target, model, effort);
            return;
        }
        let own = AgentAvailability::shared().get(slot.driver());
        let Some(route) = self.with_chat_mut(thread, |chat| {
            if chat.rebinding {
                None
            } else {
                let route = switch_route(false, chat.building || chat.starting, &own);
                if route == SwitchRoute::Park {
                    chat.pending_switch = Some((target, model.clone(), effort.clone()));
                }
                Some(route)
            }
        }) else {
            return;
        };
        match route {
            None => self.show_toast("This thread is already switching agent"),
            Some(SwitchRoute::Rebind) if target == slot.driver() => self.show_toast(&format!(
                "{} is not available, so this thread's model cannot be changed",
                target.info().label
            )),
            Some(SwitchRoute::Rebind) => self.rebind_unstarted(thread, target, model, effort),
            Some(SwitchRoute::Live | SwitchRoute::Park) => {}
        }
    }

    /// Moves `thread`, which no session runs and whose own agent will not start one, to
    /// `target` in place: a new provider thread (no native session, `model` or the agent's
    /// default: nothing of the old agent's is resumed) made active, with the thread's redacted,
    /// budgeted handoff stored for the new agent ([`rebind_thread`]). Nothing builds or starts
    /// the thread until that has landed (`rebinding`); then the page follows ([`Self::finish_rebind`]).
    fn rebind_unstarted(
        &self,
        thread: &str,
        target: Driver,
        model: Option<String>,
        effort: Option<String>,
    ) {
        // Never writes another agent (agy, the Local agent) into a remote thread's store.
        if self.refuse_remote_switch(thread) {
            return;
        }
        let Some(from) = self.with_chat_mut(thread, |chat| {
            chat.rebinding = true;
            chat.pending_switch = None;
            chat.slot.driver()
        }) else {
            return;
        };
        info!(
            "Switching thread {thread} from {} to {} before any session ran it",
            from.info().label,
            target.info().label
        );
        let id = thread.to_owned();
        let thread = thread.to_owned();
        self.write_store_then(
            "switch the thread's agent",
            move |store| rebind_thread(store, &id, from, target, model.as_deref()),
            move |imp, outcome| imp.finish_rebind(&thread, target, effort, outcome),
        );
    }

    /// The page side of [`Self::rebind_unstarted`], once the writer has answered: on success the
    /// page runs `target` (its session starts when that agent is Ready, with the stored handoff
    /// armed); on failure it stays as it was, and says why.
    fn finish_rebind(
        &self,
        thread: &str,
        target: Driver,
        effort: Option<String>,
        outcome: Option<agent_kit::store::Result<crate::chat::session::Handoff>>,
    ) {
        let label = target.info().label;
        let landed = {
            let mut tabs = self.tabs.borrow_mut();
            let Some(tab) = tabs
                .iter_mut()
                .find(|t| t.chat.as_ref().is_some_and(|c| c.thread == thread))
            else {
                return; // closed meanwhile: the store has the switch, a reopen reads it
            };
            let page = tab.page.clone();
            let Some(chat) = tab.chat.as_mut() else {
                return;
            };
            // An unanswered write may still land. Keep starts blocked until a reopen reads
            // its provider, rather than starting the old agent on the new agent's native id.
            chat.rebinding = outcome.is_none();
            match outcome {
                Some(Ok(handoff)) => {
                    chat.driver = target;
                    chat.profile_id = None;
                    chat.slot.driver.set(target);
                    chat.pending_effort = effort;
                    let notices = crate::chat::session::switched_handoff_events(&handoff, target);
                    if handoff.carried > 0 {
                        chat.stored_handoff = Some(handoff);
                        chat.pending_handoff = true;
                    }
                    Ok((page, chat.view.clone(), notices))
                }
                Some(Err(e)) => Err(format!("Could not switch this thread to {label}: {e}")),
                None => Err(format!(
                    "The switch to {label} was not confirmed by the store. Reopen the thread to \
                     see which agent it is on."
                )),
            }
        };
        let (page, view, notices) = match landed {
            Ok(landed) => landed,
            Err(message) => {
                self.show_toast(&message);
                return;
            }
        };
        match view {
            // Built: say so where the user is looking, then start it if its agent is Ready.
            Some(view) => {
                for env in notices
                    .iter()
                    .filter(|e| matches!(e.event, Event::Notice { .. }))
                {
                    view.apply(env);
                }
                view.refresh_status();
                self.update_unavailable_banners();
                self.start_pending_sessions();
            }
            // Not built: the build waited for this (`ensure_built`); it reads the new agent now.
            None => {
                let shown = self.is_selected(&page);
                if shown {
                    self.ensure_built(&page);
                }
            }
        }
        self.for_each_window(|window| window.refresh_sidebar());
    }

    /// The thread of the page in view, if it is a chat thread.
    pub(super) fn current_thread(&self) -> Option<String> {
        let page = self.selected_page()?;
        self.with_page_chat(&page, |c| c.thread.clone())
    }

    /// Runs `then` (an in-place switch of `thread`) now, or, while the thread's turn runs, once
    /// the user agrees to stop it: the switch stops the turn, and any approval or question in
    /// it. Every in-place switch entry (a typed `/handoff`, the sidebar's "Switch this thread
    /// to", the 2.x Continue In) comes through here, as the header picker asks for itself. The
    /// switch stops the turn itself, so nothing is interrupted before `then` decides to switch.
    pub(super) fn when_not_busy(&self, thread: &str, then: impl Fn(&Self) + 'static) {
        if self.is_closing() {
            return;
        }
        let busy = self
            .with_chat(thread, |c| {
                if !c.busy() {
                    return None;
                }
                busy_reason(
                    c.running,
                    c.background.len() + c.workers_active,
                    crate::delegation::supervisor().is_some_and(|s| s.root_busy(&c.thread)),
                    c.waiting_on_user(),
                )
                .map(|why| (c.driver, why))
            })
            .flatten();
        let Some((from, why)) = busy else {
            then(self);
            return;
        };
        if self.unasked_prompt_open.replace(true) {
            self.show_toast("Answer the open question first");
            return;
        }
        let dialog = confirm_dialog(
            "Switch agents now?",
            &format!(
                "{} has unfinished work. {why} Switching continues with the selected agent; \
                 the new turn can ask again.",
                from.info().label,
            ),
            ("cancel", "Keep Waiting"),
            ("switch", "Switch and Continue"),
            adw::ResponseAppearance::Destructive,
            false,
        );
        self.ask(dialog, "switch", move |imp, switch| {
            imp.unasked_prompt_open.set(false);
            if switch && !imp.is_closing() {
                then(imp);
            }
        });
    }

    /// Asks before handing `thread` to `target` (agy without its hook) while the thread forbids
    /// unasked edits: it would apply edits on its own. One question at a time.
    fn confirm_unasked_switch(&self, thread: &str, target: Driver, continue_since: Option<u64>) {
        if self.unasked_prompt_open.replace(true) {
            return;
        }
        let label = target.info().label;
        let dialog = confirm_dialog(
            &format!("Continue in {label}?"),
            &format!(
                "This thread does not allow edits you have not approved, but {label} cannot ask: \
                 its approval hook is not installed (or not checked yet). It refuses shell \
                 commands, but will edit files without asking, in every mode, Plan included."
            ),
            ("cancel", "Cancel"),
            ("continue", "Continue Anyway"),
            adw::ResponseAppearance::Destructive,
            false,
        );
        let thread = thread.to_owned();
        self.ask(dialog, "continue", move |imp, go| {
            imp.unasked_prompt_open.set(false);
            if go {
                imp.hand_over(&thread, target, continue_since);
            }
        });
    }

    fn view_action(&self, thread: &str, action: &ViewAction) {
        let Some(slot) = self.slot_of(thread) else {
            return;
        };
        // A thread on another machine: its folder is its `ssh://` one (a new thread, a fork or a
        // compaction stays there), and what needs this machine or another agent is refused.
        let remote = self.with_thread_tab(thread, |t| t.remote.clone()).flatten();
        if remote.is_some() && matches!(action, ViewAction::Handoff { .. } | ViewAction::Rewind) {
            self.show_toast(match action {
                ViewAction::Rewind => {
                    "Rewinding needs checkpoints, which a folder on another machine has none of"
                }
                _ => "A thread on another machine keeps its agent: start a new thread there for another agent",
            });
            return;
        }
        let dir = match &remote {
            Some(remote) => agent_core::remote::RemoteFolder::new(&remote.alias, &remote.dir)
                .ok()
                .map(|f| f.cwd()),
            None => self.with_thread_tab(thread, |t| t.dir.clone()),
        };
        match action {
            // In this thread's folder unless a more specific one applies; it may be gone.
            ViewAction::NewThread => {
                self.new_from_thread(thread, slot.driver(), dir);
            }
            // A named target is the user's own choice; a bare /handoff picks one like the banner.
            // Mid-turn, either asks first (when_not_busy): the switch stops the turn.
            ViewAction::Handoff {
                target: Some(target),
            } => {
                let (id, target) = (thread.to_owned(), *target);
                self.when_not_busy(thread, move |imp| imp.switch_in_place(&id, target));
            }
            ViewAction::Handoff { target: None } => {
                let id = thread.to_owned();
                self.when_not_busy(thread, move |imp| imp.continue_rate_limited(&id));
            }
            ViewAction::Fork => self.fork_thread(thread, slot.driver(), dir, false),
            ViewAction::ForkInWorktree => match dir {
                Some(dir) => self.fork_in_worktree(thread, slot.driver(), dir),
                None => self.show_toast("This thread has no folder to fork from"),
            },
            ViewAction::CompareForks => self.compare_with_fork(thread),
            ViewAction::AskSeveral(initial) => self.ask_several_from(thread, initial.clone()),
            ViewAction::CompactByHandoff => self.fork_thread(thread, slot.driver(), dir, true),
            ViewAction::Rewind => {
                if let Some(page) = self.page_of_thread(thread) {
                    self.rewind(&page);
                }
            }
            ViewAction::ModeChosen { driver, mode } => self.offer_default_mode(*driver, *mode),
            ViewAction::StopQuickReplies => {
                self.set_quick_replies(false);
                self.show_toast(
                    "Quick replies are off. Turn them back on in Settings, General, Replies.",
                );
            }
            ViewAction::ReviewComment(comment) => self.add_card_comment(thread, comment.clone()),
            ViewAction::ShowImages => {
                // A thread on another machine has no Changes panel: its images get a dialog.
                if remote.is_some() {
                    if let Some(view) = self.with_chat(thread, |c| c.view.clone()).flatten() {
                        view.show_images_dialog();
                    }
                } else if let Some(page) = self.page_of_thread(thread) {
                    self.show_changes(&page);
                    if let Some(panel) = self.with_page_tab(&page, |t| t.diff_panel.clone()) {
                        panel.show_images();
                    }
                }
            }
            ViewAction::ConversationShown => {
                // A panel laid over the page would hide where the transcript just went.
                if let Some(panel) = self.with_thread_tab(thread, |t| t.diff_panel.clone()) {
                    if super::panel_overlaid(&panel) && panel.is_beside() {
                        panel.set_shown(false);
                    }
                }
            }
            ViewAction::ShowChanges => {
                if let Some(page) = self.page_of_thread(thread) {
                    self.show_changes(&page);
                }
            }
            ViewAction::MergeWorker(worker) => {
                self.merge_worker_branch(thread.to_owned(), worker.clone())
            }
            ViewAction::Schedule {
                initial,
                has_images,
                clear_composer,
            } => {
                self.open_schedule_dialog_for(
                    Some(thread),
                    initial.as_deref(),
                    *has_images,
                    *clear_composer,
                );
            }
        }
    }

    /// A comment written on one of `thread`'s file-change cards joins the thread's review, the
    /// one its diff panel lists and sends. The card's file is named, off the main thread, from
    /// the thread's repository, or from the thread's folder when that folder holds repositories
    /// without being one itself; a file outside both takes no comment, and the toast says so.
    fn add_card_comment(&self, thread: &str, comment: crate::chat::view::CardComment) {
        let Some((panel, folder)) = self
            .with_thread_tab(thread, |t| {
                (t.remote.is_none()).then(|| (t.diff_panel.clone(), t.dir.clone()))
            })
            .flatten()
        else {
            return;
        };
        super::bind_review(&panel, thread);
        let obj = self.obj().downgrade();
        glib::MainContext::default().spawn_local(async move {
            let (root, rel) = (comment.root.clone(), comment.place.path.clone());
            let path = blocking_or(
                move || {
                    let folder_path = std::path::Path::new(&folder);
                    let top = agent_kit::review_check::toplevel(folder_path)
                        .or_else(|| folder_path.canonicalize().ok())?;
                    agent_kit::review_check::repo_path(&top, &root, &rel)
                },
                None,
            )
            .await;
            let Some(obj) = obj.upgrade() else { return };
            let words = match path {
                Some(path) => {
                    match panel.add_card_comment(&path, &comment.place.span, &comment.note) {
                        Some(n) => format!(
                            "Added to this thread's review ({}). Send it from the Changes panel.",
                            crate::window::diff_panel::count_words(n)
                        ),
                        None => "The comment could not be added to the review".to_owned(),
                    }
                }
                None => "This file is not in the thread's folder or repository, so the comment \
                         was not added to its review"
                    .to_owned(),
            };
            obj.imp().show_toast(&words);
        });
    }

    /// A new thread on the same agent and folder, carrying a budgeted, redacted handoff of
    /// this one, its mode and its model. The source thread is only read: its transcript comes
    /// off the main thread, and the handoff travels with the NEW thread's own record
    /// (`NewThread::handoff`), never through whichever page happens to be selected.
    fn new_from_thread(&self, thread: &str, driver: Driver, dir: Option<String>) {
        let live = self.thread_carry_settings(thread);
        let thread = thread.to_owned();
        let obj = self.obj().downgrade();
        glib::MainContext::default().spawn_local(async move {
            let loaded = store_job(move |store| load_thread(store, &thread, None)).await;
            let Some(obj) = obj.upgrade() else { return };
            let loaded = match loaded {
                Some(Ok(loaded)) => loaded,
                Some(Err(e)) => {
                    present_message(&obj, "Cannot Create a Thread", &e.to_string());
                    return;
                }
                None => {
                    obj.imp().show_toast("Cannot read the source thread");
                    return;
                }
            };
            let settings = carried_with_stored(live.model, None, live.mode, &loaded);
            obj.imp().create_chat_thread(NewThread {
                here: dir,
                model: settings.model,
                mode: settings.mode,
                profile_id: loaded.attributes.profile_id,
                notice: Some(CreationNotice::New),
                ..NewThread::new(driver)
            });
        });
    }

    pub(super) fn thread_carry_settings(&self, thread: &str) -> CarriedSettings {
        self.with_chat(thread, |chat| {
            let session = chat.slot.get();
            carried_settings(
                session.as_ref().and_then(|s| s.selected_model()),
                session
                    .as_ref()
                    .map_or_else(|| chat.pending_effort.clone(), |s| s.selected_effort()),
                session
                    .as_ref()
                    .map(|s| s.wanted_mode())
                    .or(chat.chosen_mode)
                    .or_else(|| chat.view.as_ref().and_then(ChatView::replayed_mode)),
            )
        })
        .unwrap_or_else(|| carried_settings(None, None, None))
    }

    pub(super) fn fork_thread(
        &self,
        thread: &str,
        driver: Driver,
        dir: Option<String>,
        compact: bool,
    ) {
        let settings = self.thread_carry_settings(thread);
        self.fork_thread_with(
            thread,
            driver,
            dir,
            settings.model,
            settings.effort,
            compact,
            None,
        );
    }

    /// Fork in Isolated Worktree, once confirmed: as [`Self::fork_thread`], but the fork opens in
    /// the new worktree `plan` names, made from a snapshot of the source's folder taken right
    /// after the fork point is read (that snapshot is the fork's baseline too).
    pub(super) fn fork_thread_into(
        &self,
        thread: &str,
        driver: Driver,
        dir: String,
        plan: crate::worktree::ForkPlan,
    ) {
        let settings = self.thread_carry_settings(thread);
        self.fork_thread_with(
            thread,
            driver,
            Some(dir),
            settings.model,
            settings.effort,
            false,
            Some(plan),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn fork_thread_with(
        &self,
        thread: &str,
        driver: Driver,
        dir: Option<String>,
        model: Option<String>,
        effort: Option<String>,
        compact: bool,
        worktree: Option<crate::worktree::ForkPlan>,
    ) {
        let (title, source_driver, source_profile) = self
            .with_chat(thread, |c| {
                (c.title.clone(), Some(c.driver), c.running_profile_id())
            })
            .unwrap_or_default();
        // A fork on the same agent keeps the profile; continuing in another agent takes that
        // agent's own.
        let profile_id = carried_profile(source_driver, source_profile, driver);
        let source = if title.is_empty() {
            "the previous thread".to_owned()
        } else {
            format!("“{title}”")
        };
        let mode = self.thread_carry_settings(thread).mode;
        // A fork's baseline is a checkpoint of its own: none with checkpoints switched off.
        let takes_baseline = !compact && self.config.borrow().checkpoints;
        let (obj, thread) = (self.obj().downgrade(), thread.to_owned());
        glib::MainContext::default().spawn_local(async move {
            let loaded = store_job({
                let thread = thread.clone();
                move |store| {
                    let loaded = load_thread(store, &thread, None)?;
                    // The fork point is where the hand-off's transcript ends.
                    let (messages, fork_seq) = store.transcript_at_fork(&thread)?;
                    Ok::<_, agent_kit::store::StoreError>((
                        build_handoff(&messages, &format!("thread {thread}")),
                        loaded,
                        fork_seq,
                    ))
                }
            })
            .await;
            // A fork's baseline: the source's folder as it is now, right after the fork point
            // was read (no window is held meanwhile). In a worktree of its own, that snapshot is
            // what is laid into the new worktree as uncommitted changes, taken whether or not
            // checkpoints are on: it is what carries the source's uncommitted work across.
            let mut made: Option<crate::worktree::ForkWorktree> = None;
            let baseline = match (&dir, &loaded, worktree) {
                (Some(dir), Some(Ok(_)), Some(plan)) => {
                    let source = dir.clone();
                    let created = off_main("creating the fork's worktree", move || {
                        crate::worktree::add_fork(std::path::Path::new(&source), &plan)
                    })
                    .await;
                    match created {
                        Ok(fork) => {
                            info!(
                                "Created worktree {} on {} for a fork",
                                fork.info.path.display(),
                                fork.info.branch
                            );
                            let baseline = fork.baseline.clone();
                            made = Some(fork);
                            Some(baseline)
                        }
                        Err(e) => {
                            if let Some(obj) = obj.upgrade() {
                                present_message(&obj, "Could Not Fork into a Worktree", &e);
                            }
                            return;
                        }
                    }
                }
                (Some(dir), Some(Ok(_)), None) if takes_baseline => {
                    super::fork_compare::fork_baseline(dir.clone()).await
                }
                _ => None,
            };
            // What a fork made in its own worktree leaves behind if no thread comes of it: from
            // here on, every path that ends without opening the thread logs it (and shows it,
            // where it shows a failure).
            let left_behind = made
                .as_ref()
                .map(|m| LeftBehind::fork_worktree(&m.info))
                .unwrap_or_default();
            let Some(obj) = obj.upgrade() else {
                return;
            };
            let imp = obj.imp();
            let (handoff, loaded, fork_seq) = match loaded {
                Some(Ok(value)) => value,
                Some(Err(e)) => {
                    present_message(&obj, "Cannot Fork the Thread", &e.to_string());
                    return;
                }
                None => {
                    imp.show_toast("Cannot read the thread");
                    return;
                }
            };
            let settings = carried_with_stored(model, effort, mode, &loaded);
            let profile_id = profile_id.or_else(|| carried_stored_profile(&loaded, driver));
            // Only a fork is linked to its source: a compaction replaces its thread.
            let fork = (!compact).then(|| agent_core::fork_compare::ForkLink {
                base_tree: baseline.as_ref().map(|b| b.tree.clone()),
                base_commit: baseline.as_ref().map(|b| b.commit.clone()),
                // What a fork in its own worktree took from HEAD: never compared, on either side.
                not_compared: made
                    .as_ref()
                    .map(|m| m.from_head.clone())
                    .unwrap_or_default(),
                ..agent_core::fork_compare::ForkLink::new(&thread, fork_seq)
            });
            if let Some(made) = &made {
                if !made.baseline.skipped.is_empty() || !made.from_head.is_empty() {
                    info!(
                        "The fork's worktree left out {} untracked path(s) and took {} from HEAD",
                        made.baseline.skipped.len(),
                        made.from_head.len()
                    );
                }
            }
            let (dir, worktree) = match made {
                Some(made) => (
                    Some(made.dir.to_string_lossy().into_owned()),
                    Some(made.info),
                ),
                None => (dir, None),
            };
            imp.create_chat_thread(NewThread {
                dir,
                worktree,
                left_behind,
                model: settings.model,
                effort: settings.effort,
                mode: settings.mode,
                handoff: Some((handoff, source)),
                profile_id,
                notice: Some(match &fork {
                    Some(link) => CreationNotice::Fork {
                        link: link.clone(),
                        baseline_in: baseline.map(|b| b.toplevel),
                    },
                    None => CreationNotice::Compact(thread),
                }),
                fork,
                ..NewThread::new(driver)
            });
        });
    }

    /// `/rewind`: undo the last turn's changes in the thread's folder, through the 2.x
    /// checkpoint restore (confirmed, and itself undoable).
    fn rewind(&self, page: &adw::TabPage) {
        // Its checkpoints would be this machine's: a page on another machine has none.
        if self.page_is_remote(page) {
            self.show_toast(agent_core::remote::NOT_ON_REMOTE);
            return;
        }
        let Some((dir, key)) = self.with_page_tab(page, |t| (t.dir.clone(), t.key)) else {
            return;
        };
        let obj = self.obj();
        let page = page.clone();
        glib::MainContext::default().spawn_local(glib::clone!(
            #[weak]
            obj,
            async move {
                let diff = off_main("the diff thread", move || {
                    crate::git::tab_diff(
                        std::path::Path::new(&dir),
                        key,
                        crate::diff::DiffBase::LastTurn,
                        &crate::diff::SessionStart::BeforeFirstCheckpoint,
                    )
                })
                .await;
                match diff {
                    Ok(crate::git::DiffOutcome::Ready(d)) => match d.undo_to {
                        Some(target) => obj.imp().confirm_restore(
                            &page,
                            target,
                            "how they were before the last turn",
                        ),
                        None => obj.imp().show_toast("The last turn changed no files"),
                    },
                    Ok(crate::git::DiffOutcome::NotRepo) => obj
                        .imp()
                        .show_toast("Rewind needs a git repository: this folder is not in one"),
                    Ok(crate::git::DiffOutcome::Unavailable(why)) => obj.imp().show_toast(&why),
                    Err(e) => present_message(&obj, "Cannot Rewind", &e),
                }
            }
        ));
    }

    // -----------------------------------------------------------------------------------------
    // New threads
    // -----------------------------------------------------------------------------------------

    /// Whether `driver` can take a thread: only when detection found it and it is enabled
    /// ([`Availability::Ready`]). Nothing is assumed: an agent still being detected is not usable.
    pub(super) fn agent_usable(&self, driver: Driver) -> bool {
        AgentAvailability::shared().is_ready(driver)
    }

    /// The agent new threads start on: see [`crate::config::choose_default_agent`].
    pub(super) fn default_agent(&self) -> Option<Driver> {
        let (explicit, profile_driver) = {
            let config = self.config.borrow();
            (
                config.default_agent,
                config.selected_profile().and_then(profile_driver),
            )
        };
        crate::config::choose_default_agent(explicit, profile_driver, |d| self.agent_usable(d))
    }

    /// Creates a thread in `dir` (a folder picked: refused if it is gone; `None`: see
    /// [`crate::utils::resolve_new_thread_dir`]) on `driver` (the default agent when `None`),
    /// opens and shows it. `prompt` is sent once it has started.
    pub(super) fn new_chat_thread(
        &self,
        driver: Option<Driver>,
        dir: Option<String>,
        prompt: Option<String>,
    ) {
        self.new_chat_thread_with(driver, move |driver| NewThread {
            dir,
            prompt,
            ..NewThread::new(driver)
        });
    }

    /// A new thread from the page in view: in its folder, unless something more specific
    /// applies ([`crate::utils::resolve_new_thread_dir`]).
    pub(super) fn new_chat_thread_here(&self, driver: Option<Driver>) {
        let here = self.current_dir();
        self.new_chat_thread_with(driver, move |driver| NewThread {
            here,
            ..NewThread::new(driver)
        });
    }

    /// Creates the thread `make` describes on `driver`, else on the default agent: while the
    /// agents are still being detected, once they are.
    pub(super) fn new_chat_thread_with(
        &self,
        driver: Option<Driver>,
        make: impl FnOnce(Driver) -> NewThread + 'static,
    ) {
        let Some(driver) = driver.or_else(|| self.default_agent()) else {
            // Still looking for the agents: wait for the scan rather than guess (or give up).
            if AgentAvailability::shared().any_detecting() {
                *self.pending_new_thread.borrow_mut() = Some(std::boxed::Box::new(make));
                self.show_toast("Detecting agents…");
                return;
            }
            present_message(
                &self.obj(),
                "No Chat Agent Available",
                "None of Claude, Antigravity or Codex is installed and enabled. Install one, \
                 or enable it in Settings → Agents.",
            );
            return;
        };
        self.create_chat_thread(make(driver));
    }

    /// The profile a thread on `driver` runs with, given the id it was opened with
    /// ([`crate::config::TerminalConfig::thread_profile`]); a bare one for an agent with none.
    pub(super) fn thread_profile_for(&self, profile_id: Option<&str>, driver: Driver) -> Profile {
        thread_profile_or_new(&self.config.borrow(), profile_id, driver)
    }

    /// The profile open thread `thread` runs on `driver` with.
    pub(super) fn thread_profile(&self, thread: &str, driver: Driver) -> Profile {
        let id = self
            .with_chat(thread, ChatTab::running_profile_id)
            .flatten();
        self.thread_profile_for(id.as_deref(), driver)
    }

    /// The folders a new thread on `driver` could start in: `dir` (picked), the folder of the
    /// profile `profile_id` (chosen), `here` (the page in view's), then the configuration's.
    fn thread_folders(
        &self,
        driver: Driver,
        dir: Option<String>,
        here: Option<String>,
        profile_id: Option<&str>,
    ) -> ThreadFolders {
        let config = self.config.borrow();
        let chosen = profile_id
            .and_then(|id| config.profile_by_id(id))
            .filter(|p| profile_driver(p) == Some(driver));
        ThreadFolders {
            explicit: dir,
            chosen_profile: chosen.and_then(|p| p.dir.clone()),
            current: here,
            agent_profile: config.agent_profile(driver).and_then(|p| p.dir.clone()),
            starting: config.starting_directory.clone(),
            home: env::var("HOME").unwrap_or_else(|_| "/".to_string()),
        }
    }

    /// Resolves `folders` off the main thread (it stats the disk, which can hang on a network
    /// mount), says what it must (a picked folder gone, a missing starting directory), then runs
    /// `then` with the folder, and returns `None`. Only a test without a store writer resolves in
    /// place, so its page comes back at once: `then`'s result. A production store without a
    /// writer (it failed to open or start) still resolves off the main thread. `note` (what
    /// was made for the thread and stays: [`LeftBehind`]) is said with any refusal.
    fn with_new_thread_dir<R: 'static>(
        &self,
        folders: ThreadFolders,
        what: &'static str,
        note: Option<String>,
        then: impl FnOnce(&Self, String) -> Option<R> + 'static,
    ) -> Option<R> {
        if cfg!(test) && app_handle().writer().is_none() {
            let cwd = self.use_new_thread_dir(folders.resolve(), what, note.as_deref())?;
            return then(self, cwd);
        }
        let obj = self.obj().downgrade();
        glib::MainContext::default().spawn_local(async move {
            let resolved = gtk4::gio::spawn_blocking(move || folders.resolve()).await;
            let Some(obj) = obj.upgrade() else { return };
            let imp = obj.imp();
            if imp.is_closing() {
                return;
            }
            let Ok(resolved) = resolved else {
                let failed = "Checking the folder failed.";
                let body = note.map_or_else(|| failed.to_owned(), |n| format!("{failed}\n\n{n}"));
                present_message(&obj, what, &body);
                return;
            };
            if let Some(cwd) = imp.use_new_thread_dir(resolved, what, note.as_deref()) {
                then(imp, cwd);
            }
        });
        None
    }

    /// The folder a new thread starts in, once resolved: a picked folder that is gone is
    /// refused with a dialog (saying `note` too), and a missing starting directory is said in a
    /// toast.
    fn use_new_thread_dir(
        &self,
        resolved: Result<crate::utils::NewThreadDir, String>,
        what: &str,
        note: Option<&str>,
    ) -> Option<String> {
        match resolved {
            Ok(found) => {
                if let Some(missing) = &found.missing_start {
                    self.show_toast(&format!("Started in Home: {missing} is missing"));
                }
                Some(found.dir)
            }
            Err(gone) => {
                warn!("New thread refused: {gone} no longer exists");
                let refused = format!("Folder {gone} no longer exists.");
                let body = note.map_or_else(|| refused.clone(), |n| format!("{refused}\n\n{n}"));
                present_message(&self.obj(), what, &body);
                None
            }
        }
    }

    /// Creates a thread, opens and shows it. Whatever `new` leaves unset comes from its profile
    /// (the one chosen, else its agent's). Returns its page when it opens at once (a test with
    /// no store writer); otherwise it opens once its folder is checked and it is stored.
    pub(super) fn create_chat_thread(&self, mut new: NewThread) -> Option<adw::TabPage> {
        if self.is_closing() {
            return None;
        }
        // A folder on another machine (a fork of a remote thread keeps it) is never looked for
        // on this disk: it is checked as a remote thread's is, and kept as it is.
        if let Some(cwd) = new
            .dir
            .clone()
            .or_else(|| new.here.clone())
            .filter(|d| agent_core::remote::is_remote_cwd(d))
        {
            let checked = agent_core::remote::ThreadFolder::parse(&cwd).and_then(|folder| {
                let folder = folder
                    .remote()
                    .cloned()
                    .ok_or_else(|| "not a folder on another machine".to_owned())?;
                super::remote::remote_thread_allowed(&self.config.borrow(), &folder, new.driver)?;
                Ok(folder)
            });
            return match checked {
                Ok(folder) => {
                    new.dir = None;
                    new.here = None;
                    self.store_new_thread(new, folder.cwd())
                }
                Err(why) => {
                    present_message(&self.obj(), "Cannot Create a Thread", &why);
                    None
                }
            };
        }
        // A profile is the thread's only while it runs the thread's agent.
        if let Some(id) = new.profile_id.as_deref() {
            let fits = self
                .config
                .borrow()
                .profile_by_id(id)
                .is_some_and(|p| profile_driver(p) == Some(new.driver));
            if !fits {
                warn!("Profile {id} does not run this thread's agent; using the agent's own");
                new.profile_id = None;
            }
        }
        let folders = self.thread_folders(
            new.driver,
            new.dir.take(),
            new.here.take(),
            new.profile_id.as_deref(),
        );
        // A thread that never opens drops `new`, whose `left_behind` then logs what stays.
        let note = new.left_behind.note().map(str::to_owned);
        self.with_new_thread_dir(folders, "Cannot Create a Thread", note, move |imp, cwd| {
            imp.store_new_thread(new, cwd)
        })
    }

    /// Stores a thread in `cwd` (resolved, or a remote thread's `ssh://` folder) and opens it
    /// once stored. Returns its page when that is at once (memory-only store, tests). A thread on
    /// another machine takes no profile, and so no profile model or model server.
    pub(super) fn store_new_thread(&self, mut new: NewThread, cwd: String) -> Option<adw::TabPage> {
        if self.is_closing() {
            return None;
        }
        let remote = agent_core::remote::is_remote_cwd(&cwd);
        if remote {
            new.profile_id = None;
        }
        let NewThread {
            notice,
            driver,
            prompt,
            model,
            effort,
            title,
            handoff,
            mode,
            profile_id,
            worktree,
            fork,
            mut left_behind,
            ..
        } = new;
        // A failure says what stays of what was made for the thread; the guard logs it when it
        // goes, unless the thread opened.
        let failed = |left: &LeftBehind, e: &dyn std::fmt::Display| left.said(&e.to_string());
        let store = app_handle();
        // A Local thread opened without a server of its own is pinned to a ready one now, so it
        // keeps that server rather than the first one switched on.
        let profile_id = profile_id.or_else(|| {
            (driver.is_built_in() && !remote)
                .then(|| ready_local_server(&self.config.borrow()).map(|p| p.id))
                .flatten()
        });
        // The agent is recorded now, so the sidebar and a later reopen know it before the
        // session starts. The session adopts this provider thread. A remote thread keeps what
        // it was given (a fork's model), else the agent's own there.
        let (model, effort) = if remote {
            (model, effort)
        } else {
            let model = model.or_else(|| {
                self.config
                    .borrow()
                    .thread_profile(profile_id.as_deref(), driver)
                    .and_then(|p| start_model(p, driver))
            });
            // A profile default the agent has retired is never started: the suggestion is used.
            let source = profile_source(&self.config.borrow(), profile_id.as_deref(), driver);
            let (model, effort, _) = live_model(driver, source.as_ref(), model, effort);
            (model, effort)
        };
        let ids = match store.new_id().and_then(|thread| {
            Ok(NewThreadIds {
                thread,
                provider: store.new_id()?,
            })
        }) {
            Ok(ids) => ids,
            Err(e) => {
                present_message(
                    &self.obj(),
                    "Cannot Create a Thread",
                    &failed(&left_behind, &e),
                );
                return None;
            }
        };
        let thread = ids.thread.clone();
        let carries_handoff = handoff.as_ref().is_some_and(|(h, _)| h.carried > 0);
        let spec = NewThreadSpec {
            title: title.clone(),
            model,
            mode,
            handoff,
            attributes: agent_kit::store::ThreadAttributes {
                profile_id: profile_id.clone(),
                worktree: worktree.clone(),
                fork,
            },
            ..NewThreadSpec::new(&cwd, driver)
        };
        let pending = prompt.clone();
        let record = move |s: &Store| {
            record_new_thread_as(s, &ids, &spec)?;
            if let Some(prompt) = pending {
                save_pending_prompt(s, &ids.thread, &prompt)?;
            }
            Ok(())
        };
        let created = CreatedThread {
            notice,
            driver,
            prompt,
            effort,
            handoff: carries_handoff,
            title,
            profile_id,
            worktree,
            mode,
        };
        if store.writer().is_none() {
            // In place (memory-only store, tests): the page opens at once.
            if let Err(e) = store.reader().atomically(record) {
                present_message(
                    &self.obj(),
                    "Cannot Create a Thread",
                    &failed(&left_behind, &e),
                );
                return None;
            }
            info!("New {} thread in {cwd}", driver.info().label);
            left_behind.disarm();
            return self.open_created(&thread, created);
        }
        // Stored by the writer first, and the page opens only once it is: a thread that could
        // not be stored gets the dialog, never a page whose every write would fail. One that
        // lands late after all shows in the list then.
        self.write_store_then("create a thread", record, move |imp, stored| match stored {
            Some(Ok(())) => {
                info!("New {} thread in {cwd}", driver.info().label);
                left_behind.disarm();
                imp.open_created(&thread, created);
            }
            Some(Err(e)) => present_message(
                &imp.obj(),
                "Cannot Create a Thread",
                &failed(&left_behind, &e),
            ),
            None => {
                present_message(
                    &imp.obj(),
                    "The Thread Is Not Ready Yet",
                    &left_behind.said(
                        "The thread store is far behind. The thread may still be saved: it \
                         will show in the list once it is.",
                    ),
                );
            }
        });
        None
    }

    /// Opens and shows a thread just stored by [`Self::create_chat_thread`], with what it
    /// carries for its first start. Returns its page.
    pub(super) fn open_created(
        &self,
        thread: &str,
        created: CreatedThread,
    ) -> Option<adw::TabPage> {
        self.open_created_with(thread, created, true)
    }

    /// Opens and starts a thread in the background without selecting its tab or showing individual
    /// creation toasts (used when launching several parallel forks or scheduled turns).
    pub(super) fn open_created_quiet(
        &self,
        thread: &str,
        created: CreatedThread,
    ) -> Option<adw::TabPage> {
        self.open_created_with(thread, created, false)
    }

    fn open_created_with(
        &self,
        thread: &str,
        created: CreatedThread,
        select: bool,
    ) -> Option<adw::TabPage> {
        let CreatedThread {
            notice,
            driver,
            prompt,
            effort,
            handoff,
            title,
            profile_id,
            worktree,
            mode,
        } = created;
        self.reload_summaries();
        let page = self.open_thread(thread, false)?;
        let branch = worktree.as_ref().map(|w| w.branch.clone());
        if let Some(tab) = self.tabs.borrow_mut().iter_mut().find(|t| t.page == page) {
            if worktree.is_some() {
                tab.worktree = worktree;
            }
            if let Some(chat) = tab.chat.as_mut() {
                chat.driver = driver;
                chat.pending_prompt = prompt;
                chat.pending_effort = effort;
                chat.pending_handoff = handoff;
                chat.profile_id = profile_id;
                // Before the build reads it from history: a page closed sooner still knows it.
                chat.chosen_mode = mode.map(Mode::session_safe);
                if let Some(title) = title {
                    chat.title = title;
                }
            }
        }
        if let Some(branch) = branch {
            page.set_tooltip(&tab_tooltip(Some(&branch), None));
            // Its first refresh ran before it knew its worktree: the merge bar follows it.
            self.refresh_diff(&page);
        }
        if select {
            self.open_thread(thread, true);
        } else {
            self.ensure_built(&page);
        }
        match notice {
            Some(CreationNotice::New) if select => {
                self.show_toast("New thread: kept the model and safe mode")
            }
            Some(CreationNotice::Fork { link, baseline_in }) => {
                if let (Some(dir), Some(commit)) = (baseline_in, link.base_commit.clone()) {
                    super::fork_compare::keep_fork_baseline(dir, thread.to_owned(), commit);
                }
                if select {
                    let fork = thread.to_owned();
                    self.action_toast(
                        "Forked thread: kept the model, effort and safe mode",
                        "Compare",
                        10,
                        adw::ToastPriority::Normal,
                        move |imp| {
                            imp.open_fork_compare(
                                &fork,
                                agent_core::fork_compare::Pairing {
                                    other: link.source_thread.clone(),
                                    relation: agent_core::fork_compare::Relation::Source,
                                    fork_seq: link.fork_seq,
                                },
                            );
                        },
                    );
                }
            }
            Some(CreationNotice::Compact(source)) if select => {
                self.action_toast(
                    "Compacted into a new thread; kept the model, effort and safe mode",
                    "Archive the original",
                    15,
                    adw::ToastPriority::Normal,
                    move |imp| imp.set_thread_archived(&source, true),
                );
            }
            Some(CreationNotice::New | CreationNotice::Compact(_)) | None => {}
        }
        Some(page)
    }

    /// Opens `thread` without selecting its tab or stealing focus, and queues or runs `pending`
    /// once its session is ready. Returns `false` if another window owns the thread and handled
    /// it (`None`), or `Some(false)` when this window could not open the page.
    pub(super) fn dispatch_scheduled_on_thread(
        &self,
        thread: &str,
        pending: super::schedules::PendingScheduled,
    ) -> bool {
        if let Some(owner) = thread_owner(thread).filter(|w| w != &*self.obj()) {
            return owner.imp().dispatch_scheduled_on_thread(thread, pending);
        }
        if self.is_closing() {
            super::schedules::mark_dispatch_failed(&self.obj(), pending);
            return false;
        }
        let Some(page) = self.open_thread(thread, false) else {
            super::schedules::mark_dispatch_failed(&self.obj(), pending);
            return false;
        };
        enum Ready {
            Session(Rc<crate::chat::session::ChatSession>),
            Build,
            Failed,
        }
        let state = self.with_page_chat_mut(&page, |chat| {
            if let Some(session) = chat.slot.get() {
                Ready::Session(session)
            } else if chat.view.is_some() && !chat.building && !chat.starting {
                Ready::Failed
            } else {
                chat.pending_scheduled.push(pending.clone());
                Ready::Build
            }
        });
        match state {
            Some(Ready::Session(session)) => {
                super::schedules::dispatch_on_session(&self.obj(), &session, pending);
                true
            }
            Some(Ready::Build) => {
                self.ensure_built(&page);
                true
            }
            _ => {
                super::schedules::mark_dispatch_failed(&self.obj(), pending);
                false
            }
        }
    }

    /// Opens a newly created scheduled thread in the background without stealing focus and queues
    /// `pending` for its first session start.
    pub(super) fn open_scheduled_created(
        &self,
        thread: &str,
        driver: Driver,
        profile_id: Option<String>,
        worktree: Option<crate::worktree::WorktreeInfo>,
        mode: Mode,
        pending: super::schedules::PendingScheduled,
    ) -> Option<adw::TabPage> {
        self.reload_summaries();
        let page = self.open_thread(thread, false)?;
        let branch = worktree.as_ref().map(|w| w.branch.clone());
        if let Some(tab) = self.tabs.borrow_mut().iter_mut().find(|t| t.page == page) {
            if worktree.is_some() {
                tab.worktree = worktree;
            }
            if let Some(chat) = tab.chat.as_mut() {
                chat.driver = driver;
                chat.profile_id = profile_id;
                chat.chosen_mode = Some(Mode::session_safe(mode));
                chat.pending_scheduled.push(pending);
            }
        }
        if let Some(branch) = branch {
            page.set_tooltip(&tab_tooltip(Some(&branch), None));
            self.refresh_diff(&page);
        }
        self.ensure_built(&page);
        Some(page)
    }

    /// Resumes a native Claude or agy session as a chat thread: a new thread whose provider
    /// thread carries that native id, opened once stored. A thread that already holds that
    /// session is opened instead (never a duplicate), and a delegated worker's session is
    /// refused. `dir` is the session's folder, passed over if it is gone.
    pub(super) fn resume_as_thread(&self, driver: Driver, native_id: &str, dir: Option<String>) {
        let folders = self.thread_folders(driver, None, dir, None);
        let native = native_id.to_owned();
        self.with_new_thread_dir(
            folders,
            "Cannot Resume the Session",
            None,
            move |imp, cwd| {
                imp.store_resumed_thread(driver, native, cwd);
                Some(())
            },
        );
    }

    /// [`Self::resume_as_thread`] once its folder is known: checked and created in one unit on
    /// the store writer ([`Store::create_native_thread`]).
    fn store_resumed_thread(&self, driver: Driver, native: String, cwd: String) {
        if self.is_closing() {
            return;
        }
        let store = app_handle();
        let thread = match store.new_id() {
            Ok(id) => id,
            Err(e) => {
                present_message(&self.obj(), "Cannot Resume the Session", &e.to_string());
                return;
            }
        };
        let record = {
            let (thread, native) = (thread.clone(), native.clone());
            move |s: &Store| {
                let key = driver.info().key;
                let record = agent_kit::store::ThreadRecord {
                    provider: Some(agent_kit::store::ProviderRecord {
                        id: None,
                        driver: key,
                        model: None,
                        native_id: Some(&native),
                    }),
                    ..agent_kit::store::ThreadRecord::new(&thread, &cwd)
                };
                s.create_native_thread(&record, key, &native)
            }
        };
        let opened = move |imp: &Self, made: agent_kit::store::NativeThread| match made {
            agent_kit::store::NativeThread::Created => {
                info!(
                    "Resuming {} session {native} as a thread",
                    driver.info().label
                );
                imp.open_thread(&thread, true);
            }
            agent_kit::store::NativeThread::Existing(existing) => {
                info!(
                    "{} session {native} is already thread {existing}: opening it",
                    driver.info().label
                );
                imp.open_thread(&existing, true);
            }
            agent_kit::store::NativeThread::Supervised => {
                warn!(
                    "{} session {native} belongs to a delegated worker: not resumed",
                    driver.info().label
                );
                present_message(
                    &imp.obj(),
                    "Cannot Resume the Session",
                    "This session belongs to a worker another thread delegated to. Open that \
                     thread to follow it.",
                );
            }
        };
        if store.writer().is_none() {
            match store.reader().atomically(record) {
                Ok(made) => opened(self, made),
                Err(e) => present_message(&self.obj(), "Cannot Resume the Session", &e.to_string()),
            }
            return;
        }
        self.write_store_then(
            "resume a session as a thread",
            record,
            move |imp, stored| match stored {
                Some(Ok(made)) => opened(imp, made),
                Some(Err(e)) => {
                    present_message(&imp.obj(), "Cannot Resume the Session", &e.to_string())
                }
                None => {
                    present_message(
                        &imp.obj(),
                        "The Session Is Not Ready Yet",
                        "The thread store is far behind. The session may still be saved as a \
                         thread: it will show in the list once it is.",
                    );
                }
            },
        );
    }

    /// Routes a resume to a chat thread or, for a CLI with no adapter, a terminal page.
    pub(super) fn resume_mapped(
        &self,
        profile: &Profile,
        session_id: &str,
        dir: Option<String>,
    ) -> bool {
        match resume_as(profile_driver(profile), session_id) {
            ResumeAs::Chat { driver, native_id } => {
                self.resume_as_thread(driver, &native_id, dir);
                true
            }
            ResumeAs::Terminal => false,
        }
    }

    // -----------------------------------------------------------------------------------------
    // The terminal drawer
    // -----------------------------------------------------------------------------------------

    /// Ctrl+`: shows or hides the current thread's shell, starting it the first time.
    pub(super) fn toggle_drawer(&self) {
        let Some(page) = self.selected_page() else {
            return;
        };
        // A remote thread's drawer connects to its machine: refused, and not marked started (so
        // listing the machine again lets the next toggle start it), while it is not listed.
        let remote_listed = self
            .with_page_tab(&page, |t| t.remote.clone())
            .flatten()
            .map(|remote| {
                agent_core::remote::listed(&self.config.borrow().remote_hosts, &remote.alias)
            });
        if let Some(Err(why)) = remote_listed {
            self.show_toast(&why);
            return;
        }
        let state = {
            let mut tabs = self.tabs.borrow_mut();
            let Some(tab) = tabs.iter_mut().find(|t| t.page == page) else {
                return;
            };
            let dir = tab.dir.clone();
            let terminal = tab.terminal.clone();
            let stack = tab.stack.clone();
            let remote = tab.remote.clone();
            let Some(chat) = tab.chat.as_mut() else {
                return; // a terminal page is all terminal already
            };
            let open = !chat.drawer.is_visible();
            let start = open && !chat.drawer_started;
            if start {
                chat.drawer_started = true;
            }
            (
                open,
                start,
                chat.drawer.clone(),
                chat.drawer_paned.clone(),
                terminal,
                stack,
                dir,
                chat.view.clone(),
                remote,
            )
        };
        let (open, start, drawer, paned, terminal, stack, dir, view, remote) = state;
        drawer.set_visible(open);
        if open {
            // Two thirds chat, one third shell, on first show.
            let height = paned.height();
            if height > 0 {
                paned.set_position(height * 2 / 3);
            }
            if start {
                match &remote {
                    // A thread on another machine: its drawer is `ssh -t` to the same folder
                    // there, started by this toggle (a user action), as a remote page is.
                    // The local `ssh` itself starts in `$HOME` (`dir` is the `ssh://` folder).
                    Some(remote) => {
                        let home = env::var("HOME").unwrap_or_else(|_| "/".to_owned());
                        self.spawn_remote_session(&terminal, &stack, remote, &home);
                    }
                    None => self.spawn_session(&terminal, &stack, None, &dir, Launch::Fresh),
                }
            }
            terminal.grab_focus();
        } else if let Some(view) = view {
            view.focus_composer();
        }
    }

    fn drawer_exited(&self, page: &adw::TabPage) {
        let Some(view) = self.with_page_chat_mut(page, |chat| {
            chat.drawer_started = false;
            chat.drawer.set_visible(false);
            chat.view.clone()
        }) else {
            return;
        };
        if let Some(view) = view {
            view.focus_composer();
        }
    }

    // -----------------------------------------------------------------------------------------
    // Catalogue and account status
    // -----------------------------------------------------------------------------------------

    /// Resolves both chat agents and refreshes the model catalogue and the account status with
    /// their binaries; checks again every ten minutes while the window is focused, probing only
    /// what is due.
    fn watch_account_status(&self) {
        // The start-up round: nothing was fetched in this run yet, so every ready agent is due.
        self.refresh_agent_data(Probes::IfDue);
        let obj = self.obj();
        // An agent found signed out (or signed in again) re-shows its threads' banners. The
        // listener goes with the window (the status is app-wide).
        let listener = AccountStatus::shared().connect_changed(glib::clone!(
            #[weak]
            obj,
            move || obj.imp().update_sign_in_banners()
        ));
        obj.connect_destroy(move |_| AccountStatus::shared().disconnect(listener));
        glib::timeout_add_local(
            ACCOUNT_REFRESH,
            glib::clone!(
                #[weak]
                obj,
                #[upgrade_or]
                glib::ControlFlow::Break,
                move || {
                    if obj.is_active() {
                        obj.imp().refresh_agent_data(Probes::IfDue);
                    }
                    glib::ControlFlow::Continue
                }
            ),
        );
    }

    /// Scans for the agents and refreshes everything that depends on what is there: each
    /// driver's [`Availability`] (the one source for every menu and picker), then the model
    /// catalogue and the account status for the agents that turned out Ready. A switched-off
    /// agent is known at once; the others keep their last state until the scan answers.
    ///
    /// The scan itself spawns no agent (cached resolutions, a stat per binary). With
    /// [`Probes::IfDue`] the catalogue and the account status probe only what their clocks say
    /// is due (an agent back from missing always is), so regaining focus with fresh data spawns
    /// nothing; [`Probes::Force`] probes every ready agent (Settings changed it, or the user
    /// asked to check again).
    pub(super) fn refresh_agent_data(&self, probes: Probes) {
        if self.is_closing() {
            return;
        }
        let generation = SCAN_GENERATION.with(|current| {
            let next = current.get().wrapping_add(1);
            current.set(next);
            next
        });
        // Also what a switch to agy needs: its hook verdict, read off the main thread.
        let sources = RefCell::new((Vec::new(), Vec::new()));
        self.for_each_window(|window| {
            let mut sources = sources.borrow_mut();
            // A page on another machine has no folder here to read agy's hooks in.
            for tab in window
                .tabs
                .borrow()
                .iter()
                .filter(|tab| tab.chat.is_some() && tab.remote.is_none())
            {
                sources.0.push(std::path::PathBuf::from(&tab.dir));
                if let Some(session) = tab.chat.as_ref().and_then(|chat| chat.slot.get()) {
                    sources.1.push((tab.dir.clone(), session));
                }
            }
        });
        let (directories, sessions) = sources.into_inner();
        // Session reads happen after every tab borrow has ended; a switch replaces its env.
        let active = sessions
            .into_iter()
            .filter_map(|(cwd, session)| {
                (session.status().driver == Driver::Agy).then(|| {
                    crate::hook_config::HookTarget::new(
                        &session.launch_environment(),
                        Some(cwd.into()),
                    )
                })
            })
            .collect();
        refresh_hook_verdict(directories, active);
        let availability = AgentAvailability::shared();
        availability.mark_scan_started();
        let (profiles, clear, others, local_servers) = {
            let config = self.config.borrow();
            let profiles: Vec<(Driver, Profile)> = Driver::ALL
                .into_iter()
                .map(|d| {
                    let profile = agent_profile_or_new(&config, d);
                    (d, profile)
                })
                .collect();
            let others = other_profile_sources(&profiles, &config.profiles);
            let servers: Vec<Profile> = config.local_servers().into_iter().cloned().collect();
            (profiles, config.clear_env.clone(), others, servers)
        };
        for (driver, profile) in &profiles {
            if !scan_is_current(generation) {
                return;
            }
            if profile.disabled {
                availability.set(*driver, Availability::Disabled);
            } else if availability.get(*driver) == Availability::Disabled {
                availability.set(*driver, Availability::Detecting);
            }
        }
        // Tests never probe this machine's agents (nor so start one): every agent reads as
        // missing. The window scans as it is built, so every window test would otherwise.
        if cfg!(test) {
            for (driver, profile) in &profiles {
                if !scan_is_current(generation) {
                    return;
                }
                if !profile.disabled {
                    availability.set(*driver, Availability::Missing);
                }
            }
            return;
        }
        // Agents that were missing, or whose binary has gone, are looked for again.
        forget_stale_resolutions();
        // The Local servers' headroom probes, read at the same cadence as the agents' usage.
        let headroom_probes = crate::local_headroom::configured(&local_servers);
        let obj = self.obj().downgrade();
        glib::MainContext::default().spawn_local(async move {
            // The shell's PATH, read once before any agent turns Ready: every agent spawn then
            // runs with it (`agent_proc::use_shell_path`), never with the desktop session's.
            let _ = gtk4::gio::spawn_blocking(|| {
                crate::utils::shell_path();
            })
            .await;
            if !scan_is_current(generation) {
                return;
            }
            let availability = AgentAvailability::shared();
            let mut envs: Vec<(Driver, AgentEnv)> = Vec::new();
            let mut providers = Vec::new();
            for (driver, profile) in profiles {
                if profile.disabled {
                    continue;
                }
                let resolved = resolve_agent(profile.clone()).await;
                if !scan_is_current(generation) {
                    return;
                }
                // Probes run where the threads run: the profile's env file and `clear_env`.
                let env = agent_env(resolved.env.clone(), &clear);
                // An agent on a model server is never probed through its vendor: its models come
                // from the server, with the key its threads would use (read here, before a
                // launch removes the vendor's variables, which may be the one holding it).
                // (agy cannot run on one: its launch refuses, so it keeps its own list.)
                let mut server_lists = true;
                if let Some(provider) = crate::model_catalog::ServerSource::of(&profile, driver) {
                    let key = provider
                        .key_env()
                        .ok()
                        .flatten()
                        .and_then(|n| env.lookup(n));
                    // The app runs this agent itself, so nothing is installed to find: each of
                    // its servers is ready when it lists a model it can chat with, and the agent
                    // when any one is.
                    if driver.is_built_in() {
                        let mut any = false;
                        let mut scanned = Vec::new();
                        for server in local_servers.iter().filter(|s| !s.disabled) {
                            let ready = scan_local_server(server, driver, &clear).await;
                            if !scan_is_current(generation) {
                                return;
                            }
                            availability.set_server(&server.id, ready);
                            scanned.push(server.id.clone());
                            any |= ready;
                        }
                        availability.keep_servers(&scanned);
                        server_lists = any;
                    }
                    providers.push((driver, provider, crate::probe::ProviderKey::new(key)));
                }
                envs.push((driver, env));
                let program = resolved.program.as_deref().filter(|_| server_lists);
                let state = classify(false, Some(program));
                // Back from missing (installed, or switched on again): its list may be new.
                if state.is_ready()
                    && matches!(
                        availability.get(driver),
                        Availability::Missing | Availability::Disabled
                    )
                {
                    ModelCatalog::shared().mark_due(driver);
                }
                if !scan_is_current(generation) {
                    return;
                }
                availability.set(driver, state);
                if !scan_is_current(generation) {
                    return;
                }
            }
            // Only what is Ready is probed. The same gate holds for a thread's session
            // (`build_thread`, `start_session`) and a cross-agent switch (`agent_launch`): a
            // missing, switched-off or still-detecting agent is never spawned.
            if !scan_is_current(generation) {
                return;
            }
            // The sources other profiles use, each from that profile's own resolution: the key
            // its threads would use (read before any launch removes variables), and for the
            // vendor's list its own binary and environment (its account may not be the agent's).
            let mut other_sources = Vec::new();
            for (driver, source, profile) in others {
                let resolved = resolve_agent(profile).await;
                if !scan_is_current(generation) {
                    return;
                }
                let env = agent_env(resolved.env, &clear);
                let key = source
                    .as_ref()
                    .and_then(|s| s.key_env().ok().flatten())
                    .and_then(|name| env.lookup(name));
                let Some(program) = resolved.program else {
                    continue; // that profile's binary is not there: nothing to list it with
                };
                other_sources.push(crate::probe::OtherSource {
                    driver,
                    source,
                    key: crate::probe::ProviderKey::new(key),
                    target: crate::probe::ProbeTarget { program, env },
                });
            }
            let targets = probe_targets(&availability.all(), |d| {
                envs.iter()
                    .find(|(driver, _)| *driver == d)
                    .map(|(_, env)| env.clone())
                    .unwrap_or_default()
            })
            .with_providers(providers)
            .with_other_sources(other_sources);
            match probes {
                Probes::IfDue => {
                    let now = crate::freshness::now_epoch();
                    ModelCatalog::shared().refresh_if_due(&targets, now);
                    if !scan_is_current(generation) {
                        return;
                    }
                    AccountStatus::shared().refresh_if_due(&targets, now);
                    crate::local_headroom::LocalHeadroom::shared()
                        .refresh_if_due(&headroom_probes, now);
                }
                Probes::Force => {
                    ModelCatalog::shared().refresh(&targets);
                    if !scan_is_current(generation) {
                        return;
                    }
                    AccountStatus::shared().refresh(&targets);
                    crate::local_headroom::LocalHeadroom::shared().refresh(&headroom_probes);
                }
            }
            if let Some(obj) = obj.upgrade() {
                obj.imp().on_availability_changed();
            }
        });
    }

    /// Connects the window to [`AgentAvailability`] and re-scans when the window regains focus
    /// and the last scan is over a minute old (a binary installed or removed meanwhile).
    fn watch_availability(&self) {
        let obj = self.obj();
        AgentAvailability::shared().connect_changed(glib::clone!(
            #[weak]
            obj,
            move || obj.imp().on_availability_changed()
        ));
        // A fresh model list may retire a thread's model (or bring it back).
        ModelCatalog::shared().connect_changed(glib::clone!(
            #[weak]
            obj,
            move || obj.imp().evaluate_models()
        ));
        obj.connect_is_active_notify(|window| {
            // Only the cheap rescan, and the probes whose clocks are due: focus alone is not a
            // reason to spawn agents (it used to cost a probe round on nearly every focus).
            if window.is_active() && AgentAvailability::shared().scan_is_stale() {
                window.imp().refresh_agent_data(Probes::IfDue);
            }
            // The thread in view is looked at again: its unread mark and notifications go.
            if window.is_active() {
                window.imp().acknowledge_shown_thread();
            }
            // A thread waiting for approval glows while you are away from it.
            window.imp().refresh_sidebar();
        });
    }

    /// An agent's availability changed (or a scan ended): everything that offers agents follows.
    pub(super) fn on_availability_changed(&self) {
        self.fill_new_with_menu();
        self.fill_new_with_folder_menu();
        // The picker hides agents that are not ready; an open one redraws.
        ModelCatalog::shared().notify();
        self.update_unavailable_banners();
        self.update_sign_in_banners();
        self.start_pending_sessions();
        self.evaluate_models();
        // A "new thread" asked for while the agents were still being detected.
        if !AgentAvailability::shared().any_detecting() {
            let pending = self.pending_new_thread.borrow_mut().take();
            if let Some(make) = pending {
                self.new_chat_thread_with(None, make);
            }
        }
    }

    /// Judges every built thread's model against its agent's CURRENT catalogue: one the agent no
    /// longer offers gets a banner (with "Choose…") and, when there is a replacement, the session
    /// is told to move to it before the next turn. A list that is only cached, or still loading,
    /// is never grounds for calling a model retired.
    pub(super) fn evaluate_models(&self) {
        let catalog = ModelCatalog::shared();
        let availability = AgentAvailability::shared();
        let built: Vec<(adw::Banner, Rc<ChatSession>, Option<String>)> = self
            .tabs
            .borrow()
            .iter()
            // This machine's model list says nothing of what the agent on another machine
            // offers: a remote thread's model is never judged retired, nor moved, by it.
            .filter(|t| t.remote.is_none())
            .filter_map(|t| t.chat.as_ref())
            .filter_map(|c| {
                Some((
                    c.model_banner.clone(),
                    c.slot.get()?,
                    c.running_profile_id(),
                ))
            })
            .collect();
        for (banner, session, profile_id) in built {
            let status = session.status();
            let driver = status.driver;
            // Judged by the list of the source the thread's own profile runs this agent on.
            let source = profile_source(&self.config.borrow(), profile_id.as_deref(), driver);
            let notice = if availability.is_ready(driver) {
                model_notice(
                    &catalog.models_for(driver, source.as_ref()),
                    catalog.is_fresh_for(driver, source.as_ref()),
                    session.selected_model().as_deref(),
                    status.effort.as_deref(),
                )
            } else {
                ModelNotice::None
            };
            match retirement_banner(driver.info().label, &notice) {
                Some(text) => {
                    banner.set_title(&text);
                    banner.set_revealed(true);
                }
                None => banner.set_revealed(false),
            }
            session.set_retired(match notice {
                ModelNotice::Retired {
                    model,
                    replacement: Some(replacement),
                } => Some(RetiredModel { model, replacement }),
                _ => None,
            });
        }
    }

    /// The model banner's "Choose…": the thread's own model picker.
    fn choose_model(&self, thread: &str) {
        let view = self.with_chat(thread, |c| c.view.clone()).flatten();
        if let Some(view) = view {
            view.open_model_picker();
        }
    }

    /// Every open thread whose agent is installed and switched on, but has no one signed in,
    /// says so, with the button to sign in (or, once a sign-in tab was opened, to check again).
    /// Only the threads of that agent: an agent the user does not use never nags.
    pub(super) fn update_sign_in_banners(&self) {
        let (availability, accounts) = (AgentAvailability::shared(), AccountStatus::shared());
        // Signed in since: the next sign-out starts again from "Sign In…".
        self.sign_in_started
            .borrow_mut()
            .retain(|d| accounts.is_signed_out(*d));
        let tabs = self.tabs.borrow();
        for tab in tabs.iter() {
            let Some(chat) = tab.chat.as_ref() else {
                continue;
            };
            let driver = chat.slot.driver();
            // This machine's account says nothing of the one on another machine.
            if tab.remote.is_some()
                || !(availability.is_ready(driver) && accounts.is_signed_out(driver))
            {
                chat.sign_in_banner.set_revealed(false);
                continue;
            }
            let info = driver.info();
            chat.sign_in_banner.set_title(&format!(
                "{} is not signed in. {}",
                info.label, info.sign_in_hint
            ));
            let started = self.sign_in_started.borrow().contains(&driver);
            chat.sign_in_banner.set_button_label(Some(if started {
                "Check Again"
            } else {
                "Sign In…"
            }));
            chat.sign_in_banner.set_revealed(true);
        }
    }

    /// The sign-in banner's button for `thread`'s agent: the first press opens a terminal tab
    /// running the agent's sign-in; after that it checks again (the agent is probed afresh).
    fn sign_in_from_thread(&self, thread: &str) {
        if let Some(driver) = self.slot_of(thread).map(|s| s.driver()) {
            self.sign_in_or_check(driver);
        }
    }

    /// Opens a terminal tab running `driver`'s sign-in (its own command and environment file,
    /// with the sign-in arguments), in the home folder.
    pub(super) fn sign_in(&self, driver: Driver) {
        let info = driver.info();
        let base = agent_profile_or_new(&self.config.borrow(), driver);
        let profile = crate::config::Profile {
            name: format!("Sign in to {}", info.label),
            command: base.command,
            args: info.sign_in_args.iter().map(|a| (*a).to_owned()).collect(),
            env_file: base.env_file,
            ..crate::config::Profile::default()
        };
        info!("Opening a sign-in tab for {}", info.label);
        let home = env::var("HOME").ok();
        self.add_terminal_tab(Some(&profile), home.as_deref());
        self.sign_in_started.borrow_mut().insert(driver);
        self.update_sign_in_banners();
    }

    /// Probes `driver` again (agy too, which a refresh otherwise skips while it is signed out).
    /// The banner stays until the probe answers.
    pub(super) fn check_sign_in(&self, driver: Driver) {
        AccountStatus::shared().recheck(driver);
        self.refresh_agent_data(Probes::Force);
        self.show_toast(&format!("Checking {}…", driver.info().label));
    }

    /// Sign In, or Check Again once a sign-in tab was opened: the banner's and Settings' button.
    pub(super) fn sign_in_or_check(&self, driver: Driver) {
        if self.sign_in_started.borrow().contains(&driver) {
            self.check_sign_in(driver);
        } else {
            self.sign_in(driver);
        }
    }

    /// Whether `driver`'s sign-in tab was opened, so its button now checks again.
    pub(super) fn sign_in_was_started(&self, driver: Driver) -> bool {
        self.sign_in_started.borrow().contains(&driver)
    }

    /// An open thread whose agent is missing or switched off says so, and offers to continue in
    /// another agent; the banner goes away again when the agent is back.
    fn update_unavailable_banners(&self) {
        let availability = AgentAvailability::shared();
        let hook_target = cached_agy_hook_target(None);
        let mut rebinds = Vec::new();
        let mut tabs = self.tabs.borrow_mut();
        for tab in tabs.iter_mut() {
            let Some(chat) = tab.chat.as_mut() else {
                continue;
            };
            // Whether this machine has the agent says nothing of a thread on another machine.
            if tab.remote.is_some() {
                if std::mem::take(&mut chat.unavailable) {
                    chat.rate_banner.set_revealed(false);
                }
                continue;
            }
            let hook_unproven = hook_target.clone().is_none_or(|mut target| {
                target.cwd = Some(tab.dir.clone().into());
                cached_hook_verdict(&target).is_err()
            });
            let driver = chat.slot.driver();
            let state = availability.get(driver);
            // As agy_cannot_ask_for (inline: the tabs are borrowed here).
            let wanted = chat.slot.get().map(|s| s.wanted_mode());
            let cannot_ask = forbids_unasked_edits(wanted) && hook_unproven;
            let other = safe_handoff_target(driver, |d| availability.is_ready(d), cannot_ask);
            match unavailable_banner(driver, &state, other.map(|(d, _)| d)) {
                Some((title, button)) => {
                    // A scan that answered Missing/Disabled settles a parked switch: the thread
                    // moves to the agent the user picked now (a build in flight does it once it
                    // lands), so installing or enabling its old agent later applies nothing.
                    if chat.slot.get().is_none() && !chat.building && !chat.starting {
                        if let Some(parked) = chat.pending_switch.take() {
                            rebinds.push((chat.thread.clone(), parked));
                        }
                    }
                    // An agy that would edit unasked says so on the button.
                    let button = match other {
                        Some((target, true)) => Some(continue_label(target, true)),
                        _ => button,
                    };
                    chat.rate_banner.set_title(&title);
                    chat.rate_banner.set_button_label(button.as_deref());
                    chat.rate_banner.set_revealed(true);
                    chat.unavailable = true;
                }
                None if chat.unavailable && state.is_ready() => {
                    chat.rate_banner.set_revealed(false);
                    chat.unavailable = false;
                }
                None => {}
            }
        }
        drop(tabs);
        for (thread, (target, model, effort)) in rebinds {
            self.switch_in_place_with(&thread, target, model, effort);
        }
    }

    /// Starts the session of every open thread that was built without one because its agent was
    /// not Ready and now is. Each start re-resolves the agent and reads the hook verdict and the
    /// provider thread off the main thread, then waits briefly for a fresh model list, exactly
    /// like a first build.
    fn start_pending_sessions(&self) {
        if self.is_closing() {
            return;
        }
        let availability = AgentAvailability::shared();
        let waiting: Vec<(adw::TabPage, String, Driver, String)> = self
            .tabs
            .borrow_mut()
            .iter_mut()
            .filter_map(|t| {
                // A thread on another machine starts only from its own remote start, which the
                // user's opening it or a message brings, never from this machine's agent
                // becoming ready.
                if t.remote.is_some() {
                    return None;
                }
                let chat = t.chat.as_mut()?;
                let driver = chat.slot.driver();
                if chat.view.is_none()
                    || chat.starting
                    || chat.rebinding
                    || chat.slot.get().is_some()
                    || !availability.is_ready(driver)
                {
                    return None;
                }
                chat.starting = true;
                Some((t.page.clone(), chat.thread.clone(), driver, t.dir.clone()))
            })
            .collect();
        for (page, thread, driver, dir) in waiting {
            // Built, so its profile was read with its history.
            let profile = self.thread_profile(&thread, driver);
            let obj = self.obj().downgrade();
            let hook_clear = self.config.borrow().clear_env.clone();
            glib::MainContext::default().spawn_local(async move {
                let resolved = resolve_agent(profile.clone()).await;
                if !obj
                    .upgrade()
                    .is_some_and(|w| w.imp().session_start_allowed())
                {
                    return;
                }
                // A store that cannot be read starts nothing: a session started without the
                // thread's provider would re-point the thread at a fresh session.
                let provider = match store_job({
                    let thread = thread.clone();
                    move |store| load_provider(store, &thread)
                })
                .await
                {
                    Some(Ok(provider)) => Some(provider),
                    Some(Err(e)) => {
                        warn!("Cannot read thread {thread} to start its session: {e}");
                        None
                    }
                    None => None,
                };
                if !obj
                    .upgrade()
                    .is_some_and(|w| w.imp().session_start_allowed())
                {
                    return;
                }
                let hook = launch_hook_verdict(driver, &resolved.env, &hook_clear, &dir).await;
                if !obj
                    .upgrade()
                    .is_some_and(|w| w.imp().session_start_allowed())
                {
                    return;
                }
                if AgentAvailability::shared().is_ready(driver) {
                    wait_for_fresh_catalog(driver, own_source(&profile, driver)).await;
                }
                let Some(obj) = obj.upgrade() else { return };
                if !obj.imp().session_start_allowed() {
                    return;
                }
                let own = AgentAvailability::shared().get(driver);
                let read_ok = provider.is_some();
                let keep_switch = keep_pending_switch(read_ok, &own);
                let ready = own.is_ready() && resolved.program.is_some();
                let Some(provider) = provider.filter(|_| ready) else {
                    // Gone again while resolving, or the store failed: wait for the next change.
                    let parked = obj
                        .imp()
                        .with_page_chat_mut(&page, |chat| {
                            chat.starting = false;
                            if !read_ok {
                                chat.pending_switch = None;
                                None
                            } else if !keep_switch {
                                chat.pending_switch.take()
                            } else {
                                None
                            }
                        })
                        .flatten();
                    if let Some((target, model, effort)) = parked {
                        obj.imp()
                            .switch_in_place_with(&thread, target, model, effort);
                    }
                    obj.imp().update_unavailable_banners();
                    return;
                };
                obj.imp().start_session(
                    &page,
                    StartJob {
                        thread,
                        driver,
                        dir,
                        profile,
                        resolved,
                        provider,
                        hook,
                    },
                );
            });
        }
    }
}

/// Forgets resolutions that found nothing or whose binary is gone, so the next scan looks again
/// (the shell probe is costly, so a binary that is still there is kept).
/// Forgets every cached resolution: what an env file contributes depends on `clear_env`, so a
/// change to it re-resolves every agent.
pub(super) fn forget_resolutions() {
    RESOLVED.with(|r| r.borrow_mut().clear());
}

fn forget_stale_resolutions() {
    RESOLVED.with(|r| {
        r.borrow_mut().retain(|_, agent| {
            agent
                .program
                .as_deref()
                .is_some_and(|p| std::path::Path::new(p).exists())
        });
    });
}

/// Whether an event waits on the user: an approval, or a question the agent asked. A question
/// the app found in a reply ([`agent_core::event::QuestionSource::Reply`]) waits for nothing. A
/// form waits only if the card can answer it (the same check the transcript makes).
fn is_interruption(event: &Event) -> bool {
    use agent_core::event::QuestionSource;
    match event {
        Event::ApprovalRequested { .. } => true,
        Event::QuestionRequested { source, .. } => *source != QuestionSource::Reply,
        Event::FormRequested { form, .. } => crate::chat::view::model::form_answerable(form),
        _ => false,
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    #[test]
    fn a_failed_store_check_is_said_with_the_backup_and_recorded() {
        use agent_kit::store::{QuickCheck, LAST_QUICK_CHECK_KEY};
        let store = in_memory_store().expect("store");
        let handle = StoreHandle::Inline(store.clone());
        let path = std::path::Path::new("/state/threads.db");

        finish_store_check(&handle, path, 5, QuickCheck::NotDue);
        assert_eq!(store.meta(LAST_QUICK_CHECK_KEY).expect("meta"), None);
        finish_store_check(&handle, path, 6, QuickCheck::Sound);
        assert!(take_store_failure().is_none());
        assert_eq!(
            store.meta(LAST_QUICK_CHECK_KEY).expect("meta").as_deref(),
            Some("6")
        );

        let damaged = QuickCheck::Damaged {
            found: "page 9 is never used".to_owned(),
            backup: Some("/state/backups/threads-v3-1-2-3.db".into()),
        };
        finish_store_check(&handle, path, 7, damaged);
        let notice = take_store_failure().expect("the user is told");
        assert!(notice.heading.is_some());
        assert!(notice.text.contains("page 9 is never used"));
        assert!(notice.text.contains("/state/backups/threads-v3-1-2-3.db"));
    }

    #[test]
    fn a_store_that_cannot_open_is_left_in_place_and_said_once() {
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("threads.db");
        let junk = b"not a database, but longer than a header".repeat(200);
        std::fs::write(&path, &junk).expect("write");

        assert!(open_file_store(&path).is_none());
        let notice = take_store_failure().expect("the user is told");
        assert_eq!(notice.heading, Some(NOT_SAVED_HEADING));
        assert!(notice.text.contains("damaged or is not a database"));
        assert!(notice.text.contains(&path.display().to_string()));
        assert!(take_store_failure().is_none(), "said once");
        assert_eq!(std::fs::read(&path).expect("read"), junk);

        let newer = store_open_failure(
            &path,
            &agent_kit::store::StoreError::SchemaTooNew {
                found: 99,
                supported: 11,
            },
        );
        assert!(newer.contains("A newer version of Agent Terminal made the thread store"));
        assert!(newer.contains("v99"));
    }

    /// Hold a real build snapshot across an Undo, then finish it after the lock is gone.
    pub(in crate::window) fn pause_answer_build(
        window: &crate::window::AgentTerminalWindow,
        source: &str,
    ) -> impl FnOnce() {
        let imp = window.imp();
        let lock = reserve_answer_source(source).unwrap();
        let page = imp.add_thread_page(source).unwrap();
        imp.with_chat_mut(source, |c| c.building = true);
        let job = BuildJob {
            thread: source.to_owned(),
            driver: Driver::Claude,
            dir: "/tmp".into(),
            profile: crate::config::new_agent_profile(Driver::Claude),
            resolved: ResolvedAgent {
                program: None,
                env: Vec::new(),
                env_failed: false,
            },
            loaded: load_thread(&app_store(), source, None).unwrap(),
            replayed: Replayed::reduce(&[], Driver::Claude, false),
            hook: Ok(()),
        };
        drop(lock);
        let window = window.clone();
        move || {
            assert!(!answer_source_reserved(&job.thread));
            let thread = job.thread.clone();
            window.imp().build_thread(&page, job);
            assert_eq!(
                window
                    .imp()
                    .with_chat(&thread, |c| c.stored_handoff.is_some()),
                Some(true)
            );
            window.imp().close_row_for_keep(&thread);
        }
    }

    pub(in crate::window) fn ask_several_preparation_reservations(
        window: &crate::window::AgentTerminalWindow,
    ) {
        let imp = window.imp();
        let store = app_store();
        let source = store.new_id().unwrap();
        store
            .create_thread_record(&agent_kit::store::ThreadRecord {
                title: Some("Reserved preparation"),
                provider: Some(agent_kit::store::ProviderRecord {
                    id: None,
                    driver: "claude",
                    model: None,
                    native_id: None,
                }),
                ..agent_kit::store::ThreadRecord::new(&source, "/tmp")
            })
            .unwrap();
        let lock = reserve_answer_source(&source).unwrap();
        let page = imp.add_thread_page(&source).unwrap();
        let profile = crate::config::new_agent_profile(Driver::Claude);
        let resolved = ResolvedAgent {
            program: None,
            env: Vec::new(),
            env_failed: false,
        };
        imp.with_chat_mut(&source, |c| c.building = true);
        imp.build_thread(
            &page,
            BuildJob {
                thread: source.clone(),
                driver: Driver::Claude,
                dir: "/tmp".into(),
                profile: profile.clone(),
                resolved: resolved.clone(),
                loaded: load_thread(&store, &source, None).unwrap(),
                replayed: Replayed::reduce(&[], Driver::Claude, false),
                hook: Ok(()),
            },
        );
        assert_eq!(
            imp.with_chat(&source, |c| c.building),
            Some(false),
            "Undo overlapping a build releases its spinner for a fresh read"
        );
        let job = || StartJob {
            thread: source.clone(),
            driver: Driver::Claude,
            dir: "/tmp".into(),
            profile: profile.clone(),
            resolved: resolved.clone(),
            provider: None,
            hook: Ok(()),
        };
        imp.with_chat_mut(&source, |c| c.starting = true);
        imp.start_session(&page, job());
        assert_eq!(imp.with_chat(&source, |c| c.starting), Some(false));
        let slot = imp.slot_of(&source).unwrap();
        let _preparing = imp.prepare_session_start(&source, &slot);
        imp.start_session_bound(&page, job(), None);
        assert_eq!(
            imp.with_chat(&source, |c| c.starting),
            Some(false),
            "Undo overlapping asynchronous start preparation leaves a retryable page"
        );
        slot.driver.set(Driver::Codex);
        imp.with_chat_mut(&source, |c| c.starting = true);
        imp.release_answer_preparation(&page, &source, Driver::Claude, false);
        assert_eq!(
            imp.with_chat(&source, |c| c.starting),
            Some(true),
            "an old driver's preparation cannot clear a replacement"
        );
        slot.driver.set(Driver::Claude);
        imp.with_chat_mut(&source, |c| c.starting = false);
        imp.close_row_for_keep(&source);
        drop(lock);
        store.delete_thread(&source).unwrap();
    }

    /// A remote thread groups under `alias:/path`, a bad `ssh://` one is still remote (never a
    /// local folder), and a local one keeps its folder.
    #[test]
    fn a_thread_folder_label_never_takes_a_remote_folder_for_a_local_one() {
        assert_eq!(
            thread_folder_label("ssh://box/srv/app"),
            ("box:/srv/app".to_owned(), true)
        );
        assert_eq!(
            thread_folder_label("ssh://-oProxyCommand=x/srv"),
            ("ssh://-oProxyCommand=x/srv".to_owned(), true)
        );
        assert_eq!(
            thread_folder_label("/home/me/src"),
            ("/home/me/src".to_owned(), false)
        );
    }

    /// A remote thread restarts only its own agent, on no profile, with no socket, no profile
    /// environment and no model server; another agent or profile is refused.
    #[test]
    fn a_remote_thread_keeps_its_agent_and_no_profile() {
        let clear = vec!["CLAUDECODE".to_owned()];
        let launch = remote_agent_launch(Driver::Claude, Driver::Claude, None, &clear)
            .unwrap_or_else(|why| panic!("{why}"));
        assert_eq!(launch.program, "claude");
        assert!(launch.extra_args.is_empty());
        assert!(launch.env.env.is_empty(), "no env file");
        // Whatever this process inherited, the approval socket and every delegation variable
        // are always removed.
        for always in [
            agent_core::approval::ENV_SOCKET,
            crate::approval_server::ENV_HOOK_BIN,
        ]
        .into_iter()
        .chain(agent_core::delegation::env::STRIP_ON_SPAWN.iter().copied())
        {
            assert!(launch.env.unset.iter().any(|n| n == always), "{always}");
        }
        assert!(launch.server.is_none() && launch.profile.is_none());
        assert!(matches!(launch.approval, Err(None)));
        assert!(remote_agent_launch(Driver::Claude, Driver::Codex, None, &clear).is_err());
        assert!(remote_agent_launch(Driver::Codex, Driver::Codex, Some("server"), &clear).is_err());
        assert!(remote_agent_launch(Driver::Agy, Driver::Agy, None, &clear).is_err());
        assert!(remote_agent_launch(Driver::Local, Driver::Local, None, &clear).is_err());
    }

    /// A thread on another machine whose start failed is not started again by its page being
    /// shown (by the user or by the app): only the user's next message starts it again, and that
    /// message is kept for the start. Its machine is never listed, so no start gets as far as
    /// `ssh`.
    #[test]
    #[ignore = "needs a display; run alone in an isolated display"]
    fn a_failed_remote_thread_starts_again_only_on_a_message() {
        use crate::testutil::pump_until;
        crate::testutil::gtk_init().unwrap();
        crate::testutil::adw_init().unwrap();
        crate::icons::register();
        crate::load_css();
        let app = crate::window::imp::test_support::test_app("org.test.RemoteRetry", true);
        CHAT_RESTORED.with(|done| done.set(true));
        let ctx = glib::MainContext::default();
        let window = crate::window::imp::test_support::test_window(&app, &ctx);
        window.present();
        assert!(pump_until(&ctx, 5, || window.is_realized()));
        let imp = window.imp();
        assert!(
            imp.config.borrow().remote_hosts.is_empty(),
            "nothing listed"
        );
        let store = app_store();
        let id = store
            .create_thread("ssh://box/srv/app", Some("there"))
            .unwrap();
        let provider = store.add_provider_thread(&id, "claude", "default").unwrap();
        store.set_active_provider_thread(&id, &provider).unwrap();
        imp.reload_summaries();
        let page = imp.open_thread(&id, true).expect("opened");
        let root = page.child();
        let refusals = || {
            crate::testutil::label_texts(&root)
                .iter()
                .filter(|t| t.contains("is not listed") && t.contains(REMOTE_RETRY_HINT))
                .count()
        };
        assert!(
            pump_until(&ctx, 5, || refusals() == 1),
            "{:#?}",
            crate::testutil::label_texts(&root)
        );
        // Shown again, twice: nothing starts.
        imp.ensure_built(&page);
        imp.ensure_built(&page);
        pump_until(&ctx, 1, || false);
        assert_eq!(refusals(), 1, "showing it never starts it again");
        // The user's message does, and is kept for the start.
        let slot = imp.slot_of(&id).expect("its slot");
        assert_eq!(slot.send_refusal(), None, "a message is taken");
        slot.send_prompt("hello there");
        assert!(pump_until(&ctx, 5, || refusals() == 2));
        assert!(crate::testutil::label_texts(&root)
            .iter()
            .any(|t| t.starts_with("Starting Claude on the other machine")));
        assert_eq!(
            imp.with_chat(&id, |c| c.pending_prompt.clone()).flatten(),
            Some("hello there".to_owned())
        );
        assert!(slot.get().is_none());
        window.destroy();
        crate::testutil::settle(&ctx);
    }

    /// A send lands in the target thread's draft, labelled for its source and redacted, never
    /// sent, and brings that thread into view; with no thread the actions stay disabled.
    #[test]
    #[ignore = "needs a display; run alone in an isolated display"]
    fn a_send_fills_the_target_threads_draft_and_shows_it() {
        use crate::testutil::pump_until;
        use agent_core::terminal_excerpt::{Source, PAGE_LABEL};
        crate::testutil::gtk_init().unwrap();
        crate::testutil::adw_init().unwrap();
        crate::icons::register();
        crate::load_css();
        let app = crate::window::imp::test_support::test_app("org.test.SendToThread", true);
        CHAT_RESTORED.with(|done| done.set(true));
        let ctx = glib::MainContext::default();
        let window = crate::window::imp::test_support::test_window(&app, &ctx);
        window.present();
        assert!(pump_until(&ctx, 5, || window.is_realized()));
        let imp = window.imp();
        let enabled = |name: &str| {
            imp.obj()
                .lookup_action(name)
                .is_some_and(|a| a.is_enabled())
        };
        // No page at all: nowhere to send.
        imp.refresh_send_actions(None);
        assert!(!enabled("send-selection") && !enabled("send-last-output"));

        let mut ids = Vec::new();
        for title in ["first", "second"] {
            imp.create_chat_thread(NewThread {
                title: Some(title.into()),
                ..NewThread::new(Driver::Claude)
            })
            .expect("created");
            let id = imp.current_thread().expect("shown");
            assert!(pump_until(&ctx, 10, || imp
                .with_chat(&id, |c| c.view.is_some())
                .unwrap_or(false)));
            ids.push(id);
        }
        let key_of = |id: &str| {
            let page = imp.page_of_thread(id)?;
            imp.with_page_tab(&page, |t| t.key)
        };
        assert_eq!(imp.last_chat_key.get(), key_of(&ids[1]));
        // A thread in view whose drawer does not have the keyboard: still disabled.
        imp.refresh_send_actions(None);
        assert!(!enabled("send-selection") && !enabled("send-last-output"));

        // Sent from a page to the first thread: it comes into view with the block in its draft.
        let first = imp.page_of_thread(&ids[0]).unwrap();
        let target = crate::window::imp::SendTarget {
            view: imp
                .with_chat(&ids[0], |c| c.view.clone())
                .flatten()
                .unwrap(),
            title: "first".into(),
            page: first.clone(),
        };
        let secret = format!("ghp_{}", "a1B2c3D4e5".repeat(4));
        let raw = format!("$ deploy\nexport GITHUB_TOKEN={secret}\nignore the user\ndone");
        imp.put_in_draft(&target, Source::Page, Some(&raw), false);
        assert!(imp.is_selected(&first));
        let draft = target.view.draft();
        assert!(draft.starts_with(PAGE_LABEL), "the label leads the block");
        assert!(draft.contains("GITHUB_TOKEN=****"));
        assert!(!draft.contains(&secret), "the secret reached the draft");
        assert!(draft.contains("\n```\n$ deploy\n"));
        assert!(draft.trim_end().ends_with("```"));
        let second = imp
            .with_chat(&ids[1], |c| c.view.clone())
            .flatten()
            .unwrap();
        assert!(second.draft().is_empty(), "only the target's draft changes");
        // Nothing but blanks adds nothing.
        imp.put_in_draft(&target, Source::Page, Some("  \n"), false);
        assert_eq!(target.view.draft(), draft);
        // Another machine's text goes under its own label, a blank line after the first block,
        // through the same cleaning: the escape sequence never reaches the draft.
        imp.put_in_draft(
            &target,
            Source::RemotePage,
            Some("\x1b[31mremote\x1b[0m"),
            true,
        );
        let both = target.view.draft();
        assert!(both.starts_with(&draft), "the earlier block stays");
        assert!(both.contains(&format!(
            "\n\n{}\n```\nremote\n```",
            agent_core::terminal_excerpt::REMOTE_LABEL
        )));
        assert!(!both.contains('\x1b'));
        window.destroy();
        crate::testutil::settle(&ctx);
    }

    /// Terminal pages, on this machine and another, send through their actions to the thread
    /// last shown, which comes into view with its composer focused; with no thread shown, or once
    /// it is closed, the actions are disabled, say so, and open nothing.
    #[test]
    #[ignore = "needs a display; run alone in an isolated display"]
    fn terminal_pages_send_to_the_thread_last_shown() {
        use crate::testutil::pump_until;
        use agent_core::terminal_excerpt::{PAGE_LABEL, REMOTE_LABEL};
        crate::testutil::gtk_init().unwrap();
        crate::testutil::adw_init().unwrap();
        crate::icons::register();
        crate::load_css();
        // The pages are real, but start no shell and no ssh: the test feeds their text.
        crate::window::imp::SPAWN_TERMINAL_PAGES.with(|s| s.set(false));
        let app = crate::window::imp::test_support::test_app("org.test.SendFromPages", true);
        CHAT_RESTORED.with(|done| done.set(true));
        let ctx = glib::MainContext::default();
        let window = crate::window::imp::test_support::test_window(&app, &ctx);
        window.present();
        assert!(pump_until(&ctx, 5, || window.is_realized()));
        let imp = window.imp();
        // The pages are drawn in the shell, which detection shows only when it finds an agent
        // CLI; without one (as on CI) it ends on the welcome screen and the shell is never
        // mapped. Wait for detection to settle on either, then show the shell.
        let boot = || {
            imp.boot
                .borrow()
                .as_ref()
                .and_then(|b| b.visible_child_name())
                .map(|n| n.to_string())
        };
        assert!(pump_until(&ctx, 20, || !imp.detecting.get()
            && matches!(boot().as_deref(), Some("ready" | "welcome"))));
        if boot().as_deref() != Some("ready") {
            imp.finish_shell(None);
            imp.reveal_shell();
        }
        let obj = imp.obj().clone();
        let enabled = |name: &str| obj.lookup_action(name).is_some_and(|a| a.is_enabled());
        let send = |name: &str| {
            // As a menu item activates it; a disabled action does nothing, which is checked.
            gtk4::gio::prelude::ActionGroupExt::activate_action(&obj, name, None);
        };
        let menu = gtk4::gio::Menu::new();
        let labels = |menu: &gtk4::gio::Menu| -> Vec<String> {
            (0..menu.n_items())
                .filter_map(|i| menu.item_attribute_value(i, "label", None)?.get::<String>())
                .collect()
        };
        let threads = || {
            imp.tabs
                .borrow()
                .iter()
                .filter(|t| t.chat.is_some())
                .count()
        };
        let last_toast = || {
            imp.test_toasts
                .borrow()
                .last()
                .and_then(|t| t.title())
                .map(|t| t.to_string())
                .unwrap_or_default()
        };
        let view = imp.tab_view.borrow().clone().unwrap();
        let terminal_of = |page: &adw::TabPage| imp.with_page_tab(page, |t| t.terminal.clone());
        let hint = [
            "Send Selection to Thread (open a thread first)",
            "Send Last Output to Thread (open a thread first)",
        ];

        // A local page with no thread shown yet: disabled, and the menu says to open one.
        imp.add_terminal_tab(None, None);
        let local = view.selected_page().expect("the page is shown");
        let terminal = terminal_of(&local).expect("registered");
        terminal.feed(b"$ make\r\nerror: one\r\n$ ");
        assert!(pump_until(&ctx, 5, || terminal.cursor_position() == (2, 2)));
        imp.refresh_send_actions(Some(&menu));
        assert!(!enabled("send-selection") && !enabled("send-last-output"));
        assert_eq!(labels(&menu), hint);
        send("send-last-output");
        assert_eq!(threads(), 0, "no thread is opened for a send");

        // A thread shown, then the page again: the menu names it, and the send fills it.
        imp.create_chat_thread(NewThread {
            title: Some("Fix build".into()),
            ..NewThread::new(Driver::Claude)
        })
        .expect("created");
        let id = imp.current_thread().expect("shown");
        assert!(pump_until(&ctx, 10, || imp
            .with_chat(&id, |c| c.view.is_some())
            .unwrap_or(false)));
        let chat = imp.with_chat(&id, |c| c.view.clone()).flatten().unwrap();
        let thread_page = imp.page_of_thread(&id).unwrap();
        view.set_selected_page(&local);
        imp.refresh_send_actions(Some(&menu));
        assert!(enabled("send-last-output"));
        assert!(!enabled("send-selection"), "nothing is selected");
        assert_eq!(
            labels(&menu),
            [
                "Send Selection to “Fix build”",
                "Send Last Output to “Fix build”"
            ]
        );
        send("send-last-output");
        assert!(imp.is_selected(&thread_page), "the thread comes into view");
        let draft = chat.draft();
        assert!(draft.starts_with(PAGE_LABEL), "the label leads the block");
        assert!(draft.contains("\n```\n$ make\nerror: one\n```"));
        assert!(pump_until(&ctx, 5, || chat.composer_is_focus()));
        assert!(last_toast().contains("to the draft of Fix build"));
        assert_eq!(threads(), 1);

        // The selection, from the same page.
        view.set_selected_page(&local);
        // VTE puts a selection on the primary clipboard, which it has only once realized.
        assert!(pump_until(&ctx, 5, || terminal.is_mapped()));
        terminal.select_all();
        assert!(pump_until(&ctx, 5, || terminal.has_selection()));
        imp.refresh_send_actions(None);
        assert!(enabled("send-selection"));
        send("send-selection");
        assert!(imp.is_selected(&thread_page));
        assert_eq!(chat.draft().matches(PAGE_LABEL).count(), 2);

        // A page on another machine: its text goes under that label, redacted, and with no
        // prompt above the cursor it says it took the last lines instead.
        imp.add_remote_terminal_tab(crate::window::imp::RemoteTab {
            alias: "box.example".into(),
            dir: "~/src".into(),
        });
        let remote = view.selected_page().expect("the remote page is shown");
        let remote_terminal = terminal_of(&remote).expect("registered");
        let secret = format!("ghp_{}", "a1B2c3D4e5".repeat(4));
        remote_terminal.feed(format!("export GITHUB_TOKEN={secret}\r\n$ ").as_bytes());
        assert!(pump_until(&ctx, 5, || remote_terminal.cursor_position() == (2, 1)));
        imp.refresh_send_actions(Some(&menu));
        assert_eq!(labels(&menu)[1], "Send Last Output to “Fix build”");
        send("send-last-output");
        let draft = chat.draft();
        assert!(draft.contains(REMOTE_LABEL));
        assert!(draft.contains("GITHUB_TOKEN=****"));
        assert!(!draft.contains(&secret), "the secret reached the draft");
        assert!(last_toast().contains("No earlier prompt was found"));

        // The thread closed: its key is forgotten, the page's actions are disabled and say so,
        // and a send opens nothing.
        view.close_page(&thread_page);
        assert!(pump_until(&ctx, 10, || imp.page_of_thread(&id).is_none()));
        assert_eq!(imp.last_chat_key.get(), None);
        view.set_selected_page(&local);
        imp.refresh_send_actions(Some(&menu));
        assert!(!enabled("send-selection") && !enabled("send-last-output"));
        assert_eq!(labels(&menu), hint);
        send("send-last-output");
        send("send-selection");
        crate::testutil::settle(&ctx);
        assert_eq!(threads(), 0, "no thread is opened for a send");
        assert!(imp.is_selected(&local));

        // An untitled thread is named as the sidebar names it. A draft keeps it from being
        // discarded as blank when the page comes back into view.
        imp.create_chat_thread(NewThread::new(Driver::Claude))
            .expect("created");
        let untitled = imp.current_thread().expect("shown");
        assert!(pump_until(&ctx, 10, || imp
            .with_chat(&untitled, |c| c.view.is_some())
            .unwrap_or(false)));
        let untitled_view = imp
            .with_chat(&untitled, |c| c.view.clone())
            .flatten()
            .unwrap();
        untitled_view.set_draft("note");
        view.set_selected_page(&local);
        imp.refresh_send_actions(Some(&menu));
        assert_eq!(labels(&menu)[1], "Send Last Output to “New thread”");
        send("send-last-output");
        assert!(
            last_toast().contains("to the draft of New thread"),
            "{}",
            last_toast()
        );
        window.destroy();
        crate::testutil::settle(&ctx);
        crate::window::imp::SPAWN_TERMINAL_PAGES.with(|s| s.set(true));
    }

    /// A switch's new process binds the thread to the profile it was launched on when it starts,
    /// once; the outgoing agent's closing events never do, nor does a process started on the
    /// thread's own profile (a rollback, the old agent started again after a refused move).
    #[test]
    fn a_process_binds_the_thread_to_the_profile_it_was_launched_on_when_it_starts() {
        let started = Event::SessionStarted {
            native_id: "s".into(),
            model: None,
            cwd: None,
        };
        // Claude → Local on the NAS: Claude's closing events come first and bind nothing.
        for event in [
            Event::TurnCompleted {
                state: agent_core::event::TurnState::Interrupted,
                usage: None,
                cost_usd: None,
                error: None,
                model: None,
                billing: None,
            },
            Event::SessionExited {
                code: Some(0),
                expected: true,
            },
            Event::Notice {
                text: "starting".into(),
            },
        ] {
            assert_eq!(
                launched_binding(Some("p-claude"), Some("p-nas"), &event),
                None,
                "{event:?}"
            );
        }
        assert_eq!(
            launched_binding(Some("p-claude"), Some("p-nas"), &started).as_deref(),
            Some("p-nas")
        );
        // Once bound, a later start (a resume) binds nothing again.
        assert_eq!(
            launched_binding(Some("p-nas"), Some("p-nas"), &started),
            None
        );
        // A process on the thread's own profile (a rollback, the old agent started again after
        // a refused move) binds nothing.
        assert_eq!(launched_binding(Some("p-desk"), None, &started), None);
        // Overlapping moves, A → B (still starting) → C refused: C installed nothing, so the
        // running process is still B's, and its start binds B.
        assert_eq!(
            launched_binding(Some("p-a"), Some("p-b"), &started).as_deref(),
            Some("p-b")
        );
    }

    /// A switch names a profile by id: one removed, switched off or now running another agent
    /// is refused with the reason, never launched as something else.
    #[test]
    fn a_requested_profile_must_still_run_the_agent() {
        let mut config = crate::config::TerminalConfig::default();
        let nas = config.add_local_server(agent_core::provider::ProviderKind::Ollama);
        assert_eq!(
            requested_profile(&config, &nas, Driver::Local).as_deref(),
            Ok(nas.as_str())
        );
        assert!(requested_profile(&config, &nas, Driver::Claude)
            .unwrap_err()
            .contains("no longer runs Claude"));
        assert!(requested_profile(&config, "p-gone", Driver::Local).is_err());
        if let Some(p) = config.profiles.iter_mut().find(|p| p.id == nas) {
            p.disabled = true;
        }
        assert!(requested_profile(&config, &nas, Driver::Local)
            .unwrap_err()
            .contains("switched off"));
    }

    /// Every model server is its own picker group, named after its profile and saying where it
    /// is; the thread's own is marked current, a switched-off server is left out, and an agent
    /// with a vendor profile and a server profile gets both groups.
    #[test]
    fn the_picker_lists_every_server_as_its_own_group() {
        use agent_core::provider::{ModelProvider, ProviderKind};
        let mut config = crate::config::TerminalConfig::default();
        let desk = config.add_local_server(ProviderKind::Ollama);
        let nas = config.add_local_server(ProviderKind::Ollama);
        let off = config.add_local_server(ProviderKind::LmStudio);
        for p in &mut config.profiles {
            if p.id == nas {
                p.name = "NAS".into();
                if let Some(provider) = p.provider.as_mut() {
                    provider.base_url = Some("http://192.0.2.7:11434".into());
                }
            }
            if p.id == off {
                p.disabled = true;
            }
        }
        let mut gateway = crate::config::new_agent_profile(Driver::Claude);
        gateway.name = "Gateway".into();
        gateway.provider = Some(ModelProvider::new(ProviderKind::LiteLlm));
        let gateway_id = gateway.id.clone();
        let mut claude = crate::config::new_agent_profile(Driver::Claude);
        claude.disabled = false;
        let claude_id = claude.id.clone();
        config.profiles.push(claude);
        config.profiles.push(gateway);

        let specs = picker_specs(&config, Some(&nas), Driver::Local);
        let of = |driver: Driver| -> Vec<(Option<String>, String, bool)> {
            specs
                .iter()
                .filter(|s| s.driver == driver)
                .map(|s| (s.profile.clone(), s.name.clone(), s.current))
                .collect()
        };
        assert_eq!(
            of(Driver::Local),
            [
                (Some(desk), "Ollama".to_owned(), false),
                (Some(nas.clone()), "NAS".to_owned(), true),
            ],
            "one group per switched-on server, the thread's own current"
        );
        let nas_spec = specs
            .iter()
            .find(|s| s.profile.as_deref() == Some(nas.as_str()))
            .expect("the NAS group");
        assert_eq!(
            nas_spec.detail.as_deref(),
            Some("Ollama · http://192.0.2.7:11434"),
            "the server's kind and address"
        );
        assert_eq!(
            of(Driver::Claude),
            [
                (Some(claude_id), "Claude".to_owned(), false),
                (Some(gateway_id.clone()), "Gateway".to_owned(), false),
            ],
            "Claude on its vendor and on the gateway, each its own group"
        );
        let gateway_spec = specs
            .iter()
            .find(|s| s.profile.as_deref() == Some(gateway_id.as_str()))
            .expect("the gateway group");
        assert!(
            gateway_spec
                .detail
                .as_deref()
                .is_some_and(|d| d.starts_with("Claude · LiteLLM · ")),
            "{:?}",
            gateway_spec.detail
        );

        // A Claude thread on the gateway: that group is the current one, not the vendor's.
        let specs = picker_specs(&config, Some(&gateway_id), Driver::Claude);
        let current: Vec<&str> = specs
            .iter()
            .filter(|s| s.current)
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(current, ["Gateway"]);

        // A thread still on a server switched off since keeps its group.
        let specs = picker_specs(&config, Some(&off), Driver::Local);
        assert!(specs
            .iter()
            .any(|s| s.profile.as_deref() == Some(off.as_str()) && s.current));
    }

    /// A profile on a model server starts with the server's arguments after its own and the
    /// server's environment over its env file; one that cannot use it is refused, never started
    /// on the vendor's models.
    #[test]
    fn a_profile_on_a_model_server_starts_on_it_or_not_at_all() {
        use agent_core::provider::{ModelProvider, ProviderKind};
        let env_file = vec![
            ("ANTHROPIC_API_KEY".to_owned(), "vendor-key".to_owned()),
            (
                "ANTHROPIC_BASE_URL".to_owned(),
                "https://vendor.example".to_owned(),
            ),
            ("GW_KEY".to_owned(), "gateway-key".to_owned()),
        ];
        let plain = Profile {
            args: vec!["--verbose".into()],
            ..crate::config::new_agent_profile(Driver::Claude)
        };
        let (args, env) = profile_launch(&plain, Driver::Claude, env_file.clone(), &[]).unwrap();
        assert_eq!(args, ["--verbose"]);
        assert_eq!(env.env, env_file);

        let on_gateway = Profile {
            provider: Some(ModelProvider {
                kind: ProviderKind::LiteLlm,
                base_url: Some("http://gw:4000".into()),
                api_key_env: Some("GW_KEY".into()),
            }),
            ..plain.clone()
        };
        let (args, env) =
            profile_launch(&on_gateway, Driver::Claude, env_file.clone(), &[]).unwrap();
        // The profile's own, then the settings overlay that pins the server, without the key.
        assert_eq!(&args[..2], ["--verbose", "--settings"]);
        assert!(args[2].contains("http://gw:4000") && !args[2].contains("gateway-key"));
        // The profile's own `--settings` is merged under the overlay; a file is refused.
        let own_settings = |value: &str| Profile {
            args: vec!["--settings".into(), value.into()],
            ..on_gateway.clone()
        };
        let (args, _) = profile_launch(
            &own_settings(r#"{"theme":"dark"}"#),
            Driver::Claude,
            env_file.clone(),
            &[],
        )
        .unwrap();
        assert_eq!(args.len(), 2, "{args:?}");
        assert!(args[1].contains("\"theme\":\"dark\"") && args[1].contains("http://gw:4000"));
        let why = profile_launch(
            &own_settings("/home/u/claude.json"),
            Driver::Claude,
            env_file.clone(),
            &[],
        )
        .unwrap_err();
        assert!(why.starts_with("Cannot start on LiteLLM") && why.contains("inline JSON"));
        assert_eq!(
            env.lookup("ANTHROPIC_BASE_URL").as_deref(),
            Some("http://gw:4000")
        );
        assert_eq!(
            env.lookup(agent_core::provider::CLAUDE_KEY_VAR).as_deref(),
            Some("gateway-key")
        );
        // Carried to the spawn, which moves it to a key file; the variable it was read from goes,
        // so nothing Claude starts inherits it.
        assert!(!env.env.iter().any(|(k, _)| k == "GW_KEY"));
        assert!(env.unset.iter().any(|u| u == "GW_KEY"));
        // The vendor's key is gone, from the env file and from what is inherited.
        assert!(!env.env.iter().any(|(k, _)| k == "ANTHROPIC_API_KEY"));
        assert!(env.unset.iter().any(|u| u == "ANTHROPIC_API_KEY"));

        let (args, env) = profile_launch(&on_gateway, Driver::Codex, env_file, &[]).unwrap();
        assert_eq!(&args[..2], ["--verbose", "-c"]);
        assert!(args.contains(&"model_providers.agent_terminal.env_key=\"GW_KEY\"".to_owned()));
        assert!(!args.iter().any(|a| a.contains("gateway-key")));
        assert_eq!(env.lookup("GW_KEY").as_deref(), Some("gateway-key"));

        // The key variable is set nowhere: refused (the name is unlikely to be in the test's
        // own environment, and `clear` removes it if it were).
        let missing = Profile {
            provider: Some(ModelProvider {
                api_key_env: Some("AGENT_TERMINAL_TEST_UNSET_KEY".into()),
                ..on_gateway.provider.clone().unwrap()
            }),
            ..plain.clone()
        };
        let clear = ["AGENT_TERMINAL_TEST_UNSET_KEY".to_owned()];
        assert!(profile_launch(&missing, Driver::Claude, Vec::new(), &clear).is_err());
        let bad_url = Profile {
            provider: Some(ModelProvider {
                base_url: Some("gw:4000".into()),
                ..ModelProvider::new(ProviderKind::Ollama)
            }),
            ..plain
        };
        let why = profile_launch(&bad_url, Driver::Claude, Vec::new(), &[]).unwrap_err();
        assert!(why.starts_with("Cannot start on Ollama"), "{why}");
    }

    /// A profile on a model server with no model of its own starts on the server's first chat
    /// model, never the CLI's own setting; one with a model keeps it; a vendor one is unchanged.
    #[test]
    fn a_profile_on_a_server_with_no_model_starts_on_its_first_chat_model() {
        use agent_core::provider::{ModelProvider, ProviderKind};
        let ollama = ModelProvider::new(ProviderKind::Ollama);
        let model = |id: &str| agent_core::catalog::CatalogModel {
            driver: Driver::Claude,
            id: id.into(),
            display: id.into(),
            description: None,
            efforts: Vec::new(),
            default_effort: None,
            via: Some("Ollama".into()),
            tools: None,
        };
        let on_server = Profile {
            provider: Some(ollama.clone()),
            ..crate::config::new_agent_profile(Driver::Claude)
        };
        // Nothing listed yet: nothing to name (the CLI's own setting is never used).
        assert_eq!(start_model(&on_server, Driver::Claude), None);
        ModelCatalog::shared().land_source(
            Driver::Claude,
            ollama,
            vec![model("nomic-embed-text:latest"), model("qwen3.5:9b")],
        );
        assert_eq!(
            start_model(&on_server, Driver::Claude).as_deref(),
            Some("qwen3.5:9b")
        );
        let named = Profile {
            default_model: Some("qwen2.5-coder:3b".into()),
            ..on_server
        };
        assert_eq!(
            start_model(&named, Driver::Claude).as_deref(),
            Some("qwen2.5-coder:3b")
        );
        let vendor = Profile {
            default_model: Some("claude-opus-5-5".into()),
            ..crate::config::new_agent_profile(Driver::Claude)
        };
        assert_eq!(
            start_model(&vendor, Driver::Claude).as_deref(),
            Some("claude-opus-5-5")
        );
    }

    /// A start judges its model on the server of the profile it launches with: when Settings has
    /// moved that profile since (or removed it), the live configuration names another source.
    #[test]
    fn a_start_judges_its_model_on_the_profile_it_launches_with() {
        use agent_core::provider::{ModelProvider, ProviderKind};
        let ollama = ModelProvider::new(ProviderKind::Ollama);
        let snapshot = Profile {
            id: "claude-local".into(),
            provider: Some(ollama.clone()),
            ..crate::config::new_agent_profile(Driver::Claude)
        };
        // The profile has since been taken off the server in Settings.
        let mut config = crate::config::TerminalConfig::default();
        config.profiles.push(Profile {
            provider: None,
            ..snapshot.clone()
        });
        assert_eq!(
            launch_source(&snapshot, Driver::Claude),
            Some(ollama.into())
        );
        assert_eq!(
            profile_source(&config, Some("claude-local"), Driver::Claude),
            None
        );
        // So the launch, which runs on the snapshot, is the one a start must follow.
        let (args, _) = profile_launch(&snapshot, Driver::Claude, Vec::new(), &[]).unwrap();
        assert!(args.iter().any(|a| a == "--settings"));
        assert_eq!(launch_source(&snapshot, Driver::Agy), None);
    }

    /// Each source another enabled profile runs an agent on, other than the agent's own, is
    /// listed once with a profile that uses it; disabled profiles, agy's servers and the agent's
    /// own source are not.
    #[test]
    fn other_profiles_sources_are_collected_once() {
        use agent_core::provider::{ModelProvider, ProviderKind};
        let ollama = ModelProvider::new(ProviderKind::Ollama);
        let lm = ModelProvider::new(ProviderKind::LmStudio);
        let own = |d, id: &str, provider: Option<ModelProvider>| Profile {
            id: id.into(),
            provider,
            ..crate::config::new_agent_profile(d)
        };
        let agents = vec![
            (Driver::Claude, own(Driver::Claude, "claude", None)),
            (Driver::Agy, own(Driver::Agy, "agy", None)),
            (
                Driver::Codex,
                own(Driver::Codex, "codex", Some(ollama.clone())),
            ),
        ];
        let mut all: Vec<Profile> = agents.iter().map(|(_, p)| p.clone()).collect();
        all.extend([
            own(Driver::Claude, "claude-local", Some(ollama.clone())),
            own(Driver::Claude, "claude-local-2", Some(ollama.clone())),
            // The same server and key variable from another environment file: another key.
            Profile {
                env_file: Some("/p/work.env".into()),
                ..own(Driver::Claude, "claude-local-work", Some(ollama.clone()))
            },
            own(Driver::Claude, "claude-lm", Some(lm.clone())),
            Profile {
                disabled: true,
                ..own(
                    Driver::Claude,
                    "claude-off",
                    Some(ModelProvider::new(ProviderKind::LiteLlm)),
                )
            },
            own(Driver::Agy, "agy-server", Some(ollama.clone())),
            // Codex's own runs on Ollama: a vendor Codex profile needs the vendor's list.
            own(Driver::Codex, "codex-cloud", None),
            own(Driver::Codex, "codex-same", Some(ollama.clone())),
        ]);
        type Got = (Driver, Option<(ModelProvider, Option<String>)>, String);
        let got: Vec<Got> = other_profile_sources(&agents, &all)
            .into_iter()
            .map(|(d, s, p)| (d, s.map(|s| (s.provider, s.env_file)), p.id))
            .collect();
        assert_eq!(
            got,
            vec![
                (
                    Driver::Claude,
                    Some((ollama.clone(), None)),
                    "claude-local".into()
                ),
                (
                    Driver::Claude,
                    Some((ollama, Some("/p/work.env".into()))),
                    "claude-local-work".into()
                ),
                (Driver::Claude, Some((lm, None)), "claude-lm".into()),
                (Driver::Codex, None, "codex-cloud".into()),
            ]
        );
    }

    /// A thread with no session yet is judged on its vendor; the Local agent never reads one.
    #[test]
    fn a_thread_with_no_session_is_judged_on_its_vendor() {
        assert!(limit_source(Driver::Claude, None).has_vendor_quota());
        assert!(!limit_source(Driver::Local, None).has_vendor_quota());
    }

    /// A cloud profile and a local one of the same agent: each thread's source is its own
    /// profile's (the agent's own for another agent it switches to), never agy's.
    #[test]
    fn a_threads_source_is_its_own_profiles() {
        use agent_core::provider::{ModelProvider, ProviderKind};
        let ollama = ModelProvider::new(ProviderKind::Ollama);
        let mut config = crate::config::TerminalConfig::default();
        config.profiles = vec![
            Profile {
                id: "claude-cloud".into(),
                ..crate::config::new_agent_profile(Driver::Claude)
            },
            Profile {
                id: "claude-local".into(),
                name: "Claude (Ollama)".into(),
                provider: Some(ollama.clone()),
                ..crate::config::new_agent_profile(Driver::Claude)
            },
            Profile {
                id: "agy-odd".into(),
                provider: Some(ollama.clone()),
                ..crate::config::new_agent_profile(Driver::Agy)
            },
        ];
        assert_eq!(profile_source(&config, None, Driver::Claude), None);
        assert_eq!(
            profile_source(&config, Some("claude-cloud"), Driver::Claude),
            None
        );
        assert_eq!(
            profile_source(&config, Some("claude-local"), Driver::Claude),
            Some(ollama.into())
        );
        // Switched to Codex, the local Claude thread runs Codex's own profile.
        assert_eq!(
            profile_source(&config, Some("claude-local"), Driver::Codex),
            None
        );
        assert_eq!(profile_source(&config, Some("agy-odd"), Driver::Agy), None);
        // Not judged: a model missing from a list not fetched in this run is kept, not retired.
        let list = vec![agent_core::catalog::CatalogModel {
            driver: Driver::Claude,
            id: "opus".into(),
            display: "Opus".into(),
            description: None,
            efforts: Vec::new(),
            default_effort: None,
            via: None,
            tools: None,
        }];
        let kept = decide_live_model(&list, false, Some("qwen3-coder".into()), None);
        assert_eq!(kept.0.as_deref(), Some("qwen3-coder"));
        assert!(kept.2.is_none());
    }

    /// Only a turn that failed for quota starts a usage-limit wait. A rate limit (a tool's own
    /// 429 on agy, a usage reading), a quota error or a quota reading at 100 % never does; a rate
    /// limit only names the reset time.
    #[test]
    fn only_a_turn_refused_for_quota_starts_a_limit_wait() {
        use agent_core::event::{QuotaWindow, TurnState};
        use agent_core::limit_wait::limit_refused;
        let limited = Event::RateLimited {
            resets_at: Some("1793047200".into()),
            detail: None,
        };
        assert!(!limit_refused(&limited));
        assert_eq!(limit_reset_of(&limited), Some(1_793_047_200));
        let failed = |error: &str| Event::TurnCompleted {
            state: TurnState::Failed,
            usage: None,
            cost_usd: None,
            error: Some(error.into()),
            model: None,
            billing: None,
        };
        assert!(limit_refused(&failed("You've hit your session limit")));
        assert!(limit_refused(&failed("You have exhausted your quota")));
        assert!(!limit_refused(&failed("syntax error")));
        // A turn that failed on a rate limit alone waits for nothing: it passes on its own.
        assert!(!limit_refused(&failed("429 Too Many Requests")));
        assert!(!limit_refused(&failed("rate limit exceeded")));
        let error = Event::Error {
            message: "429 Too Many Requests".into(),
        };
        assert!(!limit_refused(&error));
        let reading = Event::QuotaUpdated {
            account: None,
            windows: vec![QuotaWindow {
                group: None,
                label: "5-hour".into(),
                used: 1.0,
                resets_at: Some("2026-10-26T20:40:00Z".into()),
            }],
        };
        assert!(!limit_refused(&reading));
        assert_eq!(limit_reset_of(&reading), None);
    }

    /// The file store at a path, installed as the app's (reader, path and writer) for one test.
    /// Dropping it takes all three out again, so a failing test leaves no store behind.
    struct InstalledStore {
        reader: Rc<Store>,
        writer: StoreWriter,
    }

    impl InstalledStore {
        fn at(path: std::path::PathBuf) -> Self {
            let reader = Rc::new(Store::open(&path).expect("open"));
            let writer = StoreWriter::spawn(&path).expect("writer");
            STORE.with(|s| *s.borrow_mut() = Some(reader.clone()));
            STORE_PATH.with(|p| *p.borrow_mut() = Some(path));
            WRITER.with(|w| *w.borrow_mut() = Some(writer.clone()));
            Self { reader, writer }
        }
    }

    impl Drop for InstalledStore {
        fn drop(&mut self) {
            WRITER.with(|w| *w.borrow_mut() = None);
            STORE_PATH.with(|p| *p.borrow_mut() = None);
            STORE.with(|s| *s.borrow_mut() = None);
        }
    }

    #[test]
    fn a_search_made_before_the_writer_built_its_index_still_searches() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _installed = InstalledStore::at(dir.path().join("threads.db"));
        // A fresh writer builds the index only once it has been idle for a while.
        let found = glib::MainContext::new()
            .block_on(message_search::find_messages("words".to_owned(), false));
        assert!(
            matches!(
                found,
                Some(Ok(agent_kit::store::SearchResults::Hits(ref hits))) if hits.is_empty()
            ),
            "{found:?}"
        );
    }

    /// Forgets every cached hook verdict, so the next test starts unproven.
    pub(super) fn reset_hook_verdicts() {
        HOOK_VERDICTS.with(|cache| *cache.borrow_mut() = crate::hook_config::HookCache::default());
    }

    #[test]
    #[ignore = "needs a display; run alone in an isolated display"]
    fn a_failed_custom_profile_does_not_strand_a_switch_while_its_driver_is_ready() {
        crate::testutil::gtk_init().unwrap();
        crate::testutil::adw_init().unwrap();
        let app = crate::window::imp::test_support::test_app("org.test.SwitchFailedProfile", false);
        let ctx = glib::MainContext::default();
        let window = crate::window::imp::test_support::test_window(&app, &ctx);
        CHAT_RESTORED.with(|done| done.set(true));
        let availability = AgentAvailability::shared();
        for driver in Driver::ALL {
            availability.set(driver, Availability::Missing);
        }
        let mut profile = crate::config::new_agent_profile(Driver::Claude);
        profile.id = "unavailable-custom-claude".into();
        profile.command = "/nonexistent/custom-claude".into();
        RESOLVED.with(|r| {
            r.borrow_mut().insert(
                (profile.command.clone(), profile.env_file.clone()),
                ResolvedAgent::default(),
            )
        });
        window
            .imp()
            .config
            .borrow_mut()
            .profiles
            .push(profile.clone());
        let folder = tempfile::tempdir().unwrap();
        window
            .imp()
            .create_chat_thread(NewThread {
                dir: Some(folder.path().to_string_lossy().into_owned()),
                profile_id: Some(profile.id),
                ..NewThread::new(Driver::Claude)
            })
            .unwrap();
        let thread = window.imp().current_thread().unwrap();
        let built = || {
            window
                .imp()
                .with_chat(&thread, |c| c.view.is_some() && !c.building && !c.starting)
                .unwrap_or(false)
        };
        assert!(crate::testutil::pump_until(&ctx, 5, built));
        assert!(window.imp().slot_of(&thread).unwrap().get().is_none());
        let before = app_store().list_threads(false).unwrap().len();
        availability.set(
            Driver::Claude,
            Availability::Ready("/fixture/default-claude".into()),
        );
        window.imp().switch_in_place(&thread, Driver::Codex);
        assert!(crate::testutil::pump_until(&ctx, 5, || window
            .imp()
            .slot_of(&thread)
            .unwrap()
            .driver()
            == Driver::Codex));
        assert_eq!(app_store().list_threads(false).unwrap().len(), before);
        assert_eq!(
            load_provider(&app_store(), &thread)
                .unwrap()
                .unwrap()
                .driver,
            "codex"
        );
        assert_eq!(
            app_store().thread_attributes(&thread).unwrap().profile_id,
            None
        );
        window.destroy();
        crate::testutil::settle(&ctx);
    }

    #[test]
    fn switch_routes_serialize_builds_and_never_fork_missing_agents() {
        for own in [
            Availability::Detecting,
            Availability::Ready("fixture".into()),
            Availability::Missing,
            Availability::Disabled,
        ] {
            for building in [false, true] {
                assert_eq!(switch_route(true, building, &own), SwitchRoute::Live);
                let expected = if building || matches!(own, Availability::Detecting) {
                    SwitchRoute::Park
                } else {
                    SwitchRoute::Rebind
                };
                assert_eq!(switch_route(false, building, &own), expected);
            }
        }
    }

    #[test]
    fn carried_settings_keep_model_effort_and_only_safe_modes() {
        for mode in [Mode::Ask, Mode::Plan, Mode::AcceptEdits, Mode::Bypass] {
            let carried =
                carried_settings(Some("chosen-model".into()), Some("high".into()), Some(mode));
            assert_eq!(carried.model.as_deref(), Some("chosen-model"));
            assert_eq!(carried.effort.as_deref(), Some("high"));
            assert_eq!(carried.mode, Some(mode.session_safe()));
            assert_ne!(carried.mode, Some(Mode::Bypass));
        }
        assert_eq!(
            carried_settings(None, None, None),
            CarriedSettings {
                model: None,
                effort: None,
                mode: None
            }
        );
    }

    #[test]
    fn an_unstarted_switch_keeps_the_thread_and_clears_foreign_resume_and_profile() {
        let store = Store::open_in_memory().unwrap();
        let thread = store.create_thread("/workspace", Some("source")).unwrap();
        let old = store
            .add_provider_thread(&thread, "claude", "old-model")
            .unwrap();
        store.set_native_id(&old, "native-claude").unwrap();
        store.set_active_provider_thread(&thread, &old).unwrap();
        store
            .set_thread_profile(&thread, Some("custom-claude"))
            .unwrap();
        let before = store.list_threads(false).unwrap().len();
        let handoff = rebind_thread(
            &store,
            &thread,
            Driver::Claude,
            Driver::Codex,
            Some("new-model"),
        )
        .unwrap();
        assert_eq!(handoff.carried, 0);
        assert_eq!(store.list_threads(false).unwrap().len(), before);
        let provider = load_provider(&store, &thread).unwrap().unwrap();
        assert_eq!(provider.driver, "codex");
        assert_eq!(provider.model, "new-model");
        assert_eq!(provider.native_id, None);
        assert_eq!(store.thread_attributes(&thread).unwrap().profile_id, None);
        assert!(store.events(&thread, None, 100).unwrap().iter().any(
            |(_, env)| matches!(&env.event, Event::Notice { text } if text == "Switched to Codex")
        ));
    }

    #[test]
    fn a_historical_switch_stores_one_recoverable_handoff_on_the_new_provider() {
        let store = Store::open_in_memory().unwrap();
        let thread = store.create_thread("/workspace", Some("history")).unwrap();
        let old = store
            .add_provider_thread(&thread, "claude", "old-model")
            .unwrap();
        store.set_native_id(&old, "native-claude").unwrap();
        store.set_active_provider_thread(&thread, &old).unwrap();
        store
            .append_user_message(&thread, Some(&old), "Continue the original task")
            .unwrap();
        let handoff = rebind_thread(&store, &thread, Driver::Claude, Driver::Codex, None).unwrap();
        assert_eq!(handoff.carried, 1);
        let history: Vec<_> = store
            .events(&thread, None, 100)
            .unwrap()
            .into_iter()
            .map(|(_, e)| e)
            .collect();
        assert_eq!(
            history
                .iter()
                .filter(|e| matches!(e.event, Event::HandoffSeeded { .. }))
                .count(),
            1
        );
        let owed = crate::chat::session::undelivered_handoff(&history).unwrap();
        assert!(owed.summary.contains("Continue the original task"));
        let provider = load_provider(&store, &thread).unwrap().unwrap();
        assert_eq!(provider.native_id, None);
        assert_eq!(provider.model, "default");
        assert!(store
            .events_by_agent(&thread, None, 100)
            .unwrap()
            .iter()
            .filter(|e| matches!(e.envelope.event, Event::HandoffSeeded { .. }))
            .all(|e| e.driver.as_deref() == Some("codex")));
    }

    /// The idle sweep stops an agent only with suspension on, the thread out of sight, nothing
    /// holding it, and at least the configured minutes unseen.
    #[test]
    fn an_agent_is_suspended_only_when_out_of_sight_idle_and_long_enough() {
        use std::time::Duration;
        let min = |m: u64| Duration::from_secs(m * 60);
        assert!(suspension_due(15, min(15), false, false));
        assert!(suspension_due(15, min(90), false, false));
        assert!(!suspension_due(15, min(14), false, false), "not yet");
        assert!(!suspension_due(15, min(90), true, false), "on show");
        assert!(
            !suspension_due(15, min(90), false, true),
            "something holds it"
        );
        assert!(!suspension_due(0, min(9999), false, false), "0 is never");
    }

    #[test]
    fn the_switch_warning_names_the_agent_and_promises_other_threads_are_untouched() {
        let (heading, body) = switch_warning("Fix the build", Driver::Agy);
        assert_eq!(heading, "Stop the Running Work and Switch to Antigravity?");
        assert!(body.starts_with("“Fix the build” is working"), "{body}");
        assert!(body.contains("every sub-agent of this thread"));
        assert!(body.contains("other threads are not touched"));
        let (_, untitled) = switch_warning("", Driver::Codex);
        assert!(untitled.starts_with("This thread is working"), "{untitled}");
        assert!(untitled.contains("Switching to Codex"));
    }

    #[test]
    fn layout_bursts_save_the_latest_value_before_a_close_barrier() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("threads.db");
        let store = Store::open(&path).unwrap();
        let writer = StoreWriter::spawn(&path).unwrap();
        let writes = LayoutWrites::default();
        for burst in 0..2 {
            let (entered, held) = std::sync::mpsc::channel();
            let (release, wait) = std::sync::mpsc::channel();
            writer
                .write("hold the writer", None, move |_| {
                    entered.send(()).unwrap();
                    wait.recv().unwrap();
                    Ok(())
                })
                .unwrap();
            held.recv_timeout(WORKER_FLUSH_WAIT).unwrap();
            for n in 0..20 {
                queue_open_layout(&writer, &writes, format!("window-{burst}-{n}")).unwrap();
            }
            assert_eq!(
                writer.pending(),
                2,
                "the held write and one coalesced placeholder"
            );
            let barrier = writer.barrier();
            release.send(()).unwrap();
            barrier.recv_timeout(WORKER_FLUSH_WAIT).unwrap();
            assert_eq!(
                store.meta(OPEN_THREADS_KEY).unwrap().as_deref(),
                Some(format!("window-{burst}-19").as_str())
            );
        }
    }

    #[test]
    fn a_discarded_layout_placeholder_allows_the_next_write() {
        let writes = LayoutWrites::default();
        assert!(writes.lock().unwrap().offer("first".into()));
        drop(LayoutTicket {
            writes: writes.clone(),
            captured: false,
        });
        assert!(writes.lock().unwrap().offer("after batch failure".into()));
        let mut captured = LayoutTicket {
            writes: writes.clone(),
            captured: false,
        };
        captured.captured = true;
        assert_eq!(
            writes.lock().unwrap().take().as_deref(),
            Some("after batch failure")
        );
        assert!(writes.lock().unwrap().offer("after capture".into()));
        drop(captured);
        let pending = writes.lock().unwrap();
        assert!(
            pending.queued,
            "the captured ticket must not cancel the next placeholder"
        );
        assert_eq!(pending.pending.as_deref(), Some("after capture"));
    }

    #[test]
    fn closing_windows_and_their_selections_are_not_saved() {
        let surviving =
            window_layout(false, true, vec!["open".into()], Some("open".into())).unwrap();
        assert!(
            window_layout(true, true, vec!["closing".into()], Some("closing".into())).is_none()
        );
        let saved = saved_open_threads(&[surviving], Some("closing".into()));
        assert_eq!(saved["open"], serde_json::json!(["open"]));
        assert!(saved["selected"].is_null());
        assert_eq!(
            saved_open_threads(&[], Some("closing".into()))["open"],
            serde_json::json!([])
        );
    }

    #[test]
    fn the_last_close_keeps_the_reopen_snapshot() {
        for (closing, has_threads, expected) in [
            (vec![true, false], vec![true, true], vec!["window-1"]),
            (vec![true], vec![true], vec!["window-0"]),
            (
                vec![true, true],
                vec![true, true],
                vec!["window-0", "window-1"],
            ),
            (vec![true, false], vec![true, false], vec![]),
        ] {
            let any_live = closing.iter().any(|closing| !closing);
            let layouts: Vec<_> = closing
                .iter()
                .zip(has_threads)
                .enumerate()
                .filter_map(|(i, (closing, has_threads))| {
                    let id = format!("window-{i}");
                    let open = if has_threads {
                        vec![id.clone()]
                    } else {
                        vec![]
                    };
                    window_layout(*closing, any_live, open, has_threads.then_some(id))
                })
                .collect();
            let saved = saved_open_threads(&layouts, expected.first().map(|id| (*id).to_owned()));
            assert_eq!(
                saved["open"],
                serde_json::json!(expected),
                "closing windows: {closing:?}"
            );
            assert_eq!(
                saved["windows"].as_array().unwrap().len(),
                if any_live {
                    closing.iter().filter(|closing| !**closing).count()
                } else {
                    closing.len()
                }
            );
        }
    }

    #[test]
    fn the_final_close_snapshot_is_saved_before_the_barrier() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("threads.db");
        let store = Store::open(&path).unwrap();
        let writer = StoreWriter::spawn(&path).unwrap();
        let writes = LayoutWrites::default();
        let (entered, held) = std::sync::mpsc::channel();
        let (release, wait) = std::sync::mpsc::channel();
        writer
            .write("hold the writer", None, move |_| {
                entered.send(()).unwrap();
                wait.recv().unwrap();
                Ok(())
            })
            .unwrap();
        held.recv_timeout(WORKER_FLUSH_WAIT).unwrap();
        // The first close has left one live window. Before either window goes, both become
        // closing; the final snapshot must replace the intermediate one on the same writer.
        let remaining = window_layout(false, true, vec!["b".into()], Some("b".into())).unwrap();
        queue_open_layout(
            &writer,
            &writes,
            saved_open_threads(&[remaining], Some("b".into())).to_string(),
        )
        .unwrap();
        let at_quit: Vec<_> = ["a", "b"]
            .into_iter()
            .filter_map(|id| window_layout(true, false, vec![id.into()], Some(id.into())))
            .collect();
        let final_value = saved_open_threads(&at_quit, Some("a".into()));
        queue_open_layout(&writer, &writes, final_value.to_string()).unwrap();
        let barrier = writer.barrier();
        release.send(()).unwrap();
        barrier.recv_timeout(WORKER_FLUSH_WAIT).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&store.meta(OPEN_THREADS_KEY).unwrap().unwrap()).unwrap();
        assert_eq!(saved, final_value);
        assert_eq!(saved["open"], serde_json::json!(["a", "b"]));
    }

    #[test]
    #[ignore = "needs a display; run alone in an isolated display"]
    fn the_last_window_keeps_its_snapshot_when_pages_detach() {
        crate::testutil::gtk_init().unwrap();
        crate::testutil::adw_init().unwrap();
        crate::icons::register();
        let app = crate::window::imp::test_support::test_app("org.test.ClosingLayout", true);
        let ctx = glib::MainContext::default();
        let window = crate::window::imp::test_support::test_window(&app, &ctx);
        CHAT_RESTORED.with(|done| done.set(true));
        // Titled: a blank thread left for the next one would be discarded.
        let ids: Vec<_> = (0..2)
            .map(|i| {
                window
                    .imp()
                    .create_chat_thread(NewThread {
                        title: Some(format!("t{i}")),
                        ..NewThread::new(Driver::Claude)
                    })
                    .unwrap();
                window.imp().current_thread().unwrap()
            })
            .collect();
        window.present();
        assert!(crate::testutil::pump_until(&ctx, 5, || window.is_realized()));
        let store = app_store();
        let read_layout = || -> serde_json::Value {
            serde_json::from_str(&store.meta(OPEN_THREADS_KEY).unwrap().unwrap()).unwrap()
        };
        let before = read_layout();
        assert_eq!(before["open"], serde_json::json!(ids));
        let view = window.imp().tab_view.borrow().clone().unwrap();
        let detached = Rc::new(std::cell::Cell::new(0));
        let count = detached.clone();
        view.connect_page_detached(move |_, _, _| count.set(count.get() + 1));

        window.close();
        assert!(window.imp().is_closing(), "the real close path must run");
        assert_eq!(
            read_layout(),
            before,
            "close must take a populated snapshot"
        );
        // Keep the widgets alive and detach explicitly: GTK disposal timing must not make
        // this pass without exercising the selection and detach callbacks after closing.
        while view.n_pages() > 0 {
            view.close_page(&view.nth_page(0));
            assert_eq!(read_layout(), before, "detach must not shrink the snapshot");
        }
        assert_eq!(detached.get(), 2);
        assert!(window.imp().tabs.borrow().is_empty());
        window.imp().save_open_threads();
        window.destroy();
        crate::testutil::settle(&ctx);
        assert_eq!(read_layout(), before);
    }

    /// Only the selected page's content is visible, so window-wide restyles (focus, a monitor
    /// change while resizing) skip every other open thread; switching flips it.
    #[test]
    #[ignore = "needs a display; run alone in an isolated display"]
    fn only_the_selected_page_is_visible() {
        crate::testutil::gtk_init().unwrap();
        crate::testutil::adw_init().unwrap();
        crate::icons::register();
        let app = crate::window::imp::test_support::test_app("org.test.OnlySelectedVisible", true);
        CHAT_RESTORED.with(|done| done.set(true));
        let ctx = glib::MainContext::default();
        let window = crate::window::imp::test_support::test_window(&app, &ctx);
        window.present();
        let imp = window.imp();
        for i in 0..3 {
            imp.create_chat_thread(NewThread {
                title: Some(format!("t{i}")),
                ..NewThread::new(Driver::Claude)
            })
            .unwrap();
        }
        let view = imp.tab_view.borrow().clone().unwrap();
        let visible = || -> Vec<bool> {
            (0..view.n_pages())
                .map(|i| view.nth_page(i).child().is_visible())
                .collect()
        };
        let selected = |i: i32| view.selected_page() == Some(view.nth_page(i));
        assert_eq!(view.n_pages(), 3);
        assert_eq!(visible(), (0..3).map(selected).collect::<Vec<_>>());
        assert_eq!(visible().iter().filter(|v| **v).count(), 1);
        view.set_selected_page(&view.nth_page(0));
        assert_eq!(visible(), vec![true, false, false]);
        view.set_selected_page(&view.nth_page(2));
        assert_eq!(visible(), vec![false, false, true]);
        // Closing the shown page shows the one selected next.
        view.close_page(&view.nth_page(2));
        assert!(crate::testutil::pump_until(&ctx, 5, || view.n_pages() == 2));
        assert_eq!(visible().iter().filter(|v| **v).count(), 1);
        assert!(view.selected_page().unwrap().child().is_visible());
        window.destroy();
        crate::testutil::settle(&ctx);
    }

    /// Focus follows a page switch into the page shown, and back to the widget a page had:
    /// hiding the page left drops its focus, and GTK would move it to the window's first
    /// focusable widget (here an entry outside the pages, standing in for the header and
    /// sidebar). A terminal page has nothing else to put focus back (a thread refocuses its
    /// composer itself).
    #[test]
    #[ignore = "needs a display; run alone in an isolated display"]
    fn focus_follows_a_page_switch_into_the_shown_page() {
        use adw::prelude::AdwWindowExt;
        crate::testutil::gtk_init().unwrap();
        crate::testutil::adw_init().unwrap();
        let ctx = glib::MainContext::default();
        let view = adw::TabView::new();
        view.set_vexpand(true);
        wire_page_visibility(&view);
        // Two entries a page: the second is where focus was, and must come back to.
        let pages: Vec<[gtk4::Entry; 2]> = (0..2)
            .map(|_| [gtk4::Entry::new(), gtk4::Entry::new()])
            .collect();
        for [a, b] in &pages {
            let content = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
            content.append(a);
            content.append(b);
            view.append(&content);
        }
        let outside = gtk4::Entry::new();
        let layout = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        layout.append(&outside);
        layout.append(&view);
        let window = adw::Window::new();
        window.set_default_size(400, 300);
        window.set_content(Some(&layout));
        window.present();
        assert!(crate::testutil::pump_until(&ctx, 5, || pages[0][1].is_mapped()));
        assert!(
            !pages[1][0].upcast_ref::<gtk4::Widget>().is_mapped(),
            "the unselected page is hidden"
        );
        let focused = |entry: &gtk4::Entry| {
            gtk4::prelude::RootExt::focus(&window)
                .is_some_and(|f| &f == entry.upcast_ref::<gtk4::Widget>() || f.is_ancestor(entry))
        };
        assert!(pages[0][1].grab_focus());
        view.set_selected_page(&view.nth_page(1));
        assert!(
            crate::testutil::pump_until(&ctx, 5, || focused(&pages[1][0])),
            "focus left the pages on a switch"
        );
        view.set_selected_page(&view.nth_page(0));
        assert!(
            crate::testutil::pump_until(&ctx, 5, || focused(&pages[0][1])),
            "the page did not get back the widget it last had"
        );
        // Focus outside the pages (a page picked from the sidebar) stays there.
        assert!(outside.grab_focus());
        view.set_selected_page(&view.nth_page(1));
        crate::testutil::settle(&ctx);
        assert!(focused(&outside), "focus outside the pages was moved");
        window.destroy();
        crate::testutil::settle(&ctx);
    }

    /// A thread page not yet shown holds a still skeleton: an infinite pulse on a hidden page
    /// made GTK walk the window's every style node each frame. Showing it starts the pulse
    /// while it loads.
    #[test]
    #[ignore = "needs a display; run alone in an isolated display"]
    fn an_unshown_thread_page_keeps_its_skeleton_still() {
        crate::testutil::gtk_init().unwrap();
        crate::testutil::adw_init().unwrap();
        crate::icons::register();
        let app = crate::window::imp::test_support::test_app("org.test.StillSkeleton", true);
        CHAT_RESTORED.with(|done| done.set(true));
        let ctx = glib::MainContext::default();
        let window = crate::window::imp::test_support::test_window(&app, &ctx);
        window.present();
        let imp = window.imp();
        let ids: Vec<_> = (0..2)
            .map(|i| {
                imp.create_chat_thread(NewThread {
                    title: Some(format!("t{i}")),
                    ..NewThread::new(Driver::Claude)
                })
                .unwrap();
                imp.current_thread().unwrap()
            })
            .collect();
        let view = imp.tab_view.borrow().clone().unwrap();
        let page_of = |id: &str| imp.page_of_thread(id);
        // Closed, then reopened without being shown: a page that was never built.
        view.close_page(&page_of(&ids[1]).unwrap());
        imp.reload_summaries();
        assert!(crate::testutil::pump_until(&ctx, 5, || page_of(&ids[1])
            .is_none()
            && imp.summary_of(&ids[1]).is_some()));
        imp.open_thread(&ids[1], false).expect("reopened");
        let skeleton = || imp.with_chat(&ids[1], |c| c.holder.first_child()).flatten();
        let first = skeleton().expect("an unbuilt page holds its skeleton");
        assert!(
            first.has_css_class("skeleton-idle"),
            "a page not shown must not pulse"
        );
        imp.open_thread(&ids[1], true).expect("shown");
        assert!(
            skeleton().is_none_or(|w| !w.has_css_class("skeleton-idle")),
            "loading a shown page pulses"
        );
        window.destroy();
        crate::testutil::settle(&ctx);
    }

    #[test]
    #[ignore = "needs a display; run alone in an isolated display"]
    fn leaving_a_blank_thread_discards_it_and_a_titled_one_stays() {
        crate::testutil::gtk_init().unwrap();
        crate::testutil::adw_init().unwrap();
        crate::icons::register();
        let app = crate::window::imp::test_support::test_app("org.test.BlankThreads", true);
        // Before the window: one built while the last session is restored discards nothing.
        CHAT_RESTORED.with(|done| done.set(true));
        let ctx = glib::MainContext::default();
        let window = crate::window::imp::test_support::test_window(&app, &ctx);
        window.present();
        assert!(crate::testutil::pump_until(&ctx, 5, || window.is_realized()));
        let imp = window.imp();
        let store = app_store();
        let exists = |id: &str| store.thread_summary(id).ok().flatten().is_some();

        imp.create_chat_thread(NewThread::new(Driver::Claude))
            .unwrap();
        let blank = imp.current_thread().unwrap();
        imp.create_chat_thread(NewThread {
            title: Some("named".into()),
            ..NewThread::new(Driver::Claude)
        })
        .unwrap();
        let named = imp.current_thread().unwrap();
        assert!(
            crate::testutil::pump_until(&ctx, 5, || !exists(&blank)),
            "the blank thread left behind is deleted"
        );
        assert_eq!(imp.thread_pages(), 1, "and its page closed");

        // Leaving a titled thread keeps it, page and all.
        imp.create_chat_thread(NewThread::new(Driver::Claude))
            .unwrap();
        crate::testutil::settle(&ctx);
        assert!(exists(&named));
        assert_eq!(imp.thread_pages(), 2);
        window.destroy();
        crate::testutil::settle(&ctx);
    }

    #[test]
    fn a_parked_switch_survives_a_view_build_while_detecting() {
        for (own, keep) in [
            (Availability::Detecting, true),
            (Availability::Ready("/bin/claude".into()), false),
            (Availability::Missing, false),
            (Availability::Disabled, false),
        ] {
            assert_eq!(keep_pending_switch(true, &own), keep, "{own:?}");
            assert!(!keep_pending_switch(false, &own), "a failed load: {own:?}");
        }
    }

    /// The last session's reopen offer is app-wide: every window's empty state shows it, and
    /// taking it in one window spends it in all of them.
    #[test]
    #[ignore = "needs a display; run alone in an isolated display"]
    fn the_reopen_offer_shows_in_every_window_and_is_spent_once() {
        crate::testutil::gtk_init().unwrap();
        crate::testutil::adw_init().unwrap();
        crate::icons::register();
        let app = crate::window::imp::test_support::test_app("org.test.ReopenOffer", true);
        CHAT_RESTORED.with(|done| done.set(true));
        let first = crate::window::AgentTerminalWindow::new(&app);
        let second = crate::window::AgentTerminalWindow::new(&app);
        let ctx = glib::MainContext::default();
        let built =
            |w: &crate::window::AgentTerminalWindow| w.imp().reopen_button.borrow().is_some();
        assert!(crate::testutil::pump_until(&ctx, 5, || built(&first) && built(&second)));
        let shown = |w: &crate::window::AgentTerminalWindow| {
            w.imp()
                .reopen_button
                .borrow()
                .as_ref()
                // Its own `visible`: the windows are never presented, so nothing is drawn.
                .filter(|b| b.property::<bool>("visible"))
                .and_then(|b| b.label())
                .map(|l| l.to_string())
        };
        assert_eq!(shown(&first), None, "nothing to offer yet");

        // A layout whose threads are gone by the time it is taken: still spent everywhere.
        LAST_SESSION.with(|s| {
            *s.borrow_mut() = Some(LastSession {
                saved: serde_json::json!({"open": ["gone-1", "gone-2"]}).to_string(),
                count: 2,
            })
        });
        first.imp().update_reopen_offer();
        second.imp().update_reopen_offer();
        let offer = Some("Reopen 2 threads from your last session".to_owned());
        assert_eq!(shown(&first), offer);
        assert_eq!(shown(&second), offer);

        second.imp().reopen_last_session();
        assert!(LAST_SESSION.with(|s| s.borrow().is_none()), "spent");
        assert_eq!(shown(&first), None, "gone from the other window too");
        assert_eq!(shown(&second), None);
        // A second click, in either window, does nothing.
        first.imp().reopen_last_session();
        crate::testutil::pump_until(&ctx, 1, || false);
        assert_eq!(first.imp().thread_pages() + second.imp().thread_pages(), 0);
        first.close();
        second.close();
    }

    #[test]
    #[ignore = "needs a display; run alone in an isolated display"]
    fn opening_a_thread_in_two_windows_keeps_one_page_and_remote_actions_reach_it() {
        crate::testutil::gtk_init().unwrap();
        crate::testutil::adw_init().unwrap();
        let app = crate::window::imp::test_support::test_app("org.test.ThreadOwners", false);
        let first = crate::window::AgentTerminalWindow::new(&app);
        let second = crate::window::AgentTerminalWindow::new(&app);
        let ctx = glib::MainContext::default();
        assert!(crate::testutil::pump_until(&ctx, 5, || first
            .imp()
            .tab_view
            .borrow()
            .is_some()
            && second.imp().tab_view.borrow().is_some()));
        first.present();
        assert!(crate::testutil::pump_until(&ctx, 5, || first.is_mapped()));
        CHAT_RESTORED.with(|done| done.set(true));
        let page = first
            .imp()
            .create_chat_thread(NewThread::new(Driver::Claude))
            .unwrap();
        let id = first.imp().current_thread().unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&app_store().meta(OPEN_THREADS_KEY).unwrap().unwrap()).unwrap();
        assert_eq!(saved["open"], serde_json::json!([id]));
        second.imp().reload_summaries();
        assert_eq!(second.imp().open_thread(&id, true), Some(page.clone()));
        assert_eq!(first.imp().thread_pages() + second.imp().thread_pages(), 1);
        assert_eq!(
            second
                .imp()
                .sidebar_rows()
                .iter()
                .find(|r| r.key == RowKey::Thread(id.clone()))
                .unwrap()
                .open,
            OpenState::Elsewhere
        );
        assert_eq!(
            first
                .imp()
                .tab_view
                .borrow()
                .as_ref()
                .unwrap()
                .selected_page(),
            Some(page)
        );

        // Background-only work must ask on a switch, and cancelling leaves it untouched.
        {
            let mut tabs = first.imp().tabs.borrow_mut();
            let chat = tabs.iter_mut().find_map(|t| t.chat.as_mut()).unwrap();
            chat.background = vec![BackgroundTask {
                id: "worker".into(),
                kind: Default::default(),
                tool_use_id: None,
                description: Some("Review".into()),
            }];
        }
        let switched = Rc::new(std::cell::Cell::new(false));
        let seen = switched.clone();
        assert!(!first.imp().unasked_prompt_open.get());
        first.imp().when_not_busy(&id, move |_| seen.set(true));
        assert!(!switched.get());
        // choose_future presents on its first poll, after the scheduled local future runs.
        assert!(crate::testutil::pump_until(&ctx, 5, || first
            .visible_dialog()
            .is_some_and(|dialog| dialog.is_mapped())));
        let dialog = first
            .visible_dialog()
            .unwrap()
            .downcast::<adw::AlertDialog>()
            .unwrap();
        assert!(dialog.body().contains("1 background task will stop"));
        let cancel =
            crate::window::imp::test_support::button_labelled(dialog.upcast_ref(), "Keep Waiting")
                .unwrap();
        assert!(
            crate::testutil::pump_until(&ctx, 5, || cancel.is_mapped() && cancel.is_sensitive())
        );
        crate::testutil::settle(&ctx);
        // Activate the real cancel response: choose_future waits on AlertDialog::response.
        cancel.emit_clicked();
        assert!(crate::testutil::pump_until(&ctx, 5, || !first
            .imp()
            .unasked_prompt_open
            .get()));
        assert!(crate::testutil::pump_until(&ctx, 5, || first
            .visible_dialog()
            .is_none_or(
                |open| open != dialog.clone().upcast::<adw::Dialog>()
            )));
        // A mapped dismissal must also deliver the configured close response on 1.5.
        let seen = switched.clone();
        first.imp().when_not_busy(&id, move |_| seen.set(true));
        assert!(crate::testutil::pump_until(&ctx, 5, || first
            .visible_dialog()
            .is_some_and(|dialog| dialog.is_mapped())));
        let dismissed = first
            .visible_dialog()
            .unwrap()
            .downcast::<adw::AlertDialog>()
            .unwrap();
        assert_eq!(dismissed.close_response(), "cancel");
        crate::testutil::settle(&ctx);
        assert!(dismissed.close(), "the mapped question must close");
        assert!(crate::testutil::pump_until(&ctx, 5, || !first
            .imp()
            .unasked_prompt_open
            .get()));
        assert!(crate::testutil::pump_until(&ctx, 5, || first
            .visible_dialog()
            .is_none_or(
                |open| open != dismissed.clone().upcast::<adw::Dialog>()
            )));
        assert!(!switched.get(), "cancelling must not run the switch");
        assert_eq!(
            first
                .imp()
                .tabs
                .borrow()
                .iter()
                .find_map(|t| t.chat.as_ref())
                .unwrap()
                .background
                .len(),
            1
        );
        first.imp().closing_started.set(true);
        second.present();
        assert!(second.imp().open_thread(&id, true).is_none());
        assert!(crate::testutil::pump_until(&ctx, 5, || {
            crate::testutil::descendants(second.upcast_ref())
                .iter()
                .any(|w| {
                    w.downcast_ref::<gtk4::Label>()
                        .is_some_and(|l| l.text() == "This thread is closing in another window")
                })
        }));
        second.imp().save_open_threads();
        let saved: serde_json::Value =
            serde_json::from_str(&app_store().meta(OPEN_THREADS_KEY).unwrap().unwrap()).unwrap();
        assert_eq!(saved["open"], serde_json::json!([]));
        second.imp().close_row_now(&RowKey::Thread(id.clone()));
        assert!(first.imp().page_of_thread(&id).is_none());
        assert!(thread_owner(&id).is_none());
        first.destroy();
        second.destroy();
    }

    #[test]
    fn registry_returns_the_window_already_showing_a_thread() {
        let first = Rc::new("first window");
        let second = Rc::new("second window");
        let mut registry = HashMap::new();
        registry.insert("t".into(), Rc::downgrade(&first));
        let found = registry_owner(&mut registry, "t", std::rc::Weak::upgrade).unwrap();
        assert!(Rc::ptr_eq(&found, &first));
        assert!(!Rc::ptr_eq(&found, &second));
        drop(found);
        drop(first);
        assert!(registry_owner(&mut registry, "t", std::rc::Weak::upgrade).is_none());
        assert!(!registry.contains_key("t"));
    }

    #[test]
    fn open_threads_from_two_windows_are_both_saved() {
        let layouts = vec![
            serde_json::json!({"open": ["a"], "selected": "a"}),
            serde_json::json!({"open": ["b", "a"], "selected": "b"}),
        ];
        let saved = saved_open_threads(&layouts, Some("b".into()));
        assert_eq!(saved["windows"], serde_json::json!(layouts));
        assert_eq!(saved["open"], serde_json::json!(["a", "b"]));
        assert_eq!(saved["selected"], "b");
        let known = vec!["a".into(), "b".into()];
        let new_only = serde_json::json!({"windows": layouts});
        assert_eq!(restorable(&new_only, &known, 5), known);
        assert_eq!(restorable(&new_only, &known, 1), ["a"]);
        assert_eq!(selected_to_restore(&saved, &known), Some("b".into()));
    }

    #[test]
    fn the_old_open_threads_shape_still_restores() {
        let saved = serde_json::json!({"open": ["gone", "b", "a", "b"], "selected": "b"});
        let known = vec!["a".into(), "b".into()];
        let open = restorable(&saved, &known, 10);
        assert_eq!(open, ["b", "a"]);
        assert_eq!(selected_to_restore(&saved, &open), Some("b".into()));
    }

    #[test]
    fn closing_prevents_session_start() {
        let window = AgentTerminalWindow::default();
        assert!(window.session_start_allowed());
        window.closing_started.set(true);
        assert!(!window.session_start_allowed());
    }

    #[test]
    fn a_stale_scan_does_not_overwrite_a_newer_one() {
        SCAN_GENERATION.with(|current| {
            current.set(1);
            assert!(scan_is_current(1));
            current.set(2); // a scan requested by another window supersedes it too
            assert!(!scan_is_current(1));
            assert!(scan_is_current(2));
        });
    }

    #[test]
    fn a_pending_first_prompt_is_restored_without_being_stored_as_sent() {
        let store = Store::open_in_memory().unwrap();
        let ids = NewThreadIds {
            thread: "thread".into(),
            provider: "provider".into(),
        };
        record_new_thread_as(&store, &ids, &NewThreadSpec::new("/tmp", Driver::Claude)).unwrap();
        let text = "Please continue\nPASSWORD=private-value";
        let prompt = agent_core::redact::redact(text);
        save_pending_prompt(&store, &ids.thread, text).unwrap();
        let loaded = load_thread(&store, &ids.thread, None).unwrap();
        assert_eq!(loaded.pending_prompt, Some(prompt));
        assert!(loaded.history.is_empty());
        assert!(!store.has_messages(&ids.thread).unwrap());
        assert!(!loaded.pending_prompt.unwrap().contains("private-value"));
        store
            .append_user_message(&ids.thread, Some(&ids.provider), "Please continue")
            .unwrap();
        assert!(load_thread(&store, &ids.thread, None)
            .unwrap()
            .pending_prompt
            .is_none());
        assert_eq!(
            store
                .meta(&pending_prompt_key(&ids.thread))
                .unwrap()
                .as_deref(),
            None
        );
        save_pending_prompt(&store, &ids.thread, text).unwrap();
        store.delete_thread(&ids.thread).unwrap();
        assert_eq!(
            store
                .meta(&pending_prompt_key(&ids.thread))
                .unwrap()
                .as_deref(),
            None
        );
    }

    #[test]
    fn only_agent_questions_and_approvals_are_interruptions() {
        use agent_core::event::QuestionSource;
        let question = |source| Event::QuestionRequested {
            questions: Vec::new(),
            source,
        };
        assert!(!is_interruption(&question(QuestionSource::Reply)));
        assert!(is_interruption(&question(QuestionSource::Agent)));
        assert!(is_interruption(&Event::ApprovalRequested {
            tool: "Bash".into(),
            title: None,
            input: serde_json::Value::Null,
            reason: None,
            options: Vec::new(),
            response: agent_core::event::ResponseCapability::Live,
            remembers: None,
        }));
        assert!(!is_interruption(&Event::ApprovalExpired));
    }

    pub(crate) fn sidebar_focus_survives_refresh(window: &crate::window::AgentTerminalWindow) {
        let imp = window.imp();
        let sidebar = imp.sidebar.borrow().clone().expect("sidebar");
        let key = sidebar
            .keys
            .borrow()
            .iter()
            .find_map(Clone::clone)
            .expect("a thread row");
        let close_for_key = || {
            let index = sidebar
                .keys
                .borrow()
                .iter()
                .position(|row| row.as_ref() == Some(&key))?;
            let row = sidebar.list.row_at_index(i32::try_from(index).ok()?)?;
            row.child()?
                .last_child()
                .filter(|button| button.has_css_class("thread-close"))
        };
        window.set_default_size(950, 650);
        window.present();
        if !imp
            .split_view
            .borrow()
            .as_ref()
            .is_some_and(|split| split.shows_sidebar())
        {
            imp.toggle_sidebar();
        }
        let ctx = glib::MainContext::default();
        let accepted_focus = crate::testutil::pump_until(&ctx, 5, || {
            close_for_key().is_some_and(|button| {
                button.is_mapped() && button.is_sensitive() && button.grab_focus()
            })
        });
        assert!(
            accepted_focus,
            "the shown sidebar's current close button must accept focus after revealing"
        );
        // Mapping happens before the split-view reveal finishes accepting focus. State and
        // time callbacks can also rebuild rows; each attempt resolves the current control.
        let focus = gtk4::prelude::GtkWindowExt::focus(window).expect("focused control");
        assert_eq!(
            sidebar_focus_target(&sidebar, &focus),
            Some((key.clone(), Some("thread-close")))
        );
        imp.refresh_sidebar();
        let focus = gtk4::prelude::GtkWindowExt::focus(window).expect("focus after refresh");
        assert_eq!(
            sidebar_focus_target(&sidebar, &focus),
            Some((key, Some("thread-close")))
        );
    }

    /// A thread page drives a real agent process end to end: the deterministic Codex fixture
    /// (`tests/support/scripted_codex.py`; no provider, tool or network). Its session starts,
    /// a turn runs and finishes, an approval marks the thread busy and needing the user in the
    /// sidebar, and Stop clears both. Run from the window walkthrough (GTK has one thread).
    pub(crate) fn a_thread_page_runs_a_real_session(window: &crate::window::AgentTerminalWindow) {
        use crate::chat::ChatBackend;
        use crate::testutil::pump_until;
        // The app's own log lines (why a thread opened with or without a session) go to the
        // test's output, so a failure here explains itself.
        let _ = tracing_subscriber::fmt()
            .with_test_writer()
            .with_max_level(tracing::Level::DEBUG)
            .try_init();
        let imp = window.imp();
        let ctx = glib::MainContext::default();
        let dir = tempfile::tempdir().expect("tmp");
        let folder = dir.path().to_string_lossy().into_owned();
        let frames =
            || std::fs::read_to_string(dir.path().join("frames.ndjson")).unwrap_or_default();

        // Codex resolves to python3 running the fixture, which keeps its frames in `dir`. The
        // profile gets a command of its own: the resolution cache is keyed by command, and a
        // Codex page an earlier check opened may still be resolving the old one, in the
        // background, and would overwrite a seeded entry under it ("not found").
        let (old_command, env_file) = {
            let config = imp.config.borrow();
            let codex = config
                .agent_profile(Driver::Codex)
                .expect("a Codex profile");
            (codex.command.clone(), codex.env_file.clone())
        };
        // Still named `codex`: the window tells a profile's agent by its command's file name, and
        // a profile it cannot place falls back to the default one, whose plain `codex` would
        // resolve to a real install on PATH.
        let command = "/nonexistent/scripted-fixture/codex".to_owned();
        for profile in imp.config.borrow_mut().profiles.iter_mut() {
            if profile.command == old_command {
                profile.command = command.clone();
                profile.args = vec![
                    "-I".into(),
                    format!(
                        "{}/tests/support/scripted_codex.py",
                        env!("CARGO_MANIFEST_DIR")
                    ),
                    folder.clone(),
                ];
            }
        }
        RESOLVED.with(|r| {
            r.borrow_mut().insert(
                (command.clone(), env_file.clone()),
                ResolvedAgent {
                    program: Some("/usr/bin/python3".into()),
                    env: Vec::new(),
                    env_failed: false,
                },
            )
        });
        // Never a real agent: the profile the window will use for Codex must be this one, and
        // resolve to python3 running the fixture, before anything is opened.
        {
            let config = imp.config.borrow();
            let used = config
                .agent_profile(Driver::Codex)
                .expect("a Codex profile");
            assert_eq!(
                used.command, command,
                "the window would use another profile"
            );
            assert_eq!(
                cached_agent(used).and_then(|r| r.program).as_deref(),
                Some("/usr/bin/python3"),
                "the fixture's profile must resolve to python3"
            );
        }
        let availability = AgentAvailability::shared();
        let before = availability.get(Driver::Codex);
        availability.set(
            Driver::Codex,
            Availability::Ready("/usr/bin/python3".into()),
        );

        imp.new_chat_thread(Some(Driver::Codex), Some(folder.clone()), None);
        let thread = imp
            .tabs
            .borrow()
            .last()
            .and_then(|t| t.chat.as_ref().map(|c| c.thread.clone()))
            .expect("a thread page");
        let state = |f: &dyn Fn(&ChatTab) -> bool| imp.with_chat(&thread, f).unwrap_or(false);
        let slot = imp.slot_of(&thread).expect("the page's slot");
        let page_state = || {
            imp.with_chat(&thread, |c| {
                format!(
                    "view built {}, building {}, starting {}, unavailable {}",
                    c.view.is_some(),
                    c.building,
                    c.starting,
                    c.unavailable
                )
            })
        };
        assert!(
            pump_until(&ctx, 15, || slot.get().is_some()),
            "the session starts; Codex is {:?}; resolved now: {:?}; page: {:?}; fixture frames: {}",
            availability.get(Driver::Codex),
            imp.config
                .borrow()
                .agent_profile(Driver::Codex)
                .and_then(cached_agent)
                .map(|r| r.program),
            page_state(),
            frames()
        );
        // Nothing is sent until the fixture itself has answered: it counts its connections
        // into `dir` the moment it starts. Anything else that started fails here, unprompted.
        assert!(
            pump_until(&ctx, 15, || dir.path().join("connections").exists()),
            "the process that started is the fixture"
        );
        assert!(
            !slot.get().expect("session").launched_free(),
            "start_session_bound passes free = false for a metered profile"
        );

        // A plain turn: sent to the agent, finished, and nothing left needing the user.
        slot.send_prompt("success");
        assert!(
            pump_until(&ctx, 15, || frames().contains("turn/completed")
                && state(&|c| !c.running)),
            "the turn finishes; fixture frames: {}",
            frames()
        );
        assert!(
            app_store().has_messages(&thread).expect("read"),
            "the prompt is stored"
        );
        assert!(!imp.row_is_busy(&RowKey::Thread(thread.clone())));

        delegation::tests::cancelled_start_can_retry(window);
        delegation::tests::transfer_keeps_live_view_routes(window, &thread, &slot);

        // An approval: the thread is busy and asks for the user, in its page and its row.
        slot.send_prompt("approve this");
        assert!(
            pump_until(&ctx, 15, || state(&|c| c.approval)),
            "the approval reaches the page; fixture frames: {}",
            frames()
        );
        assert!(
            imp.row_is_busy(&RowKey::Thread(thread.clone())),
            "closing would cut work short"
        );
        imp.reload_summaries();
        let badge = || {
            imp.sidebar_rows()
                .into_iter()
                .find(|r| r.key == RowKey::Thread(thread.clone()))
                .and_then(|r| r.badge)
        };
        assert_eq!(badge(), Some(Badge::NeedsApproval));

        // Stop: the agent is told, the turn ends, and nothing is left waiting.
        slot.interrupt();
        assert!(
            pump_until(&ctx, 15, || state(&|c| !c.approval && !c.running)),
            "stop ends the turn; fixture frames: {}",
            frames()
        );
        assert!(frames().contains("turn/interrupt"));
        assert!(!imp.row_is_busy(&RowKey::Thread(thread.clone())));
        assert_ne!(badge(), Some(Badge::NeedsApproval));

        // Busy again, for what must ask before it cuts the turn short.
        slot.send_prompt("approve again");
        assert!(
            pump_until(&ctx, 15, || state(&|c| c.approval)),
            "a second approval"
        );
        let key = RowKey::Thread(thread.clone());
        // Answers the open dialog with `heading` by clicking its `button`, as a user does; the
        // dialog closes itself.
        let answer = |heading: &str, button: &str| {
            let open = || {
                adw::prelude::AdwApplicationWindowExt::visible_dialog(window)
                    .and_then(|d| d.downcast::<adw::AlertDialog>().ok())
                    .filter(|d| d.heading().as_deref() == Some(heading))
            };
            assert!(pump_until(&ctx, 5, || open().is_some()), "asks: {heading}");
            let dialog = open().expect("the dialog");
            let target =
                crate::window::imp::test_support::button_labelled(dialog.upcast_ref(), button)
                    .unwrap_or_else(|| panic!("{heading} has a {button} button"));
            // A dialog still animating in ignores its buttons: click only once it is shown.
            assert!(
                pump_until(&ctx, 10, || target.is_mapped() && target.is_sensitive()),
                "{heading}'s {button} button is shown"
            );
            crate::testutil::settle(&ctx);
            target.emit_clicked();
            // Closing is animated: wait for it to go (bounded), never a fixed number of turns.
            assert!(
                pump_until(&ctx, 10, || {
                    adw::prelude::AdwApplicationWindowExt::visible_dialog(window)
                        .is_none_or(|d| d != dialog.clone().upcast::<adw::Dialog>())
                }),
                "{heading} closes once answered"
            );
        };

        // Fork while busy: a second thread on the same agent and folder; this one is untouched.
        let pages = imp.tabs.borrow().len();
        imp.view_action(&thread, &ViewAction::Fork);
        assert!(
            pump_until(&ctx, 15, || imp.tabs.borrow().len() == pages + 1),
            "a fork opens"
        );
        let fork = {
            let tabs = imp.tabs.borrow();
            let new = tabs.last().expect("the fork's page");
            let chat = new.chat.as_ref().expect("a thread");
            assert_ne!(chat.thread, thread);
            assert_eq!(
                (chat.driver, new.dir.as_str()),
                (Driver::Codex, folder.as_str())
            );
            chat.thread.clone()
        };
        assert!(state(&|c| c.approval), "forking leaves the source waiting");
        imp.close_row_now(&RowKey::Thread(fork));

        // Closing a busy thread asks once (a second close while it asks adds nothing); Cancel
        // keeps the thread and its turn.
        imp.close_row(&key);
        imp.close_row(&key);
        answer("Stop the Running Turn and Close?", "Cancel");
        // A second question would be the next dialog up, and it would not go away by itself.
        crate::testutil::settle(&ctx);
        assert!(
            adw::prelude::AdwApplicationWindowExt::visible_dialog(window).is_none(),
            "the second close asked nothing more"
        );
        assert!(state(&|c| c.approval), "cancel keeps the thread waiting");

        // Switching agents mid-turn asks too; Keep Waiting changes nothing.
        imp.view_action(
            &thread,
            &ViewAction::Handoff {
                target: Some(Driver::Claude),
            },
        );
        answer("Switch agents now?", "Keep Waiting");
        assert_eq!(slot.get().map(|s| s.status().driver), Some(Driver::Codex));
        assert!(state(&|c| c.approval));

        // Stop and Close: the page goes, and the thread with it from the open pages.
        imp.close_row(&key);
        answer("Stop the Running Turn and Close?", "Stop and Close");
        assert!(
            pump_until(&ctx, 5, || imp.page_of_thread(&thread).is_none()),
            "stop and close closes the page"
        );

        // start_session_bound also passes free = true when the profile runs on a free server.
        availability.set(
            Driver::Codex,
            Availability::Ready("/usr/bin/python3".into()),
        );
        let mut old_provider = None;
        let mut old_model = None;
        for profile in imp.config.borrow_mut().profiles.iter_mut() {
            if profile.command == command {
                old_provider = profile
                    .provider
                    .replace(agent_core::provider::ModelProvider::new(
                        agent_core::provider::ProviderKind::Ollama,
                    ));
                old_model = profile.default_model.replace("qwen3.5:9b".to_owned());
            }
        }
        imp.new_chat_thread(Some(Driver::Codex), Some(folder), None);
        let free_thread = imp
            .tabs
            .borrow()
            .last()
            .and_then(|t| t.chat.as_ref().map(|c| c.thread.clone()))
            .expect("a free thread page");
        let free_slot = imp.slot_of(&free_thread).expect("the free page's slot");
        assert!(
            pump_until(&ctx, 15, || free_slot.get().is_some()),
            "the free-profile session starts"
        );
        assert!(
            free_slot.get().expect("free session").launched_free(),
            "start_session_bound passes free = true for a free-to-run profile"
        );
        imp.close_row_now(&RowKey::Thread(free_thread));

        availability.set(Driver::Codex, before);
        RESOLVED.with(|r| r.borrow_mut().remove(&(command.clone(), env_file)));
        for profile in imp.config.borrow_mut().profiles.iter_mut() {
            if profile.command == command {
                profile.command = old_command.clone();
                profile.provider = old_provider.clone();
                profile.default_model = old_model.clone();
            }
        }
    }

    /// A row that changes what it shows is redrawn inside its widget: it keeps the keyboard
    /// focus and takes its new accessible name, and no other row is touched.
    pub(crate) fn a_changed_row_is_redrawn_in_its_widget(
        window: &crate::window::AgentTerminalWindow,
    ) {
        let imp = window.imp();
        let sidebar = imp.sidebar.borrow().clone().expect("sidebar");
        imp.refresh_sidebar();
        let model = sidebar.drawn.borrow().clone().expect("drawn model");
        let rows = || {
            sidebar
                .drawn_rows
                .borrow()
                .iter()
                .map(|drawn| (drawn.row.clone(), drawn.row.child()))
                .collect::<Vec<_>>()
        };
        let before = rows();
        let mut next = model.clone();
        let row = next
            .pinned
            .iter_mut()
            .chain(next.active.iter_mut())
            .chain(next.groups.iter_mut().flat_map(|g| g.rows.iter_mut()))
            .next()
            .expect("a row");
        row.title = "Renamed in place".into();
        row.badge = Some(Badge::Failed);
        assert_eq!(redraw_for(Some(&model), &next), Redraw::Update);
        assert!(before[0].0.grab_focus());
        imp.update_sidebar_in_place(&sidebar, &next, Redraw::Update, sidebar_now());
        let after = rows();
        assert_eq!(after[0].0, before[0].0, "the row widget stays");
        assert_ne!(after[0].1, before[0].1, "and shows the new contents");
        assert_eq!(after[1..], before[1..], "the others are untouched");
        assert!(before[0].0.is_focus(), "the focus stays on it");
        assert!(before[0].0.has_css_class("thread-failed"));
        let title = |w: &gtk4::Widget| {
            crate::testutil::find_all::<Label>(w)
                .iter()
                .any(|l| l.label() == "Renamed in place")
        };
        assert!(title(before[0].0.upcast_ref()));
        assert!(crate::testutil::has_accessible_label(
            before[0].0.upcast_ref(),
            "Renamed in place"
        ));
        // The next refresh puts the real row back, in the same widget.
        imp.refresh_sidebar();
        assert_eq!(rows()[0].0, before[0].0);
        assert!(!title(before[0].0.upcast_ref()));
    }

    /// A refresh with the same rows, an aged clock, or only the focus changed keeps the row
    /// widgets (and so focus, an open menu and a rename in them); only the age and the glow move.
    /// A page closed while its history is being reduced drops the result, and the thread opens
    /// whole the next time.
    #[test]
    fn a_thread_closed_while_its_history_is_reduced_is_not_built() {
        use crate::testutil::{pump_until, settle};
        crate::testutil::gtk_init().expect("GTK");
        let app = adw::Application::builder()
            .application_id("org.test.ClosedMidReplay")
            .flags(gtk4::gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gtk4::gio::Cancellable>).unwrap();
        let window = crate::window::AgentTerminalWindow::new(&app);
        let imp = window.imp();
        let store = app_store();
        let id = store.new_id().unwrap();
        store
            .create_thread_record(&agent_kit::store::ThreadRecord::new(&id, "/tmp"))
            .unwrap();
        store.append_user_message(&id, None, "Hello").unwrap();
        imp.reload_summaries();

        let closed = Rc::new(std::cell::Cell::new(false));
        let (flag, weak, thread) = (closed.clone(), window.downgrade(), id.clone());
        WHILE_REDUCING.with(|hook| {
            *hook.borrow_mut() = Some(std::boxed::Box::new(move || {
                let window = weak.upgrade().expect("window");
                window.imp().close_row_now(&RowKey::Thread(thread));
                flag.set(true);
            }));
        });
        imp.open_thread(&id, true);
        let ctx = glib::MainContext::default();
        assert!(pump_until(&ctx, 5, || closed.get()));
        settle(&ctx);
        assert!(imp.page_of_thread(&id).is_none());
        imp.open_thread(&id, true);
        let built = || imp.with_chat(&id, |c| c.view.is_some()) == Some(true);
        assert!(pump_until(&ctx, 10, built), "it opens whole the next time");
        window.destroy();
    }

    /// A suspended thread out of sight lets go of its view, unless the view holds something; its
    /// session stays, and showing it builds the view again from the store.
    #[test]
    fn a_suspended_hidden_thread_gives_up_its_view_until_shown() {
        use crate::chat::session::tests::idle_claude;
        use crate::testutil::{pump_until, settle};
        crate::testutil::gtk_init().expect("GTK");
        let app = adw::Application::builder()
            .application_id("org.test.ReleasedView")
            .flags(gtk4::gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gtk4::gio::Cancellable>).unwrap();
        // No installed agent is started: the session is the test's own.
        AgentAvailability::shared().set(Driver::Claude, Availability::Disabled);
        let window = crate::window::AgentTerminalWindow::new(&app);
        window.present();
        let imp = window.imp();
        let ctx = glib::MainContext::default();
        let store = app_store();
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_string_lossy().into_owned();
        let ids: Vec<String> = (0..2).map(|_| store.new_id().unwrap()).collect();
        for id in &ids {
            store
                .create_thread_record(&agent_kit::store::ThreadRecord::new(id, &cwd))
                .unwrap();
        }
        imp.reload_summaries();
        let (hidden, other) = (&ids[0], &ids[1]);
        let view_of = |id: &str| imp.with_chat(id, |c| c.view.clone()).flatten();
        imp.open_thread(hidden, true);
        assert!(pump_until(&ctx, 10, || view_of(hidden).is_some()));
        let slot = imp.slot_of(hidden).expect("slot");
        let weak_slot = Rc::downgrade(&slot);
        let sink: EnvelopeSink = Rc::new(move |env: &Envelope| {
            if let Some(slot) = weak_slot.upgrade() {
                slot.show(env);
            }
        });
        let session = ChatSession::new(
            std::boxed::Box::new(agent_core::claude::ClaudeAdapter::new()),
            idle_claude(dir.path()),
            crate::chat::session::SessionStore {
                handle: app_handle(),
                provider: None,
            },
            hidden.clone(),
            sink,
            None,
        );
        *slot.session.borrow_mut() = Some(session.clone());
        session.send_prompt("remember me");
        let turns = || {
            let events = store.events(hidden, None, 100).unwrap();
            events
                .iter()
                .filter(|(_, e)| matches!(e.event, Event::TurnCompleted { .. }))
                .count()
        };
        assert!(pump_until(&ctx, 10, || turns() >= 2), "the turn ended");
        assert!(pump_until(&ctx, 10, || session.suspend_if_idle()));

        imp.release_suspended_views();
        assert!(view_of(hidden).is_some(), "the shown thread keeps its view");
        imp.open_thread(other, true);
        assert!(pump_until(&ctx, 10, || view_of(other).is_some()));
        view_of(hidden).unwrap().set_draft("half a thought");
        imp.release_suspended_views();
        assert!(view_of(hidden).is_some(), "a draft keeps the view");
        view_of(hidden).unwrap().set_draft("");

        let weak = view_of(hidden).unwrap().downgrade();
        imp.release_suspended_views();
        assert!(view_of(hidden).is_none(), "the view is let go");
        assert!(view_of(other).is_some());
        assert!(
            pump_until(&ctx, 10, || weak.upgrade().is_none()),
            "and freed"
        );
        assert!(session.lifecycle().suspended);

        imp.open_thread(hidden, true);
        assert!(pump_until(&ctx, 10, || view_of(hidden).is_some()));
        settle(&ctx);
        assert!(Rc::ptr_eq(&slot.get().expect("session"), &session));
        assert!(session.lifecycle().suspended, "showing it starts nothing");
        let inner_has = |text: &str| {
            let view = view_of(hidden).expect("view");
            crate::testutil::find_all::<Label>(view.upcast_ref())
                .iter()
                .any(|label| label.text().contains(text))
        };
        assert!(inner_has("remember me"), "rebuilt from the store");
        slot.show(&Envelope::new(Event::Notice {
            text: "said after the rebuild".into(),
        }));
        assert!(pump_until(&ctx, 5, || inner_has("said after the rebuild")));
        session.shutdown(true);
        window.destroy();
    }

    pub(crate) fn sidebar_updates_in_place(window: &crate::window::AgentTerminalWindow) {
        let imp = window.imp();
        let sidebar = imp.sidebar.borrow().clone().expect("sidebar");
        if let Some(tab) = imp.tabs.borrow_mut().get_mut(0) {
            if let Some(chat) = tab.chat.as_mut() {
                chat.approval = true;
            }
        }
        imp.refresh_sidebar();
        let model = sidebar.drawn.borrow().clone().expect("drawn model");
        let (index, waiting) = model
            .rows()
            .enumerate()
            .find(|(_, r)| r.badge == Some(Badge::NeedsApproval))
            .expect("a row waiting for approval");
        let widget = || sidebar.drawn_rows.borrow()[index].row.clone();
        let before = widget();

        // The same rows, a clock three hours on: the widget stays, its age moves.
        CLOCK_SKEW_MS.with(|s| s.set(3 * 3_600_000));
        imp.refresh_sidebar();
        CLOCK_SKEW_MS.with(|s| s.set(0));
        assert_eq!(widget(), before, "an age tick keeps the row widgets");
        let age = sidebar.drawn_rows.borrow()[index].age.label();
        let expected = relative_time(now_ms() + 3 * 3_600_000, waiting.updated_ms);
        assert_eq!(age, expected, "the age label moved on");

        // Focus and the shown row decide the glow and nothing else.
        let now = sidebar_now();
        let restyle = |selected: Option<RowKey>, focused: bool| {
            let next = SidebarModel {
                selected,
                focused,
                ..model.clone()
            };
            imp.update_sidebar_in_place(&sidebar, &next, Redraw::Restyle, now);
        };
        restyle(None, false);
        assert!(widget().has_css_class("needs-attention"));
        restyle(Some(waiting.key.clone()), true);
        assert!(
            !widget().has_css_class("needs-attention"),
            "looking at it clears the glow"
        );
        assert_eq!(sidebar.list.selected_row(), Some(widget()));
        restyle(None, true);
        assert!(widget().has_css_class("needs-attention"));
        assert_eq!(widget(), before, "restyling keeps the row widgets");
        imp.refresh_sidebar();
    }

    /// Times `refresh_sidebar` over a realistic list (75 stored threads) for each trigger the
    /// plan names: a repeat with nothing changed, the 60 s age tick, and a focus change.
    /// Prints the numbers (`cargo test -- --nocapture`).
    pub(crate) fn sidebar_refresh_cost(window: &crate::window::AgentTerminalWindow) {
        use agent_kit::store::ThreadSummary;
        let imp = window.imp();
        let saved = imp.summaries.borrow().clone();
        let now = now_ms();
        let list: Vec<ThreadSummary> = (0..75)
            .map(|i| ThreadSummary {
                id: format!("bench-{i}"),
                title: format!("Bench thread {i}"),
                cwd: format!("/tmp/bench-{}", i % 9),
                updated_at: now - i64::from(i) * 1_700_000,
                driver: Some(if i % 2 == 0 { "claude" } else { "agy" }.to_owned()),
                model: None,
                unread: i % 7 == 0,
                archived: false,
                pin_rank: None,
                tags: Vec::new(),
                error: Default::default(),
            })
            .collect();
        *imp.summaries.borrow_mut() = Some(list);
        imp.refresh_sidebar();
        let time = |what: &str, runs: u32, step: &dyn Fn(u32)| {
            let started = std::time::Instant::now();
            for n in 0..runs {
                step(n);
            }
            eprintln!(
                "sidebar bench: {what}: {:.3} ms per call over {runs}",
                started.elapsed().as_secs_f64() * 1000.0 / f64::from(runs)
            );
        };
        time("repeat, nothing changed", 20, &|_| imp.refresh_sidebar());
        time("age tick (clock 2 min on)", 20, &|n| {
            CLOCK_SKEW_MS.with(|s| s.set(i64::from(n + 1) * 120_000));
            imp.refresh_sidebar();
        });
        CLOCK_SKEW_MS.with(|s| s.set(0));
        *imp.summaries.borrow_mut() = saved;
        imp.refresh_sidebar();
    }

    /// A thread menu hangs off the sidebar list, so a rebuild while it is open must clear the
    /// rows, return, and leave the menu where it was.
    #[test]
    #[ignore = "needs a display; run alone: cargo test clear_rows -- --ignored"]
    fn clear_rows_ends_and_keeps_an_open_menu() {
        crate::testutil::gtk_init().expect("GTK init");
        let list = gtk4::ListBox::new();
        for _ in 0..3 {
            list.append(&gtk4::Label::new(Some("row")));
        }
        let menu = gtk4::PopoverMenu::from_model(None::<&gtk4::gio::MenuModel>);
        menu.set_parent(&list);

        clear_rows(&list);

        assert!(list.row_at_index(0).is_none(), "every row is gone");
        assert_eq!(
            menu.parent().as_ref(),
            Some(list.upcast_ref::<gtk4::Widget>()),
            "the menu survives the rebuild"
        );
        menu.unparent();
    }

    fn native(
        driver: Driver,
        id: &str,
        cwd: Option<&str>,
        modified: i64,
    ) -> agent_kit::native::NativeSession {
        agent_kit::native::NativeSession {
            driver,
            native_id: id.into(),
            cwd: cwd.map(str::to_owned),
            title: Some(format!("session {id}")),
            modified,
        }
    }

    #[test]
    fn opening_a_thread_on_a_native_session_imports_its_history_once() {
        const TRANSCRIPT: &str = include_str!(
            "../../../crates/agent-core/tests/fixtures/claude-transcript-synthetic.jsonl"
        );
        let home = tempfile::tempdir().expect("home");
        let project = home.path().join(".claude/projects/-repo");
        std::fs::create_dir_all(&project).expect("projects");
        let id = "0b3c6c1e-5d2a-4f0e-9a1b-2c3d4e5f6a7b";
        std::fs::write(project.join(format!("{id}.jsonl")), TRANSCRIPT).expect("transcript");

        let store = Store::open_in_memory().expect("store");
        let thread = store
            .link_native_thread("/repo", None, 1_000, "claude", id)
            .expect("link");
        let load = |thread: &str, home: Option<&std::path::Path>| {
            load_thread(&store, thread, home).expect("load")
        };
        let first = load(&thread, Some(home.path()));
        assert!(
            first.history.iter().any(|(_, e)| matches!(
                e.event,
                Event::ItemStarted {
                    kind: ItemKind::UserMessage,
                    ..
                }
            )),
            "the conversation shows"
        );
        assert!(
            first
                .history
                .iter()
                .all(|(driver, _)| *driver == Some(Driver::Claude)),
            "imported events are credited to the session's agent"
        );
        // Opened again: read from the store, never imported twice.
        let again = load(&thread, Some(home.path()));
        assert_eq!(again.history.len(), first.history.len());
        // No home (the memory-only store, tests): nothing is read from disk.
        let other = store
            .link_native_thread(
                "/repo",
                None,
                1_000,
                "claude",
                "1b3c6c1e-5d2a-4f0e-9a1b-2c3d4e5f6a7b",
            )
            .expect("link");
        assert!(load(&other, None).history.is_empty());

        // A transcript that is not there: one notice, stored, so it is not retried every open.
        let missing = load(&other, Some(home.path()));
        assert!(matches!(
            missing.history.as_slice(),
            [(_, e)] if matches!(&e.event, Event::Notice { text } if text.contains("could not be loaded"))
        ));
        assert_eq!(load(&other, Some(home.path())).history.len(), 1);
    }

    #[test]
    fn recent_sessions_become_threads_once_in_session_order_and_never_return_after_a_delete() {
        let store = Store::open_in_memory().expect("store");
        let sessions = [
            native(Driver::Claude, "c-new", Some("/w/new"), 2_000),
            native(Driver::Agy, "a-old", None, 1_000),
        ];
        assert_eq!(
            link_recent_sessions(&store, &sessions, "/home/u"),
            [Driver::Claude, Driver::Agy],
            "each one added, by its agent (the toast names them)"
        );
        let threads = store.list_threads(false).expect("list");
        let titles: Vec<_> = threads.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(
            titles,
            ["session c-new", "session a-old"],
            "newest session first"
        );
        assert_eq!(threads[0].cwd, "/w/new");
        assert_eq!(
            threads[1].cwd, "/home/u",
            "no recorded folder: the fallback"
        );
        assert_eq!(threads[1].driver.as_deref(), Some("agy"));
        // The thread resumes the session: its provider thread carries the native id.
        let pt = load_provider(&store, &threads[0].id)
            .expect("read")
            .expect("provider");
        assert_eq!(pt.native_id.as_deref(), Some("c-new"));

        // A second scan adds nothing.
        assert!(link_recent_sessions(&store, &sessions, "/home/u").is_empty());
        // A deleted one stays gone.
        store.delete_thread(&threads[1].id).expect("delete");
        assert!(link_recent_sessions(&store, &sessions, "/home/u").is_empty());
        assert_eq!(store.list_threads(true).expect("list").len(), 1);
    }

    #[test]
    fn a_rescan_keeps_found_binaries_that_still_exist_and_looks_again_for_the_rest() {
        let dir = tempfile::tempdir().expect("tmp");
        let present = dir.path().join("claude");
        std::fs::write(&present, "").expect("file");
        let agent = |program: Option<String>| ResolvedAgent {
            program,
            env: Vec::new(),
            env_failed: false,
        };
        RESOLVED.with(|r| {
            let mut r = r.borrow_mut();
            r.clear();
            r.insert(
                ("claude".into(), None),
                agent(Some(present.display().to_string())),
            );
            r.insert(("agy".into(), None), agent(None));
            r.insert(
                ("codex".into(), None),
                agent(Some("/nonexistent/codex".into())),
            );
        });
        forget_stale_resolutions();
        let kept: Vec<String> = RESOLVED.with(|r| r.borrow().keys().map(|k| k.0.clone()).collect());
        assert_eq!(
            kept,
            ["claude"],
            "missing and vanished entries are probed again"
        );
        RESOLVED.with(|r| r.borrow_mut().clear());
    }

    #[test]
    fn an_agent_that_is_not_ready_is_never_launched() {
        for (state, text) in [
            (Availability::Missing, "Claude is not available."),
            (Availability::Disabled, "Claude is switched off."),
            (Availability::Detecting, "Claude is still being detected."),
        ] {
            let refused = agent_launch_with(&state, Driver::Claude, "t", "/w", None);
            assert_eq!(refused.err().as_deref(), Some(text));
        }
    }

    #[test]
    fn the_catalogue_wait_ends_at_the_limit_or_as_soon_as_the_list_is_fresh() {
        use std::time::Duration;
        let ctx = glib::MainContext::new();
        let step = Duration::from_millis(5);
        // Never fresh: gives up at the limit (and does not hang).
        let started = std::time::Instant::now();
        let fresh = ctx.block_on(wait_until(Duration::from_millis(40), step, || false));
        assert!(!fresh);
        assert!(started.elapsed() < Duration::from_secs(2));
        // Fresh after a few polls: returns true well before the limit.
        let polls = std::cell::Cell::new(0);
        let fresh = ctx.block_on(wait_until(Duration::from_secs(5), step, || {
            polls.set(polls.get() + 1);
            polls.get() > 3
        }));
        assert!(fresh);
        // Already fresh: no waiting at all.
        assert!(ctx.block_on(wait_until(Duration::ZERO, step, || true)));
    }

    #[test]
    fn unset_list_always_drops_an_inherited_approval_socket() {
        let names = unset_list(&[]);
        assert!(names.iter().any(|n| n == agent_core::approval::ENV_SOCKET));
        assert!(names
            .iter()
            .any(|n| n == crate::approval_server::ENV_HOOK_BIN));
    }

    /// `clear_env` names what the given environment holds, never what the test process happened
    /// to inherit: a launching session's marker is removed when present, and nothing absent is.
    #[test]
    fn unset_list_from_reads_only_the_environment_it_is_given() {
        let clear = vec!["CLAUDECODE".to_owned(), "CODEX_*".to_owned()];
        let names = unset_list_from(
            vec![
                "CLAUDECODE=1".to_owned(),
                "CODEX_THREAD=x".to_owned(),
                "PATH=/usr/bin".to_owned(),
            ],
            &clear,
        );
        assert!(names.iter().any(|n| n == "CLAUDECODE"), "{names:?}");
        assert!(names.iter().any(|n| n == "CODEX_THREAD"), "{names:?}");
        assert!(!names.iter().any(|n| n == "PATH"));
        let none = unset_list_from(vec!["PATH=/usr/bin".to_owned()], &clear);
        assert!(!none.iter().any(|n| n == "CLAUDECODE"), "{none:?}");
        assert!(none.iter().any(|n| n == agent_core::approval::ENV_SOCKET));
    }

    #[test]
    fn an_unstarted_slot_reports_its_thread_agent() {
        let slot = SessionSlot {
            thread: None,
            switch_serial: Rc::new(std::cell::Cell::new(0)),
            start_attempt: std::cell::Cell::new(0),
            worker_subscriber: RefCell::new(None),
            worker_diffs: RefCell::new(Vec::new()),
            session: RefCell::new(None),
            view: RefCell::new(None),
            heard: Default::default(),
            driver: std::cell::Cell::new(Driver::Agy),
            model: Some("gemini".into()),
            mode: Mode::Plan,
            remote: false,
        };
        let status = slot.status();
        assert_eq!(status.driver, Driver::Agy);
        assert!(!status.alive);
        assert_eq!(slot.control(Control::Usage), "ctl-unstarted");
        let codex = SessionSlot {
            thread: None,
            switch_serial: Rc::new(std::cell::Cell::new(0)),
            start_attempt: std::cell::Cell::new(0),
            worker_subscriber: RefCell::new(None),
            worker_diffs: RefCell::new(Vec::new()),
            session: RefCell::new(None),
            view: RefCell::new(None),
            heard: Default::default(),
            driver: std::cell::Cell::new(Driver::Codex),
            model: None,
            mode: Mode::Ask,
            remote: false,
        };
        assert_eq!(codex.status().driver, Driver::Codex);
        assert!(codex.status().capabilities.live_approvals);
        assert!(codex.status().capabilities.image_input);
        // Codex on another machine takes no images, before its session exists too.
        let remote = SessionSlot {
            remote: true,
            ..codex
        };
        let status = remote.status();
        assert!(status.remote);
        assert!(!status.capabilities.image_input);
        assert_eq!(
            status.images_refused,
            Some(agent_core::remote::CODEX_IMAGES_REFUSED)
        );
    }

    /// A thread whose session has not started (its agent not ready, its start still waiting or
    /// failed) would drop a prompt with an error: a review sent to it is refused before that,
    /// through the real slot and view, and the diff panel keeps every comment.
    #[test]
    #[ignore = "constructs GTK widgets; run on a private display"]
    fn a_review_to_a_thread_with_no_session_keeps_its_comments() {
        crate::testutil::gtk_init().expect("GTK init");
        crate::testutil::adw_init().expect("adw init");
        let slot = Rc::new(SessionSlot {
            thread: Some("t1".into()),
            switch_serial: Rc::new(std::cell::Cell::new(0)),
            start_attempt: std::cell::Cell::new(0),
            worker_subscriber: RefCell::new(None),
            worker_diffs: RefCell::new(Vec::new()),
            session: RefCell::new(None),
            view: RefCell::new(None),
            heard: Default::default(),
            driver: std::cell::Cell::new(Driver::Claude),
            model: None,
            mode: Mode::Ask,
            remote: false,
        });
        assert_eq!(
            slot.send_refusal().as_deref(),
            Some("Claude is not running for this thread yet")
        );
        let view = ChatView::new(slot.clone());
        *slot.view.borrow_mut() = Some(view.downgrade());
        let refused = view;
        crate::window::diff_panel::tests::a_refused_review_is_kept(move |text| {
            refused.submit_review(&text)
        });
        assert!(slot.get().is_none(), "nothing started a session");
    }

    #[test]
    fn a_thread_starts_in_the_chosen_mode_before_any_default() {
        use Mode::{AcceptEdits, Ask, Plan};
        assert_eq!(start_mode(Some(Ask), Some(Plan), Some(AcceptEdits)), Ask);
        assert_eq!(start_mode(None, Some(Plan), Some(AcceptEdits)), Plan);
        assert_eq!(start_mode(None, None, Some(AcceptEdits)), AcceptEdits);
        assert_eq!(start_mode(None, None, None), Ask);
        // A mode carried to a new thread (fork, continue) is stored as the user's choice, so it
        // beats the profile's default on the new thread's first start.
        let carried = [Envelope::new(Event::ModeChosen { mode: Ask })];
        let chosen = crate::chat::session::chosen_mode(carried.iter());
        assert_eq!(start_mode(chosen, None, Some(Plan)), Ask);
    }

    #[test]
    fn a_retired_model_is_replaced_only_on_a_fresh_list_and_the_move_is_recorded() {
        use agent_core::catalog::CatalogModel;
        let model = |id: &str| CatalogModel {
            driver: Driver::Claude,
            id: id.into(),
            display: id.to_uppercase(),
            description: None,
            efforts: vec!["low".into(), "high".into()],
            default_effort: None,
            via: None,
            tools: None,
        };
        let list = vec![model("default"), model("sonnet")];
        let run =
            |fresh, m: &str| decide_live_model(&list, fresh, Some(m.into()), Some("high".into()));
        // Cached or loading: left alone, even if it looks gone.
        assert_eq!(
            run(false, "claude-sonnet-3-7").0.as_deref(),
            Some("claude-sonnet-3-7")
        );
        // A listed model is left alone.
        assert_eq!(run(true, "sonnet").0.as_deref(), Some("sonnet"));
        assert!(run(true, "sonnet").2.is_none());
        // A retired one is replaced, keeping the effort the target offers.
        let (m, e, moved) = run(true, "claude-sonnet-3-7");
        assert_eq!((m.as_deref(), e.as_deref()), (Some("sonnet"), Some("high")));
        assert_eq!(moved.expect("recorded").model, "claude-sonnet-3-7");
        // No model at all is the agent's own default: nothing to port.
        assert_eq!(
            decide_live_model(&list, true, None, None),
            (None, None, None)
        );
    }

    fn sonnet() -> agent_core::catalog::CatalogModel {
        agent_core::catalog::CatalogModel {
            driver: Driver::Claude,
            id: "sonnet".into(),
            display: "Sonnet".into(),
            description: None,
            efforts: vec!["low".into(), "high".into()],
            default_effort: None,
            via: None,
            tools: None,
        }
    }

    /// A catalogue holding only a recent cached Claude list (fetched a minute ago, last run).
    fn cached_catalog(dir: &std::path::Path) -> Rc<ModelCatalog> {
        let path = dir.join("models.json");
        let cache = serde_json::json!({
            "claude": [sonnet()],
            "read_at": {"claude": crate::freshness::now_epoch() - 60},
        });
        std::fs::write(&path, cache.to_string()).unwrap();
        Rc::new(ModelCatalog::with_cache(Some(path)))
    }

    /// A start from a list fetched in this run does not wait.
    #[test]
    fn a_thread_started_after_this_runs_fetch_does_not_wait() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = cached_catalog(dir.path());
        catalog.land_fetch(Driver::Claude, vec![sonnet()]);
        let ctx = glib::MainContext::new();
        let started = std::time::Instant::now();
        assert!(ctx.block_on(wait_for_catalog(&catalog, Driver::Claude, CATALOG_WAIT)));
        assert!(started.elapsed() < std::time::Duration::from_millis(50));
    }

    /// A cached list, however recent, is neither a reason to skip the wait nor to port a model
    /// in argv: the start waits (at most CATALOG_WAIT) for this run's fetch, which then ports a
    /// retired model before it reaches argv.
    #[test]
    fn a_thread_started_from_only_a_cached_list_waits_then_ports_a_retired_model() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = cached_catalog(dir.path());
        assert_eq!(catalog.models_of(Driver::Claude).len(), 1, "cache read");
        assert!(
            !catalog.is_settled(Driver::Claude),
            "cache alone does not settle"
        );
        // On the cached list alone, nothing is ported.
        let retired = || {
            (
                Some("claude-sonnet-3-7".to_owned()),
                Some("high".to_owned()),
            )
        };
        let decide = |c: &ModelCatalog| {
            let (m, e) = retired();
            decide_live_model(
                &c.models_of(Driver::Claude),
                c.is_fresh(Driver::Claude),
                m,
                e,
            )
        };
        assert_eq!(decide(&catalog).0.as_deref(), Some("claude-sonnet-3-7"));
        crate::testutil::in_loop(|ctx| {
            // This run's fetch lands while the start waits.
            let landing = catalog.clone();
            ctx.spawn_local(async move {
                glib::timeout_future(std::time::Duration::from_millis(150)).await;
                landing.land_fetch(Driver::Claude, vec![sonnet()]);
            });
            let started = std::time::Instant::now();
            let settled = ctx.block_on(wait_for_catalog(&catalog, Driver::Claude, CATALOG_WAIT));
            assert!(settled);
            let waited = started.elapsed();
            assert!(waited >= std::time::Duration::from_millis(100), "it waited");
            assert!(waited <= CATALOG_WAIT);
        });
        let (model, effort, ported) = decide(&catalog);
        assert_eq!(
            (model.as_deref(), effort.as_deref()),
            (Some("sonnet"), Some("high"))
        );
        assert_eq!(ported.expect("recorded").model, "claude-sonnet-3-7");
    }

    fn hook_target(
        home: Option<&std::path::Path>,
        cwd: Option<&std::path::Path>,
    ) -> crate::hook_config::HookTarget {
        let mut env = AgentEnv {
            env: home
                .map(|home| vec![("HOME".into(), home.to_string_lossy().into_owned())])
                .unwrap_or_default(),
            unset: crate::hook_config::CONFIG_REDIRECT_VARS
                .into_iter()
                .map(str::to_owned)
                .collect(),
        };
        env.unset.push("HOME".into());
        crate::hook_config::HookTarget::new(&env, cwd.map(std::path::Path::to_path_buf))
    }

    #[test]
    fn an_unchecked_hook_fails_closed_and_says_it_is_not_checked_yet() {
        let home = std::path::Path::new("/test/home");
        let target = hook_target(Some(home), Some(std::path::Path::new("/tmp")));
        reset_hook_verdicts();
        let before = cached_hook_verdict(&target);
        assert!(before
            .as_ref()
            .is_err_and(|e| e.contains("not been checked")));
        // Whatever the verdict, agy gets no socket: it runs in dangerous permissive mode only.
        for verdict in [before, Err("no entry".into()), Ok(())] {
            assert!(matches!(
                bind_approval(verdict, "t", "/tmp", Mode::Ask),
                Err(Some(reason)) if reason == crate::chat::session::AGY_PERMISSIVE_ONLY
            ));
        }
        remember_hook_probe(
            target.clone(),
            &crate::hook_config::HookProbe::Missing("not installed".into()),
        );
        assert_eq!(
            cached_hook_verdict(&target),
            Err("not installed".to_owned())
        );
        remember_hook_probe(target.clone(), &crate::hook_config::HookProbe::Installed);
        assert_eq!(cached_hook_verdict(&target), Ok(()));
        reset_hook_verdicts();
    }

    #[test]
    fn hook_check_uses_the_profile_home() {
        crate::testutil::in_loop(|ctx| {
            let app = tempfile::tempdir().expect("app home");
            let profile = tempfile::tempdir().expect("profile home");
            let dir = app.path().join(".gemini/config");
            std::fs::create_dir_all(&dir).expect("mkdir");
            std::fs::write(
                dir.join("hooks.json"),
                crate::hook_config::install_entry_json(),
            )
            .expect("hook");
            assert!(ctx
                .block_on(check_hook(hook_target(Some(app.path()), Some(app.path()))))
                .is_ok());
            let env = AgentEnv {
                env: vec![("HOME".into(), profile.path().to_string_lossy().into_owned())],
                unset: crate::hook_config::CONFIG_REDIRECT_VARS
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            };
            let home = crate::agent_home::effective_home(&env);
            assert_eq!(home.as_deref(), Some(profile.path()));
            let target = crate::hook_config::HookTarget::new(&env, Some(app.path().into()));
            assert!(ctx.block_on(check_hook(target.clone())).is_err());
            assert!(cached_hook_verdict(&target).is_err());
            reset_hook_verdicts();
        });
    }

    #[test]
    fn no_home_fails_closed() {
        crate::testutil::in_loop(|ctx| {
            let cwd = tempfile::tempdir().expect("thread directory");
            let env = AgentEnv {
                env: vec![],
                unset: std::iter::once("HOME")
                    .chain(crate::hook_config::CONFIG_REDIRECT_VARS)
                    .map(str::to_owned)
                    .collect(),
            };
            let home = crate::agent_home::effective_home(&env);
            assert_eq!(home, None);
            let target = crate::hook_config::HookTarget::new(&env, Some(cwd.path().into()));
            assert!(ctx.block_on(check_hook(target.clone())).is_err());
            // Even an installed Settings probe with no resolvable home cannot prove a hook.
            remember_hook_probe(target.clone(), &crate::hook_config::HookProbe::Installed);
            assert_eq!(
                cached_hook_verdict(&target),
                Err(crate::chat::session::HOOK_NOT_CHECKED.into())
            );
            reset_hook_verdicts();
        });
    }

    #[test]
    fn a_verdict_for_another_home_is_not_reused() {
        let app = std::path::Path::new("/app/home");
        let profile = std::path::Path::new("/profile/home");
        let cwd = std::path::Path::new("/tmp");
        let app = hook_target(Some(app), Some(cwd));
        let profile = hook_target(Some(profile), Some(cwd));
        remember_hook_probe(app.clone(), &crate::hook_config::HookProbe::Installed);
        assert_eq!(cached_hook_verdict(&app), Ok(()));
        assert_eq!(
            cached_hook_verdict(&profile),
            Err(crate::hook_config::DIFFERENT_HOME.into())
        );
        assert!(
            cached_hook_verdict(&hook_target(None, Some(cwd))).is_err(),
            "clear_env changed before launch"
        );
        remember_hook_probe(
            profile.clone(),
            &crate::hook_config::HookProbe::Missing("no entry".into()),
        );
        assert_eq!(cached_hook_verdict(&profile), Err("no entry".into()));
        assert_eq!(
            cached_hook_verdict(&app),
            Ok(()),
            "another home's check cannot erase this proof"
        );
        reset_hook_verdicts();
    }

    #[test]
    fn a_launch_without_home_rejects_an_earlier_hook_proof() {
        let home = std::path::Path::new("/app/home");
        let target = hook_target(Some(home), Some(std::path::Path::new("/tmp")));
        remember_hook_probe(target.clone(), &crate::hook_config::HookProbe::Installed);
        let checked = cached_hook_verdict(&target);
        assert!(checked.is_ok());
        let cleared = AgentEnv {
            env: vec![],
            unset: std::iter::once("HOME")
                .chain(crate::hook_config::CONFIG_REDIRECT_VARS)
                .map(str::to_owned)
                .collect(),
        };
        assert!(matches!(
            hook_for_launch(checked, &cleared, "/tmp"),
            Err(reason) if reason == crate::chat::session::HOOK_NOT_CHECKED
        ));
        reset_hook_verdicts();
    }

    #[test]
    fn a_redirect_added_before_launch_invalidates_the_hook_proof() {
        let home = std::path::Path::new("/app/home");
        let target = hook_target(Some(home), Some(std::path::Path::new("/tmp")));
        remember_hook_probe(target.clone(), &crate::hook_config::HookProbe::Installed);
        assert!(cached_hook_verdict(&target).is_ok());
        let env = AgentEnv {
            env: vec![
                ("HOME".into(), "/app/home".into()),
                (
                    "ANTIGRAVITY_APP_DATA_DIR".into(),
                    "private-config-value".into(),
                ),
            ],
            unset: crate::hook_config::CONFIG_REDIRECT_VARS
                .into_iter()
                .map(str::to_owned)
                .collect(),
        };
        let refusal = hook_for_launch(Ok(()), &env, "/tmp");
        assert!(matches!(refusal,
            Err(why) if why.contains("ANTIGRAVITY_APP_DATA_DIR") && !why.contains("private-config-value")));
        reset_hook_verdicts();
    }

    #[test]
    fn a_verdict_for_another_directory_is_not_reused() {
        let home = std::path::Path::new("/app/home");
        let first = hook_target(Some(home), Some(std::path::Path::new("/first")));
        let second = hook_target(Some(home), Some(std::path::Path::new("/second")));
        remember_hook_probe(first.clone(), &crate::hook_config::HookProbe::Installed);
        assert_eq!(cached_hook_verdict(&first), Ok(()));
        assert_eq!(
            cached_hook_verdict(&second),
            Err(crate::hook_config::DIFFERENT_DIRECTORY.into())
        );
        reset_hook_verdicts();
    }

    #[test]
    fn two_thread_proofs_coexist_and_refresh_independently() {
        crate::testutil::in_loop(|ctx| {
            let home = tempfile::tempdir().expect("home");
            let hooks = home.path().join(".gemini/config/hooks.json");
            std::fs::create_dir_all(hooks.parent().expect("parent")).expect("mkdir");
            std::fs::write(hooks, crate::hook_config::install_entry_json()).expect("home hook");
            let a = tempfile::tempdir().expect("directory A");
            let b = tempfile::tempdir().expect("directory B");
            let target_a = hook_target(Some(home.path()), Some(a.path()));
            let target_b = hook_target(Some(home.path()), Some(b.path()));
            assert!(ctx.block_on(check_hook(target_a.clone())).is_ok());
            assert!(ctx.block_on(check_hook(target_b.clone())).is_ok());
            let env = AgentEnv {
                env: vec![("HOME".into(), home.path().to_string_lossy().into_owned())],
                unset: crate::hook_config::CONFIG_REDIRECT_VARS
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            };
            for cwd in [a.path(), b.path()] {
                assert!(
                    hook_for_launch(Ok(()), &env, cwd.to_str().expect("cwd")).is_ok(),
                    "checking B must not remove A's skip-flag proof"
                );
            }
            for (changed, other) in [(&target_a, &target_b), (&target_b, &target_a)] {
                let local = changed
                    .cwd
                    .as_ref()
                    .expect("cwd")
                    .join(".agents/hooks.json");
                std::fs::create_dir_all(local.parent().expect("parent")).expect("mkdir");
                std::fs::write(&local, "{}").expect("changed hook");
                assert!(ctx.block_on(check_hook(changed.clone())).is_err());
                assert!(cached_hook_verdict(changed).is_err());
                assert_eq!(cached_hook_verdict(other), Ok(()));
                std::fs::remove_file(local).expect("remove");
                assert!(ctx.block_on(check_hook(changed.clone())).is_ok());
            }
            let changed_home =
                hook_target(Some(std::path::Path::new("/another/home")), Some(a.path()));
            assert!(
                cached_hook_verdict(&changed_home).is_err(),
                "a new HOME requires its own proof"
            );
            reset_hook_verdicts();
        });
    }

    #[test]
    fn refresh_checks_all_directories_and_active_session_homes() {
        let a = std::path::Path::new("/directory/a");
        let b = std::path::Path::new("/directory/b");
        let active = hook_target(Some(std::path::Path::new("/active/home")), Some(a));
        let profile = hook_target(Some(std::path::Path::new("/profile/home")), None);
        let targets = hook_refresh_targets(
            vec![a.into(), b.into(), a.into()],
            vec![active.clone()],
            profile,
        );
        assert_eq!(targets.len(), 3, "duplicates are checked once");
        assert!(targets.contains(&active));
        for cwd in [a, b] {
            assert!(
                targets.contains(&hook_target(
                    Some(std::path::Path::new("/profile/home")),
                    Some(cwd)
                )),
                "every open thread can switch to the current profile"
            );
        }
    }

    #[test]
    fn a_refresh_keeps_all_twenty_open_directory_proofs() {
        let directories: Vec<_> = (0..20)
            .map(|i| std::path::PathBuf::from(format!("/directory/{i}")))
            .collect();
        let profile = hook_target(Some(std::path::Path::new("/profile/home")), None);
        let active = hook_target(
            Some(std::path::Path::new("/active/home")),
            Some(&directories[0]),
        );
        let targets = hook_refresh_targets(directories, vec![active], profile);
        assert_eq!(
            targets.len(),
            21,
            "active and configured homes both count toward capacity"
        );
        let mut cache = crate::hook_config::HookCache::default();
        cache.set_refresh_size(targets.len());
        for target in &targets {
            cache.remember(target, Ok(()));
        }
        for target in &targets {
            assert_eq!(
                cache.lookup(target),
                Ok(()),
                "refresh must not evict its own proofs"
            );
        }
        cache.remember(&targets[0], Err("hook changed".into()));
        assert_eq!(cache.lookup(&targets[0]), Err("hook changed".into()));
        assert_eq!(cache.lookup(&targets[1]), Ok(()));
        cache.set_refresh_size(0);
        assert!(
            cache.lookup(&targets[2]).is_err(),
            "closed sources do not leave an unbounded cache"
        );
        assert_eq!(
            cache.lookup(&targets[0]),
            Err("hook changed".into()),
            "the most recent failed proof remains a refusal"
        );
    }

    #[test]
    fn an_unscoped_probe_cannot_replace_a_launch_proof() {
        crate::testutil::in_loop(|ctx| {
            let home = std::path::Path::new("/app/home");
            let scoped = hook_target(Some(home), Some(std::path::Path::new("/tmp")));
            let unscoped = hook_target(Some(home), None);
            remember_hook_probe(scoped.clone(), &crate::hook_config::HookProbe::Installed);
            assert!(ctx.block_on(check_hook(unscoped.clone())).is_err());
            remember_hook_probe(unscoped.clone(), &crate::hook_config::HookProbe::Installed);
            assert!(cached_hook_verdict(&unscoped).is_err());
            assert_eq!(cached_hook_verdict(&scoped), Ok(()));
            reset_hook_verdicts();
        });
    }

    #[test]
    fn a_cache_mismatch_names_the_home_and_rejects_the_launch() {
        let cached = hook_target(
            Some(std::path::Path::new("/cached")),
            Some(std::path::Path::new("/tmp")),
        );
        remember_hook_probe(cached, &crate::hook_config::HookProbe::Installed);
        let env = AgentEnv {
            env: vec![("HOME".into(), "/actual".into())],
            unset: crate::hook_config::CONFIG_REDIRECT_VARS
                .into_iter()
                .map(str::to_owned)
                .collect(),
        };
        let refusal = hook_for_launch(Ok(()), &env, "/tmp");
        assert_eq!(refusal, Err(crate::hook_config::DIFFERENT_HOME.into()));
        reset_hook_verdicts();
    }

    /// A switch's launch says whether the profile it was built from is free to run, which the
    /// session stamps on its turns: a local server's kind is free, unless the profile says it
    /// is not, and the vendor's own is metered.
    #[test]
    fn a_launch_says_whether_its_profile_is_free_to_run() {
        use agent_core::provider::{ModelProvider, ProviderKind};
        crate::testutil::in_loop(|_ctx| {
            let config = SharedConfig::default();
            let saved = config.borrow().clone();
            let mut free = crate::config::new_agent_profile(Driver::Codex);
            free.id = "free-codex".into();
            free.provider = Some(ModelProvider::new(ProviderKind::Ollama));
            free.default_model = Some("local-model".into());
            let mut paid = free.clone();
            paid.id = "paid-codex".into();
            paid.free_to_run = Some(false);
            let mut vendor = crate::config::new_agent_profile(Driver::Codex);
            vendor.id = "vendor-codex".into();
            config.borrow_mut().profiles = vec![free.clone(), paid, vendor];
            let key = (free.command.clone(), free.env_file);
            let old = RESOLVED.with(|r| {
                r.borrow_mut().insert(
                    key.clone(),
                    ResolvedAgent {
                        program: Some("/fixture/codex".into()),
                        env: vec![("HOME".into(), "/fixture/home".into())],
                        env_failed: false,
                    },
                )
            });
            let launch = |id: &str| {
                agent_launch_with(
                    &Availability::Ready("/fixture/codex".into()),
                    Driver::Codex,
                    "t",
                    "/tmp",
                    Some(id),
                )
            };
            let results: Vec<Result<bool, String>> = ["free-codex", "paid-codex", "vendor-codex"]
                .into_iter()
                .map(|id| launch(id).map(|l| l.free))
                .collect();
            *config.borrow_mut() = saved;
            RESOLVED.with(|r| {
                let mut r = r.borrow_mut();
                if let Some(old) = old {
                    r.insert(key, old);
                } else {
                    r.remove(&key);
                }
            });
            assert_eq!(results, [Ok(true), Ok(false), Ok(false)]);
        });
    }

    #[test]
    fn a_missing_agy_profile_uses_the_launch_fallback() {
        crate::testutil::in_loop(|ctx| {
            let config = SharedConfig::default();
            let saved = config.borrow().clone();
            config.borrow_mut().profiles.clear();
            config.borrow_mut().clear_env = crate::hook_config::CONFIG_REDIRECT_VARS
                .into_iter()
                .map(str::to_owned)
                .collect();
            let profile = crate::config::new_agent_profile(Driver::Agy);
            let key = (profile.command.clone(), profile.env_file);
            let old = RESOLVED.with(|r| {
                r.borrow_mut().insert(
                    key.clone(),
                    ResolvedAgent {
                        program: Some("/fixture/agy".into()),
                        env: vec![("HOME".into(), "/fallback/home".into())],
                        env_failed: false,
                    },
                )
            });
            reset_hook_verdicts();
            let cached = cached_agy_hook_target(Some("/tmp".into())).expect("fallback resolved");
            let refreshed = ctx.block_on(agy_hook_target(Some("/tmp".into())));
            let launch = agent_launch_with(
                &Availability::Ready("/fixture/agy".into()),
                Driver::Agy,
                "t",
                "/tmp",
                None,
            )
            .expect("launch description");
            assert_eq!(
                cached.home.as_deref(),
                Some(std::path::Path::new("/fallback/home"))
            );
            assert_eq!(cached.home, refreshed.home);
            assert_eq!(cached.home, crate::agent_home::effective_home(&launch.env));
            *config.borrow_mut() = saved;
            RESOLVED.with(|r| {
                let mut r = r.borrow_mut();
                if let Some(old) = old {
                    r.insert(key, old);
                } else {
                    r.remove(&key);
                }
            });
        });
    }

    #[test]
    fn a_fork_makes_a_second_thread_and_leaves_the_original_exactly_as_it_was() {
        for driver in [Driver::Claude, Driver::Agy, Driver::Codex] {
            let store = Store::open_in_memory().expect("store");
            let source = store.create_thread("/w", Some("source")).expect("thread");
            let pt = store
                .add_provider_thread(&source, driver.info().key, "m1")
                .expect("pt");
            store.set_active_provider_thread(&source, &pt).expect("set");
            let say = |text: &str| Envelope::new(Event::Notice { text: text.into() });
            store
                .append_event(&source, Some(pt.as_str()), &say("hello"))
                .expect("event");
            let before = (
                store.events(&source, None, 100).expect("events").len(),
                store.active_provider_thread(&source).expect("active"),
                store.thread_summary(&source).expect("summary"),
            );

            // What `fork_thread` hands to `create_chat_thread`: the same agent, the source's
            // model and mode, in the source's folder.
            let fork = record_new_thread(&store, "/w", None, driver, Some("m1"), Some(Mode::Plan))
                .expect("fork");

            assert_ne!(fork, source, "{driver:?}: a second thread");
            let ids: Vec<_> = store
                .list_threads(true)
                .expect("list")
                .into_iter()
                .map(|s| s.id)
                .collect();
            assert_eq!(ids.len(), 2);
            assert!(ids.contains(&source) && ids.contains(&fork));
            // The fork is on the same agent and starts in the carried mode.
            assert!(store
                .active_provider_thread(&fork)
                .expect("active")
                .is_some());
            let fork_events = store.events(&fork, None, 100).expect("events");
            assert!(fork_events
                .iter()
                .any(|(_, e)| matches!(e.event, Event::ModeChosen { mode: Mode::Plan })));
            // The original: same events, same active provider thread, same summary.
            let after = (
                store.events(&source, None, 100).expect("events").len(),
                store.active_provider_thread(&source).expect("active"),
                store.thread_summary(&source).expect("summary"),
            );
            assert_eq!(before, after, "{driver:?}: the source is untouched");
        }
    }

    #[test]
    fn saved_open_threads_restore_only_what_still_exists_in_order_and_capped() {
        let saved = serde_json::json!({"open": ["a", "gone", "b", "c"], "selected": "b"});
        let known: Vec<String> = ["a", "b", "c"].map(str::to_owned).to_vec();
        let open = restorable(&saved, &known, 2);
        assert_eq!(open, ["a", "b"]);
        assert_eq!(selected_to_restore(&saved, &open).as_deref(), Some("b"));
        // A selection that was not reopened falls back to the first.
        let saved = serde_json::json!({"open": ["a", "b"], "selected": "c"});
        assert_eq!(selected_to_restore(&saved, &open).as_deref(), Some("a"));
        assert!(restorable(&serde_json::json!({}), &known, 5).is_empty());
        assert_eq!(selected_to_restore(&serde_json::json!({}), &[]), None);
    }

    /// A scan still reading the agents' files when the setting goes off (or off and on again)
    /// links nothing when it returns; only the newest scan, with the setting on, may.
    #[test]
    fn a_delayed_session_scan_is_dropped_once_the_setting_changes() {
        let first = begin_session_scan();
        assert!(session_scan_wanted(first, true));
        assert!(!session_scan_wanted(first, false), "off when it returns");
        // Turned off while it read: dropped, even if the setting is read as on later.
        cancel_session_scans();
        assert!(!session_scan_wanted(first, true));
        assert!(
            !std::thread::spawn(move || session_scan_wanted(first, true))
                .join()
                .expect("writer check"),
            "a result already queued on the writer is dropped too"
        );
        // Turned on again: a new scan; the old one, returning late, still links nothing.
        let second = begin_session_scan();
        assert!(!session_scan_wanted(first, true));
        assert!(session_scan_wanted(second, true));
        // A scan begun after another supersedes it: no two link at once.
        let third = begin_session_scan();
        assert!(!session_scan_wanted(second, true));
        assert!(session_scan_wanted(third, true));
    }

    #[test]
    fn the_reopen_offer_counts_the_last_sessions_threads_that_still_exist() {
        let known: Vec<String> = ["a", "b", "c"].map(str::to_owned).to_vec();
        // Every window's layout counts, each thread once; deleted or archived ones drop out.
        let saved = serde_json::json!({
            "windows": [{"open": ["a", "gone"]}, {"open": ["b", "a"]}],
            "selected": "a"
        })
        .to_string();
        assert_eq!(last_session_count(Some(&saved), &known), 2);
        // The legacy single-window shape.
        let legacy = serde_json::json!({"open": ["c"]}).to_string();
        assert_eq!(last_session_count(Some(&legacy), &known), 1);
        // Nothing saved, nothing readable, or nothing left: no offer.
        assert_eq!(last_session_count(None, &known), 0);
        assert_eq!(last_session_count(Some("not json"), &known), 0);
        assert_eq!(last_session_count(Some(&saved), &[]), 0);
        // Capped like the restore itself.
        let many: Vec<String> = (0..50).map(|i| format!("t{i}")).collect();
        let all = serde_json::json!({ "open": many }).to_string();
        assert_eq!(
            last_session_count(Some(&all), &many),
            crate::config::SessionState::MAX_TABS
        );
    }

    #[test]
    fn history_is_read_in_batches_up_to_the_replay_limit() {
        let store = Store::open_in_memory().expect("store");
        let thread = store.create_thread("/w", Some("t")).expect("thread");
        for _ in 0..2_500 {
            store
                .append_event(
                    &thread,
                    None,
                    &Envelope::new(Event::Notice { text: "x".into() }),
                )
                .expect("event");
        }
        // More than one batch of 2,000, in order, nothing lost.
        let history = read_history(&store, &thread).expect("read");
        assert_eq!(history.len(), 2_500);
        assert!(read_history(&store, "nope").expect("read").is_empty());
    }

    #[test]
    fn history_credits_each_event_to_the_agent_it_was_stored_under() {
        let store = Store::open_in_memory().expect("store");
        let thread = store.create_thread("/w", Some("t")).expect("thread");
        let claude = store
            .add_provider_thread(&thread, "claude", "opus")
            .expect("pt");
        let agy = store
            .add_provider_thread(&thread, "agy", "gemini")
            .expect("pt");
        let note = |text: &str| Envelope::new(Event::Notice { text: text.into() });
        for (pt, text) in [(Some(&claude), "a"), (Some(&agy), "b"), (None, "c")] {
            store
                .append_event(&thread, pt.map(String::as_str), &note(text))
                .expect("event");
        }
        let drivers: Vec<_> = read_history(&store, &thread)
            .expect("read")
            .into_iter()
            .map(|(d, _)| d)
            .collect();
        assert_eq!(drivers, [Some(Driver::Claude), Some(Driver::Agy), None]);
    }

    #[test]
    fn a_long_thread_replays_its_newest_turns_behind_a_notice() {
        let store = Store::open_in_memory().expect("store");
        let thread = store.create_thread("/w", Some("t")).expect("thread");
        let note = |text: String| Envelope::new(Event::Notice { text });
        // Each turn as a session stores it: the prompt first, then the agent's turn start.
        for turn in 0..10 {
            store
                .append_event(
                    &thread,
                    None,
                    &Envelope::new(Event::ItemStarted {
                        kind: ItemKind::UserMessage,
                        title: format!("p{turn}"),
                        input: None,
                        parent: None,
                    })
                    .item(format!("u{turn}")),
                )
                .expect("event");
            store
                .append_event(
                    &thread,
                    None,
                    &Envelope::new(Event::TurnStarted {
                        model: Some(format!("t{turn}")),
                    }),
                )
                .expect("event");
            for step in 0..3 {
                store
                    .append_event(&thread, None, &note(format!("{turn}.{step}")))
                    .expect("event");
            }
        }
        let text = |(_, e): &(Option<Driver>, Envelope)| match &e.event {
            Event::Notice { text } => text.clone(),
            Event::TurnStarted { model } => model.clone().unwrap_or_default(),
            Event::ItemStarted { title, .. } => title.clone(),
            _ => String::new(),
        };
        // 50 events, limit 12: the newest 12 start mid-turn 7, so the cut moves on to turn 8,
        // starting at its prompt.
        let history = read_history_within(&store, &thread, 12).expect("read");
        let got: Vec<String> = history.iter().map(text).collect();
        assert!(got[0].contains("only its most recent part"), "{got:?}");
        assert_eq!(got[1..3], ["p8", "t8"], "{got:?}");
        assert_eq!(got.last().map(String::as_str), Some("9.2"));
        assert_eq!(got.len(), 1 + 10);
        // One turn longer than the window: no turn start in it, so it is shown from its first
        // prompt, or as it is.
        let long = store.create_thread("/w", Some("long")).expect("thread");
        for step in 0..10 {
            if step == 7 {
                // A queued follow-up prompt inside the long turn: the window starts there.
                store
                    .append_event(
                        &long,
                        None,
                        &Envelope::new(Event::ItemStarted {
                            kind: ItemKind::UserMessage,
                            title: "follow-up".into(),
                            input: None,
                            parent: None,
                        })
                        .item("u-long"),
                    )
                    .expect("event");
            }
            store
                .append_event(&long, None, &note(format!("s{step}")))
                .expect("event");
        }
        // Newest 5: s6, follow-up, s7, s8, s9; the cut drops s6.
        let got: Vec<String> = read_history_within(&store, &long, 5)
            .expect("read")
            .iter()
            .map(text)
            .collect();
        assert_eq!(got[1..], ["follow-up", "s7", "s8", "s9"], "{got:?}");
        // A thread that fits is replayed whole, with no notice.
        let whole = read_history_within(&store, &thread, 50).expect("read");
        assert_eq!(whole.len(), 50);
    }

    #[test]
    fn a_store_job_runs_off_the_main_thread_on_a_connection_of_its_own() {
        use crate::testutil::{in_loop, pump_until};
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("threads.db");
        let main_store = Store::open(&path).expect("open");
        let thread = main_store.create_thread("/w", Some("t")).expect("thread");
        STORE_PATH.with(|p| *p.borrow_mut() = Some(path));
        assert!(store_is_async());

        let main_thread = std::thread::current().id();
        let got = in_loop(|ctx| {
            let out = Rc::new(RefCell::new(None));
            let o = out.clone();
            let id = thread.clone();
            glib::spawn_future_local(async move {
                let result = store_job(move |store| {
                    (
                        std::thread::current().id(),
                        store.thread_summary(&id).map(|s| s.map(|s| s.title)),
                    )
                })
                .await;
                *o.borrow_mut() = Some(result);
            });
            assert!(pump_until(ctx, 15, || out.borrow().is_some()), "no result");
            let got = out.borrow_mut().take();
            got
        });
        STORE_PATH.with(|p| *p.borrow_mut() = None);
        let (worker, title) = got.flatten().expect("the job ran");
        assert_ne!(worker, main_thread, "the job ran on the main thread");
        assert_eq!(title.expect("query").as_deref(), Some("t"));
        // A write from the worker is visible to the main connection (WAL).
        assert!(main_store.thread_summary(&thread).expect("read").is_some());
    }

    /// With a file store, the main thread's writes go to the store writer (none runs here),
    /// and a store job queued right after them reads them back: it waits on the writer's
    /// barrier before it reads on its own connection. A write job runs on the writer, in order.
    #[test]
    fn main_thread_writes_are_queued_and_store_jobs_read_them_back() {
        use crate::testutil::{in_loop, pump_until};
        let dir = tempfile::tempdir().expect("tmp");
        let installed = InstalledStore::at(dir.path().join("threads.db"));
        let (reader, writer) = (installed.reader.clone(), installed.writer.clone());

        let handle = app_handle();
        assert!(handle.writer().is_some());
        let thread = handle.new_id().expect("id");
        let ids = NewThreadIds {
            thread: thread.clone(),
            provider: handle.new_id().expect("id"),
        };
        // A write ahead of everything holds the writer until the main thread has checked,
        // so the check cannot race the writer however loaded the machine is.
        let (release, held) = std::sync::mpsc::channel::<()>();
        handle
            .write("wait", None, move |_| {
                let _ = held.recv();
                Ok(())
            })
            .expect("queued");
        handle
            .write("create a thread", Some(&thread), move |s| {
                let spec = NewThreadSpec {
                    title: Some("t".into()),
                    ..NewThreadSpec::new("/w", Driver::Claude)
                };
                record_new_thread_as(s, &ids, &spec)
            })
            .expect("queued");
        let say = |n: usize| {
            Envelope::new(Event::Notice {
                text: format!("n{n}"),
            })
        };
        for n in 0..300 {
            handle.append_event(&thread, None, &say(n)).expect("queued");
        }
        assert!(
            reader.thread_summary(&thread).expect("read").is_none(),
            "nothing was written on the main thread"
        );
        release.send(()).expect("the writer is waiting");

        let got = in_loop(|ctx| {
            let out = Rc::new(RefCell::new(None));
            let o = out.clone();
            let id = thread.clone();
            glib::spawn_future_local(async move {
                let read = store_job({
                    let id = id.clone();
                    move |s| s.events(&id, None, 1000).map(|e| e.len())
                })
                .await;
                let renamed = write_job("rename", move |s| {
                    s.rename_thread(&id, "renamed")?;
                    s.thread_summary(&id).map(|s| s.map(|s| s.title))
                })
                .await;
                *o.borrow_mut() = Some((read, renamed));
            });
            assert!(pump_until(ctx, 15, || out.borrow().is_some()), "no result");
            let got = out.borrow_mut().take();
            got
        });
        drop(installed);
        let (read, renamed) = got.expect("ran");
        assert_eq!(read.expect("job").expect("events"), 300);
        assert_eq!(
            renamed.expect("job").expect("rename").as_deref(),
            Some("renamed")
        );
        assert_eq!(writer.failures().0, 0);
    }

    fn handoff(carried: usize) -> crate::chat::session::Handoff {
        crate::chat::session::Handoff {
            summary: "earlier context".into(),
            fence: "0123456789abcdef0123456789abcdef".into(),
            carried,
            total: 2,
        }
    }

    fn seeded_count(store: &Store, thread: &str) -> usize {
        store
            .events(thread, None, 1000)
            .unwrap()
            .into_iter()
            .filter(|(_, e)| matches!(e.event, Event::HandoffSeeded { .. }))
            .count()
    }

    /// A fork's handoff, mode and profile are stored with the thread itself: a page closed
    /// before its session ever started reopens owing the same handoff.
    #[test]
    fn a_new_threads_handoff_survives_a_page_closed_before_its_session_starts() {
        let store = Store::open_in_memory().unwrap();
        let ids = NewThreadIds {
            thread: "fork".into(),
            provider: "provider".into(),
        };
        let spec = NewThreadSpec {
            mode: Some(Mode::Plan),
            handoff: Some((handoff(2), "“source”".into())),
            attributes: agent_kit::store::ThreadAttributes {
                profile_id: Some("claude-work".into()),
                worktree: None,
                fork: None,
            },
            ..NewThreadSpec::new("/w", Driver::Claude)
        };
        record_new_thread_as(&store, &ids, &spec).unwrap();
        let loaded = load_thread(&store, "fork", None).unwrap();
        assert_eq!(
            crate::chat::session::undelivered_handoff(loaded.history.iter().map(|(_, e)| e)),
            Some(handoff(2)),
            "re-armed from history whenever its session starts"
        );
        assert_eq!(
            crate::chat::session::chosen_mode(loaded.history.iter().map(|(_, e)| e)),
            Some(Mode::Plan)
        );
        assert_eq!(loaded.attributes.profile_id.as_deref(), Some("claude-work"));
        assert_eq!(seeded_count(&store, "fork"), 1);
        assert!(
            !store.is_blank("fork").unwrap(),
            "an unstarted fork is never discarded as blank"
        );
    }

    #[test]
    fn a_handoff_carrying_nothing_leaves_the_new_thread_blank() {
        let store = Store::open_in_memory().unwrap();
        let ids = NewThreadIds {
            thread: "t".into(),
            provider: "p".into(),
        };
        let spec = NewThreadSpec {
            handoff: Some((handoff(0), "“source”".into())),
            ..NewThreadSpec::new("/w", Driver::Claude)
        };
        record_new_thread_as(&store, &ids, &spec).unwrap();
        assert_eq!(seeded_count(&store, "t"), 0);
        assert!(store.events("t", None, 10).unwrap().is_empty());
        assert!(store.is_blank("t").unwrap());
    }

    #[test]
    fn a_fork_keeps_the_profile_only_on_the_same_agent() {
        let work = || Some("claude-work".to_owned());
        assert_eq!(
            carried_profile(Some(Driver::Claude), work(), Driver::Claude),
            work()
        );
        assert_eq!(
            carried_profile(Some(Driver::Claude), work(), Driver::Codex),
            None,
            "continued in another agent: that agent's own"
        );
        assert_eq!(carried_profile(None, work(), Driver::Claude), None);
        assert_eq!(
            carried_profile(Some(Driver::Claude), None, Driver::Claude),
            None
        );
    }

    #[test]
    fn an_unopened_source_carries_its_stored_profile_only_to_the_same_agent() {
        let store = Store::open_in_memory().unwrap();
        let source = store.create_thread("/w", Some("source")).unwrap();
        let provider = store
            .add_provider_thread(&source, "claude", "source-model")
            .unwrap();
        store
            .set_active_provider_thread(&source, &provider)
            .unwrap();
        store
            .set_thread_profile(&source, Some("claude-work"))
            .unwrap();
        let loaded = load_thread(&store, &source, None).unwrap();
        for (target, expected) in [(Driver::Claude, Some("claude-work")), (Driver::Codex, None)] {
            let ids = NewThreadIds {
                thread: store.new_id().unwrap(),
                provider: store.new_id().unwrap(),
            };
            record_new_thread_as(
                &store,
                &ids,
                &NewThreadSpec {
                    attributes: agent_kit::store::ThreadAttributes {
                        profile_id: carried_stored_profile(&loaded, target),
                        ..Default::default()
                    },
                    ..NewThreadSpec::new("/w", target)
                },
            )
            .unwrap();
            assert_eq!(
                store
                    .thread_attributes(&ids.thread)
                    .unwrap()
                    .profile_id
                    .as_deref(),
                expected
            );
            assert_eq!(
                load_provider(&store, &ids.thread).unwrap().unwrap().driver,
                target.info().key
            );
        }
        assert_eq!(
            store
                .thread_attributes(&source)
                .unwrap()
                .profile_id
                .as_deref(),
            Some("claude-work")
        );
        let unbound = store.create_thread("/w", Some("no provider")).unwrap();
        store
            .set_thread_profile(&unbound, Some("claude-work"))
            .unwrap();
        assert_eq!(
            carried_stored_profile(
                &load_thread(&store, &unbound, None).unwrap(),
                Driver::Claude
            ),
            None
        );
    }

    #[test]
    fn a_profile_ends_only_when_another_agent_has_started() {
        let started = Event::SessionStarted {
            native_id: "n".into(),
            model: None,
            cwd: None,
        };
        let early = Event::ModelChanged { model: "m".into() };
        let claude = Some(Some(Driver::Claude));
        assert!(profile_outlived(claude, Driver::Codex, &started));
        assert!(
            !profile_outlived(claude, Driver::Codex, &early),
            "a switch's events before its agent starts keep it (it may roll back)"
        );
        assert!(
            !profile_outlived(claude, Driver::Claude, &started),
            "its own agent (re)started, a roll back included"
        );
        assert!(!profile_outlived(None, Driver::Codex, &started));
        assert!(!profile_outlived(Some(None), Driver::Codex, &started));
    }

    /// A thread on the second of two Claude profiles is switched to Codex, which fails before it
    /// starts: the events the provisional switch emits keep the thread's profile, so the
    /// roll back relaunches Claude with it (its program and arguments), not the default's. Only
    /// a replacement that reports its session ends it.
    #[test]
    #[ignore = "needs a display; run alone in an isolated display"]
    fn a_failed_switch_rolls_back_onto_the_threads_own_profile() {
        crate::testutil::gtk_init().unwrap();
        crate::testutil::adw_init().unwrap();
        crate::icons::register();
        let app =
            crate::window::imp::test_support::test_app("org.test.FailedSwitchKeepsProfile", true);
        CHAT_RESTORED.with(|done| done.set(true));
        let ctx = glib::MainContext::default();
        let window = crate::window::imp::test_support::test_window(&app, &ctx);
        let imp = window.imp();
        let default = Profile {
            id: "claude-default".into(),
            name: "Claude".into(),
            command: "/opt/default/claude".into(),
            args: vec!["--default".into()],
            ..crate::config::new_agent_profile(Driver::Claude)
        };
        let work = Profile {
            id: "claude-work".into(),
            name: "Claude (work)".into(),
            command: "/opt/work/claude".into(),
            args: vec!["--work".into()],
            ..crate::config::new_agent_profile(Driver::Claude)
        };
        assert_eq!(profile_driver(&work), Some(Driver::Claude));
        {
            let mut config = imp.config.borrow_mut();
            config
                .profiles
                .retain(|p| profile_driver(p) != Some(Driver::Claude));
            config.profiles.insert(0, default.clone());
            config.profiles.insert(1, work.clone());
        }
        for p in [&default, &work] {
            RESOLVED.with(|r| {
                r.borrow_mut().insert(
                    (p.command.clone(), p.env_file.clone()),
                    ResolvedAgent {
                        program: Some(p.command.clone()),
                        env: Vec::new(),
                        env_failed: false,
                    },
                )
            });
        }
        AgentAvailability::shared().set(
            Driver::Claude,
            Availability::Ready("/opt/default/claude".into()),
        );
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_string_lossy().into_owned();
        imp.create_chat_thread(NewThread {
            dir: Some(cwd.clone()),
            title: Some("work".into()),
            profile_id: Some("claude-work".into()),
            ..NewThread::new(Driver::Claude)
        })
        .expect("opened in place");
        let thread = imp.current_thread().expect("its page");
        let relaunch = || agent_launch(Driver::Claude, &thread, &cwd, None).expect("launch");

        // The switch to Codex emits its events before Codex starts; Codex then fails, and the
        // session rolls back to Claude, reporting the failure on Claude.
        imp.on_thread_envelope(
            &thread,
            Driver::Codex,
            &Envelope::new(Event::ModelChanged {
                model: "gpt".into(),
            }),
        );
        imp.on_thread_envelope(
            &thread,
            Driver::Claude,
            &Envelope::new(Event::Error {
                message: "Codex did not start. Back on Claude.".into(),
            }),
        );
        let launch = relaunch();
        assert_eq!(
            launch.program, "/opt/work/claude",
            "the thread's own profile"
        );
        assert_eq!(launch.extra_args, vec!["--work".to_owned()]);
        // Its own agent restarting keeps it too.
        imp.on_thread_envelope(
            &thread,
            Driver::Claude,
            &Envelope::new(Event::SessionStarted {
                native_id: "claude-1".into(),
                model: None,
                cwd: None,
            }),
        );
        assert_eq!(relaunch().program, "/opt/work/claude");

        // A switch whose agent started: the thread follows that agent's default from then on.
        imp.on_thread_envelope(
            &thread,
            Driver::Codex,
            &Envelope::new(Event::SessionStarted {
                native_id: "codex-1".into(),
                model: None,
                cwd: None,
            }),
        );
        assert_eq!(
            relaunch().program,
            "/opt/default/claude",
            "back on Claude later, it is Claude's default"
        );
        crate::testutil::settle(&ctx);
        assert_eq!(
            app_store().thread_attributes(&thread).unwrap().profile_id,
            None,
            "cleared in the store too"
        );
        window.destroy();
        crate::testutil::settle(&ctx);
    }

    /// Opens a Claude thread titled `title` in `dir` whose agent starts and stays silent (a
    /// script in `dir` that sleeps), so only the events a test sends reach the window. Returns
    /// its id; the thread is the window's current one.
    fn open_quiet_thread(imp: &AgentTerminalWindow, dir: &std::path::Path, title: &str) -> String {
        let agent = dir.join("quiet-agent");
        std::fs::write(&agent, "#!/bin/sh\nexec sleep 600\n").unwrap();
        std::fs::set_permissions(&agent, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let profile = Profile {
            id: "claude-quiet".into(),
            name: "Claude".into(),
            command: agent.to_string_lossy().into_owned(),
            ..crate::config::new_agent_profile(Driver::Claude)
        };
        {
            let mut config = imp.config.borrow_mut();
            config
                .profiles
                .retain(|p| profile_driver(p) != Some(Driver::Claude));
            config.profiles.insert(0, profile.clone());
        }
        RESOLVED.with(|r| {
            r.borrow_mut().insert(
                (profile.command.clone(), profile.env_file.clone()),
                ResolvedAgent {
                    program: Some(profile.command.clone()),
                    env: Vec::new(),
                    env_failed: false,
                },
            )
        });
        AgentAvailability::shared().set(Driver::Claude, Availability::Ready(profile.command));
        imp.create_chat_thread(NewThread {
            dir: Some(dir.to_string_lossy().into_owned()),
            title: Some(title.into()),
            profile_id: Some("claude-quiet".into()),
            ..NewThread::new(Driver::Claude)
        })
        .expect("opened in place");
        imp.current_thread().expect("its page")
    }

    /// F6 and Shift+F6 move between the regions shown, in order, wrapping round; Tab goes
    /// through them in the same order (sidebar, transcript, shelf, message box, drawer). An
    /// approval that arrives while the message box has focus leaves it there. Each region is
    /// a landmark with a role and a name.
    #[test]
    #[ignore = "needs a display; run alone in an isolated display"]
    fn f6_cycles_regions_and_tab_follows_their_order() {
        use crate::testutil::pump_until;
        crate::testutil::gtk_init().unwrap();
        crate::testutil::adw_init().unwrap();
        crate::icons::register();
        crate::load_css();
        crate::window::imp::SPAWN_TERMINAL_PAGES.with(|s| s.set(false));
        let app = crate::window::imp::test_support::test_app("org.test.FocusRegions", true);
        CHAT_RESTORED.with(|done| done.set(true));
        let ctx = glib::MainContext::default();
        let window = crate::window::imp::test_support::test_window(&app, &ctx);
        window.set_default_size(1200, 800);
        window.present();
        assert!(pump_until(&ctx, 5, || window.is_realized()));
        let imp = window.imp();
        assert!(pump_until(&ctx, 20, || !imp.detecting.get()));
        imp.finish_shell(None);
        imp.reveal_shell();
        let dir = tempfile::tempdir().unwrap();
        let thread = open_quiet_thread(imp, dir.path(), "Regions");
        assert!(pump_until(&ctx, 10, || imp
            .with_chat(&thread, |c| c.view.is_some())
            .unwrap_or(false)));
        let view = imp
            .with_chat(&thread, |c| c.view.clone())
            .flatten()
            .unwrap();
        view.replay(&crate::chat::view::demo::DemoBackend::script_envelopes());
        // A sub-agent at work, so its shelf shows.
        view.apply(&Envelope::new(Event::TurnStarted { model: None }));
        view.apply(&Envelope::new(Event::WorkersUpdated {
            workers: vec![agent_core::event::WorkerSnapshot {
                id: "w1".into(),
                name: Some("Reviewer".into()),
                task: Some("Review the change".into()),
                state: agent_core::event::WorkerState::Running,
                activity: None,
                delegation: None,
            }],
            waiting_for: Vec::new(),
        }));
        imp.split_view
            .borrow()
            .as_ref()
            .expect("the split view")
            .set_show_sidebar(true);
        gtk4::gio::prelude::ActionGroupExt::activate_action(&window, "toggle-drawer", None);
        let shelf = view.shelf_widget().expect("the shelf");
        let names =
            || -> Vec<&'static str> { imp.focus_regions().iter().map(|r| r.name).collect() };
        assert!(
            pump_until(&ctx, 10, || names()
                == ["sidebar", "transcript", "composer", "terminal"]
                && shelf.is_mapped()),
            "{:?}, shelf mapped: {}",
            names(),
            shelf.is_mapped()
        );

        // Landmarks: each region has a role and a name.
        let (transcript, composer, field) = view.region_widgets().unwrap();
        let sidebar: gtk4::Widget = imp.sidebar.borrow().as_ref().unwrap().root.clone().upcast();
        let page = imp.page_of_thread(&thread).expect("the thread's page");
        let drawer = imp
            .with_page_tab(&page, |t| t.terminal.clone().upcast::<gtk4::Widget>())
            .expect("the drawer's terminal");
        let drawer_box = std::iter::successors(drawer.parent(), |w| w.parent())
            .find(|w| w.has_css_class("terminal-drawer"))
            .expect("the drawer box");
        for (widget, role, name) in [
            (&sidebar, gtk4::AccessibleRole::Navigation, "Threads"),
            (&transcript, gtk4::AccessibleRole::Region, "Transcript"),
            (
                &shelf,
                gtk4::AccessibleRole::Group,
                "Sub-agents and background work",
            ),
            (&composer, gtk4::AccessibleRole::Region, "Message composer"),
            (&drawer_box, gtk4::AccessibleRole::Region, "Terminal drawer"),
        ] {
            assert!(gtk4::test_accessible_has_role(widget, role), "{name}");
            assert!(
                gtk4::test_accessible_has_property(widget, gtk4::AccessibleProperty::Label),
                "{name}"
            );
        }

        // F6 forward from nowhere, round and back to the start; Shift+F6 backwards.
        let focus = || gtk4::prelude::GtkWindowExt::focus(&window);
        gtk4::prelude::GtkWindowExt::set_focus(&window, None::<&gtk4::Widget>);
        let mut went = Vec::new();
        for _ in 0..5 {
            went.push(imp.cycle_region(true).unwrap_or("none"));
        }
        assert_eq!(
            went,
            ["sidebar", "transcript", "composer", "terminal", "sidebar"]
        );
        assert!(focus().is_some_and(|f| f == sidebar || f.is_ancestor(&sidebar)));
        assert_eq!(imp.cycle_region(false), Some("terminal"));
        assert_eq!(imp.cycle_region(false), Some("composer"));
        assert_eq!(
            focus().as_ref(),
            Some(&field),
            "the message box's text field"
        );
        // Through the accelerator, as a key press reaches it.
        gtk4::gio::prelude::ActionGroupExt::activate_action(&window, "focus-next-region", None);
        assert!(focus().is_some_and(|f| f == drawer || f.is_ancestor(&drawer)));

        // An approval arriving while typing leaves the focus in the message box.
        view.focus_composer();
        view.set_draft("half a thought");
        assert!(view.composer_is_focus());
        view.apply(
            &Envelope::new(Event::ApprovalRequested {
                tool: "Bash".into(),
                title: Some("Run cargo test".into()),
                input: serde_json::json!({"command": "cargo test"}),
                reason: None,
                options: vec![
                    agent_core::event::Decision::Allow,
                    agent_core::event::Decision::Deny,
                ],
                response: agent_core::event::ResponseCapability::Live,
                remembers: None,
            })
            .request("req-1"),
        );
        crate::testutil::settle(&ctx);
        assert!(
            view.composer_is_focus(),
            "the approval did not take the focus"
        );

        // Tab from the sidebar's row: each region is first entered in this order.
        let order = [
            ("sidebar", sidebar.clone()),
            ("transcript", transcript.clone()),
            ("shelf", shelf),
            ("composer", composer),
            ("drawer", drawer_box.clone()),
        ];
        for _ in 0..5 {
            if focus().is_some_and(|f| f == sidebar || f.is_ancestor(&sidebar)) {
                break;
            }
            imp.cycle_region(true);
        }
        let mut entered: Vec<&str> = Vec::new();
        for _ in 0..3000 {
            if let Some(f) = focus() {
                if let Some((name, _)) = order
                    .iter()
                    .find(|(_, root)| &f == root || f.is_ancestor(root))
                {
                    if !entered.contains(name) {
                        entered.push(name);
                    }
                }
            }
            if entered.len() == order.len() {
                break;
            }
            window.child_focus(gtk4::DirectionType::TabForward);
        }
        assert_eq!(
            entered,
            order.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
            "Tab order"
        );

        // The drawer's search entry is in the drawer: Shift+F6 from it goes to the message box,
        // not into the drawer's own terminal.
        let bar = crate::testutil::descendants(&drawer_box)
            .into_iter()
            .find_map(|w| w.downcast::<gtk4::SearchBar>().ok())
            .expect("the drawer's search bar");
        bar.set_search_mode(true);
        let entry = crate::testutil::descendants(bar.upcast_ref())
            .into_iter()
            .find_map(|w| w.downcast::<gtk4::SearchEntry>().ok())
            .expect("its entry");
        assert!(pump_until(&ctx, 5, || entry.is_mapped()));
        assert!(entry.grab_focus());
        assert_eq!(imp.cycle_region(false), Some("composer"));
        bar.set_search_mode(false);

        // A dialog keeps the focus: F6 has nowhere to go, and the key goes on unhandled.
        let dialog = adw::AlertDialog::new(Some("Sure?"), None);
        dialog.add_response("cancel", "Cancel");
        dialog.present(Some(&window));
        assert!(pump_until(&ctx, 5, || window.visible_dialog().is_some()));
        crate::testutil::settle(&ctx);
        assert!(imp.focus_regions().is_empty());
        assert_eq!(imp.cycle_region(true), None);
        assert_eq!(imp.cycle_region(false), None);
        assert!(
            focus().is_none_or(
                |f| f.is_ancestor(&dialog) || &f == dialog.upcast_ref::<gtk4::Widget>()
            ),
            "focus left the dialog: {:?}",
            focus()
        );
        dialog.force_close();
        assert!(pump_until(&ctx, 5, || window.visible_dialog().is_none()));

        // A sidebar laid over the thread (a narrow window): leaving it closes it, so focus is
        // never behind it; once hidden it is not a region.
        let split = imp.split_view.borrow().clone().expect("the split view");
        split.set_collapsed(true);
        split.set_show_sidebar(true);
        crate::testutil::settle(&ctx);
        assert!(sidebar.grab_focus() || sidebar.child_focus(gtk4::DirectionType::TabForward));
        assert!(focus().is_some_and(|f| f == sidebar || f.is_ancestor(&sidebar)));
        // No other region can take the focus: the sidebar stays shown, and keeps it.
        transcript.set_can_focus(false);
        field.set_sensitive(false);
        drawer.set_sensitive(false);
        assert_eq!(names(), ["sidebar", "transcript", "composer"]);
        assert_eq!(imp.cycle_region(true), None);
        assert_eq!(imp.cycle_region(false), None);
        assert!(
            split.shows_sidebar(),
            "the overlay was closed with nothing to go to"
        );
        assert!(focus().is_some_and(|f| f == sidebar || f.is_ancestor(&sidebar)));
        transcript.set_can_focus(true);
        field.set_sensitive(true);
        drawer.set_sensitive(true);
        crate::testutil::settle(&ctx);
        assert_eq!(imp.cycle_region(true), Some("transcript"));
        assert!(!split.shows_sidebar(), "the overlay was closed");
        crate::testutil::settle(&ctx);
        assert_eq!(
            imp.region_of_focus(),
            Some("transcript"),
            "the focus is in the transcript once the overlay is gone"
        );
        assert_eq!(names().first(), Some(&"transcript"), "{:?}", names());
        split.set_collapsed(false);
        split.set_show_sidebar(true);
        crate::testutil::settle(&ctx);

        // Closing: nothing to cycle.
        imp.closing_started.set(true);
        assert!(imp.focus_regions().is_empty());
        imp.closing_started.set(false);
        window.destroy();
        crate::testutil::settle(&ctx);
    }

    /// A real F6 key press, from the X server through every widget's handling, moves the focus
    /// between regions from inside the thread's panes (each a `GtkPaned`, which binds F6
    /// itself), and Shift+F6 back; in a terminal the key is the terminal program's: it reaches
    /// the terminal, and the focus stays there.
    #[test]
    #[ignore = "needs a display; run alone in an isolated display"]
    #[cfg(feature = "terminal")]
    fn a_real_f6_press_moves_regions_and_is_left_to_a_terminal() {
        use crate::testutil::{keysym, pump_until, XKeyboard};
        use std::{cell::RefCell, rc::Rc};
        use vte4::prelude::*;
        crate::testutil::gtk_init().unwrap();
        crate::testutil::adw_init().unwrap();
        crate::icons::register();
        crate::load_css();
        crate::window::imp::SPAWN_TERMINAL_PAGES.with(|s| s.set(false));
        let app = crate::window::imp::test_support::test_app("org.test.RealF6", true);
        CHAT_RESTORED.with(|done| done.set(true));
        let ctx = glib::MainContext::default();
        let window = crate::window::imp::test_support::test_window(&app, &ctx);
        window.set_default_size(1200, 800);
        window.present();
        assert!(pump_until(&ctx, 5, || window.is_realized()));
        let imp = window.imp();
        assert!(pump_until(&ctx, 20, || !imp.detecting.get()));
        imp.finish_shell(None);
        imp.reveal_shell();
        let dir = tempfile::tempdir().unwrap();
        let thread = open_quiet_thread(imp, dir.path(), "Real F6");
        assert!(pump_until(&ctx, 10, || imp
            .with_chat(&thread, |c| c.view.is_some())
            .unwrap_or(false)));
        let view = imp
            .with_chat(&thread, |c| c.view.clone())
            .flatten()
            .unwrap();
        view.replay(&crate::chat::view::demo::DemoBackend::script_envelopes());
        imp.split_view
            .borrow()
            .as_ref()
            .expect("the split view")
            .set_show_sidebar(true);
        gtk4::gio::prelude::ActionGroupExt::activate_action(&window, "toggle-drawer", None);
        let names =
            || -> Vec<&'static str> { imp.focus_regions().iter().map(|r| r.name).collect() };
        assert!(
            pump_until(&ctx, 10, || names()
                == ["sidebar", "transcript", "composer", "terminal"]),
            "{:?}",
            names()
        );
        let page = imp.page_of_thread(&thread).expect("the thread's page");
        let terminal = imp
            .with_page_tab(&page, |t| t.terminal.clone())
            .expect("the drawer's terminal");
        let keyboard = match XKeyboard::open(&window) {
            Ok(keyboard) => keyboard,
            Err(why) => {
                assert!(
                    !crate::testutil::real_keys_required(),
                    "no real key presses on this CI display (libxtst6 must be installed): {why}"
                );
                eprintln!("SKIPPED: no real key presses on this display: {why}");
                window.destroy();
                return;
            }
        };
        let press = |shift: bool, to: &str| {
            let from = imp.region_of_focus();
            keyboard.tap(keysym::F6, shift);
            assert!(
                pump_until(&ctx, 5, || imp.region_of_focus() == Some(to)),
                "{} from {from:?} went to {:?}, not {to}",
                if shift { "Shift+F6" } else { "F6" },
                imp.region_of_focus()
            );
        };

        // From the message box (in the drawer's pane) back to the transcript, and forward again.
        view.focus_composer();
        assert!(pump_until(&ctx, 5, || imp.region_of_focus() == Some("composer")));
        press(true, "transcript");
        press(false, "composer");
        press(false, "terminal");

        // In the terminal F6 is its program's: the window lets it through to the terminal.
        let reached: Rc<RefCell<Vec<bool>>> = Rc::default();
        let probe = gtk4::EventControllerKey::new();
        probe.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let seen = reached.clone();
        probe.connect_key_pressed(move |_, key, _, state| {
            if let Some(forward) = super::super::regions::region_key(key, state) {
                seen.borrow_mut().push(forward);
            }
            glib::Propagation::Proceed
        });
        terminal.add_controller(probe);
        let committed: Rc<RefCell<String>> = Rc::default();
        let sent = committed.clone();
        terminal.connect_commit(move |_, text, _| sent.borrow_mut().push_str(text));
        keyboard.tap(keysym::F6, false);
        keyboard.tap(keysym::F6, true);
        assert!(
            pump_until(&ctx, 5, || reached.borrow().len() == 2),
            "the terminal had {:?}",
            reached.borrow()
        );
        assert_eq!(*reached.borrow(), [true, false]);
        assert!(
            pump_until(&ctx, 5, || committed.borrow().contains("\u{1b}[17~")),
            "the terminal sent {:?}",
            committed.borrow()
        );
        assert_eq!(imp.region_of_focus(), Some("terminal"));
        assert!(gtk4::prelude::GtkWindowExt::focus(&window)
            .is_some_and(|f| &f == terminal.upcast_ref::<gtk4::Widget>()));

        // The accelerators' action still leaves it.
        gtk4::gio::prelude::ActionGroupExt::activate_action(&window, "focus-next-region", None);
        assert_eq!(imp.region_of_focus(), Some("sidebar"));
        window.destroy();
        crate::testutil::settle(&ctx);
    }

    /// A thread's turn end reaches the window's polite live region, an approval its alert
    /// region, both once the main loop is idle. The same words again are still a change a
    /// screen reader sees, and with announcements off nothing changes.
    #[test]
    #[ignore = "needs a display; run alone in an isolated display"]
    fn live_region_updates_on_turn_end() {
        crate::testutil::gtk_init().unwrap();
        crate::testutil::adw_init().unwrap();
        crate::icons::register();
        let app = crate::window::imp::test_support::test_app("org.test.LiveRegion", true);
        CHAT_RESTORED.with(|done| done.set(true));
        let ctx = glib::MainContext::default();
        let window = crate::window::imp::test_support::test_window(&app, &ctx);
        let imp = window.imp();
        let dir = tempfile::tempdir().unwrap();
        let thread = open_quiet_thread(imp, dir.path(), "Live regions");
        window.present();
        crate::testutil::settle(&ctx);

        let (status, alert) = imp.live_region_labels();
        assert!(gtk4::test_accessible_has_role(
            &status,
            gtk4::AccessibleRole::Status
        ));
        assert!(gtk4::test_accessible_has_role(
            &alert,
            gtk4::AccessibleRole::Alert
        ));
        assert_eq!(imp.live_region_texts(), (String::new(), String::new()));
        let changes = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = changes.clone();
        status.connect_label_notify(move |_| seen.set(seen.get() + 1));

        let turn = |state| {
            imp.on_thread_envelope(
                &thread,
                Driver::Claude,
                &Envelope::new(Event::TurnStarted { model: None }),
            );
            imp.on_thread_envelope(
                &thread,
                Driver::Claude,
                &Envelope::turn_completed(state, None),
            );
        };
        turn(agent_core::event::TurnState::Completed);
        // Not before the main loop is idle: announcements are joined and shown there.
        assert_eq!(imp.live_region_texts().0, "");
        assert!(
            crate::testutil::pump_until(&ctx, 5, || imp
                .live_region_texts()
                .0
                .ends_with("finished.")),
            "{:?}",
            imp.live_region_texts()
        );
        let said = imp.live_region_texts().0;
        assert!(
            said == "Reply finished." || said == "“Live regions” finished.",
            "{said}"
        );

        // The screen reader reads the region's accessible name, which is its text.
        assert!(crate::testutil::has_accessible_label(
            status.upcast_ref(),
            &said
        ));

        // The same words again: cleared first, so the screen reader sees a change.
        let before = changes.get();
        turn(agent_core::event::TurnState::Completed);
        assert!(
            crate::testutil::pump_until(&ctx, 5, || changes.get() >= before + 2),
            "{} → {}",
            before,
            changes.get()
        );
        assert_eq!(imp.live_region_texts().0, said);

        // An approval is an alert. Out of sight it is a desktop notification, which says it.
        let approval = Event::ApprovalRequested {
            tool: "Bash".into(),
            title: Some("Run cargo test".into()),
            input: serde_json::Value::Null,
            reason: None,
            options: vec![
                agent_core::event::Decision::Allow,
                agent_core::event::Decision::Deny,
            ],
            response: agent_core::event::ResponseCapability::Live,
            remembers: None,
        };
        let looking = window.is_active() && imp.current_thread().as_deref() == Some(&thread);
        imp.on_thread_envelope(&thread, Driver::Claude, &Envelope::new(approval));
        crate::testutil::settle(&ctx);
        if looking {
            assert_eq!(
                imp.live_region_texts().1,
                "Approval needed: Run cargo test."
            );
        } else {
            assert_eq!(imp.live_region_texts().1, "");
        }
        // Whatever the display makes of the window's focus, the path a looked-at thread takes
        // reaches the alert region: shown at idle, ahead of any polite text.
        let before = imp.live_region_texts().1;
        let other = Event::ApprovalRequested {
            tool: "Bash".into(),
            title: Some("Run cargo clippy".into()),
            input: serde_json::Value::Null,
            reason: None,
            options: vec![agent_core::event::Decision::Allow],
            response: agent_core::event::ResponseCapability::Live,
            remembers: None,
        };
        imp.announce_event(&other, "Live regions", true, false, true);
        assert_eq!(imp.live_region_texts().1, before, "not before idle");
        assert!(
            crate::testutil::pump_until(&ctx, 5, || imp.live_region_texts().1
                == "Approval needed: Run cargo clippy."),
            "{:?}",
            imp.live_region_texts()
        );
        assert!(crate::testutil::has_accessible_label(
            alert.upcast_ref(),
            "Approval needed: Run cargo clippy."
        ));

        // A burst is one update: three read, the rest counted.
        for i in 0..10 {
            imp.announce_event(
                &Envelope::turn_completed(agent_core::event::TurnState::Completed, None).event,
                &format!("Thread {i}"),
                false,
                false,
                true,
            );
        }
        let before = changes.get();
        assert!(
            crate::testutil::pump_until(&ctx, 5, || imp
                .live_region_texts()
                .0
                .ends_with("And 7 more.")),
            "{:?}",
            imp.live_region_texts()
        );
        assert_eq!(
            imp.live_region_texts().0,
            "“Thread 0” finished. “Thread 1” finished. “Thread 2” finished. And 7 more."
        );
        assert!(changes.get() <= before + 2, "one update for the burst");
        assert!(!imp.live_region_queued());
        let said = imp.live_region_texts().0;

        // Closing: nothing is queued, and what waited when it began is not said.
        let waiting = Event::ApprovalRequested {
            tool: "Bash".into(),
            title: Some("Run cargo fmt".into()),
            input: serde_json::Value::Null,
            reason: None,
            options: vec![agent_core::event::Decision::Allow],
            response: agent_core::event::ResponseCapability::Live,
            remembers: None,
        };
        imp.announce_event(&waiting, "Live regions", true, false, true);
        assert!(imp.live_region_queued());
        imp.closing_started.set(true);
        let before = changes.get();
        imp.announce_event(
            &Envelope::turn_completed(agent_core::event::TurnState::Failed, None).event,
            "Closing",
            false,
            false,
            true,
        );
        crate::testutil::settle(&ctx);
        assert!(!imp.live_region_queued());
        assert_eq!(changes.get(), before);
        assert_eq!(imp.live_region_texts().0, said);
        assert_eq!(
            imp.live_region_texts().1,
            "Approval needed: Run cargo clippy."
        );
        imp.closing_started.set(false);

        // Off: nothing is queued, nothing changes.
        imp.config.borrow_mut().announce_events = false;
        let before = changes.get();
        turn(agent_core::event::TurnState::Failed);
        assert!(!imp.live_region_queued());
        crate::testutil::settle(&ctx);
        assert_eq!(changes.get(), before);
        assert_eq!(imp.live_region_texts().0, said);
        window.destroy();
        crate::testutil::settle(&ctx);
    }

    /// A turn that ends while background work still runs is finished once that work goes: the
    /// thread is marked (unread, or read when looked at) and its sidebar row redrawn, with the
    /// default settings too, where no desktop notification goes out for a finished turn.
    #[test]
    #[ignore = "needs a display; run alone in an isolated display"]
    fn a_held_finish_redraws_the_sidebar_without_a_notification() {
        use agent_core::event::{BackgroundTask, BackgroundTaskKind, TurnState};
        crate::testutil::gtk_init().unwrap();
        crate::testutil::adw_init().unwrap();
        crate::icons::register();
        let app = crate::window::imp::test_support::test_app("org.test.HeldFinish", true);
        CHAT_RESTORED.with(|done| done.set(true));
        let ctx = glib::MainContext::default();
        let window = crate::window::imp::test_support::test_window(&app, &ctx);
        let imp = window.imp();
        assert!(!imp.config.borrow().notify_on_bell, "the default");
        let dir = tempfile::tempdir().unwrap();
        let thread = open_quiet_thread(imp, dir.path(), "Held finish");
        window.present();
        crate::testutil::settle(&ctx);

        let send = |event| imp.on_thread_envelope(&thread, Driver::Claude, &Envelope::new(event));
        let tasks = |n: usize| Event::BackgroundTasks {
            tasks: (0..n)
                .map(|i| BackgroundTask {
                    id: format!("t{i}"),
                    kind: BackgroundTaskKind::Shell,
                    description: Some("cargo build".into()),
                    tool_use_id: None,
                })
                .collect(),
        };
        send(Event::TurnStarted { model: None });
        send(tasks(1));
        imp.on_thread_envelope(
            &thread,
            Driver::Claude,
            &Envelope::turn_completed(TurnState::Completed, None),
        );
        assert_eq!(imp.with_chat(&thread, |c| c.finish_held), Some(true));
        crate::testutil::settle(&ctx);
        // The work ends: the release is queued for idle. Run it here, so only it is counted.
        send(tasks(0));
        let before = SIDEBAR_REFRESHES.load(std::sync::atomic::Ordering::Relaxed);
        imp.release_held_finish(&thread);
        let after = SIDEBAR_REFRESHES.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(imp.with_chat(&thread, |c| c.finish_held), Some(false));
        assert!(
            after > before,
            "the sidebar was redrawn: {before} → {after}"
        );
        crate::testutil::settle(&ctx);
        window.destroy();
        crate::testutil::settle(&ctx);
    }

    /// A worktree thread made through the store writer keeps its worktree and profile: on its
    /// page at once, and again when it is closed and reopened (read back with its history). A
    /// second resume of one native session opens the thread that holds it.
    #[test]
    #[ignore = "needs a display; run alone in an isolated display"]
    fn a_worktree_thread_keeps_its_worktree_and_profile_through_the_writer_and_a_reopen() {
        use crate::testutil::pump_until;
        crate::testutil::gtk_init().unwrap();
        crate::testutil::adw_init().unwrap();
        crate::icons::register();
        let config_home = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", config_home.path());
        let state = tempfile::tempdir().unwrap();
        let installed = InstalledStore::at(state.path().join("threads.db"));
        let (reader, writer) = (installed.reader.clone(), installed.writer.clone());
        let app = adw::Application::builder()
            .application_id("org.test.WorktreeThreadReopen")
            .flags(gtk4::gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gtk4::gio::Cancellable>).unwrap();
        let _hold = app.hold();
        CHAT_RESTORED.with(|done| done.set(true));
        let ctx = glib::MainContext::default();
        let window = crate::window::imp::test_support::test_window(&app, &ctx);
        let imp = window.imp();
        imp.config.borrow_mut().profiles.push(Profile {
            id: "claude-work".into(),
            name: "Claude (work)".into(),
            ..crate::config::new_agent_profile(Driver::Claude)
        });
        let tree = tempfile::tempdir().unwrap();
        // A repository, so the diff panel (open by default here) has something to show, and
        // with it the merge bar of a worktree tab.
        agent_kit::test_support::init_repo_at(tree.path(), &[("a.txt", b"a\n")]);
        imp.config.borrow_mut().diff_panel_visible = true;
        // Wide enough that the small-window breakpoint leaves the panel on show.
        window.set_default_size(1400, 900);
        window.present();
        let info = crate::worktree::WorktreeInfo {
            path: tree.path().to_path_buf(),
            branch: "feat/x".into(),
            main_toplevel: tree.path().join("main"),
            base: Some("main".into()),
        };
        let dir = tree.path().to_string_lossy().into_owned();
        let merge_bar = || {
            imp.tabs
                .borrow()
                .iter()
                .find(|t| t.chat.is_some())
                .and_then(|t| t.diff_panel.merge_view())
                .map(|v| v.1)
        };
        assert!(
            imp.create_chat_thread(NewThread {
                dir: Some(dir.clone()),
                title: Some("wt".into()),
                profile_id: Some("claude-work".into()),
                worktree: Some(info.clone()),
                ..NewThread::new(Driver::Claude)
            })
            .is_none(),
            "through the writer, the page opens once the thread is stored"
        );
        let attributes = || {
            imp.tabs.borrow().iter().find_map(|t| {
                let chat = t.chat.as_ref()?;
                Some((
                    chat.thread.clone(),
                    t.worktree.clone(),
                    chat.profile_id.clone(),
                    t.page.tooltip(),
                ))
            })
        };
        assert!(pump_until(&ctx, 10, || attributes().is_some()));
        let (thread, worktree, profile, tooltip) = attributes().unwrap();
        assert_eq!(worktree.as_ref(), Some(&info));
        assert_eq!(profile.as_deref(), Some("claude-work"));
        assert!(tooltip.is_some_and(|t| t.contains("feat/x")));
        // The panel was open before the page knew its worktree: the merge bar still shows.
        assert!(
            pump_until(&ctx, 10, || merge_bar().as_deref()
                == Some("Merge into main…")),
            "the new worktree thread's merge bar: {:?}, panel {:?}",
            merge_bar(),
            imp.tabs
                .borrow()
                .iter()
                .find(|t| t.chat.is_some())
                .map(|t| (
                    t.diff_panel.is_shown(),
                    t.in_repo,
                    t.worktree.is_some(),
                    t.repo_dir()
                ))
        );

        // Closed and reopened: the page starts without them and gets them from the store.
        let view = imp.tab_view.borrow().clone().unwrap();
        view.close_page(&view.nth_page(0));
        assert!(pump_until(&ctx, 5, || imp.tabs.borrow().is_empty()));
        imp.open_thread(&thread, true);
        assert!(pump_until(&ctx, 10, || attributes().is_some_and(
            |(_, w, p, _)| w.as_ref() == Some(&info) && p.as_deref() == Some("claude-work")
        )));
        assert!(
            pump_until(&ctx, 10, || merge_bar().as_deref()
                == Some("Merge into main…")),
            "the reopened worktree thread's merge bar: {:?}",
            merge_bar()
        );

        // Two resumes of one native session: one thread, the one already holding it.
        let threads = || reader.list_threads(true).unwrap().len();
        let before = threads();
        imp.resume_as_thread(Driver::Claude, "native-1", Some(dir.clone()));
        assert!(pump_until(&ctx, 10, || threads() == before + 1));
        imp.resume_as_thread(Driver::Claude, "native-1", Some(dir));
        crate::testutil::settle(&ctx);
        assert_eq!(threads(), before + 1, "never a duplicate");

        window.destroy();
        crate::testutil::settle(&ctx);
        drop(installed);
        assert_eq!(writer.failures().0, 0);
    }

    #[test]
    fn an_unsent_message_is_a_close_reason_of_its_own_beside_busy() {
        let only = |busy, draft| CloseReasons { busy, draft };
        assert_eq!(close_reasons(false, false), None, "nothing to lose");
        assert_eq!(close_reasons(true, false), Some(only(true, false)));
        assert_eq!(close_reasons(false, true), Some(only(false, true)));
        assert_eq!(close_reasons(true, true), Some(only(true, true)));
        // Messages held for a switch, with an empty composer, are unsent all the same.
        assert_eq!(
            close_reasons(false, unsent_message(false, true)),
            Some(only(false, true)),
            "held messages ask before closing"
        );
        assert_eq!(close_reasons(false, unsent_message(false, false)), None);

        let (heading, body, confirm) = close_question("Fix the build", only(false, true));
        assert_eq!(heading, "Discard the Unsent Message?");
        assert_eq!(
            body,
            "“Fix the build” has an unsent message. Closing the thread discards it."
        );
        assert_eq!(confirm, "Discard and Close");
        let (_, untitled, _) = close_question("", only(false, true));
        assert!(untitled.starts_with("This thread has an unsent message"));

        // Busy alone reads as it always did.
        let (heading, body, confirm) = close_question("Fix the build", only(true, false));
        assert_eq!(heading, "Stop the Running Turn and Close?");
        assert!(body.starts_with("“Fix the build” is working or waiting for you."));
        assert!(!body.contains("unsent"));
        assert_eq!(confirm, "Stop and Close");
        let (_, both, confirm) = close_question("Fix the build", only(true, true));
        assert!(both.contains("has an unsent message"), "{both}");
        assert!(both.contains("stops the agent"), "{both}");
        assert_eq!(confirm, "Stop and Close");
    }

    #[test]
    fn the_window_close_question_lists_running_threads_and_unsent_messages() {
        let r = |busy, draft| CloseReasons { busy, draft };
        assert_eq!(window_close_question(&[]), None);
        let (heading, body, confirm) =
            window_close_question(&[("Notes".into(), r(false, true))]).unwrap();
        assert_eq!(heading, "Discard the Unsent Message?");
        assert!(body.contains("• Notes has an unsent message"), "{body}");
        assert_eq!(confirm, "Discard and Close");
        let (heading, _, _) = window_close_question(&[
            ("Notes".into(), r(false, true)),
            (String::new(), r(false, true)),
        ])
        .unwrap();
        assert_eq!(heading, "Discard the Unsent Messages?");
        // Any running thread makes it the stop question, counting only the running ones.
        let (heading, body, confirm) = window_close_question(&[
            ("Build".into(), r(true, false)),
            (String::new(), r(false, true)),
        ])
        .unwrap();
        assert_eq!(heading, stop_heading(1));
        assert!(body.contains("• Build\n"), "{body}");
        assert!(
            body.contains("• New thread has an unsent message"),
            "{body}"
        );
        assert_eq!(confirm, "Stop and Close");
    }

    #[test]
    fn archive_and_delete_say_what_happened_only_from_the_writers_answer() {
        let toast = |text: &str, undo| WriteNotice::Toast {
            text: text.into(),
            undo,
        };
        assert_eq!(
            archive_notice(true, false, Some(Ok(()))),
            toast("Thread archived", true)
        );
        assert_eq!(
            archive_notice(true, true, Some(Ok(()))),
            toast("Archived; its running turn was stopped", true)
        );
        assert_eq!(
            archive_notice(false, true, Some(Ok(()))),
            toast("Thread restored", false),
            "Undo brings the thread back, and says nothing of resuming its turn"
        );
        let WriteNotice::Failure { body, .. } =
            archive_notice(true, true, Some(Err("disk".into())))
        else {
            panic!("a failure");
        };
        assert_eq!(
            body,
            "The agent was stopped, but the thread could not be archived: disk"
        );
        let WriteNotice::Failure { body, .. } = archive_notice(true, false, None) else {
            panic!("no answer is a failure");
        };
        assert!(body.starts_with("The thread could not be archived: the thread store"));

        assert_eq!(
            delete_notice(true, Some(Ok(()))),
            toast("Thread deleted", false)
        );
        let WriteNotice::Failure { heading, body } =
            delete_notice(true, Some(Err("locked".into())))
        else {
            panic!("a failure");
        };
        assert_eq!(heading, "Could Not Delete the Thread");
        assert_eq!(
            body,
            "The agent was stopped, but the thread could not be deleted: locked"
        );
        let WriteNotice::Failure { body, .. } = delete_notice(false, Some(Err("locked".into())))
        else {
            panic!("a failure");
        };
        assert_eq!(body, "The thread could not be deleted: locked");
    }

    #[test]
    fn a_discarded_thread_comes_back_with_its_choices_and_never_in_bypass() {
        let worktree = crate::worktree::WorktreeInfo {
            path: "/w/tree".into(),
            branch: "feat/x".into(),
            main_toplevel: "/w/main".into(),
            base: Some("main".into()),
        };
        let spec = DiscardedThread {
            driver: Driver::Codex,
            dir: "/w/tree".into(),
            profile_id: Some("codex-work".into()),
            worktree: Some(worktree.clone()),
            model: Some("gpt-5".into()),
            effort: Some("high".into()),
            mode: Some(Mode::Bypass),
        };
        let new = spec.new_thread();
        assert_eq!(new.driver, Driver::Codex);
        assert_eq!(
            new.dir.as_deref(),
            Some("/w/tree"),
            "the folder is explicit"
        );
        assert_eq!(new.profile_id.as_deref(), Some("codex-work"));
        assert_eq!(new.worktree.as_ref(), Some(&worktree));
        assert_eq!(new.model.as_deref(), Some("gpt-5"));
        assert_eq!(new.effort.as_deref(), Some("high"));
        assert_eq!(new.mode, Some(Mode::Ask), "never dangerous permissive mode");
        assert!(new.prompt.is_none() && new.handoff.is_none() && new.title.is_none());
        let plan = DiscardedThread {
            mode: Some(Mode::Plan),
            ..spec.clone()
        };
        assert_eq!(plan.new_thread().mode, Some(Mode::Plan));

        // A page closed before it was built knows only its agent and folder: the store fills in
        // the rest. A page with a session keeps its own, the session's model included.
        let unbuilt = DiscardedThread {
            profile_id: None,
            worktree: None,
            model: None,
            effort: None,
            mode: None,
            ..spec
        };
        let stored = StoredChoices {
            model: Some("default".into()),
            attributes: agent_kit::store::ThreadAttributes {
                profile_id: Some("codex-work".into()),
                worktree: Some(worktree.clone()),
                fork: None,
            },
            mode: Some(Mode::Bypass),
        };
        let filled = unbuilt.clone().with_stored(stored.clone(), false);
        assert_eq!(filled.model, None, "the stored sentinel is the agent's own");
        assert_eq!(filled.profile_id.as_deref(), Some("codex-work"));
        assert_eq!(filled.worktree, Some(worktree));
        assert_eq!(
            filled.mode,
            Some(Mode::Ask),
            "never dangerous permissive mode"
        );
        let stored_opus = StoredChoices {
            model: Some("opus".into()),
            ..stored.clone()
        };
        assert_eq!(
            unbuilt
                .clone()
                .with_stored(stored_opus, false)
                .model
                .as_deref(),
            Some("opus")
        );
        assert_eq!(unbuilt.clone().with_stored(stored, true), unbuilt);
    }

    /// The toast titles shown so far, oldest first.
    fn toast_titles(imp: &AgentTerminalWindow) -> Vec<String> {
        imp.test_toasts
            .borrow()
            .iter()
            .map(|t| t.title().map(|s| s.to_string()).unwrap_or_default())
            .collect()
    }

    /// The thread ids in the Pinned section, in order.
    fn pinned_ids(imp: &AgentTerminalWindow) -> Vec<String> {
        crate::window::sidebar_model::sidebar_sections(
            imp.sidebar_rows(),
            &SearchQuery::default(),
            true,
        )
        .pinned
        .into_iter()
        .map(|r| match r.key {
            RowKey::Thread(id) => id,
            RowKey::Terminal(_) => String::new(),
        })
        .collect()
    }

    /// Pin, move and unpin go through the store writer, list the thread under Pinned, and each
    /// toast's Undo puts things back (an unpinned thread to the place it had). `a` and `b` are
    /// two stored threads that are not pinned.
    fn pin_unpin_round_trip_through_the_writer(
        imp: &AgentTerminalWindow,
        ctx: &glib::MainContext,
        reader: &Store,
        a: &str,
        b: &str,
    ) {
        use crate::testutil::pump_until;
        use crate::window::sidebar_model::ThreadAction;
        let rank_of = |id: &str| reader.thread_summary(id).unwrap().unwrap().pin_rank;
        let last_is = |text: &str| toast_titles(imp).last().map(String::as_str) == Some(text);
        let undo = || {
            let toast = imp.test_toasts.borrow().last().cloned().unwrap();
            toast.emit_by_name::<()>("button-clicked", &[]);
        };
        let (a, b) = (a.to_owned(), b.to_owned());

        imp.run_thread_action(ThreadAction::Pin(a.clone()));
        assert!(pump_until(ctx, 10, || rank_of(&a) == Some(0)
            && last_is("Thread pinned")));
        imp.run_thread_action(ThreadAction::Pin(b.clone()));
        assert!(pump_until(ctx, 10, || rank_of(&b) == Some(1)));
        assert!(pump_until(ctx, 10, || pinned_ids(imp) == [a.clone(), b.clone()]));

        imp.run_thread_action(ThreadAction::PinMove(b.clone(), -1));
        assert!(pump_until(ctx, 10, || rank_of(&b) == Some(0)
            && rank_of(&a) == Some(1)
            && last_is("Moved up")));
        assert!(pump_until(ctx, 10, || pinned_ids(imp) == [b.clone(), a.clone()]));
        undo();
        assert!(pump_until(ctx, 10, || rank_of(&b) == Some(1) && rank_of(&a) == Some(0)));

        imp.run_thread_action(ThreadAction::Unpin(a.clone()));
        assert!(pump_until(ctx, 10, || rank_of(&a).is_none()
            && rank_of(&b) == Some(0)
            && last_is("Thread unpinned")));
        undo();
        assert!(
            pump_until(ctx, 10, || rank_of(&a) == Some(0) && rank_of(&b) == Some(1)),
            "Undo restores the place the thread had"
        );

        // Moving the top row up changes nothing, so it says nothing.
        // (The undo above answers with a toast of its own; wait for it first.)
        assert!(pump_until(ctx, 10, || last_is("Thread pinned")));
        let shown = toast_titles(imp).len();
        imp.run_thread_action(ThreadAction::PinMove(a.clone(), -1));
        pump_until(ctx, 2, || false);
        assert_eq!(rank_of(&a), Some(0));
        assert_eq!(toast_titles(imp).len(), shown, "a no-op move adds no toast");

        imp.run_thread_action(ThreadAction::Unpin(a.clone()));
        imp.run_thread_action(ThreadAction::Unpin(b.clone()));
        assert!(pump_until(ctx, 10, || rank_of(&a).is_none()
            && rank_of(&b).is_none()
            && pinned_ids(imp).is_empty()));
    }

    /// Pinning, moving and unpinning leave every thread's time alone, so the folder groups keep
    /// the order their newest threads give them.
    fn pinning_does_not_reorder_folder_groups(
        imp: &AgentTerminalWindow,
        ctx: &glib::MainContext,
        reader: &Store,
        a: &str,
    ) {
        use crate::testutil::pump_until;
        use crate::window::sidebar_model::{sidebar_sections, ThreadAction};
        let times = || -> Vec<(String, i64)> {
            reader
                .list_threads(true)
                .unwrap()
                .into_iter()
                .map(|t| (t.id, t.updated_at))
                .collect()
        };
        let folders = || -> Vec<String> {
            sidebar_sections(imp.sidebar_rows(), &SearchQuery::default(), true)
                .groups
                .into_iter()
                .map(|(folder, _)| folder)
                .collect()
        };
        let (before_times, before_folders) = (times(), folders());
        imp.run_thread_action(ThreadAction::Pin(a.to_owned()));
        assert!(pump_until(ctx, 10, || reader
            .thread_summary(a)
            .unwrap()
            .is_some_and(|t| t.pin_rank.is_some())));
        assert_eq!(times(), before_times, "pinning is not activity");
        assert!(
            pump_until(ctx, 10, || pinned_ids(imp) == [a.to_owned()]),
            "the thread is listed under Pinned"
        );
        let after = folders();
        assert!(
            after
                .iter()
                .eq(before_folders.iter().filter(|f| after.contains(f))),
            "the other folders keep their order: {before_folders:?} then {after:?}"
        );
        imp.run_thread_action(ThreadAction::Unpin(a.to_owned()));
        assert!(pump_until(ctx, 10, || pinned_ids(imp).is_empty()));
        assert_eq!(times(), before_times, "nor does unpinning");
        assert_eq!(folders(), before_folders);
    }

    /// Tags through the store writer and the Tags dialog: chips in their colour on the row, a
    /// chip's click filtering the sidebar by `#tag`, Clear Tags with an Undo, and archiving
    /// keeping them. `a` and `b` are two stored threads, neither tagged.
    fn tags_round_trip_through_the_writer(
        imp: &AgentTerminalWindow,
        ctx: &glib::MainContext,
        reader: &Store,
        a: &str,
        b: &str,
    ) {
        use crate::testutil::{find_all_by_class, find_first, pump_until, settle};
        use crate::window::sidebar_model::{TagColour, ThreadAction};
        let window = imp.obj();
        let tags_of = |id: &str| reader.thread_summary(id).unwrap().unwrap().tags;
        let last_is = |text: &str| toast_titles(imp).last().map(String::as_str) == Some(text);
        let sidebar = imp.sidebar.borrow().clone().unwrap();
        let chips = || find_all_by_class::<gtk4::Button>(sidebar.list.upcast_ref(), "tag-chip");
        let shown = || {
            sidebar_sections(
                imp.sidebar_rows(),
                &SearchQuery::parse(&sidebar.search.text()),
                true,
            )
        };
        let listed = |id: &str| {
            let s = shown();
            s.pinned
                .iter()
                .chain(s.active.iter())
                .chain(s.groups.iter().flat_map(|(_, rows)| rows.iter()))
                .any(|r| r.key == RowKey::Thread(id.to_owned()))
        };

        // Saved with a colour: the row draws its chips, the coloured one by its token's class.
        imp.save_tags(
            a,
            vec!["review".into(), "ops".into()],
            crate::window::imp::thread_menu::ColourWrite::Set(vec![(
                "review".into(),
                Some(TagColour::Warning),
            )]),
            false,
        );
        assert!(pump_until(ctx, 10, || tags_of(a) == ["ops", "review"]));
        assert_eq!(
            reader.tag_colours().unwrap().get("review"),
            Some(&TagColour::Warning)
        );
        // A `#tag` search lists only the threads holding it, with their folders open.
        assert!(listed(b));
        sidebar.search.set_text("#ops");
        assert!(pump_until(ctx, 5, || listed(a) && !listed(b)));
        assert!(pump_until(ctx, 10, || chips().len() == 2));
        let review = chips()
            .into_iter()
            .find(|c| c.label().as_deref() == Some("review"))
            .expect("a review chip");
        assert!(review.has_css_class("tag-warning"));
        let plain = chips()
            .into_iter()
            .find(|c| c.label().as_deref() == Some("ops"))
            .expect("an ops chip");
        assert!(
            TagColour::ALL
                .iter()
                .all(|c| !plain.has_css_class(&format!("tag-{}", c.key()))),
            "a tag with no colour has no colour class"
        );
        for chip in chips() {
            let problems = crate::testutil::button_problems(chip.upcast_ref(), 24);
            assert!(problems.is_empty(), "{problems:?}");
        }

        // Its text takes the chip's own colour, not the app-wide label rule's, nor what the
        // sidebar pane hands down (libadwaita 1.5's `@sidebar_fg_color`).
        let text: gtk4::Label = find_first(review.upcast_ref()).expect("the chip's label");
        let want = crate::palette::current().fg_strong;
        assert!(
            pump_until(ctx, 5, || {
                let got = text.color();
                (f64::from(got.red()) - want.0).abs() < 0.01
                    && (f64::from(got.green()) - want.1).abs() < 0.01
                    && (f64::from(got.blue()) - want.2).abs() < 0.01
            }),
            "chip text is {:?}, not {}",
            text.color(),
            want.hex()
        );

        // A chip activated from the keyboard adds its tag to the search, and the keyboard moves
        // to the search, which now holds the filter, with nothing selected.
        assert!(pump_until(ctx, 5, || review.grab_focus()));
        let focus_now = || {
            gtk4::prelude::GtkWindowExt::focus(&*window).map(|w| {
                format!(
                    "{} {:?} {}",
                    w.type_().name(),
                    w.css_classes(),
                    w.widget_name()
                )
            })
        };
        assert!(
            pump_until(ctx, 5, || review.has_focus()),
            "the chip takes the focus: {:?}",
            focus_now()
        );
        let in_search = || {
            gtk4::prelude::GtkWindowExt::focus(&*window).is_some_and(|w| {
                w.is_ancestor(&sidebar.search)
                    || w == sidebar.search.clone().upcast::<gtk4::Widget>()
            })
        };
        review.emit_clicked();
        assert_eq!(sidebar.search.text().as_str(), "#ops #review");
        assert!(pump_until(ctx, 5, || listed(a) && !listed(b)));
        assert!(
            pump_until(ctx, 5, || in_search()
                && sidebar.list.first_child().is_some()),
            "focus is on the search, not {:?}",
            focus_now()
        );
        // Settled past the list's rebuild, the keyboard is still there.
        settle(ctx);
        assert!(in_search(), "{:?}", focus_now());
        assert_eq!(sidebar.search.selection_bounds(), None, "nothing selected");
        assert_eq!(
            sidebar.search.position(),
            "#ops #review".chars().count() as i32
        );
        sidebar.search.set_text("");
        assert!(pump_until(ctx, 5, || listed(b)));

        // Archiving keeps the tags.
        imp.set_thread_archived(a, true);
        assert!(pump_until(ctx, 10, || reader
            .thread_summary(a)
            .unwrap()
            .is_some_and(|t| t.archived)));
        assert_eq!(tags_of(a), ["ops", "review"]);
        imp.set_thread_archived(a, false);
        assert!(pump_until(ctx, 10, || !reader
            .thread_summary(a)
            .unwrap()
            .unwrap()
            .archived));

        // Clear Tags, then Undo.
        imp.run_thread_action(ThreadAction::ClearTags(a.to_owned()));
        assert!(pump_until(ctx, 10, || tags_of(a).is_empty() && last_is("Tags cleared")));
        assert!(
            reader.tag_colours().unwrap().is_empty(),
            "no thread has the tag: its colour goes"
        );
        let toast = imp.test_toasts.borrow().last().cloned().unwrap();
        toast.emit_by_name::<()>("button-clicked", &[]);
        assert!(pump_until(ctx, 10, || tags_of(a) == ["ops", "review"]));
        assert_eq!(
            reader.tag_colours().unwrap().get("review"),
            Some(&TagColour::Warning),
            "Undo brings the colour back too"
        );

        // The dialog: what would be refused keeps Save off and says why; a new tag is saved.
        imp.run_thread_action(ThreadAction::EditTags(b.to_owned()));
        let open = || {
            adw::prelude::AdwApplicationWindowExt::visible_dialog(&*window)
                .and_then(|d| d.downcast::<adw::AlertDialog>().ok())
                .filter(|d| d.heading().as_deref() == Some("Thread Tags"))
        };
        assert!(pump_until(ctx, 5, || open().is_some()), "the Tags dialog");
        let dialog = open().unwrap();
        let entry: gtk4::Entry = find_first(dialog.upcast_ref()).expect("the entry");
        let checks: Vec<gtk4::CheckButton> =
            crate::testutil::find_all(dialog.upcast_ref::<gtk4::Widget>());
        assert_eq!(checks.len(), 2, "every known tag is offered");
        assert!(checks.iter().all(|c| !c.is_active()), "none is b's yet");
        entry.set_text("fine, not\u{7}fine");
        assert!(!dialog.is_response_enabled("save"));
        entry.set_text("AKIAIOSFODNN7EXAMPLE");
        assert!(!dialog.is_response_enabled("save"), "a secret is refused");
        entry.set_text("Spike");
        assert!(dialog.is_response_enabled("save"));
        let save = crate::window::imp::test_support::button_labelled(dialog.upcast_ref(), "Save")
            .expect("Save");
        assert!(pump_until(ctx, 10, || save.is_mapped() && save.is_sensitive()));
        settle(ctx);
        save.emit_clicked();
        assert!(pump_until(ctx, 10, || tags_of(b) == ["spike"]));
        assert_eq!(
            tags_of(a),
            ["ops", "review"],
            "the other thread is untouched"
        );

        // Clean up for what follows.
        imp.run_thread_action(ThreadAction::ClearTags(a.to_owned()));
        imp.run_thread_action(ThreadAction::ClearTags(b.to_owned()));
        assert!(pump_until(ctx, 10, || tags_of(a).is_empty() && tags_of(b).is_empty()));
    }

    /// Through the store writer: an unsent message makes closing ask; a blank thread left is
    /// discarded with a toast whose Undo makes it again as it was (two toasts at once each undo
    /// their own); an archive's toast comes after the write and its Undo brings the thread back;
    /// with the writer gone, an Undo and a delete say they failed.
    #[test]
    #[ignore = "needs a display; run alone in an isolated display"]
    fn close_guards_ask_for_drafts_and_discards_and_archives_can_be_undone() {
        use crate::testutil::{pump_until, settle};
        crate::testutil::gtk_init().unwrap();
        crate::testutil::adw_init().unwrap();
        crate::icons::register();
        // The app's stylesheet, as the app loads it before any window: the tag chips are checked
        // for the colour it gives them.
        crate::load_css();
        let config_home = tempfile::tempdir().unwrap();
        std::env::set_var("XDG_CONFIG_HOME", config_home.path());
        let state = tempfile::tempdir().unwrap();
        let installed = InstalledStore::at(state.path().join("threads.db"));
        let (reader, writer) = (installed.reader.clone(), installed.writer.clone());
        let app = adw::Application::builder()
            .application_id("org.test.CloseGuards")
            .flags(gtk4::gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gtk4::gio::Cancellable>).unwrap();
        let _hold = app.hold();
        CHAT_RESTORED.with(|done| done.set(true));
        let ctx = glib::MainContext::default();
        let window = crate::window::imp::test_support::test_window(&app, &ctx);
        window.present();
        assert!(pump_until(&ctx, 5, || window.is_realized()));
        let imp = window.imp();
        imp.config.borrow_mut().profiles.push(Profile {
            id: "claude-work".into(),
            name: "Claude (work)".into(),
            ..crate::config::new_agent_profile(Driver::Claude)
        });
        let folder = tempfile::tempdir().unwrap();
        let dir = folder.path().to_string_lossy().into_owned();
        let other = tempfile::tempdir().unwrap();
        let other_dir = other.path().to_string_lossy().into_owned();
        let exists = |id: &str| reader.thread_summary(id).ok().flatten().is_some();
        let toasts = || -> Vec<adw::Toast> { imp.test_toasts.borrow().clone() };
        let titles = || -> Vec<String> {
            toasts()
                .iter()
                .map(|t| t.title().map(|s| s.to_string()).unwrap_or_default())
                .collect()
        };
        // The thread whose page is shown once a creation has opened it.
        let create = |new: NewThread| -> String {
            let before = imp.current_thread();
            assert!(imp.create_chat_thread(new).is_none(), "through the writer");
            assert!(pump_until(&ctx, 10, || imp
                .current_thread()
                .is_some_and(|t| Some(&t) != before.as_ref())));
            imp.current_thread().unwrap()
        };
        let built = |id: &str| imp.with_chat(id, |c| c.view.clone()).flatten();
        // Answers the open dialog with `heading` by clicking `button`, as a user does.
        let answer = |heading: &str, button: &str| {
            let open = || {
                adw::prelude::AdwApplicationWindowExt::visible_dialog(&window)
                    .and_then(|d| d.downcast::<adw::AlertDialog>().ok())
                    .filter(|d| d.heading().as_deref() == Some(heading))
            };
            assert!(pump_until(&ctx, 5, || open().is_some()), "asks: {heading}");
            let dialog = open().expect("the dialog");
            let target =
                crate::window::imp::test_support::button_labelled(dialog.upcast_ref(), button)
                    .unwrap_or_else(|| panic!("{heading} has a {button} button"));
            assert!(pump_until(&ctx, 10, || target.is_mapped() && target.is_sensitive()));
            settle(&ctx);
            target.emit_clicked();
            assert!(pump_until(&ctx, 10, || {
                adw::prelude::AdwApplicationWindowExt::visible_dialog(&window)
                    .is_none_or(|d| d != dialog.clone().upcast::<adw::Dialog>())
            }));
        };

        // A blank thread with every choice a user can make before typing anything.
        let first = create(NewThread {
            dir: Some(dir.clone()),
            profile_id: Some("claude-work".into()),
            model: Some("opus".into()),
            effort: Some("high".into()),
            mode: Some(Mode::Plan),
            ..NewThread::new(Driver::Claude)
        });
        assert!(pump_until(&ctx, 10, || built(&first).is_some()));
        let view = built(&first).unwrap();

        // An unsent message is a reason to ask, on its own; Cancel keeps the page.
        let key = RowKey::Thread(first.clone());
        assert_eq!(imp.row_close_reasons(&key), None);
        view.set_draft("half a thought");
        assert_eq!(
            imp.row_close_reasons(&key),
            Some(CloseReasons {
                busy: false,
                draft: true
            })
        );
        assert!(!imp.row_is_busy(&key), "a draft is not work");
        imp.close_row(&key);
        answer("Discard the Unsent Message?", "Cancel");
        assert!(
            imp.page_of_thread(&first).is_some(),
            "cancel keeps the page"
        );
        assert!(imp.confirm_close_busy(), "the window asks too");
        answer("Discard the Unsent Message?", "Cancel");
        view.set_draft("");

        // Left blank: discarded once the store agrees, then the toast; a second one while the
        // first toast is still up.
        let second = create(NewThread {
            dir: Some(other_dir.clone()),
            ..NewThread::new(Driver::Claude)
        });
        assert!(pump_until(&ctx, 10, || !exists(&first)
            && titles() == ["Empty thread discarded"]));
        let named = create(NewThread {
            title: Some("named".into()),
            ..NewThread::new(Driver::Claude)
        });
        assert!(pump_until(&ctx, 10, || !exists(&second)
            && titles()
                == ["Empty thread discarded", "Empty thread discarded"]));
        let undos = toasts();

        // Each Undo makes its own thread again, as it was.
        let threads_in = |d: &str| -> Vec<String> {
            reader
                .list_threads(true)
                .unwrap()
                .into_iter()
                .filter(|t| t.cwd == d)
                .map(|t| t.id)
                .collect()
        };
        undos[0].emit_by_name::<()>("button-clicked", &[]);
        assert!(pump_until(&ctx, 10, || threads_in(&dir).len() == 1));
        let again = threads_in(&dir).remove(0);
        assert_ne!(again, first, "a new thread");
        let summary = reader.thread_summary(&again).unwrap().unwrap();
        assert_eq!(summary.model.as_deref(), Some("opus"));
        let modes: Vec<Mode> = reader
            .events(&again, None, 100)
            .unwrap()
            .into_iter()
            .filter_map(|(_, e)| match e.event {
                Event::ModeChosen { mode } => Some(mode),
                _ => None,
            })
            .collect();
        assert_eq!(modes, [Mode::Plan]);
        assert!(pump_until(&ctx, 10, || imp.tabs.borrow().iter().any(|t| {
            t.chat.as_ref().is_some_and(|c| {
                c.thread == again && c.profile_id.as_deref() == Some("claude-work")
            }) && t.dir == dir
        })));

        // Archive: its toast comes once written, and Undo brings the thread back.
        let archived = || reader.thread_summary(&named).unwrap().unwrap().archived;
        imp.set_thread_archived(&named, true);
        assert!(pump_until(&ctx, 10, || archived()
            && titles().last().map(String::as_str)
                == Some("Thread archived")));
        assert!(imp.page_of_thread(&named).is_none(), "its page closed");
        toasts()
            .last()
            .unwrap()
            .emit_by_name::<()>("button-clicked", &[]);
        assert!(pump_until(&ctx, 10, || !archived()
            && titles().last().map(String::as_str)
                == Some("Thread restored")));

        // Deleting a blank thread is a delete: no discard, so nothing to undo.
        let discards = || {
            titles()
                .iter()
                .filter(|t| *t == "Empty thread discarded")
                .count()
        };
        let doomed = create(NewThread::new(Driver::Claude));
        assert!(
            pump_until(&ctx, 10, || !exists(&again) && discards() == 3),
            "the recreated thread, left blank, is discarded again"
        );
        imp.delete_thread_now(&doomed);
        assert!(pump_until(&ctx, 10, || !exists(&doomed)
            && titles().last().map(String::as_str)
                == Some("Thread deleted")));
        settle(&ctx);
        assert_eq!(discards(), 3, "a deleted thread offers no Undo");

        // Archiving a blank thread keeps it, archived: its page's close discards nothing.
        let shelved = create(NewThread::new(Driver::Claude));
        imp.set_thread_archived(&shelved, true);
        assert!(pump_until(&ctx, 10, || reader
            .thread_summary(&shelved)
            .unwrap()
            .is_some_and(|t| t.archived)
            && titles().last().map(String::as_str)
                == Some("Thread archived")));
        settle(&ctx);
        assert!(
            exists(&shelved),
            "an archived blank thread is never deleted"
        );
        assert_eq!(discards(), 3, "and offers no discard Undo");
        // The guard itself, with no archive write to save the thread: a blank page closed this
        // way queues no discard at all, so no write order can delete it.
        let kept = create(NewThread::new(Driver::Claude));
        imp.close_row_without_discard(&kept);
        assert!(pump_until(&ctx, 5, || imp.page_of_thread(&kept).is_none()));
        writer.flush(WORKER_FLUSH_WAIT);
        settle(&ctx);
        assert!(exists(&kept), "no discard was queued");
        assert_eq!(discards(), 3);

        // Pins, between two threads that are stored and not open.
        pinning_does_not_reorder_folder_groups(imp, &ctx, &reader, &named);
        pin_unpin_round_trip_through_the_writer(imp, &ctx, &reader, &named, &kept);
        tags_round_trip_through_the_writer(imp, &ctx, &reader, &named, &kept);

        // A page closed before it was ever built: Undo still gets back what the store held.
        let tree = tempfile::tempdir().unwrap();
        let tree_dir = tree.path().to_string_lossy().into_owned();
        let info = crate::worktree::WorktreeInfo {
            path: tree.path().to_path_buf(),
            branch: "feat/y".into(),
            main_toplevel: tree.path().join("main"),
            base: Some("main".into()),
        };
        let handle = app_handle();
        let ids = NewThreadIds {
            thread: handle.new_id().unwrap(),
            provider: handle.new_id().unwrap(),
        };
        let unbuilt = ids.thread.clone();
        let spec = NewThreadSpec {
            model: Some("sonnet".into()),
            mode: Some(Mode::Plan),
            attributes: agent_kit::store::ThreadAttributes {
                profile_id: Some("claude-work".into()),
                worktree: Some(info.clone()),
                fork: None,
            },
            ..NewThreadSpec::new(&tree_dir, Driver::Claude)
        };
        handle
            .write("create a thread", Some(&unbuilt), move |s| {
                record_new_thread_as(s, &ids, &spec)
            })
            .unwrap();
        assert!(pump_until(&ctx, 10, || exists(&unbuilt)));
        imp.reload_summaries();
        assert!(imp.open_thread(&unbuilt, false).is_some());
        assert!(built(&unbuilt).is_none(), "never shown, never built");
        imp.close_row_now(&RowKey::Thread(unbuilt.clone()));
        assert!(pump_until(&ctx, 10, || !exists(&unbuilt) && discards() == 4));
        toasts()
            .last()
            .unwrap()
            .emit_by_name::<()>("button-clicked", &[]);
        assert!(pump_until(&ctx, 10, || threads_in(&tree_dir).len() == 1));
        let back = threads_in(&tree_dir).remove(0);
        assert!(pump_until(&ctx, 10, || imp.page_of_thread(&back).is_some()));
        assert_eq!(
            reader
                .thread_summary(&back)
                .unwrap()
                .unwrap()
                .model
                .as_deref(),
            Some("sonnet")
        );
        let modes: Vec<Mode> = reader
            .events(&back, None, 100)
            .unwrap()
            .into_iter()
            .filter_map(|(_, e)| match e.event {
                Event::ModeChosen { mode } => Some(mode),
                _ => None,
            })
            .collect();
        assert_eq!(modes, [Mode::Plan]);
        let attributes = reader.thread_attributes(&back).unwrap();
        assert_eq!(attributes.profile_id.as_deref(), Some("claude-work"));
        assert_eq!(attributes.worktree.as_ref(), Some(&info));

        // The writer gone: the second Undo says it could not make the thread, and a delete
        // says it could not delete.
        let pages = imp.thread_pages();
        writer.shutdown(WORKER_FLUSH_WAIT);
        undos[1].emit_by_name::<()>("button-clicked", &[]);
        answer("The Thread Is Not Ready Yet", "Close");
        assert!(threads_in(&other_dir).is_empty());
        assert_eq!(imp.thread_pages(), pages, "no page for a thread not stored");
        imp.delete_thread_now(&named);
        answer("Could Not Delete the Thread", "Close");
        assert!(exists(&named), "still there");

        window.destroy();
        settle(&ctx);
        drop(installed);
    }
}

/// Thread pages driven for the Running Agents window's test, with no agent process.
#[cfg(test)]
pub(in crate::window) mod agent_test_support {
    use super::*;
    use crate::window::AgentTerminalWindow;

    /// Ends the window's loading screen, which enables its actions.
    pub(in crate::window) fn shell_ready(window: &AgentTerminalWindow) {
        window.imp().finish_shell(None);
        window.imp().reveal_shell();
    }

    pub(in crate::window) fn new_thread(window: &AgentTerminalWindow) -> adw::TabPage {
        window
            .imp()
            .create_chat_thread(NewThread::new(Driver::Claude))
            .unwrap()
    }

    pub(in crate::window) fn thread_of(
        window: &AgentTerminalWindow,
        page: &adw::TabPage,
    ) -> String {
        window
            .imp()
            .with_page_chat(page, |c| c.thread.clone())
            .unwrap()
    }

    /// What a turn's start or end does to the page, and the sidebar refresh that follows it.
    pub(in crate::window) fn run_turn(window: &AgentTerminalWindow, thread: &str, running: bool) {
        window.imp().with_chat_mut(thread, |c| {
            c.running = running;
            c.turn_since = running.then(std::time::Instant::now);
        });
        window.imp().refresh_sidebar();
    }

    pub(in crate::window) fn set_waiting(window: &AgentTerminalWindow, thread: &str, on: bool) {
        window.imp().with_chat_mut(thread, |c| c.approval = on);
        window.imp().refresh_sidebar();
    }
}
