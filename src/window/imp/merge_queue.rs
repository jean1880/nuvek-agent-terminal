use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

use adw::prelude::*;
use adw::subclass::prelude::*;
use agent_core::redact::redact;
use agent_kit::merge_queue::{
    check_settings, join, recover, Ask, Reply, Resolver, RunEnd, Runner, Sandbox,
};
use agent_kit::store::{MergeEntry, MergeQueue, MergeQueueSettings, Store};
use gtk4::glib;
use tracing::{info, warn};

use super::merge::Seen;
use super::schedules::first_window;
use super::threads::{off_main, store_job, store_writer, write_job};
use super::{present_message_over, AgentTerminalWindow};
use crate::window::diff_panel::SectionMergeAsk;
use crate::window::merge_queue_model::{
    agent_was_asked, entry_details, entry_words, listed, project_label, project_name, queue_words,
    resolver_choices, resolver_note, sandbox_missing, Activity, QueueForm, COMMAND_NOTE,
    MAX_MINUTES, RESOLVER_GONE, SANDBOX_NOTE,
};

const WINDOW_WAIT_SECS: u32 = 2;
const REFRESH_SECS: u32 = 1;
const STOP_POLL: Duration = Duration::from_millis(200);
const OUTPUT_HEIGHT: i32 = 220;
const CANNOT_ADD: &str = "Can't Add to Merge Queue";
const CANNOT_CHANGE: &str = "Could Not Change the Merge Queue";
const NO_STORE: &str = "Threads are not being saved in this run, so the queue has nowhere to keep \
                        its progress.";
const NO_ANSWER: &str = "The thread store did not answer";

/// A queue's run in this process, or how its last one ended.
struct Run {
    activity: Activity,
    cancel: Arc<AtomicBool>,
    again: bool,
}

impl Run {
    /// Returns a run that is over, or never began.
    fn over(activity: Activity) -> Self {
        Self {
            activity,
            cancel: Arc::new(AtomicBool::new(false)),
            again: false,
        }
    }
}

type Window = super::super::AgentTerminalWindow;

/// A finished branch on its way into a queue, with the thread it was queued from.
#[derive(Debug, Clone)]
struct Candidate {
    branch: String,
    repo: PathBuf,
    worktree: PathBuf,
    thread: Option<String>,
}

/// A queue as the list shows it.
type Shown = (MergeQueue, Vec<MergeEntry>, Activity);

/// What the store holds, and the mark it had then.
struct Held {
    mark: String,
    queues: Vec<(MergeQueue, Vec<MergeEntry>)>,
}

thread_local! {
    static RUNS: RefCell<HashMap<String, Run>> = RefCell::new(HashMap::new());
    static STOPPED: RefCell<BTreeSet<String>> = const { RefCell::new(BTreeSet::new()) };
    static CONTINUED: Cell<bool> = const { Cell::new(false) };
    static UNREAD: RefCell<Option<String>> = const { RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    static TEST_SANDBOX: RefCell<Option<Result<Sandbox, String>>> = const { RefCell::new(None) };
}

/// Returns the sandbox the tests run in, or why there is none and how to get it.
fn sandbox() -> Result<Sandbox, String> {
    #[cfg(test)]
    if let Some(chosen) = TEST_SANDBOX.with(|s| s.borrow().clone()) {
        return chosen.map_err(|why| sandbox_missing(&why));
    }
    Sandbox::find().map_err(|why| sandbox_missing(&why))
}

/// Returns what a queue does, or why it was not continued at the start though branches wait in it.
fn activity(queue: &str, entries: &[MergeEntry]) -> Activity {
    let run = RUNS.with(|runs| runs.borrow().get(queue).map(|run| run.activity.clone()));
    let waits = || entries.iter().any(|entry| !entry.state.is_final());
    run.unwrap_or_else(|| {
        UNREAD
            .with(|why| why.borrow().clone())
            .filter(|_| waits())
            .map_or(Activity::Idle, Activity::Failed)
    })
}

/// Returns the window while it is open: GTK takes a closed one from its application.
fn open(window: &glib::WeakRef<Window>) -> Option<Window> {
    window.upgrade().filter(|w| w.application().is_some())
}

/// Returns the window while it is open, or else another one of the app's.
fn open_or_other(window: &glib::WeakRef<Window>) -> Option<Window> {
    open(window).or_else(any_window)
}

fn any_window() -> Option<Window> {
    let app = gtk4::gio::Application::default().and_downcast::<adw::Application>()?;
    first_window(&app)
}

/// Says what went wrong with something the user asked for, also when its window is gone.
fn tell(window: &glib::WeakRef<Window>, heading: &str, why: &str) {
    let why = redact(why);
    match open_or_other(window) {
        Some(window) => present_message_over(&window, heading, &why),
        None => warn!("{heading}: {why}"),
    }
}

fn say_it_could_not_go_on() {
    if let Some(window) = any_window() {
        window.imp().queue_toast("The merge queue could not go on");
    }
}

/// The app's sub-agents as what resolves a queue's conflicts, asked from the queue's own thread.
struct SubAgents;

impl Resolver for SubAgents {
    fn ask(&self, ask: &Ask, cancel: &AtomicBool) -> Result<Reply, String> {
        let (told, answer) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let (ask, stops) = (ask.clone(), stop.clone());
        glib::idle_add_once(move || {
            glib::spawn_future_local(async move {
                let reply = match crate::delegation::ready().await {
                    Some(agents) => {
                        show_new_thread();
                        agents.resolve_merge(&ask, &stops).await
                    }
                    None => Ok(Reply::NotStarted("Sub-agents cannot run now.".to_owned())),
                };
                let _ = told.send(reply);
            });
        });
        loop {
            match answer.recv_timeout(STOP_POLL) {
                Ok(reply) => return reply,
                Err(RecvTimeoutError::Timeout) => {
                    stop.store(cancel.load(Ordering::Relaxed), Ordering::Relaxed);
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("The app stopped waiting for the agent.".to_owned());
                }
            }
        }
    }

    fn done(&self, worktree: &Path) {
        let worktree = worktree.to_path_buf();
        glib::idle_add_once(move || {
            if let Some(agents) = crate::delegation::supervisor() {
                agents.merge_worktree_read(&worktree);
            }
        });
    }
}

/// Shows the thread of an agent that has just started in the sidebars.
fn show_new_thread() {
    glib::timeout_add_seconds_local_once(REFRESH_SECS, || {
        let app = gtk4::gio::Application::default().and_downcast::<adw::Application>();
        for window in app.iter().flat_map(|app| app.windows()) {
            if let Some(window) = window.downcast_ref::<Window>() {
                window.imp().refresh_sidebar();
            }
        }
    });
}

/// Runs a queue until it is empty, or once more when it is running already.
fn start(queue: &str) {
    let cancel = Arc::new(AtomicBool::new(false));
    let fresh = RUNS.with(|runs| {
        let mut runs = runs.borrow_mut();
        if let Some(run) = runs.get_mut(queue) {
            if matches!(run.activity, Activity::Running | Activity::Stopping) {
                run.again = true;
                return false;
            }
        }
        runs.insert(
            queue.to_owned(),
            Run {
                activity: Activity::Running,
                cancel: cancel.clone(),
                again: false,
            },
        );
        true
    });
    if !fresh {
        return;
    }
    let (Some(writer), Some(root)) = (store_writer(), scratch_root()) else {
        ended(queue, Err(NO_STORE.to_owned()));
        return;
    };
    let sandbox = sandbox();
    let id = queue.to_owned();
    let work = move || {
        let end = catch_unwind(AssertUnwindSafe(|| {
            Runner {
                store: &writer,
                scratch_root: &root,
                sandbox: sandbox?,
                cancel: &cancel,
                on_step: &|_, _| {},
                resolver: Some(&SubAgents),
            }
            .run(&id)
        }))
        .unwrap_or_else(|_| Err("The merge queue failed unexpectedly.".to_owned()));
        glib::idle_add_once(move || ended(&id, end));
    };
    let spawned = std::thread::Builder::new()
        .name("merge-queue".to_owned())
        .spawn(work);
    if let Err(e) = spawned {
        ended(queue, Err(format!("Could not start the merge queue: {e}")));
    }
}

fn scratch_root() -> Option<PathBuf> {
    crate::model_catalog::cache_file(
        std::env::var("XDG_CACHE_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
        "merge-queue",
    )
}

/// Notes how a run ended, and runs the queue again if something joined it meanwhile.
fn ended(queue: &str, end: Result<RunEnd, String>) {
    let again = RUNS.with(|runs| {
        let mut runs = runs.borrow_mut();
        let Some(run) = runs.get_mut(queue) else {
            return false;
        };
        run.activity = match &end {
            Ok(_) => Activity::Idle,
            Err(why) => Activity::Failed(redact(why)),
        };
        std::mem::take(&mut run.again) && end.is_ok()
    });
    match &end {
        Ok(end) => info!(?end, "a merge queue's run ended"),
        Err(why) => {
            warn!("a merge queue could not go on: {}", redact(why));
            say_it_could_not_go_on();
        }
    }
    if again {
        start(queue);
    }
}

/// Stops or starts a queue and stores which, so that it stays so after a restart.
async fn set_stopped(queue: &str, stopped: bool) -> Result<(), String> {
    STOPPED.with(|all| {
        let mut all = all.borrow_mut();
        if stopped {
            all.insert(queue.to_owned());
        } else {
            all.remove(queue);
        }
    });
    if stopped {
        RUNS.with(|runs| {
            let mut runs = runs.borrow_mut();
            let run = runs
                .entry(queue.to_owned())
                .or_insert_with(|| Run::over(Activity::Idle));
            run.again = false;
            if run.activity == Activity::Running {
                run.activity = Activity::Stopping;
                run.cancel.store(true, Ordering::Relaxed);
            } else if matches!(run.activity, Activity::Failed(_)) {
                run.activity = Activity::Idle;
            }
        });
    }
    let id = queue.to_owned();
    written("stop or start a merge queue", move |s| {
        s.set_merge_queue_stopped(&id, stopped)
    })
    .await?;
    if !stopped && !was_stopped(queue) {
        start(queue);
    }
    Ok(())
}

/// Returns whether the user's last word on a queue in this process was Stop.
fn was_stopped(queue: &str) -> bool {
    STOPPED.with(|all| all.borrow().contains(queue))
}

/// Runs a write on the store and waits for it.
async fn written<T: Send + 'static>(
    what: &'static str,
    job: impl FnOnce(&Store) -> agent_kit::store::Result<T> + Send + 'static,
) -> Result<T, String> {
    match write_job(what, job).await {
        Some(done) => done.map_err(|e| e.to_string()),
        None => Err(NO_ANSWER.to_owned()),
    }
}

/// Ends what a crash left of a queue in its repository.
async fn recover_one(queue: MergeQueue) -> Result<(), String> {
    off_main("recovering a merge queue", move || {
        recover(&scratch_root().ok_or(NO_STORE)?, &queue)
    })
    .await
}

/// Reads queues from the store, or says why it cannot.
async fn read_queues(
    read: fn(&Store) -> agent_kit::store::Result<Vec<MergeQueue>>,
) -> Result<Vec<MergeQueue>, String> {
    match store_job(read).await {
        Some(read) => read.map_err(|e| e.to_string()),
        None => Err(NO_ANSWER.to_owned()),
    }
}

/// Recovers every queue, then starts each that has a branch left and was not stopped by the user.
async fn recover_and_start() -> Result<(), String> {
    let mut failed = BTreeSet::new();
    for queue in read_queues(Store::merge_queues).await? {
        let id = queue.id.clone();
        if let Err(why) = recover_one(queue).await {
            let why = redact(&why);
            warn!("Could not recover a merge queue: {why}");
            let run = Run::over(Activity::Failed(why));
            RUNS.with(|runs| {
                runs.borrow_mut().entry(id.clone()).or_insert(run);
            });
            failed.insert(id);
        }
    }
    if !failed.is_empty() {
        say_it_could_not_go_on();
    }
    let left = read_queues(Store::unfinished_merge_queues).await?;
    left.iter()
        .filter(|queue| !failed.contains(&queue.id))
        .for_each(|queue| start(&queue.id));
    Ok(())
}

/// Goes on with the queues, or keeps the reason why it cannot for the list to show.
async fn continue_unfinished() {
    let unread = recover_and_start().await.err().map(|why| {
        let why = redact(&why);
        warn!("Could not read the merge queues to continue: {why}");
        say_it_could_not_go_on();
        format!("The queues could not be read when the app started. {why}")
    });
    UNREAD.with(|kept| *kept.borrow_mut() = unread);
}

/// Continues interrupted queues, once in the life of the process and only after a window has opened the store.
pub(in crate::window) fn continue_after_start(app: &adw::Application) {
    if CONTINUED.with(|flag| flag.replace(true)) {
        return;
    }
    let app = app.downgrade();
    glib::timeout_add_seconds_local(WINDOW_WAIT_SECS, move || {
        let Some(app) = app.upgrade() else {
            return glib::ControlFlow::Break;
        };
        if first_window(&app).is_none() {
            return glib::ControlFlow::Continue;
        }
        glib::spawn_future_local(continue_unfinished());
        glib::ControlFlow::Break
    });
}

/// Returns why a branch is not finished: an agent at work on it, or work that is not committed.
fn unfinished(worktree: &Path, seen: &[Seen], own_busy: bool) -> Result<Option<String>, String> {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let here = canon(worktree);
    let busy = own_busy
        || seen.iter().any(|s| {
            s.busy
                && (canon(&s.dir).starts_with(&here)
                    || s.worktree.as_deref().map(canon).as_ref() == Some(&here))
        });
    if busy {
        return Ok(Some(
            "An agent is working on this branch. Wait for its turn to end, or stop it, first."
                .to_owned(),
        ));
    }
    if worktree.is_dir() && agent_kit::worktree::has_uncommitted(worktree)? {
        return Ok(Some(
            "The worktree has uncommitted or untracked files. Commit or remove them first: the \
             queue merges only what is committed."
                .to_owned(),
        ));
    }
    Ok(None)
}

/// Notes what is open now, and returns the check, for a worker thread, that a branch is finished.
fn finished(
    window: &Window,
    candidate: &Candidate,
) -> impl FnOnce() -> Result<(), String> + Send + 'static {
    let (seen, own_busy) = window
        .imp()
        .seen_for_merge(None, candidate.thread.as_deref());
    let worktree = candidate.worktree.clone();
    move || unfinished(&worktree, &seen, own_busy)?.map_or(Ok(()), Err)
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// Returns a wrapped note for a dialog.
fn note(text: &str, class: &str) -> gtk4::Label {
    let role = if class == "error" {
        gtk4::AccessibleRole::Alert
    } else {
        gtk4::AccessibleRole::Label
    };
    gtk4::Label::builder()
        .label(text)
        .accessible_role(role)
        .wrap(true)
        .wrap_mode(gtk4::pango::WrapMode::WordChar)
        .xalign(0.0)
        .selectable(class == "warning")
        .css_classes([class])
        .build()
}

impl AgentTerminalWindow {
    fn queue_toast(&self, text: &str) {
        self.add_toast(
            adw::Toast::builder()
                .title(text)
                .use_markup(false)
                .button_label("Show Queue")
                .action_name("win.merge-queue")
                .build(),
        );
    }

    /// "Add to Merge Queue" from a worktree thread's menu.
    pub(super) fn queue_thread(&self, thread: &str) {
        let window = self.obj().downgrade();
        let thread = thread.to_owned();
        glib::spawn_future_local(async move {
            let id = thread.clone();
            let attributes = store_job(move |s| s.thread_attributes(&id)).await;
            let Some(window) = open_or_other(&window) else {
                return;
            };
            let Some(info) = attributes.and_then(Result::ok).and_then(|a| a.worktree) else {
                let why = "This thread has no worktree of its own.";
                present_message_over(&window, CANNOT_ADD, why);
                return;
            };
            window.imp().queue_branch(Candidate {
                branch: info.branch,
                repo: info.main_toplevel,
                worktree: info.path,
                thread: Some(thread),
            });
        });
    }

    /// "Queue" in the Changes panel, for the thread's own worktree or a section's.
    pub(super) fn queue_from_panel(&self, panel_root: &gtk4::Box, ask: Option<SectionMergeAsk>) {
        let candidate = match ask {
            Some(ask) => Some(Candidate {
                branch: ask.merge.branch,
                repo: ask.merge.main_toplevel,
                worktree: ask.path,
                thread: None,
            }),
            None => self
                .tab_by_panel(panel_root, |t| t.worktree.clone())
                .flatten()
                .map(|info| Candidate {
                    branch: info.branch,
                    repo: info.main_toplevel,
                    worktree: info.path,
                    thread: None,
                }),
        };
        if let Some(candidate) = candidate {
            self.queue_branch(candidate);
        }
    }

    /// "Add to Merge Queue" from a delegated worker's inspector.
    pub(super) fn queue_worker(&self, worker: &str) {
        let lease = agent_core::delegation::WorkerId::parse(worker)
            .ok()
            .and_then(|id| crate::delegation::supervisor()?.child_lease(&id));
        let Some(lease) = lease else {
            let why = "This sub-agent does not have an isolated worktree branch.";
            present_message_over(&*self.obj(), CANNOT_ADD, why);
            return;
        };
        self.queue_branch(Candidate {
            branch: lease.branch,
            repo: lease.source_repo,
            worktree: lease.worktree,
            thread: None,
        });
    }

    /// Adds a finished branch to its project's queue, which is set up first when there is none.
    fn queue_branch(&self, candidate: Candidate) {
        let window = self.obj().downgrade();
        let finished = finished(&self.obj(), &candidate);
        glib::spawn_future_local(async move {
            let repo = candidate.repo.clone();
            let checked = off_main("checking the branch", move || {
                finished()?;
                let main = agent_kit::worktree::main_toplevel(&repo)?;
                main.canonicalize().map_err(|e| e.to_string())
            })
            .await;
            let queues = store_job(Store::merge_queues).await;
            if let Some(queue) = only_queue(&window, &candidate, checked, queues) {
                add_to(&window, queue, candidate).await;
            }
        });
    }

    /// Asks for a queue's settings and hands the saved queue to `saved`.
    fn open_queue_settings(
        &self,
        repo: PathBuf,
        existing: Option<MergeQueueSettings>,
        saved: impl Fn(&Window, MergeQueue) + 'static,
    ) {
        let form = QueueForm::of(existing.as_ref());
        let dialog = adw::Dialog::builder()
            .title("Merge Queue Settings")
            .content_width(560)
            .content_height(560)
            .build();
        let cancel = gtk4::Button::with_label("Cancel");
        let save = gtk4::Button::builder()
            .label("Save")
            .css_classes(["suggested-action"])
            .build();
        let header = adw::HeaderBar::builder()
            .show_start_title_buttons(false)
            .show_end_title_buttons(false)
            .build();
        header.pack_start(&cancel);
        header.pack_end(&save);

        let collecting = adw::EntryRow::builder()
            .title("Collecting branch")
            .text(&form.collecting)
            .sensitive(existing.is_none())
            .activates_default(true)
            .build();
        let command = adw::EntryRow::builder()
            .title("Test command")
            .text(&form.command)
            .activates_default(true)
            .build();
        let minutes = adw::SpinRow::builder()
            .title("Time limit")
            .subtitle("Minutes the tests of one branch may run")
            .adjustment(&gtk4::Adjustment::new(
                form.minutes as f64,
                1.0,
                MAX_MINUTES as f64,
                1.0,
                10.0,
                0.0,
            ))
            .build();
        let readable = adw::EntryRow::builder()
            .title("Folders the tests may read, separated by “:”")
            .text(&form.readable)
            .activates_default(true)
            .build();
        let offered = self.config.borrow();
        let offered = offered.profiles.iter();
        let offered = offered
            .filter(|p| crate::delegation::can_resolve(p))
            .map(|p| (p.id.clone(), p.name.clone()))
            .collect();
        let (choices, chosen) = resolver_choices(offered, form.resolver.as_deref());
        let names: Vec<&str> = choices.iter().map(|(_, name)| name.as_str()).collect();
        let resolver = adw::ComboRow::builder()
            .title("Resolve conflicts with")
            .model(&gtk4::StringList::new(&names))
            .selected(chosen as u32)
            .build();
        if chosen == 0 && form.resolver.is_some() {
            resolver.set_subtitle(RESOLVER_GONE);
        }

        let error = note("", "error");
        error.set_visible(false);
        error.set_margin_top(6);
        error.set_margin_bottom(6);
        error.set_margin_start(18);
        error.set_margin_end(18);
        let notes = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        if let Err(why) = sandbox() {
            notes.append(&note(&why, "warning"));
        }
        for text in [COMMAND_NOTE, SANDBOX_NOTE] {
            notes.append(&note(text, "dim-label"));
        }

        let branches = adw::PreferencesGroup::builder()
            .title(glib::markup_escape_text(&project_name(&repo)))
            .description(
                "Finished branches are merged one at a time into the collecting branch, each only \
                 after the tests pass. Your default branch and your own checkout are never changed.",
            )
            .build();
        branches.add(&collecting);
        let tests = adw::PreferencesGroup::builder().title("Tests").build();
        tests.add(&command);
        tests.add(&minutes);
        tests.add(&readable);
        let conflicts = adw::PreferencesGroup::builder()
            .title("Conflicts")
            .description(resolver_note())
            .build();
        conflicts.add(&resolver);
        let about = adw::PreferencesGroup::new();
        about.add(&notes);
        let page = adw::PreferencesPage::new();
        for group in [&about, &branches, &tests, &conflicts] {
            page.add(group);
        }
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.add_top_bar(&error);
        toolbar.set_content(Some(&page));
        dialog.set_child(Some(&toolbar));
        dialog.set_default_widget(Some(&save));
        let first = if existing.is_none() {
            &collecting
        } else {
            &command
        };
        dialog.set_focus(Some(first));

        let weak = dialog.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(dialog) = weak.upgrade() {
                dialog.close();
            }
        });
        let saved = Rc::new(saved);
        let window = self.obj().downgrade();
        let weak = dialog.downgrade();
        let closed = Rc::new(Cell::new(false));
        let closes = closed.clone();
        dialog.connect_closed(move |_| closes.set(true));
        save.connect_clicked(move |save| {
            let form = QueueForm {
                collecting: collecting.text().into(),
                command: command.text().into(),
                minutes: minutes.value() as u64,
                readable: readable.text().into(),
                resolver: choices
                    .get(resolver.selected() as usize)
                    .and_then(|(profile, _)| profile.clone()),
            };
            let (saved, window, dialog) = (saved.clone(), window.clone(), weak.clone());
            let closed = closed.clone();
            let (save, error, repo) = (save.clone(), error.clone(), repo.clone());
            save.set_sensitive(false);
            error.set_visible(false);
            glib::spawn_future_local(async move {
                let stored = store_settings(form, repo).await;
                save.set_sensitive(true);
                let shown = dialog.upgrade().filter(|_| !closed.get());
                match (stored, shown) {
                    (Ok(queue), Some(dialog)) => {
                        dialog.close();
                        if let Some(window) = open(&window) {
                            saved(&window, queue);
                        }
                    }
                    (Err(why), Some(_)) => {
                        error.set_text(&redact(&why));
                        error.set_visible(true);
                    }
                    (Err(why), None) => tell(&window, CANNOT_CHANGE, &why),
                    (Ok(_), None) => {}
                }
            });
        });
        dialog.present(Some(&*self.obj()));
    }

    /// Shows every queue with its branches and what became of them.
    pub(super) fn show_merge_queue(&self) {
        let dialog = adw::Dialog::builder()
            .title("Merge Queue")
            .content_width(680)
            .content_height(560)
            .build();
        let add = gtk4::Button::builder()
            .icon_name("at-list-add-symbolic")
            .tooltip_text("New Queue for This Project…")
            .build();
        add.update_property(&[gtk4::accessible::Property::Label(
            "New queue for this project",
        )]);
        let header = adw::HeaderBar::new();
        header.pack_start(&add);
        let list = gtk4::Box::new(gtk4::Orientation::Vertical, 18);
        for set_margin in [
            gtk4::Box::set_margin_top,
            gtk4::Box::set_margin_bottom,
            gtk4::Box::set_margin_start,
            gtk4::Box::set_margin_end,
        ] {
            set_margin(&list, 16);
        }
        let scroller = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .vexpand(true)
            .child(&list)
            .build();
        let empty = adw::StatusPage::builder()
            .icon_name("at-document-open-recent-symbolic")
            .build();
        let stack = gtk4::Stack::new();
        stack.add_named(&empty, Some("empty"));
        stack.add_named(&scroller, Some("list"));
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&stack));
        dialog.set_child(Some(&toolbar));

        let manager = Rc::new(Manager {
            window: self.obj().downgrade(),
            empty,
            stack,
            list,
            scroller,
            shown: RefCell::new(None),
            held: RefCell::new(None),
            open: RefCell::new(BTreeSet::new()),
            reading: Cell::new(false),
        });
        let weak = Rc::downgrade(&manager);
        add.connect_clicked(move |_| {
            if let Some(manager) = weak.upgrade() {
                manager.new_queue();
            }
        });
        let weak = Rc::downgrade(&manager);
        glib::timeout_add_seconds_local(REFRESH_SECS, move || match weak.upgrade() {
            Some(manager) => {
                manager.refresh();
                glib::ControlFlow::Continue
            }
            None => glib::ControlFlow::Break,
        });
        manager.refresh();
        let kept = RefCell::new(Some(manager));
        dialog.connect_closed(move |_| {
            kept.borrow_mut().take();
        });
        dialog.present(Some(&*self.obj()));
    }
}

/// Returns the one queue a checked branch joins at once, or asks for it, or says why there is none.
fn only_queue(
    window: &glib::WeakRef<Window>,
    candidate: &Candidate,
    checked: Result<PathBuf, String>,
    queues: Option<agent_kit::store::Result<Vec<MergeQueue>>>,
) -> Option<MergeQueue> {
    let repo = match checked {
        Ok(repo) => repo,
        Err(why) => {
            tell(window, CANNOT_ADD, &why);
            return None;
        }
    };
    let Some(Ok(all)) = queues else {
        tell(window, CANNOT_ADD, "The thread store could not be read.");
        return None;
    };
    let project = project_label(&repo, all.iter().map(|q| q.settings.repo.as_path()));
    let mut queues: Vec<MergeQueue> = all
        .into_iter()
        .filter(|q| q.settings.repo == repo)
        .collect();
    if queues.len() == 1 {
        return queues.pop();
    }
    let window = open_or_other(window)?;
    if !queues.is_empty() {
        choose_queue(&window, &project, queues, candidate.clone());
        return None;
    }
    let candidate = candidate.clone();
    window
        .imp()
        .open_queue_settings(repo, None, move |window, queue| {
            let (window, candidate) = (window.downgrade(), candidate.clone());
            glib::spawn_future_local(async move { add_to(&window, queue, candidate).await });
        });
    None
}

/// Checks a queue's settings, stores them and returns the queue.
async fn store_settings(form: QueueForm, repo: PathBuf) -> Result<MergeQueue, String> {
    let settings = off_main("checking the merge queue's settings", move || {
        let settings = form.settings(&repo, home().as_deref())?;
        check_settings(&settings)?;
        Ok(settings)
    })
    .await?;
    match write_job("save a merge queue", move |s: &Store| {
        let id = s.save_merge_queue(&settings)?;
        s.merge_queue(&id)
    })
    .await
    {
        Some(Ok(Some(queue))) => Ok(queue),
        Some(Err(e)) => Err(e.to_string()),
        Some(Ok(None)) | None => Err(NO_ANSWER.to_owned()),
    }
}

/// Asks which of a project's queues a branch joins.
fn choose_queue(window: &Window, project: &str, queues: Vec<MergeQueue>, candidate: Candidate) {
    let names: Vec<&str> = queues
        .iter()
        .map(|q| q.settings.collecting.as_str())
        .collect();
    let row = adw::ComboRow::builder()
        .title("Collecting branch")
        .model(&gtk4::StringList::new(&names))
        .build();
    let group = adw::PreferencesGroup::new();
    group.add(&row);
    let dialog = adw::AlertDialog::builder()
        .heading("Add to Which Merge Queue?")
        .body(format!(
            "{project} has {} merge queues. {} is merged into the collecting branch you choose, \
             once the tests pass.",
            queues.len(),
            candidate.branch
        ))
        .extra_child(&group)
        .default_response("add")
        .close_response("cancel")
        .build();
    dialog.add_responses(&[("cancel", "Cancel"), ("add", "Add")]);
    dialog.set_response_appearance("add", adw::ResponseAppearance::Suggested);
    let to = window.downgrade();
    dialog.connect_response(Some("add"), move |_, _| {
        if let Some(queue) = queues.get(row.selected() as usize).cloned() {
            let (to, candidate) = (to.clone(), candidate.clone());
            glib::spawn_future_local(async move { add_to(&to, queue, candidate).await });
        }
    });
    dialog.present(Some(window));
}

/// Puts a branch in a queue if it is finished still, and starts the queue unless the user stopped it.
async fn add_to(window: &glib::WeakRef<Window>, queue: MergeQueue, candidate: Candidate) {
    let Some(finished) = open_or_other(window).map(|w| finished(&w, &candidate)) else {
        return;
    };
    let branch = candidate.branch;
    let writer = store_writer();
    let (to, name) = (queue.clone(), branch.clone());
    let joined = off_main("adding a branch to the merge queue", move || {
        let writer = writer.ok_or(NO_STORE)?;
        finished()?;
        join(&writer, &to, &name)
    })
    .await;
    if let Err(why) = joined {
        tell(window, CANNOT_ADD, &why);
        return;
    }
    let into = &queue.settings.collecting;
    let id = queue.id.clone();
    let now = store_job(move |s| s.merge_queue(&id)).await;
    let Some(Ok(Some(now))) = now else {
        let why = "The branch joined the queue, which could not be read to start it.";
        tell(window, CANNOT_ADD, why);
        return;
    };
    let text = if now.stopped || was_stopped(&queue.id) {
        format!("{branch} waits for {into}: the merge queue is stopped")
    } else {
        start(&queue.id);
        format!("{branch} joined the merge queue for {into}")
    };
    if let Some(window) = open_or_other(window) {
        window.imp().queue_toast(&text);
    }
}

/// The open list of queues.
struct Manager {
    window: glib::WeakRef<Window>,
    empty: adw::StatusPage,
    stack: gtk4::Stack,
    list: gtk4::Box,
    scroller: gtk4::ScrolledWindow,
    shown: RefCell<Option<Vec<Shown>>>,
    held: RefCell<Option<Held>>,
    open: RefCell<BTreeSet<i64>>,
    reading: Cell<bool>,
}

impl Manager {
    /// Reads the queues again if the store holds something new, and redraws the list on a change.
    fn refresh(self: &Rc<Self>) {
        if self.reading.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        let last = self.held.borrow().as_ref().map(|held| held.mark.clone());
        glib::spawn_future_local(async move {
            let read = store_job(move |s| {
                let mark = s.merge_queues_mark()?;
                if last.as_ref() == Some(&mark) {
                    return Ok(None);
                }
                let queues = s
                    .merge_queues()?
                    .into_iter()
                    .map(|queue| {
                        let entries = listed(s.merge_entries(&queue.id)?);
                        Ok((queue, entries))
                    })
                    .collect::<agent_kit::store::Result<Vec<_>>>()?;
                agent_kit::store::Result::Ok(Some(Held { mark, queues }))
            })
            .await;
            let Some(manager) = weak.upgrade() else {
                return;
            };
            manager.reading.set(false);
            manager.show(read.and_then(Result::ok));
        });
    }

    /// Shows what was read: something new, nothing new, or that the store could not be read.
    fn show(self: &Rc<Self>, read: Option<Option<Held>>) {
        let Some(new) = read else {
            self.empty.set_title("Merge Queue Unknown");
            self.empty
                .set_description(Some("The thread store could not be read."));
            self.stack.set_visible_child_name("empty");
            self.shown.take();
            self.held.take();
            return;
        };
        if new.is_some() {
            *self.held.borrow_mut() = new;
        }
        let now: Vec<Shown> = self
            .held
            .borrow()
            .iter()
            .flat_map(|held| &held.queues)
            .map(|(queue, entries)| {
                let doing = activity(&queue.id, entries);
                (queue.clone(), entries.clone(), doing)
            })
            .collect();
        if self.shown.borrow().as_ref() != Some(&now) {
            self.draw(&now);
            *self.shown.borrow_mut() = Some(now);
        }
    }

    fn draw(self: &Rc<Self>, queues: &[Shown]) {
        let focused = self.focused();
        let scroll = self.scroller.vadjustment();
        let at = scroll.value();
        let old: Vec<gtk4::Widget> =
            std::iter::successors(self.list.first_child(), |w| w.next_sibling()).collect();
        if let Err(why) = sandbox() {
            self.list.append(&note(&why, "warning"));
        }
        let mut refocused = focused.is_none();
        for shown in queues {
            let repos = queues.iter().map(|(q, _, _)| q.settings.repo.as_path());
            let group = self.queue_group(shown, project_label(&shown.0.settings.repo, repos));
            self.list.append(&group);
            let again = focused
                .as_deref()
                .and_then(|name| descendant_named(group.upcast_ref(), name));
            if let Some(widget) = again {
                refocused |= widget.grab_focus();
            }
        }
        for widget in old {
            self.list.remove(&widget);
        }
        if !refocused {
            self.list.child_focus(gtk4::DirectionType::TabForward);
        }
        scroll.set_value(at);
        self.empty.set_title("No Merge Queue");
        self.empty.set_description(Some(
            "Add a finished branch from its thread's menu, or with Queue in the Changes panel. The \
             queue merges each one into a branch you choose, once your tests pass.",
        ));
        let page = if queues.is_empty() { "empty" } else { "list" };
        self.stack.set_visible_child_name(page);
    }

    /// Returns the name of the named widget in the list that holds the keyboard focus.
    fn focused(&self) -> Option<String> {
        let mut at = self.list.root()?.focus()?;
        if !at.is_ancestor(&self.list) {
            return None;
        }
        while !at.widget_name().starts_with("queue-") {
            at = at.parent().filter(|p| *p != self.list)?;
        }
        Some(at.widget_name().into())
    }

    /// Builds a queue's part of the list, under the name of its project.
    fn queue_group(
        self: &Rc<Self>,
        (queue, entries, doing): &Shown,
        name: String,
    ) -> adw::PreferencesGroup {
        let waiting = entries.iter().filter(|e| !e.state.is_final()).count();
        let into = &queue.settings.collecting;
        let busy = matches!(doing, Activity::Running | Activity::Stopping);
        let failed = matches!(doing, Activity::Failed(_)) && !queue.stopped;
        let button = |label: &str, part: &str, tooltip: &str| {
            let button = gtk4::Button::builder()
                .label(label)
                .name(format!("queue-{}-{part}", queue.id))
                .tooltip_text(tooltip)
                .valign(gtk4::Align::Center)
                .build();
            button.update_property(&[gtk4::accessible::Property::Label(&format!(
                "{} the merge queue of {name} into {into}",
                label.trim_end_matches('…')
            ))]);
            button
        };
        let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        let change = button("Settings…", "settings", "Change the tests and their limits");
        change.update_property(&[gtk4::accessible::Property::Label(&format!(
            "Settings of the merge queue of {name} into {into}"
        ))]);
        let (weak, settings) = (Rc::downgrade(self), queue.settings.clone());
        change.connect_clicked(move |_| {
            if let Some(manager) = weak.upgrade() {
                manager.settings(settings.repo.clone(), Some(settings.clone()));
            }
        });
        buttons.append(&change);
        if queue.stopped && !busy {
            let remove = button("Remove…", "remove", "Forget this queue and its list");
            let (weak, queue, name) = (Rc::downgrade(self), queue.clone(), name.clone());
            remove.connect_clicked(move |_| {
                if let Some(manager) = weak.upgrade() {
                    manager.ask_to_remove(&queue, &name);
                }
            });
            buttons.append(&remove);
        }
        if failed {
            let stop = button("Stop", "stop", "Do not try again, also not after a restart");
            let (shown, id) = (self.shown_in(), queue.id.clone());
            stop.connect_clicked(move |_| shown.act(&id, true));
            buttons.append(&stop);
        }
        let (label, tooltip) = if busy {
            let tooltip = "Stop the tests that run now; their branch keeps its place";
            ("Stop", tooltip)
        } else {
            ("Start", "Merge and test the branches that wait")
        };
        let run = button(label, "run", tooltip);
        let (shown, id) = (self.shown_in(), queue.id.clone());
        run.connect_clicked(move |_| shown.act(&id, busy));
        buttons.append(&run);
        let group = adw::PreferencesGroup::builder()
            .title(glib::markup_escape_text(&format!("{name} → {into}")))
            .description(glib::markup_escape_text(&queue_words(
                queue, waiting, doing,
            )))
            .header_suffix(&buttons)
            .build();
        if entries.is_empty() {
            let none = adw::ActionRow::builder().title("No branch yet").build();
            group.add(&none);
        }
        for entry in entries {
            let removable = entry.state.is_final() || (queue.stopped && !busy);
            let place = format!("the merge queue of {name} into {into}");
            group.add(&self.entry_row(entry, doing, removable.then_some(&place)));
        }
        group
    }

    /// Asks before a stopped queue is removed.
    fn ask_to_remove(self: &Rc<Self>, queue: &MergeQueue, project: &str) {
        let Some(window) = open(&self.window) else {
            return;
        };
        let dialog = adw::AlertDialog::builder()
            .heading("Remove This Merge Queue?")
            .body(format!(
                "The settings and the list of the queue of {project} into {} are forgotten, with \
                 the output of its tests. No branch and no worktree is deleted.",
                queue.settings.collecting
            ))
            .default_response("cancel")
            .close_response("cancel")
            .build();
        dialog.add_responses(&[("cancel", "Cancel"), ("remove", "Remove")]);
        dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
        let (shown, queue) = (self.shown_in(), queue.clone());
        dialog.connect_response(Some("remove"), move |_, _| {
            let (shown, queue) = (shown.clone(), queue.clone());
            glib::spawn_future_local(async move {
                let done = remove_queue(queue).await;
                shown.changed(done);
            });
        });
        dialog.present(Some(&window));
    }

    fn shown_in(self: &Rc<Self>) -> ShownIn {
        ShownIn {
            manager: Rc::downgrade(self),
            window: self.window.clone(),
        }
    }

    /// Builds the button that takes an entry off the list of the queue that `place` names.
    fn remove_button(self: &Rc<Self>, entry: &MergeEntry, place: &str) -> gtk4::Button {
        let button = gtk4::Button::builder()
            .icon_name("at-user-trash-symbolic")
            .name(format!("queue-entry-{}-remove", entry.id))
            .tooltip_text("Take Off the List")
            .css_classes(["flat"])
            .valign(gtk4::Align::Center)
            .build();
        button.update_property(&[gtk4::accessible::Property::Label(&format!(
            "Take {} off the list of {place}",
            entry.branch
        ))]);
        let (shown, id) = (self.shown_in(), entry.id);
        button.connect_clicked(move |_| {
            let shown = shown.clone();
            glib::spawn_future_local(async move {
                let done = written("remove a merge queue's branch", move |s| {
                    s.remove_merge_entry(id)
                });
                shown.changed(done.await);
            });
        });
        button
    }

    /// Builds an entry's row, which opens on the end of its output when it has some and can be taken off the list `from`.
    fn entry_row(
        self: &Rc<Self>,
        entry: &MergeEntry,
        doing: &Activity,
        from: Option<&String>,
    ) -> gtk4::Widget {
        let words = entry_words(entry, doing);
        let details = entry_details(entry);
        if details.is_empty() {
            let row = adw::ActionRow::builder()
                .use_markup(false)
                .title(&entry.branch)
                .subtitle(&words)
                .name(format!("queue-entry-{}", entry.id))
                .build();
            if let Some(place) = from {
                row.add_suffix(&self.remove_button(entry, place));
            }
            return row.upcast();
        }
        let row = adw::ExpanderRow::builder()
            .use_markup(false)
            .title(&entry.branch)
            .subtitle(&words)
            .name(format!("queue-entry-{}", entry.id))
            .expanded(self.open.borrow().contains(&entry.id))
            .build();
        if let Some(place) = from {
            row.add_suffix(&self.remove_button(entry, place));
        }
        let output = gtk4::TextView::builder()
            .editable(false)
            .cursor_visible(false)
            .monospace(true)
            .wrap_mode(gtk4::WrapMode::WordChar)
            .top_margin(8)
            .bottom_margin(8)
            .left_margin(10)
            .right_margin(10)
            .build();
        let by_agent = agent_was_asked(entry);
        let what = if by_agent {
            "What an agent did, and the end of the test output"
        } else {
            "End of the test output"
        };
        output.update_property(&[gtk4::accessible::Property::Label(&format!(
            "{what} of {}",
            entry.branch
        ))]);
        let buffer = output.buffer();
        buffer.set_text(&details);
        buffer.place_cursor(&if by_agent {
            buffer.start_iter()
        } else {
            buffer.end_iter()
        });
        output.connect_map(|view| {
            view.scroll_to_mark(&view.buffer().get_insert(), 0.0, false, 0.0, 0.0);
        });
        let scroller = gtk4::ScrolledWindow::builder()
            .max_content_height(OUTPUT_HEIGHT)
            .propagate_natural_height(true)
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .child(&output)
            .build();
        row.add_row(&scroller);
        let (weak, id) = (Rc::downgrade(self), entry.id);
        row.connect_expanded_notify(move |row| {
            let Some(manager) = weak.upgrade() else {
                return;
            };
            if row.is_expanded() {
                manager.open.borrow_mut().insert(id);
            } else {
                manager.open.borrow_mut().remove(&id);
            }
        });
        row.upcast()
    }

    fn settings(self: &Rc<Self>, repo: PathBuf, existing: Option<MergeQueueSettings>) {
        let Some(window) = open(&self.window) else {
            return;
        };
        let weak = Rc::downgrade(self);
        window
            .imp()
            .open_queue_settings(repo, existing, move |_, _| {
                if let Some(manager) = weak.upgrade() {
                    manager.refresh();
                }
            });
    }

    /// Sets up a queue for the project of the tab on show.
    fn new_queue(self: &Rc<Self>) {
        let Some(window) = open(&self.window) else {
            return;
        };
        let imp = window.imp();
        let dir = imp
            .selected_page()
            .and_then(|page| imp.with_page_tab(&page, |t| t.remote.is_none().then(|| t.repo_dir())))
            .flatten();
        let weak = Rc::downgrade(self);
        let window = self.window.clone();
        glib::spawn_future_local(async move {
            let repo = match dir {
                Some(dir) => {
                    off_main("finding the project", move || {
                        let main = agent_kit::worktree::main_toplevel(Path::new(&dir))?;
                        main.canonicalize().map_err(|e| e.to_string())
                    })
                    .await
                }
                None => Err("Open a thread in the project first.".to_owned()),
            };
            let (Some(window), Some(manager)) = (open(&window), weak.upgrade()) else {
                return;
            };
            match repo {
                Ok(repo) => manager.settings(repo, None),
                Err(why) => {
                    present_message_over(&window, "Can't Set Up a Merge Queue", &redact(&why));
                }
            }
        });
    }
}

/// Where a change made from the list is shown: the list, and the window that outlives it.
#[derive(Clone)]
struct ShownIn {
    manager: Weak<Manager>,
    window: glib::WeakRef<Window>,
}

impl ShownIn {
    /// Stops or starts a queue.
    fn act(&self, queue: &str, stop: bool) {
        let (shown, queue) = (self.clone(), queue.to_owned());
        glib::spawn_future_local(async move {
            let done = set_stopped(&queue, stop).await;
            shown.changed(done);
        });
    }

    /// Says so when a change failed, and redraws the list if it is still open.
    fn changed(&self, done: Result<(), String>) {
        if let Err(why) = done {
            tell(&self.window, CANNOT_CHANGE, &why);
        }
        if let Some(manager) = self.manager.upgrade() {
            manager.refresh();
        }
    }
}

/// Removes a stopped queue, and first what a crash may have left of it in the repository.
async fn remove_queue(queue: MergeQueue) -> Result<(), String> {
    let id = queue.id.clone();
    recover_one(queue).await?;
    let removed = id.clone();
    written("remove a merge queue", move |s| s.remove_merge_queue(&id)).await?;
    STOPPED.with(|all| all.borrow_mut().remove(&removed));
    RUNS.with(|runs| runs.borrow_mut().remove(&removed));
    Ok(())
}

fn descendant_named(root: &gtk4::Widget, name: &str) -> Option<gtk4::Widget> {
    let mut child = root.first_child();
    while let Some(widget) = child {
        if widget.widget_name() == name {
            return Some(widget);
        }
        if let Some(found) = descendant_named(&widget, name) {
            return Some(found);
        }
        child = widget.next_sibling();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{button_labelled, test_app, test_window};
    use super::super::threads::tests::InstalledStore;
    use super::*;
    use crate::testutil::{find_all, label_texts, pump_until, pump_until_dialog_open};
    use agent_kit::store::MergeState;
    use agent_kit::test_support::{git, git_or_skip, init_repo_at};
    use std::os::unix::fs::PermissionsExt;

    const UNCONFINED_BUBBLEWRAP: &str = "#!/bin/sh
dir=/
while [ $# -gt 0 ]; do
    case $1 in
        --chdir) dir=$2; shift 2 ;;
        --) shift; break ;;
        *) shift ;;
    esac
done
cd \"$dir\" && exec \"$@\"
";

    /// A project with two finished branches and the app's store, for one test.
    struct Project {
        _tmp: tempfile::TempDir,
        installed: InstalledStore,
        root: PathBuf,
        main: PathBuf,
    }

    impl Project {
        fn new() -> Option<Self> {
            let in_ci = crate::testutil::in_ci();
            if Sandbox::find().is_err() {
                may_skip("bubblewrap", in_ci);
            }
            if !git_or_skip() {
                may_skip("git", in_ci);
                return None;
            }
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            std::env::set_var("XDG_CACHE_HOME", root.join("cache"));
            let main = root.join("project");
            std::fs::create_dir(&main).unwrap();
            init_repo_at(&main, &[("a.txt", b"a\n")]);
            git(&main, &["branch", "sprint"]);
            for name in ["good", "bad"] {
                let at = root.join(name);
                let at = at.to_str().unwrap();
                git(&main, &["worktree", "add", "-q", "-b", name, at]);
                std::fs::write(root.join(name).join(name), "x\n").unwrap();
                git(&root.join(name), &["add", name]);
                git(&root.join(name), &["commit", "-q", "-m", name]);
            }
            let fake = root.join("bwrap");
            std::fs::write(&fake, UNCONFINED_BUBBLEWRAP).unwrap();
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
            TEST_SANDBOX.with(|s| *s.borrow_mut() = Some(Ok(Sandbox::Bubblewrap(fake))));
            let installed = InstalledStore::at(root.join("threads.db"));
            Some(Self {
                _tmp: tmp,
                installed,
                root,
                main,
            })
        }

        fn queue(&self, command: &str) -> MergeQueue {
            let store = &self.installed.reader;
            let settings = MergeQueueSettings {
                repo: self.main.clone(),
                collecting: "sprint".into(),
                test_command: command.into(),
                timeout_secs: 60,
                readable: Vec::new(),
                resolver: None,
            };
            let id = store.save_merge_queue(&settings).unwrap();
            store.merge_queue(&id).unwrap().unwrap()
        }

        fn candidate(&self, branch: &str) -> Candidate {
            Candidate {
                branch: branch.into(),
                repo: self.main.clone(),
                worktree: self.root.join(branch),
                thread: None,
            }
        }

        fn states(&self, queue: &str) -> Vec<MergeState> {
            let entries = self.installed.reader.merge_entries(queue).unwrap();
            entries.iter().map(|e| e.state).collect()
        }

        fn merges(&self) -> usize {
            git(&self.main, &["rev-list", "--merges", "sprint"])
                .lines()
                .count()
        }
    }

    fn idle(queue: &str) -> bool {
        activity(queue, &[]) == Activity::Idle
    }

    /// Fails in CI, where nothing may be left out, when something the tests need is missing.
    fn may_skip(missing: &str, in_ci: bool) {
        assert!(
            !in_ci,
            "{missing} is not installed here, so no queue was tested"
        );
    }

    #[test]
    fn a_missing_program_fails_the_queue_tests_in_ci_only() {
        may_skip("git", false);
        let failed = catch_unwind(|| may_skip("git", true));
        assert!(failed.is_err());
    }

    /// Keeps the store's writer busy until what it returns is dropped.
    fn hold_writes(project: &Project) -> std::sync::mpsc::Sender<()> {
        let (held, free) = std::sync::mpsc::channel::<()>();
        let _ = project.installed.writer.call_result("hold", move |_| {
            let _ = free.recv();
            Ok(())
        });
        held
    }

    #[test]
    fn a_branch_with_work_going_on_or_not_committed_is_not_finished() {
        let Some(project) = Project::new() else {
            return;
        };
        let worktree = project.root.join("good");
        let seen = |dir: &str, busy| Seen {
            title: "Other".into(),
            dir: project.root.join(dir),
            worktree: None,
            busy,
            own_child: false,
        };
        assert_eq!(unfinished(&worktree, &[], false), Ok(None));
        let others = [seen("good", false), seen("bad", true)];
        assert_eq!(unfinished(&worktree, &others, false), Ok(None));
        for (seen, own) in [(vec![seen("good", true)], false), (Vec::new(), true)] {
            let why = unfinished(&worktree, &seen, own).unwrap().unwrap();
            assert!(why.contains("is working"), "{why}");
        }
        std::fs::write(worktree.join("new"), "").unwrap();
        let why = unfinished(&worktree, &[], false).unwrap().unwrap();
        assert!(why.contains("uncommitted"), "{why}");
        let gone = unfinished(&project.root.join("gone"), &[], false);
        assert_eq!(gone, Ok(None), "a branch may outlive its worktree");
    }

    #[test]
    #[ignore = "needs a display; run through make test-one"]
    fn a_queue_is_set_up_in_its_dialog_and_lists_what_became_of_each_branch() {
        crate::testutil::gtk_init().expect("GTK");
        let Some(project) = Project::new() else {
            return;
        };
        let app = test_app("org.test.MergeQueue", true);
        let ctx = glib::MainContext::default();
        let window = test_window(&app, &ctx);
        window.present();
        let imp = window.imp();

        imp.queue_branch(project.candidate("good"));
        assert!(pump_until(&ctx, 10, || window.visible_dialog().is_some()));
        let dialog = window.visible_dialog().unwrap();
        assert!(pump_until_dialog_open(&ctx, &dialog, 10));
        let root = dialog.upcast_ref::<gtk4::Widget>();
        let said = label_texts(root).join("\n");
        for part in [
            "never one read from",
            "network, Git LFS files or submodules",
        ] {
            assert!(said.contains(part), "{part}: {said}");
        }
        let entry = |title: &str| {
            find_all::<adw::EntryRow>(root)
                .into_iter()
                .find(|row| row.title() == title)
                .unwrap()
        };
        let save = button_labelled(root, "Save").unwrap();
        entry("Collecting branch").set_text("main");
        entry("Test command").set_text("echo tested; test ! -e bad");
        save.emit_clicked();
        assert!(pump_until(&ctx, 10, || label_texts(root)
            .iter()
            .any(|t| t.contains("is the default branch"))));
        assert!(project.installed.reader.merge_queues().unwrap().is_empty());
        crate::testutil::settle(&ctx);
        crate::testutil::capture_window(window.upcast_ref(), "merge-queue-settings");

        entry("Collecting branch").set_text("sprint");
        find_all::<adw::SpinRow>(root)[0].set_value(7.0);
        save.emit_clicked();
        let store = &project.installed.reader;
        assert!(pump_until(&ctx, 10, || !store
            .merge_queues()
            .unwrap()
            .is_empty()));
        let queue = store.merge_queues().unwrap().remove(0);
        assert_eq!(queue.settings.timeout_secs, 420);
        assert!(pump_until(&ctx, 20, || project.states(&queue.id)
            == [MergeState::Merged]
            && idle(&queue.id)));

        imp.queue_branch(project.candidate("bad"));
        assert!(pump_until(&ctx, 20, || project.states(&queue.id)
            == [MergeState::Merged, MergeState::TestsFailed]
            && idle(&queue.id)));
        assert_eq!(project.merges(), 1);

        assert!(pump_until(&ctx, 10, || window.visible_dialog().is_none()));
        imp.show_merge_queue();
        assert!(pump_until(&ctx, 10, || window.visible_dialog().is_some()));
        let dialog = window.visible_dialog().unwrap();
        assert!(pump_until_dialog_open(&ctx, &dialog, 10));
        let root = dialog.upcast_ref::<gtk4::Widget>();
        let rows = || find_all::<adw::ExpanderRow>(root);
        assert!(pump_until(&ctx, 10, || rows().len() == 2));
        let shown: Vec<(String, String)> = rows()
            .iter()
            .map(|r| (r.title().into(), r.subtitle().into()))
            .collect();
        assert_eq!(
            shown,
            [
                (
                    "bad".to_owned(),
                    "Set aside: the tests failed (exit code 1)".to_owned()
                ),
                ("good".to_owned(), "Merged".to_owned()),
            ]
        );
        rows()[0].set_expanded(true);
        let output = find_all::<gtk4::TextView>(root).remove(0);
        let buffer = output.buffer();
        let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
        assert_eq!(text, "tested");
        crate::testutil::settle(&ctx);
        crate::testutil::capture_window(window.upcast_ref(), "merge-queue-list");
        assert!(crate::testutil::icon_only_without_label(root).is_empty());

        dialog.force_close();
        window.destroy();
    }

    #[test]
    #[ignore = "needs a display; run through make test-one"]
    fn an_agent_for_conflicts_is_chosen_by_the_user_and_the_list_tells_what_it_did() {
        crate::testutil::gtk_init().expect("GTK");
        let Some(project) = Project::new() else {
            return;
        };
        let app = test_app("org.test.MergeQueueAgent", true);
        let ctx = glib::MainContext::default();
        let window = test_window(&app, &ctx);
        window.present();
        let imp = window.imp();
        for (id, command, offered) in [
            ("helper", "claude", true),
            ("private", "claude", false),
            ("runner", "codex", true),
            ("starter", "agy", true),
            ("homemade", "agent-terminal-local", true),
        ] {
            imp.config
                .borrow_mut()
                .profiles
                .push(crate::config::Profile {
                    id: id.into(),
                    name: id.into(),
                    command: command.into(),
                    available_for_delegation: offered,
                    ..Default::default()
                });
        }
        let queue = project.queue("true");
        let store = &project.installed.reader;
        let settings = || store.merge_queue(&queue.id).unwrap().unwrap().settings;
        imp.open_queue_settings(project.main.clone(), Some(settings()), |_, _| {});
        let dialog = next_dialog(&ctx, &window, None);
        let root = dialog.upcast_ref::<gtk4::Widget>();
        let row = find_all::<adw::ComboRow>(root).remove(0);
        assert_eq!(
            (row.title().as_str(), row.selected()),
            ("Resolve conflicts with", 0)
        );
        let names = row.model().and_downcast::<gtk4::StringList>().unwrap();
        let names: Vec<String> = (0..names.n_items())
            .filter_map(|at| names.string(at).map(Into::into))
            .collect();
        assert_eq!(names[0], "Off");
        for other in ["private", "runner", "starter", "homemade"] {
            assert!(!names.contains(&other.to_owned()), "{other}");
        }
        let helper = names.iter().position(|name| name == "helper").unwrap();
        row.set_selected(helper as u32);
        row.grab_focus();
        crate::testutil::settle(&ctx);
        crate::testutil::capture_window(window.upcast_ref(), "merge-queue-agent-setting");
        button_labelled(root, "Save").unwrap().emit_clicked();
        assert!(pump_until(&ctx, 10, || settings().resolver.as_deref()
            == Some("helper")));
        assert!(pump_until(&ctx, 10, || window.visible_dialog().is_none()));

        let writer = &project.installed.writer;
        for branch in ["good", "bad"] {
            join(writer, &queue, branch).unwrap();
        }
        let ids: Vec<i64> = store
            .merge_entries(&queue.id)
            .unwrap()
            .iter()
            .map(|e| e.id)
            .collect();
        store.start_resolution(ids[0], 2).unwrap();
        store
            .refuse_answer(ids[0], "The agent removed a test.", Some("- fn kept()"))
            .unwrap();
        store
            .finish_unmoved(ids[0], MergeState::Conflict, "b", None, "CONFLICT")
            .unwrap();
        store.start_resolution(ids[1], 2).unwrap();
        RUNS.with(|runs| {
            runs.borrow_mut()
                .insert(queue.id.clone(), Run::over(Activity::Running));
        });
        imp.show_merge_queue();
        let dialog = next_dialog(&ctx, &window, None);
        let root = dialog.upcast_ref::<gtk4::Widget>();
        let working = "An agent is resolving it (try 1 of 2)".to_owned();
        assert!(pump_until(&ctx, 10, || label_texts(root).contains(&working)));
        let aside = find_all::<adw::ExpanderRow>(root).remove(0);
        aside.set_expanded(true);
        let buffer = find_all::<gtk4::TextView>(root).remove(0).buffer();
        let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
        for part in ["The agent removed a test.", "- fn kept()", "CONFLICT"] {
            assert!(text.contains(part), "{part}: {text}");
        }
        crate::testutil::settle(&ctx);
        crate::testutil::capture_window(window.upcast_ref(), "merge-queue-agent-resolving");
        RUNS.with(|runs| runs.borrow_mut().remove(&queue.id));
        dialog.force_close();
        window.destroy();
    }

    #[test]
    #[ignore = "needs a display; run through make test-one"]
    fn a_conflict_no_agent_can_take_is_set_aside_and_the_queue_goes_on() {
        crate::testutil::gtk_init().expect("GTK");
        let Some(project) = Project::new() else {
            return;
        };
        let ctx = glib::MainContext::default();
        for (name, text) in [("good", "one\n"), ("bad", "two\n")] {
            let at = project.root.join(name);
            std::fs::write(at.join("a.txt"), text).unwrap();
            git(&at, &["commit", "-q", "-a", "-m", "change"]);
        }
        let store = &project.installed.reader;
        let mut queue = project.queue("true");
        queue.settings.resolver = Some("gone".into());
        store.save_merge_queue(&queue.settings).unwrap();
        for branch in ["good", "bad"] {
            join(&project.installed.writer, &queue, branch).unwrap();
        }
        start(&queue.id);
        assert!(pump_until(&ctx, 60, || project.states(&queue.id)
            == [MergeState::Merged, MergeState::Conflict]
            && idle(&queue.id)));
        let aside = store.merge_entries(&queue.id).unwrap().remove(1);
        assert_eq!(aside.resolution.tries, 0);
        assert!(aside.resolution.note.contains("Sub-agents cannot run now"));

        let app = test_app("org.test.MergeQueueNoAgent", true);
        let window = test_window(&app, &ctx);
        window.present();
        window.imp().show_merge_queue();
        let dialog = next_dialog(&ctx, &window, None);
        let root = dialog.upcast_ref::<gtk4::Widget>();
        let rows = || find_all::<adw::ExpanderRow>(root);
        assert!(pump_until(&ctx, 10, || !rows().is_empty()));
        rows()[0].set_expanded(true);
        let output = find_all::<gtk4::TextView>(root).remove(0);
        let label = "End of the test output of bad";
        assert!(crate::testutil::has_accessible_label(
            output.upcast_ref(),
            label
        ));
        dialog.force_close();
        assert!(pump_until(&ctx, 10, || window.visible_dialog().is_none()));

        window.imp().open_queue_settings(
            project.main.clone(),
            Some(queue.settings.clone()),
            |_, _| {},
        );
        let dialog = next_dialog(&ctx, &window, None);
        let root = dialog.upcast_ref::<gtk4::Widget>();
        let row = find_all::<adw::ComboRow>(root).remove(0);
        assert_eq!(row.selected(), 0);
        assert_eq!(row.subtitle().as_deref(), Some(RESOLVER_GONE));
        crate::testutil::settle(&ctx);
        crate::testutil::capture_window(window.upcast_ref(), "merge-queue-agent-gone");
        button_labelled(root, "Save").unwrap().emit_clicked();
        let stored = || store.merge_queue(&queue.id).unwrap().unwrap().settings;
        assert!(pump_until(&ctx, 10, || stored().resolver.is_none()));
        dialog.force_close();
        window.destroy();
    }

    #[test]
    #[ignore = "needs a display; run through make test-one"]
    fn a_queue_stops_and_starts_from_the_list_and_keeps_its_focus() {
        crate::testutil::gtk_init().expect("GTK");
        let Some(project) = Project::new() else {
            return;
        };
        let app = test_app("org.test.MergeQueueStop", true);
        let ctx = glib::MainContext::default();
        let window = test_window(&app, &ctx);
        window.present();
        let imp = window.imp();
        let go = project.root.join("go");
        let command = format!("until test -e '{}'; do sleep 0.1; done", go.display());
        let queue = project.queue(&command);
        imp.queue_branch(project.candidate("good"));
        assert!(pump_until(&ctx, 20, || project.states(&queue.id)
            == [MergeState::Testing]));

        imp.show_merge_queue();
        assert!(pump_until(&ctx, 10, || window.visible_dialog().is_some()));
        let dialog = window.visible_dialog().unwrap();
        assert!(pump_until_dialog_open(&ctx, &dialog, 10));
        let root = dialog.upcast_ref::<gtk4::Widget>();
        assert!(pump_until(&ctx, 10, || label_texts(root)
            .contains(&"Testing".to_owned())));
        let stop = button_labelled(root, "Stop").unwrap();
        assert!(stop.grab_focus());
        stop.emit_clicked();
        assert!(pump_until(&ctx, 20, || idle(&queue.id)));
        assert!(pump_until(&ctx, 10, || button_labelled(root, "Start")
            .is_some_and(|b| b.is_sensitive())));
        assert_eq!(project.states(&queue.id), [MergeState::Queued]);
        assert!(label_texts(root).contains(&"Stopped, 1 branch left".to_owned()));

        ctx.block_on(continue_unfinished());
        assert!(idle(&queue.id), "a stopped queue stays stopped");

        std::fs::write(&go, "").unwrap();
        let start = button_labelled(root, "Start").unwrap();
        assert!(start.grab_focus());
        start.emit_clicked();
        assert!(pump_until(&ctx, 20, || project.states(&queue.id)
            == [MergeState::Merged]
            && idle(&queue.id)));
        assert!(pump_until(&ctx, 10, || label_texts(root)
            .contains(&"Merged".to_owned())));
        let focus = gtk4::prelude::GtkWindowExt::focus(&window).unwrap();
        assert_eq!(focus.widget_name(), format!("queue-{}-run", queue.id));
        dialog.force_close();
        window.destroy();
    }

    #[test]
    #[ignore = "needs a display; run through make test-one"]
    fn a_queue_goes_on_after_a_restart_and_says_when_bubblewrap_is_missing() {
        crate::testutil::gtk_init().expect("GTK");
        let Some(project) = Project::new() else {
            return;
        };
        let app = test_app("org.test.MergeQueueRestart", true);
        let ctx = glib::MainContext::default();
        let window = test_window(&app, &ctx);
        window.present();
        let queue = project.queue("test -e good");
        let writer = &project.installed.writer;
        join(writer, &queue, "good").unwrap();
        let works = TEST_SANDBOX.with(|s| s.borrow().clone());
        let missing = || Some(Err("bubblewrap is not installed.".to_owned()));
        TEST_SANDBOX.with(|s| *s.borrow_mut() = missing());
        ctx.block_on(continue_unfinished());
        assert!(pump_until(&ctx, 10, || matches!(
            activity(&queue.id, &[]),
            Activity::Failed(_)
        )));
        assert_eq!(project.states(&queue.id), [MergeState::Queued]);

        window.imp().show_merge_queue();
        assert!(pump_until(&ctx, 10, || window.visible_dialog().is_some()));
        let dialog = window.visible_dialog().unwrap();
        let root = dialog.upcast_ref::<gtk4::Widget>();
        assert!(pump_until(&ctx, 10, || {
            let said = label_texts(root).join("\n");
            said.contains("bubblewrap is not installed") && said.contains("sudo apt install")
        }));
        dialog.force_close();

        TEST_SANDBOX.with(|s| *s.borrow_mut() = works);
        RUNS.with(|runs| runs.borrow_mut().clear());
        ctx.block_on(continue_unfinished());
        assert!(pump_until(&ctx, 20, || project.states(&queue.id)
            == [MergeState::Merged]
            && idle(&queue.id)));
        RUNS.with(|runs| runs.borrow_mut().clear());
        ctx.block_on(continue_unfinished());
        assert!(
            RUNS.with(|runs| runs.borrow().is_empty()),
            "nothing is left"
        );
        assert_eq!(project.merges(), 1);
        window.destroy();
    }

    /// Waits for a dialog other than `not` to be open, and returns it.
    fn next_dialog(
        ctx: &glib::MainContext,
        window: &super::super::super::AgentTerminalWindow,
        not: Option<&adw::Dialog>,
    ) -> adw::Dialog {
        assert!(pump_until(ctx, 10, || {
            window.visible_dialog().is_some_and(|d| Some(&d) != not)
        }));
        let dialog = window.visible_dialog().unwrap();
        assert!(pump_until_dialog_open(ctx, &dialog, 10));
        dialog
    }

    #[test]
    #[ignore = "needs a display; run through make test-one"]
    fn settings_that_are_refused_say_so_where_it_shows_and_enter_saves() {
        crate::testutil::gtk_init().expect("GTK");
        let Some(project) = Project::new() else {
            return;
        };
        let app = test_app("org.test.MergeQueueRefused", true);
        let ctx = glib::MainContext::default();
        let window = test_window(&app, &ctx);
        window.present();
        let saved = Rc::new(Cell::new(false));
        let told = saved.clone();
        window
            .imp()
            .open_queue_settings(project.main.clone(), None, move |_, _| told.set(true));
        let dialog = next_dialog(&ctx, &window, None);
        let root = dialog.upcast_ref::<gtk4::Widget>();
        let rows = find_all::<adw::EntryRow>(root);
        for (row, text) in rows.iter().zip(["sprint", "true", "/"]) {
            row.set_text(text);
        }
        let focus = gtk4::prelude::GtkWindowExt::focus(&window).unwrap();
        assert!(focus.is_ancestor(&rows[0]), "the first field has the focus");
        let enter = || {
            assert!(rows[2].grab_focus());
            let field = rows[2].delegate().and_downcast::<gtk4::Text>().unwrap();
            field.emit_activate();
        };
        enter();
        let error = || {
            crate::testutil::find_all_by_class::<gtk4::Label>(root, "error")
                .into_iter()
                .find(|label| label.is_mapped())
        };
        assert!(pump_until(&ctx, 10, || error().is_some()));
        crate::testutil::settle(&ctx);
        let error = error().unwrap();
        assert!(error
            .ancestor(gtk4::ScrolledWindow::static_type())
            .is_none());
        assert!(!error.text().is_empty() && !saved.get());
        crate::testutil::capture_window(window.upcast_ref(), "merge-queue-refused");

        rows[2].set_text("");
        enter();
        assert!(pump_until(&ctx, 10, || saved.get()));
        window.destroy();
    }

    #[test]
    #[ignore = "needs a display; run through make test-one"]
    fn a_branch_of_a_project_with_two_queues_joins_the_one_chosen() {
        crate::testutil::gtk_init().expect("GTK");
        let Some(project) = Project::new() else {
            return;
        };
        let app = test_app("org.test.MergeQueueTwo", true);
        let ctx = glib::MainContext::default();
        let window = test_window(&app, &ctx);
        window.present();
        git(&project.main, &["branch", "other"]);
        let first = project.queue("true");
        let store = &project.installed.reader;
        let settings = MergeQueueSettings {
            collecting: "other".into(),
            ..first.settings.clone()
        };
        let second = store.save_merge_queue(&settings).unwrap();

        let add = || {
            let imp = window.imp();
            imp.queue_branch(project.candidate("good"));
            next_dialog(&ctx, &window, None)
        };
        let dialog = add();
        dialog.force_close();
        assert!(pump_until(&ctx, 10, || window.visible_dialog().is_none()));
        assert!(project.states(&first.id).is_empty() && project.states(&second).is_empty());

        let dialog = add();
        let root = dialog.upcast_ref::<gtk4::Widget>();
        let row = find_all::<adw::ComboRow>(root).remove(0);
        let names = row.model().and_downcast::<gtk4::StringList>().unwrap();
        let at = (0..2).find(|n| names.string(*n).as_deref() == Some("sprint"));
        row.set_selected(at.unwrap());
        button_labelled(root, "Add").unwrap().emit_clicked();
        assert!(pump_until(&ctx, 20, || project.states(&first.id)
            == [MergeState::Merged]
            && idle(&first.id)));
        assert!(project.states(&second).is_empty());
        window.destroy();
    }

    #[test]
    #[ignore = "needs a display; run through make test-one"]
    fn a_queue_that_failed_is_stopped_and_it_and_its_branches_are_removed() {
        crate::testutil::gtk_init().expect("GTK");
        let Some(project) = Project::new() else {
            return;
        };
        let app = test_app("org.test.MergeQueueRemove", true);
        let ctx = glib::MainContext::default();
        let window = test_window(&app, &ctx);
        window.present();
        let queue = project.queue("true");
        let missing = Some(Err("bubblewrap is not installed.".to_owned()));
        TEST_SANDBOX.with(|s| *s.borrow_mut() = missing);
        for branch in ["good", "bad"] {
            join(&project.installed.writer, &queue, branch).unwrap();
        }
        ctx.block_on(continue_unfinished());
        let failed = || matches!(activity(&queue.id, &[]), Activity::Failed(_));
        assert!(pump_until(&ctx, 10, failed));

        window.imp().show_merge_queue();
        let dialog = next_dialog(&ctx, &window, None);
        let root = dialog.upcast_ref::<gtk4::Widget>();
        let bins = || {
            let named = |b: &gtk4::Button| b.widget_name().ends_with("-remove");
            let all = find_all::<gtk4::Button>(root).into_iter().filter(named);
            all.filter(|b| b.label().is_none()).collect::<Vec<_>>()
        };
        assert!(pump_until(&ctx, 10, || button_labelled(root, "Stop").is_some()));
        assert!(button_labelled(root, "Start").is_some());
        assert!(button_labelled(root, "Remove…").is_none() && bins().is_empty());
        button_labelled(root, "Stop").unwrap().emit_clicked();
        assert!(pump_until(&ctx, 10, || button_labelled(root, "Remove…").is_some()));
        assert!(label_texts(root).contains(&"Stopped, 2 branches left".to_owned()));
        assert!(button_labelled(root, "Stop").is_none());
        ctx.block_on(continue_unfinished());
        assert!(idle(&queue.id), "it is not tried again");

        bins()[0].emit_clicked();
        assert!(pump_until(&ctx, 10, || bins().len() == 1));
        assert_eq!(project.states(&queue.id).len(), 1);

        button_labelled(root, "Remove…").unwrap().emit_clicked();
        let asks = next_dialog(&ctx, &window, Some(&dialog));
        let kept = button_labelled(asks.upcast_ref(), "Cancel").unwrap();
        kept.emit_clicked();
        assert!(pump_until(&ctx, 10, || window.visible_dialog().as_ref()
            == Some(&dialog)));
        let store = &project.installed.reader;
        assert_eq!(store.merge_queues().unwrap().len(), 1);
        button_labelled(root, "Remove…").unwrap().emit_clicked();
        let asks = next_dialog(&ctx, &window, Some(&dialog));
        let remove = button_labelled(asks.upcast_ref(), "Remove").unwrap();
        remove.emit_clicked();
        assert!(pump_until(&ctx, 10, || store
            .merge_queues()
            .unwrap()
            .is_empty()));
        assert!(pump_until(&ctx, 10, || label_texts(root)
            .contains(&"No Merge Queue".to_owned())));
        git(&project.main, &["rev-parse", "good", "bad", "sprint"]);
        dialog.force_close();
        window.destroy();
    }

    #[test]
    #[ignore = "needs a display; run through make test-one"]
    fn a_queue_stopped_while_a_branch_joins_stays_stopped() {
        crate::testutil::gtk_init().expect("GTK");
        let Some(project) = Project::new() else {
            return;
        };
        let app = test_app("org.test.MergeQueueJoin", true);
        let ctx = glib::MainContext::default();
        let window = test_window(&app, &ctx);
        let queue = project.queue("true");
        ctx.block_on(set_stopped(&queue.id, true)).unwrap();
        assert!(!queue.stopped, "read before it was stopped");
        let good = project.candidate("good");
        ctx.block_on(add_to(&window.downgrade(), queue.clone(), good));
        assert!(idle(&queue.id));
        assert_eq!(project.states(&queue.id), [MergeState::Queued]);
        window.destroy();
    }

    #[test]
    #[ignore = "needs a display; run through make test-one"]
    fn a_change_that_fails_after_the_list_was_closed_says_so_on_the_window() {
        crate::testutil::gtk_init().expect("GTK");
        let Some(project) = Project::new() else {
            return;
        };
        let app = test_app("org.test.MergeQueueClosed", true);
        let ctx = glib::MainContext::default();
        let window = test_window(&app, &ctx);
        window.present();
        let queue = project.queue("true");
        window.imp().show_merge_queue();
        let dialog = next_dialog(&ctx, &window, None);
        let root = dialog.upcast_ref::<gtk4::Widget>();
        assert!(pump_until(&ctx, 10, || button_labelled(root, "Start").is_some()));
        let store = &project.installed.reader;
        store.set_merge_queue_stopped(&queue.id, true).unwrap();
        store.remove_merge_queue(&queue.id).unwrap();
        let held = hold_writes(&project);
        button_labelled(root, "Start").unwrap().emit_clicked();
        dialog.force_close();
        assert!(pump_until(&ctx, 10, || window.visible_dialog().is_none()));
        drop(held);
        let said = next_dialog(&ctx, &window, None);
        let said = said.downcast::<adw::AlertDialog>().unwrap();
        assert_eq!(said.heading().as_deref(), Some(CANNOT_CHANGE));
        said.force_close();
        window.destroy();
    }

    #[test]
    #[ignore = "needs a display; run through make test-one"]
    fn a_queue_that_could_not_be_recovered_or_read_at_the_start_shows_why() {
        crate::testutil::gtk_init().expect("GTK");
        let Some(project) = Project::new() else {
            return;
        };
        let app = test_app("org.test.MergeQueueUnread", true);
        let ctx = glib::MainContext::default();
        let window = test_window(&app, &ctx);
        window.present();
        let queue = project.queue("true");
        let store = &project.installed.reader;
        join(&project.installed.writer, &queue, "good").unwrap();
        store.set_merge_queue_stopped(&queue.id, true).unwrap();
        let name = format!("agent-terminal-merge-queue-{}", queue.id);
        let in_the_way = project.main.join(".git/worktrees").join(name);
        std::fs::create_dir(&in_the_way).unwrap();
        ctx.block_on(continue_unfinished());

        window.imp().show_merge_queue();
        let dialog = next_dialog(&ctx, &window, None);
        let root = dialog.upcast_ref::<gtk4::Widget>();
        let says = |part: &str| label_texts(root).iter().any(|text| text.contains(part));
        assert!(pump_until(&ctx, 10, || says(
            "Could not go on, 1 branch left"
        )));
        assert!(says("is in the way"));
        crate::testutil::settle(&ctx);
        crate::testutil::capture_window(window.upcast_ref(), "merge-queue-not-recovered");

        std::fs::remove_dir(&in_the_way).unwrap();
        RUNS.with(|runs| runs.borrow_mut().clear());
        store.set_merge_queue_stopped(&queue.id, false).unwrap();
        project.installed.read_from(project.root.join("bwrap/none"));
        ctx.block_on(continue_unfinished());
        project.installed.read_from(project.root.join("threads.db"));
        assert!(pump_until(&ctx, 10, || says(
            "could not be read when the app started"
        )));
        assert_eq!(project.states(&queue.id), [MergeState::Queued]);
        button_labelled(root, "Start").unwrap().emit_clicked();
        assert!(pump_until(&ctx, 20, || project.states(&queue.id)
            == [MergeState::Merged]
            && idle(&queue.id)));
        assert!(pump_until(&ctx, 10, || says("Idle, no branch waits")));
        dialog.force_close();
        window.destroy();
    }

    #[test]
    #[ignore = "needs a display; run through make test-one"]
    fn a_branch_changed_while_its_queue_is_chosen_is_refused() {
        crate::testutil::gtk_init().expect("GTK");
        let Some(project) = Project::new() else {
            return;
        };
        let app = test_app("org.test.MergeQueueChanged", true);
        let ctx = glib::MainContext::default();
        let window = test_window(&app, &ctx);
        window.present();
        git(&project.main, &["branch", "other"]);
        let first = project.queue("true");
        let store = &project.installed.reader;
        let settings = MergeQueueSettings {
            collecting: "other".into(),
            ..first.settings.clone()
        };
        let second = store.save_merge_queue(&settings).unwrap();
        window.imp().queue_branch(project.candidate("good"));
        let dialog = next_dialog(&ctx, &window, None);
        std::fs::write(project.root.join("good/late"), "").unwrap();
        let add = button_labelled(dialog.upcast_ref(), "Add").unwrap();
        add.emit_clicked();
        let refused = next_dialog(&ctx, &window, Some(&dialog));
        let refused = refused.downcast::<adw::AlertDialog>().unwrap();
        assert_eq!(refused.heading().as_deref(), Some(CANNOT_ADD));
        assert!(refused.body().contains("uncommitted"));
        assert!(project.states(&first.id).is_empty() && project.states(&second).is_empty());
        refused.force_close();
        window.destroy();
    }

    #[test]
    #[ignore = "needs a display; run through make test-one"]
    fn a_window_closed_while_a_branch_joins_is_let_go_and_shows_nothing() {
        crate::testutil::gtk_init().expect("GTK");
        let Some(project) = Project::new() else {
            return;
        };
        let app = test_app("org.test.MergeQueueGone", true);
        let ctx = glib::MainContext::default();
        let queue = project.queue("true");
        let gone = MergeQueue {
            id: "gone".into(),
            ..queue.clone()
        };
        for (into, branch, kept) in [(&queue, "good", false), (&gone, "bad", true)] {
            let window = test_window(&app, &ctx);
            window.present();
            let weak = window.downgrade();
            let held = hold_writes(&project);
            let (to, into) = (weak.clone(), into.clone());
            let candidate = project.candidate(branch);
            let over = Rc::new(Cell::new(false));
            let told = over.clone();
            glib::spawn_future_local(async move {
                add_to(&to, into, candidate).await;
                told.set(true);
            });
            crate::testutil::settle(&ctx);
            assert!(window.visible_dialog().is_none() && open(&weak).is_some());
            window.destroy();
            assert!(open_or_other(&weak).is_none());
            let window = kept.then_some(window);
            assert!(
                kept || pump_until(&ctx, 10, || weak.upgrade().is_none()),
                "the wait keeps the window"
            );
            drop(held);
            assert!(pump_until(&ctx, 20, || over.get()));
            let shown = window.and_then(|w| w.visible_dialog());
            let said = shown.map(|dialog| label_texts(dialog.upcast_ref()));
            assert_eq!(said, None);
        }
        assert!(pump_until(&ctx, 20, || project.states(&queue.id)
            == [MergeState::Merged]
            && idle(&queue.id)));
    }

    #[test]
    #[ignore = "needs a display; run through make test-one"]
    fn a_branch_whose_window_closed_is_still_queued_or_refused_on_another() {
        crate::testutil::gtk_init().expect("GTK");
        let Some(project) = Project::new() else {
            return;
        };
        let app = test_app("org.test.MergeQueueOtherWindow", true);
        let ctx = glib::MainContext::default();
        let closed = test_window(&app, &ctx);
        let weak = closed.downgrade();
        closed.destroy();
        let window = test_window(&app, &ctx);
        window.present();
        let queue = project.queue("true");
        let good = project.candidate("good");
        let repo = queue.settings.repo.clone();
        let only = only_queue(&weak, &good, Ok(repo), Some(Ok(vec![queue.clone()])));
        assert_eq!(only.map(|q| q.id), Some(queue.id));
        assert!(window.visible_dialog().is_none());
        let refused = only_queue(&weak, &good, Err("it has uncommitted files".into()), None);
        assert!(refused.is_none());
        let said = next_dialog(&ctx, &window, None);
        let said = said.downcast::<adw::AlertDialog>().unwrap();
        assert!(said.body().contains("uncommitted"));
        said.force_close();
        window.destroy();
    }

    #[test]
    #[ignore = "needs a display; run through make test-one"]
    fn settings_that_could_not_be_saved_after_their_dialog_closed_say_so() {
        crate::testutil::gtk_init().expect("GTK");
        let Some(project) = Project::new() else {
            return;
        };
        let app = test_app("org.test.MergeQueueUnsaved", true);
        let ctx = glib::MainContext::default();
        let window = test_window(&app, &ctx);
        window.present();
        window
            .imp()
            .open_queue_settings(project.main.clone(), None, |_, _| {});
        let dialog = next_dialog(&ctx, &window, None);
        let root = dialog.upcast_ref::<gtk4::Widget>();
        let branch = find_all::<adw::EntryRow>(root)
            .into_iter()
            .find(|row| row.title() == "Collecting branch")
            .unwrap();
        branch.set_text("main");
        button_labelled(root, "Save").unwrap().emit_clicked();
        dialog.force_close();
        let said = next_dialog(&ctx, &window, Some(&dialog));
        let said = said.downcast::<adw::AlertDialog>().unwrap();
        assert_eq!(said.heading().as_deref(), Some(CANNOT_CHANGE));
        said.force_close();
        window.destroy();
    }

    #[test]
    #[ignore = "needs a display; run through make test-one"]
    fn queues_of_projects_with_one_name_are_told_apart() {
        crate::testutil::gtk_init().expect("GTK");
        let Some(project) = Project::new() else {
            return;
        };
        let app = test_app("org.test.MergeQueueNames", true);
        let ctx = glib::MainContext::default();
        let window = test_window(&app, &ctx);
        window.present();
        let first = project.queue("true");
        let store = &project.installed.reader;
        let elsewhere = MergeQueueSettings {
            repo: project.root.join("elsewhere/project"),
            ..first.settings.clone()
        };
        store.save_merge_queue(&elsewhere).unwrap();
        for queue in store.merge_queues().unwrap() {
            let id = store.enqueue_merge(&queue.id, "feat", "aaa").unwrap();
            store
                .finish_unmoved(id, MergeState::Conflict, "bbb", None, "")
                .unwrap();
        }
        window.imp().show_merge_queue();
        let dialog = next_dialog(&ctx, &window, None);
        let root = dialog.upcast_ref::<gtk4::Widget>();
        let named = |label: &str| {
            find_all::<gtk4::Button>(root)
                .iter()
                .any(|b| crate::testutil::has_accessible_label(b.upcast_ref(), label))
        };
        assert!(pump_until(&ctx, 10, || button_labelled(root, "Start").is_some()));
        for repo in [&project.main, &elsewhere.repo] {
            let name = format!("project ({})", repo.display());
            assert!(label_texts(root).contains(&format!("{name} → sprint")));
            let queue = format!("the merge queue of {name} into sprint");
            for label in [
                format!("Start {queue}"),
                format!("Settings of {queue}"),
                format!("Take feat off the list of {queue}"),
            ] {
                assert!(named(&label), "{label}");
            }
        }
        crate::testutil::settle(&ctx);
        crate::testutil::capture_window(window.upcast_ref(), "merge-queue-one-name");
        dialog.force_close();
        assert!(pump_until(&ctx, 10, || window.visible_dialog().is_none()));

        let other = MergeQueueSettings {
            collecting: "other".into(),
            ..first.settings.clone()
        };
        store.save_merge_queue(&other).unwrap();
        window.imp().queue_branch(project.candidate("good"));
        let dialog = next_dialog(&ctx, &window, None);
        let asks = dialog.downcast::<adw::AlertDialog>().unwrap();
        let name = format!("project ({}) has 2 merge queues", project.main.display());
        assert!(asks.body().starts_with(&name), "{}", asks.body());
        asks.force_close();
        window.destroy();
    }

    #[test]
    #[ignore = "needs a display; run through make test-one"]
    fn the_list_keeps_its_place_and_recovers_from_a_store_it_could_not_read() {
        crate::testutil::gtk_init().expect("GTK");
        let Some(project) = Project::new() else {
            return;
        };
        let app = test_app("org.test.MergeQueueList", true);
        let ctx = glib::MainContext::default();
        let window = test_window(&app, &ctx);
        window.present();
        let queue = project.queue("true");
        let store = &project.installed.reader;
        for n in 0..30 {
            let id = store.enqueue_merge(&queue.id, &format!("b{n}"), "aaa");
            store
                .finish_unmoved(id.unwrap(), MergeState::Conflict, "bbb", None, "CONFLICT")
                .unwrap();
        }
        window.imp().show_merge_queue();
        let dialog = next_dialog(&ctx, &window, None);
        let root = dialog.upcast_ref::<gtk4::Widget>();
        let rows = || find_all::<adw::ExpanderRow>(root).len();
        assert!(pump_until(&ctx, 10, || rows() == 30));
        crate::testutil::settle(&ctx);
        let start = button_labelled(root, "Start").unwrap();
        assert!(start.grab_focus());
        crate::testutil::settle(&ctx);
        let scroller = start
            .ancestor(gtk4::ScrolledWindow::static_type())
            .and_downcast::<gtk4::ScrolledWindow>()
            .unwrap();
        scroller.vadjustment().set_value(400.0);
        store.enqueue_merge(&queue.id, "late", "aaa").unwrap();
        assert!(pump_until(&ctx, 10, || label_texts(root).contains(&"late".to_owned())));
        crate::testutil::settle(&ctx);
        assert_eq!(scroller.vadjustment().value(), 400.0);

        let manager = Rc::new(Manager {
            window: window.downgrade(),
            empty: adw::StatusPage::new(),
            stack: gtk4::Stack::new(),
            list: gtk4::Box::new(gtk4::Orientation::Vertical, 0),
            scroller: gtk4::ScrolledWindow::new(),
            shown: RefCell::new(None),
            held: RefCell::new(None),
            open: RefCell::new(BTreeSet::new()),
            reading: Cell::new(false),
        });
        manager.stack.add_named(&manager.empty, Some("empty"));
        manager.stack.add_named(&manager.list, Some("list"));
        manager.show(None);
        assert_eq!(manager.empty.title(), "Merge Queue Unknown");
        manager.show(Some(Some(Held {
            mark: String::new(),
            queues: Vec::new(),
        })));
        assert_eq!(manager.empty.title(), "No Merge Queue");
        dialog.force_close();
        window.destroy();
    }
}
