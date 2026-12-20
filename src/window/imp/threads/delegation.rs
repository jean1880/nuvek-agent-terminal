//! The narrow application services used by the app-owned delegation supervisor.

use super::*;
use crate::chat::session::{ChatSession, SwitchTarget};
use crate::chat::WorkerAction;
use crate::delegation::seam::WorkerSubscriber;
use crate::delegation::seam::{ChildStop, ResolvedChild};
use crate::delegation::supervisor::RootSwitch;
use agent_core::delegation::scope::{Scope, ScopedEnvelope};
use agent_core::delegation::wire::WorkerSummary;

/// The thread's notice when an opted-in Antigravity root starts unbound because its managed
/// registration is unusable (`Supervisor::agy_root_problem`).
pub(super) fn unbound_notice(reason: &str) -> String {
    format!(
        "Antigravity started without cross-agent delegation: {reason}. Set it up in Settings → \
         Agents → Cross-agent delegation (Configure / Repair), then reopen this thread."
    )
}

/// The thread's notice when an Antigravity root starts unbound because its workspace withholds
/// delegation (`RootSwitch::Unbound`): the fix is in the folder, not in Settings.
pub(super) fn workspace_unbound_notice(reason: &str) -> String {
    format!(
        "Antigravity started without cross-agent delegation: {reason}. Once that is fixed in \
         the thread's folder or its parents, reopen this thread."
    )
}

/// The notice for a prepared root switch, if it starts unbound.
fn switch_notice(outcome: RootSwitch, problem: Option<String>) -> Option<String> {
    match outcome {
        RootSwitch::Unbound(reason) => Some(workspace_unbound_notice(&reason)),
        _ => problem.as_deref().map(unbound_notice),
    }
}

/// A preparation continuation belongs to one slot and one start attempt. Stop, transfer and
/// a newer attempt invalidate it; clearing an old attempt must not clear a newer spinner.
pub(super) struct PendingStart {
    slot: std::rc::Weak<SessionSlot>,
    serial: u64,
    attempt: u64,
}

impl PendingStart {
    pub(super) fn new(slot: &Rc<SessionSlot>) -> Self {
        let attempt = slot.start_attempt.get().wrapping_add(1);
        slot.start_attempt.set(attempt);
        Self {
            slot: Rc::downgrade(slot),
            serial: slot.switch_serial.get(),
            attempt,
        }
    }

    pub(super) fn current(&self, window: &AgentTerminalWindow, thread: &str) -> bool {
        self.slot.upgrade().is_some_and(|expected| {
            expected.switch_serial.get() == self.serial
                && expected.start_attempt.get() == self.attempt
                && window.session_start_allowed()
                && thread_owner(thread).as_ref() == Some(&*window.obj())
                && window
                    .slot_of(thread)
                    .is_some_and(|live| Rc::ptr_eq(&live, &expected))
        })
    }

    pub(super) fn clear_cancelled(&self, window: &AgentTerminalWindow, thread: &str) {
        let Some(expected) = self.slot.upgrade() else {
            return;
        };
        if expected.start_attempt.get() != self.attempt {
            return;
        }
        window.with_chat_mut(thread, |chat| {
            if Rc::ptr_eq(&chat.slot, &expected) {
                chat.starting = false;
            }
        });
    }
}

#[cfg(test)]
#[path = "delegation_tests.rs"]
pub(super) mod tests;

/// Whether any tab, thread or terminal, in any window is in `path` or below it. No disk access
/// on the UI path: workspace removal also proves containment and ownership on its worker
/// before invoking git without --force.
fn tab_open_in(path: &std::path::Path) -> bool {
    every_window().iter().any(|window| {
        window
            .imp()
            .tabs
            .borrow()
            .iter()
            // A page on another machine is in no folder here.
            .any(|tab| tab.remote.is_none() && std::path::Path::new(&tab.dir).starts_with(path))
    })
}

/// Every window of the application, including one holding only terminal tabs, and any window
/// an open thread is registered to that the application does not list.
pub(super) fn every_window() -> Vec<crate::window::AgentTerminalWindow> {
    let mut windows: Vec<crate::window::AgentTerminalWindow> = gtk4::gio::Application::default()
        .and_downcast::<gtk4::Application>()
        .map(|app| {
            app.windows()
                .into_iter()
                .filter_map(|w| w.downcast::<crate::window::AgentTerminalWindow>().ok())
                .collect()
        })
        .unwrap_or_default();
    OPEN_THREADS.with(|registry| {
        for window in registry.borrow().values().filter_map(|w| w.upgrade()) {
            if !windows.contains(&window) {
                windows.push(window);
            }
        }
    });
    windows
}
/// Runs of one worker whose turn baselines stay in memory. An older run's cards compare against
/// the agent's own edit, as a reopened thread's do.
const KEPT_DIFF_RUNS: usize = 4;

/// Holds `diffs` for `scope`, letting go of that worker's oldest beyond [`KEPT_DIFF_RUNS`].
pub(super) fn keep_diffs<T>(kept: &mut Vec<(Scope, T)>, scope: Scope, diffs: T) {
    let worker = scope.worker.clone();
    kept.push((scope, diffs));
    let mut over = kept
        .iter()
        .filter(|(s, _)| s.worker == worker)
        .count()
        .saturating_sub(KEPT_DIFF_RUNS);
    kept.retain(|(s, _)| {
        let drop = over > 0 && s.worker == worker;
        over -= usize::from(drop);
        !drop
    });
}

/// The diffs of one run of a worker, made in its own workspace when not held.
pub(super) fn worker_diffs(slot: &SessionSlot, scope: &Scope) -> Option<Rc<ThreadDiffs>> {
    let held = slot
        .worker_diffs
        .borrow()
        .iter()
        .find(|(s, _)| s == scope)
        .map(|(_, diffs)| diffs.clone());
    if held.is_some() {
        return held;
    }
    let supervisor = crate::delegation::supervisor()?;
    let directory = supervisor.child_workspace(&scope.worker)?;
    let directory = directory.to_str()?;
    let view = slot.view.borrow().clone();
    let source = ThreadDiffs::new(
        directory,
        next_tab_key(),
        "delegated agent",
        Rc::new(move |text| {
            if let Some(window) = view
                .as_ref()
                .and_then(|v| v.upgrade())
                .as_ref()
                .and_then(window_of)
            {
                window.imp().show_toast(text);
            }
        }),
    );
    keep_diffs(
        &mut slot.worker_diffs.borrow_mut(),
        scope.clone(),
        source.clone(),
    );
    Some(source)
}

/// One weak UI subscriber also records diffs in each child's actual working directory.
struct ThreadWorkerSubscriber {
    slot: std::rc::Weak<SessionSlot>,
    view: Rc<dyn WorkerSubscriber>,
}

impl WorkerSubscriber for ThreadWorkerSubscriber {
    fn scoped(&self, event: &ScopedEnvelope) {
        if let Some(slot) = self.slot.upgrade() {
            let diffs = worker_diffs(&slot, &event.scope);
            // A sub-agent's approval or question is the root thread's to show: its sidebar row,
            // notification and busy state, as for its own.
            if let Some(thread) = slot.thread.clone() {
                if event.scope.worker != event.scope.root {
                    if let Some(change) = ChildAskChange::of(&event.scope, &event.envelope) {
                        // Deferred: the supervisor is publishing this event.
                        glib::idle_add_local_once(move || {
                            if let Some(window) = thread_owner(&thread) {
                                window.imp().apply_child_ask(&thread, change);
                            }
                        });
                    }
                }
            }
            if let Some(diffs) = diffs {
                match &event.envelope.event {
                    Event::TurnStarted { .. } => {
                        diffs.turn_started(SharedConfig::default().borrow().checkpoints)
                    }
                    Event::ItemStarted {
                        kind: ItemKind::FileChange,
                        ..
                    } => {
                        if let Some(item) = &event.envelope.item {
                            diffs.item_started(item);
                        }
                    }
                    Event::TurnCompleted { .. } | Event::SessionExited { .. } => diffs.turn_ended(),
                    _ => (),
                }
            }
        }
        self.view.scoped(event);
    }

    fn replayed(&self, event: &ScopedEnvelope) {
        self.view.replayed(event);
    }
    fn replay_finished(&self) {
        self.view.replay_finished();
    }
    fn spoke(
        &self,
        from: &agent_core::delegation::WorkerId,
        to: &agent_core::delegation::WorkerId,
    ) {
        self.view.spoke(from, to);
    }
    fn registry(&self, root: &str, workers: &[WorkerSummary]) {
        self.view.registry(root, workers);
        if let Some(window) = thread_owner(root) {
            // A child finishing may release a root's held notification; defer to avoid
            // re-entering the supervisor while it publishes the registry.
            let window = window.downgrade();
            let root = root.to_owned();
            let active: Vec<String> = workers
                .iter()
                .filter(|w| w.state.is_active())
                .map(|w| w.worker_id.to_string())
                .collect();
            glib::idle_add_local_once(move || {
                if let Some(window) = window.upgrade() {
                    window
                        .imp()
                        .apply_child_ask(&root, ChildAskChange::Active(active));
                    window.imp().refresh_sidebar();
                    window.imp().release_held_finish(&root);
                }
            });
        }
    }
}

/// What a delegated sub-agent's event does to the root thread's wait for the user.
enum ChildAskChange {
    /// An approval, question or form the sub-agent waits on (`question`: not an approval).
    Asked {
        worker: String,
        request: Option<String>,
        question: bool,
    },
    /// An answer, or a withdrawal. `request` names which, when the event does.
    Resolved {
        worker: String,
        request: Option<String>,
    },
    /// The sub-agent's turn or process ended.
    Ended { worker: String },
    /// The sub-agents still active, from the registry: any other asks are stale.
    Active(Vec<String>),
}

impl ChildAskChange {
    fn of(scope: &Scope, envelope: &agent_core::event::Envelope) -> Option<Self> {
        let worker = scope.worker.to_string();
        let request = envelope.request.clone();
        match &envelope.event {
            ev if is_interruption(ev) => Some(Self::Asked {
                worker,
                request,
                question: matches!(
                    ev,
                    Event::QuestionRequested { .. } | Event::FormRequested { .. }
                ),
            }),
            Event::ApprovalResolved { .. }
            | Event::QuestionResolved { .. }
            | Event::FormResolved { .. } => Some(Self::Resolved { worker, request }),
            Event::ApprovalExpired | Event::TurnCompleted { .. } | Event::SessionExited { .. } => {
                Some(Self::Ended { worker })
            }
            _ => None,
        }
    }
}

fn scope_matches_slot(slot: &SessionSlot, scope: &Scope) -> bool {
    // The supervisor owns worker→root membership; the view cannot nominate another open root.
    slot.thread.as_deref().is_some_and(|thread| {
        crate::delegation::supervisor()
            .is_some_and(|s| s.scope_belongs_to_thread(scope, thread) && s.scope_is_current(scope))
    })
}

/// The session and process generation of `worker`, one of this thread's, while its process is up.
pub(super) fn running_worker(
    slot: &SessionSlot,
    worker: &agent_core::delegation::WorkerId,
) -> Option<(Rc<ChatSession>, agent_core::delegation::ProcessGeneration)> {
    let supervisor = crate::delegation::supervisor()?;
    let scope = supervisor.worker_scope(slot.thread.as_deref()?, worker)?;
    let session = supervisor.child_session(worker)?;
    session
        .status()
        .alive
        .then_some((session, scope.generation))
}

pub(super) fn worker_action(slot: &SessionSlot, action: WorkerAction) -> bool {
    let scope = match &action {
        WorkerAction::Send { scope, .. }
        | WorkerAction::Cancel { scope }
        | WorkerAction::Close { scope }
        | WorkerAction::Approve { scope, .. }
        | WorkerAction::Answer { scope, .. }
        | WorkerAction::Form { scope, .. } => scope,
    };
    if !scope_matches_slot(slot, scope) {
        return false;
    }
    let Some(supervisor) = crate::delegation::supervisor() else {
        return false;
    };
    match action {
        WorkerAction::Send { scope, text } => supervisor.submit_human(&scope.worker, &text),
        WorkerAction::Cancel { scope } => supervisor.cancel_human(&scope),
        WorkerAction::Close { scope } => supervisor.close_human(&scope),
        WorkerAction::Approve {
            scope,
            request,
            decision,
            custom_rule,
        } => {
            let Some(session) = supervisor.checked_child_session(&scope) else {
                return false;
            };
            session.respond_approval_with_rule(&request, decision, custom_rule);
        }
        WorkerAction::Answer {
            scope,
            request,
            answers,
            annotations,
        } => {
            let Some(session) = supervisor.checked_child_session(&scope) else {
                return false;
            };
            session.answer_questions(&request, answers, annotations);
        }
        WorkerAction::Form {
            scope,
            request,
            action,
            content,
        } => {
            let Some(session) = supervisor.checked_child_session(&scope) else {
                return false;
            };
            return session.respond_form(&request, action, content);
        }
    }
    true
}

/// Switches the slot's session to `driver`, on `target`'s profile when one is named (another
/// model server: a new process there, see [`crate::chat::session::ChatSession::switch_to`]).
pub(super) fn switch(
    slot: &SessionSlot,
    driver: Driver,
    model: Option<String>,
    effort: Option<String>,
    target: Option<SwitchTarget>,
) {
    let Some(session) = slot.get() else {
        return;
    };
    let go = move |session: &ChatSession,
                   model: Option<String>,
                   effort: Option<String>,
                   target: Option<SwitchTarget>| match target {
        Some(target) => session.switch_to(driver, target, model, effort),
        None => session.switch(driver, model, effort),
    };
    let Some((supervisor, thread)) = crate::delegation::supervisor().zip(slot.thread.clone())
    else {
        go(&session, model, effort, target);
        session.rebind_start();
        return;
    };
    // The profile the switch names; else the thread's own on its own agent, and another agent's
    // default on a switch.
    let named = target.as_ref().and_then(|t| {
        SharedConfig::default()
            .borrow()
            .profile_by_id(&t.profile)
            .cloned()
    });
    let profile = match (named, super::thread_owner(&thread)) {
        (Some(named), _) => named,
        (None, Some(window)) => window.imp().thread_profile(&thread, driver),
        (None, None) => SharedConfig::default()
            .borrow()
            .agent_profile(driver)
            .cloned()
            .unwrap_or_else(|| crate::config::new_agent_profile(driver)),
    };
    let serial = slot.switch_serial.clone();
    let chosen = serial.get().wrapping_add(1);
    serial.set(chosen);
    let armed = session.continue_after_switch_armed();
    glib::MainContext::default().spawn_local(async move {
        super::resolve_agent(profile.clone()).await;

        let problem = supervisor.agy_root_problem(&profile, driver).await;
        if serial.get() != chosen {
            if let Some(armed) = armed {
                session.forget_continue_after_switch(Some(armed));
            }
            return;
        }
        let outcome = supervisor
            .prepare_root_switch(&thread, &profile, driver, problem.is_none())
            .await;
        if let RootSwitch::Failed(reason) = &outcome {
            tracing::warn!(thread = %thread, agent = ?driver, %reason, "failed to prepare root switch");
            session.note(format!(
                "Could not switch to {}: {reason}",
                driver.info().label
            ));
            if let Some(armed) = armed {
                session.forget_continue_after_switch(Some(armed));
            }
            session.rebind_start();
            return;
        }
        let notice = switch_notice(outcome, problem);
        if serial.get() != chosen {
            if let Some(armed) = armed {
                session.forget_continue_after_switch(Some(armed));
            }
            session.rebind_start();
            return;
        }
        go(&session, model, effort, target);
        if let Some(notice) = notice {
            session.note(notice);
        }
        session.rebind_start();
    });
}

pub(super) fn stop_target(stop: ChildStop) -> super::super::closing::StopTarget {
    super::super::closing::StopTarget {
        agent: stop.agent,
        title: stop.title,
        watch: stop.watch,
    }
}

impl AgentTerminalWindow {
    /// Applies a delegated sub-agent's wait for the user to its root thread: the row's approval
    /// badge, the desktop notification and the unread mark a thread's own approval gets, and
    /// their withdrawal once nothing is left to answer.
    fn apply_child_ask(&self, thread: &str, change: ChildAskChange) {
        let in_view = self.selected_row_key() == Some(RowKey::Thread(thread.to_owned()));
        let focused = self.obj().is_active();
        let mut notify: Option<(adw::TabPage, bool)> = None;
        let withdraw;
        {
            let mut tabs = self.tabs.borrow_mut();
            let Some(tab) = tabs
                .iter_mut()
                .find(|t| t.chat.as_ref().is_some_and(|c| c.thread == thread))
            else {
                return;
            };
            let page = tab.page.clone();
            let Some(chat) = tab.chat.as_mut() else {
                return;
            };
            let before = chat.child_asks.clone();
            match change {
                ChildAskChange::Asked {
                    worker,
                    request,
                    question,
                } => {
                    chat.child_asks.requested(&worker, request.as_deref());
                    let r = react(Attention::Asked, in_view, focused, false);
                    chat.unread |= r.unread;
                    if r.notify {
                        notify = Some((page, question));
                    }
                }
                ChildAskChange::Resolved { worker, request } => {
                    chat.child_asks.resolved(&worker, request.as_deref());
                }
                ChildAskChange::Ended { worker } => chat.child_asks.worker_ended(&worker),
                ChildAskChange::Active(active) => {
                    let active: Vec<&str> = active.iter().map(String::as_str).collect();
                    chat.child_asks.retain_workers(&active);
                }
            }
            if notify.is_none() && chat.child_asks == before {
                return;
            }
            withdraw = !chat.waiting_on_user();
        }
        if withdraw {
            self.withdraw_approval_notice(thread);
        }
        if let Some((page, question)) = notify {
            let heading = if question {
                "A thread has a question"
            } else {
                "A thread needs approval"
            };
            self.notify_thread(&page, &approval_notification_id(thread), heading);
            self.bump_thread_attention_toast(&page, thread, question);
        }
        self.refresh_sidebar();
    }

    pub(in crate::window::imp) fn start_transferred_threads(&self) {
        let pages: Vec<_> = self
            .tabs
            .borrow()
            .iter()
            .filter(|tab| tab.chat.as_ref().is_some_and(|chat| chat.view.is_none()))
            .map(|tab| tab.page.clone())
            .collect();
        for page in pages {
            self.ensure_built(&page);
        }
        self.start_pending_sessions();
    }

    pub(in crate::window::imp) fn resume_transferred_thread(
        &self,
        thread: &str,
        slot: &Rc<SessionSlot>,
    ) {
        let Some(session) = slot.get() else {
            return;
        };
        let driver = slot.driver();
        let profile = self.thread_profile(thread, driver);
        let thread = thread.to_owned();
        let serial = slot.switch_serial.clone();
        let chosen = serial.get();
        glib::MainContext::default().spawn_local(async move {
            let (prepared, notice) = match crate::delegation::supervisor() {
                Some(supervisor) => {
                    let problem = supervisor.agy_root_problem(&profile, driver).await;
                    let outcome = supervisor
                        .root_transfer_resume(&thread, &profile, driver, problem.is_none())
                        .await;
                    if let RootSwitch::Failed(reason) = &outcome {
                        tracing::warn!(thread = %thread, agent = ?driver, %reason, "failed to resume transferred root");
                    }
                    (outcome.is_ready(), switch_notice(outcome, problem))
                }
                None => (true, None),
            };
            // Closing, Stop or a newer transfer invalidates this continuation.
            if prepared && serial.get() == chosen && thread_owner(&thread).is_some() {
                if let Some(notice) = notice {
                    session.note(notice);
                }
                session.rebind_start();
            }
        });
    }

    pub(super) fn attach_worker_view(&self, thread: &str, slot: &Rc<SessionSlot>, view: &ChatView) {
        if cfg!(test) && crate::delegation::supervisor().is_none() {
            return;
        }
        let thread = thread.to_owned();
        let weak_slot = Rc::downgrade(slot);
        let weak_view = view.downgrade();
        glib::MainContext::default().spawn_local(async move {
            let Some(supervisor) = crate::delegation::ready().await else {
                return;
            };
            let (Some(slot), Some(view)) = (weak_slot.upgrade(), weak_view.upgrade()) else {
                return;
            };
            let subscriber: Rc<dyn WorkerSubscriber> = Rc::new(ThreadWorkerSubscriber {
                slot: Rc::downgrade(&slot),
                view: view.delegation_subscriber(&thread),
            });
            *slot.worker_subscriber.borrow_mut() = Some(subscriber.clone());
            supervisor.subscribe(&thread, Rc::downgrade(&subscriber));
        });
    }

    pub(super) fn start_delegation(&self) {
        // Construction tests never bind sockets or inspect the user's agent configuration.
        if cfg!(test) {
            return;
        }
        let command = match std::env::current_exe() {
            Ok(command) if command.is_absolute() => command,
            _ => {
                warn!("Delegation unavailable: cannot locate this executable");
                return;
            }
        };
        let config = self.config.clone();
        let profiles = config.clone();
        let tags_config = config.clone();
        let probe_config = config.clone();
        let sandbox_config = config.clone();
        let weak = self.obj().downgrade();
        // usage.json for tools outside the app; once per process.
        crate::usage_file::install();
        let tags_cache = Rc::new(crate::model_tags_file::TagsCache::default());
        let catalog = crate::delegation::services::CatalogServices {
            models: Rc::new(|driver, profile| {
                let availability = AgentAvailability::shared();
                let source = crate::model_catalog::ServerSource::of(profile, driver);
                crate::model_catalog::only_ready(
                    crate::model_catalog::ModelCatalog::shared().models_for(driver, source.as_ref()),
                    |d| availability.is_ready(d),
                )
            }),
            usage: Rc::new(|driver| {
                Some(crate::account_status::AccountStatus::shared().snapshot(driver))
            }),
            tags: Rc::new(move || -> crate::delegation::seam::LocalFuture<crate::model_tags_file::TagsState> {
                let (cache, files) = {
                    let config = tags_config.borrow();
                    (
                        tags_cache.clone(),
                        (config.model_tags_file(), config.user_model_tags_file()),
                    )
                };
                std::boxed::Box::pin(async move { cache.current(files.0, files.1).await })
            }),
            refresh_usage: Rc::new(move |wait: std::time::Duration| -> crate::delegation::seam::LocalFuture<()> {
                // The Local servers' headroom probes start first and run beside the agents'.
                let probes = crate::local_headroom::configured(probe_config.borrow().local_servers());
                std::boxed::Box::pin(async move {
                    let started = std::time::Instant::now();
                    let floor = crate::delegation::services::USAGE_REFRESH_FLOOR;
                    let headroom = crate::local_headroom::LocalHeadroom::shared();
                    headroom.refresh_older_than(&probes, floor, crate::freshness::now_epoch());
                    // The targets of the window's last availability scan: only agents that are
                    // ready, in the environment their threads get.
                    let targets = crate::model_catalog::ModelCatalog::shared().last_targets();
                    crate::account_status::AccountStatus::shared()
                        .refresh_and_wait(&targets, floor, crate::freshness::now_epoch(), wait)
                        .await;
                    headroom
                        .refresh_and_wait(
                            &probes,
                            floor,
                            crate::freshness::now_epoch(),
                            wait.saturating_sub(started.elapsed()),
                        )
                        .await;
                })
            }),
            local_usage: Rc::new(|profile, now| {
                crate::local_headroom::LocalHeadroom::shared().usage_of(profile, now)
            }),
        };
        crate::delegation::start(crate::delegation::AppServices {
            handle: app_handle(),
            store_path: STORE_PATH.with(|p| p.borrow().clone()),
            app_pid: std::process::id(),
            bridge_command: command,
            profiles: Rc::new(move || profiles.borrow().profiles.clone()),
            resolve: Rc::new(move |profile| {
                let driver = profile_driver(profile)?;
                if profile.disabled || !AgentAvailability::shared().is_ready(driver) {
                    return None;
                }
                // Each Local server is its own profile: it delegates only when that profile
                // itself opted in and its own server lists a chat model.
                if driver == Driver::Local
                    && (!profile.available_for_delegation
                        || !AgentAvailability::shared().server_ready(&profile.id))
                {
                    return None;
                }
                let resolved = cached_agent(profile)?;
                if resolved.env_failed {
                    return None;
                }
                // A worker whose model provider refuses it is unavailable, never started on its
                // vendor's models instead.
                let (extra_args, env) = match profile_launch(
                    profile,
                    driver,
                    resolved.env,
                    &config.borrow().clear_env,
                ) {
                    Ok(launch) => launch,
                    Err(why) => {
                        warn!(profile = %profile.name, %why, "a worker's model provider refused it");
                        return None;
                    }
                };
                let source = own_source(profile, driver);
                let local_context = if driver == Driver::Local {
                    match config.borrow().local_defaults.launch(&profile.local) {
                        Ok(context) => Some(context),
                        Err(why) => {
                            warn!(profile = %profile.name, %why, "a Local worker's settings are invalid");
                            return None;
                        }
                    }
                } else {
                    None
                };
                Some(ResolvedChild {
                    local_context,
                    program: resolved.program?,
                    extra_args,
                    env,
                    // On a model server a worker naming no model gets the server's first chat
                    // model, as a thread does; on the vendor, the profile's own as before.
                    default_model: match source {
                        Some(_) => start_model(profile, driver),
                        None => profile.default_model.clone(),
                    },
                    default_effort: profile.default_effort.clone(),
                    source,
                    free: crate::config::profile_is_free(profile, driver),
                })
            }),
            // A worker's metered turn is spending as a thread's is: its root's window, or any
            // open one, checks the warnings.
            committed: Rc::new({
                let weak = weak.clone();
                move |event| {
                    if super::super::spending::moves_real_money(event) {
                        super::super::spending::check_spending_budget_on(weak.upgrade());
                    }
                }
            }),
            // Every window lists the root, so each reads its threads again. It only shows a
            // count: nothing is sent to the root or shown in its thread.
            reports_changed: Rc::new(|| {
                for window in every_window() {
                    window.imp().reload_summaries();
                }
            }),
            sandboxed_commands: Rc::new({
                let config = sandbox_config;
                move || config.borrow().worker_sandboxed_commands
            }),
            make_adapter: Rc::new(make_adapter),
            tab_open_in: Rc::new(tab_open_in),
            report: Rc::new(move |text| {
                warn!(message = %agent_core::redact::redact(text), "Delegation");
                if let Some(obj) = weak.upgrade() {
                    obj.imp().show_toast(text);
                }
            }),
            catalog,
        });
    }
}
