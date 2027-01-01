use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use adw::prelude::*;
use adw::subclass::prelude::*;
use agent_core::redact::redact;
use agent_kit::merge_queue::{check_settings, join, RunEnd, Runner, Sandbox};
use agent_kit::store::{MergeEntry, MergeQueue, MergeQueueSettings, Store};
use gtk4::glib;
use tracing::{info, warn};

use super::merge::Seen;
use super::schedules::first_window;
use super::threads::{off_main, store_job, store_writer, write_job};
use super::{present_message_over, AgentTerminalWindow};
use crate::window::diff_panel::SectionMergeAsk;
use crate::window::merge_queue_model::{
    entry_words, listed, queue_words, sandbox_missing, Activity, QueueForm, COMMAND_NOTE,
    MAX_MINUTES, SANDBOX_NOTE,
};

const WINDOW_WAIT_SECS: u32 = 2;
const REFRESH_SECS: u32 = 1;
const OUTPUT_HEIGHT: i32 = 220;
const CANNOT_ADD: &str = "Can't Add to Merge Queue";
const NO_STORE: &str = "Threads are not being saved in this run, so the queue has nowhere to keep \
                        its progress.";

/// A queue's run in this process, or how its last one ended.
struct Run {
    activity: Activity,
    cancel: Arc<AtomicBool>,
    again: bool,
}

/// A finished branch on its way into a queue.
#[derive(Debug, Clone)]
struct Candidate {
    branch: String,
    repo: PathBuf,
    worktree: PathBuf,
}

/// A queue as the list shows it.
type Shown = (MergeQueue, Vec<MergeEntry>, Activity);

thread_local! {
    static RUNS: RefCell<HashMap<String, Run>> = RefCell::new(HashMap::new());
    static CONTINUED: Cell<bool> = const { Cell::new(false) };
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

fn activity(queue: &str) -> Activity {
    RUNS.with(|runs| {
        runs.borrow()
            .get(queue)
            .map(|run| run.activity.clone())
            .unwrap_or_default()
    })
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
            let app = gtk4::gio::Application::default().and_downcast::<adw::Application>();
            if let Some(window) = app.as_ref().and_then(first_window) {
                window.imp().queue_toast("The merge queue could not go on");
            }
        }
    }
    if again {
        start(queue);
    }
}

/// Stops or starts a queue and stores which, so that it stays so after a restart.
async fn set_stopped(queue: &str, stopped: bool) -> Result<(), String> {
    if stopped {
        RUNS.with(|runs| {
            if let Some(run) = runs.borrow_mut().get_mut(queue) {
                run.again = false;
                if run.activity == Activity::Running {
                    run.activity = Activity::Stopping;
                    run.cancel.store(true, Ordering::Relaxed);
                }
            }
        });
    }
    let id = queue.to_owned();
    match write_job("stop or start a merge queue", move |s: &Store| {
        s.set_merge_queue_stopped(&id, stopped)
    })
    .await
    {
        Some(Ok(())) => {}
        Some(Err(e)) => return Err(e.to_string()),
        None => return Err("The thread store did not answer".to_owned()),
    }
    if !stopped {
        start(queue);
    }
    Ok(())
}

/// Starts every queue that has a branch left and was not stopped by the user.
async fn continue_unfinished() {
    let left = store_job(Store::unfinished_merge_queues).await;
    match left {
        Some(Ok(queues)) => queues.iter().for_each(|queue| start(&queue.id)),
        Some(Err(e)) => warn!("Could not read the merge queues to continue: {e}"),
        None => warn!("Could not read the merge queues to continue"),
    }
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
        let obj = self.obj().downgrade();
        let thread = thread.to_owned();
        glib::spawn_future_local(async move {
            let id = thread.clone();
            let attributes = store_job(move |s| s.thread_attributes(&id)).await;
            let Some(obj) = obj.upgrade() else { return };
            let Some(info) = attributes.and_then(Result::ok).and_then(|a| a.worktree) else {
                present_message_over(&obj, CANNOT_ADD, "This thread has no worktree of its own.");
                return;
            };
            let (seen, busy) = obj.imp().seen_for_merge(None, Some(&thread));
            obj.imp().queue_branch(
                Candidate {
                    branch: info.branch,
                    repo: info.main_toplevel,
                    worktree: info.path,
                },
                seen,
                busy,
            );
        });
    }

    /// "Queue" in the Changes panel, for the thread's own worktree or a section's.
    pub(super) fn queue_from_panel(&self, panel_root: &gtk4::Box, ask: Option<SectionMergeAsk>) {
        let candidate = match ask {
            Some(ask) => Some(Candidate {
                branch: ask.merge.branch,
                repo: ask.merge.main_toplevel,
                worktree: ask.path,
            }),
            None => self
                .tab_by_panel(panel_root, |t| t.worktree.clone())
                .flatten()
                .map(|info| Candidate {
                    branch: info.branch,
                    repo: info.main_toplevel,
                    worktree: info.path,
                }),
        };
        let Some(candidate) = candidate else { return };
        let (seen, _) = self.seen_for_merge(None, None);
        self.queue_branch(candidate, seen, false);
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
        let (seen, _) = self.seen_for_merge(None, None);
        self.queue_branch(
            Candidate {
                branch: lease.branch,
                repo: lease.source_repo,
                worktree: lease.worktree,
            },
            seen,
            false,
        );
    }

    /// Adds a finished branch to its project's queue, which is set up first when there is none.
    fn queue_branch(&self, candidate: Candidate, seen: Vec<Seen>, own_busy: bool) {
        let obj = self.obj().downgrade();
        glib::spawn_future_local(async move {
            let asked = candidate.clone();
            let checked = off_main("checking the branch", move || {
                if let Some(why) = unfinished(&asked.worktree, &seen, own_busy)? {
                    return Err(why);
                }
                let main = agent_kit::worktree::main_toplevel(&asked.repo)?;
                main.canonicalize().map_err(|e| e.to_string())
            })
            .await;
            let queues = store_job(Store::merge_queues).await;
            let Some(obj) = obj.upgrade() else { return };
            let repo = match checked {
                Ok(repo) => repo,
                Err(why) => {
                    present_message_over(&obj, CANNOT_ADD, &redact(&why));
                    return;
                }
            };
            let Some(Ok(queues)) = queues else {
                present_message_over(&obj, CANNOT_ADD, "The thread store could not be read.");
                return;
            };
            let branch = candidate.branch;
            match queues.into_iter().find(|q| q.settings.repo == repo) {
                Some(queue) => add_to(&obj, queue, branch).await,
                None => obj
                    .imp()
                    .open_queue_settings(repo, None, move |window, queue| {
                        let (window, branch) = (window.clone(), branch.clone());
                        glib::spawn_future_local(async move {
                            add_to(&window, queue, branch).await;
                        });
                    }),
            }
        });
    }

    /// Asks for a queue's settings and hands the saved queue to `saved`.
    fn open_queue_settings(
        &self,
        repo: PathBuf,
        existing: Option<MergeQueueSettings>,
        saved: impl Fn(&super::super::AgentTerminalWindow, MergeQueue) + 'static,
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
            .build();
        let command = adw::EntryRow::builder()
            .title("Test command")
            .text(&form.command)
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
            .build();

        let error = note("", "error");
        error.set_visible(false);
        let notes = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        notes.append(&error);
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
        let about = adw::PreferencesGroup::new();
        about.add(&notes);
        let page = adw::PreferencesPage::new();
        for group in [&about, &branches, &tests] {
            page.add(group);
        }
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&page));
        dialog.set_child(Some(&toolbar));

        let weak = dialog.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(dialog) = weak.upgrade() {
                dialog.close();
            }
        });
        let saved = Rc::new(saved);
        let window = self.obj().downgrade();
        let weak = dialog.downgrade();
        save.connect_clicked(move |save| {
            let form = QueueForm {
                collecting: collecting.text().into(),
                command: command.text().into(),
                minutes: minutes.value() as u64,
                readable: readable.text().into(),
            };
            let (saved, window, dialog) = (saved.clone(), window.clone(), weak.clone());
            let (save, error, repo) = (save.clone(), error.clone(), repo.clone());
            save.set_sensitive(false);
            glib::spawn_future_local(async move {
                let stored = store_settings(form, repo).await;
                save.set_sensitive(true);
                let (Some(window), Some(dialog)) = (window.upgrade(), dialog.upgrade()) else {
                    return;
                };
                match stored {
                    Ok(queue) => {
                        dialog.close();
                        saved(&window, queue);
                    }
                    Err(why) => {
                        error.set_text(&redact(&why));
                        error.set_visible(true);
                    }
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
            .title("No Merge Queue")
            .description(
                "Add a finished branch from its thread's menu, or with Queue in the Changes \
                 panel. The queue merges each one into a branch you choose, once your tests pass.",
            )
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
            shown: RefCell::new(None),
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

fn project_name(repo: &Path) -> String {
    repo.file_name().map_or_else(
        || repo.display().to_string(),
        |n| n.to_string_lossy().into(),
    )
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
        Some(Ok(None)) | None => Err("The thread store did not answer".to_owned()),
    }
}

/// Puts a branch in a queue and starts it, unless the user stopped it.
async fn add_to(window: &super::super::AgentTerminalWindow, queue: MergeQueue, branch: String) {
    let writer = store_writer();
    let (to, name) = (queue.clone(), branch.clone());
    let joined = off_main("adding a branch to the merge queue", move || {
        let writer = writer.ok_or(NO_STORE)?;
        join(&writer, &to, &name)
    })
    .await;
    if let Err(why) = joined {
        present_message_over(window, CANNOT_ADD, &redact(&why));
        return;
    }
    let into = &queue.settings.collecting;
    let text = if queue.stopped {
        format!("{branch} waits for {into}: the merge queue is stopped")
    } else {
        start(&queue.id);
        format!("{branch} joined the merge queue for {into}")
    };
    window.imp().queue_toast(&text);
}

/// The open list of queues.
struct Manager {
    window: glib::WeakRef<super::super::AgentTerminalWindow>,
    empty: adw::StatusPage,
    stack: gtk4::Stack,
    list: gtk4::Box,
    shown: RefCell<Option<Vec<Shown>>>,
    open: RefCell<BTreeSet<i64>>,
    reading: Cell<bool>,
}

impl Manager {
    /// Reads the queues again and redraws the list when something changed.
    fn refresh(self: &Rc<Self>) {
        if self.reading.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let read = store_job(|s| {
                s.merge_queues()?
                    .into_iter()
                    .map(|q| Ok((listed(s.merge_entries(&q.id)?), q)))
                    .collect::<agent_kit::store::Result<Vec<_>>>()
            })
            .await;
            let Some(manager) = weak.upgrade() else {
                return;
            };
            manager.reading.set(false);
            let Some(Ok(read)) = read else {
                manager.empty.set_title("Merge Queue Unknown");
                manager
                    .empty
                    .set_description(Some("The thread store could not be read."));
                manager.stack.set_visible_child_name("empty");
                manager.shown.take();
                return;
            };
            let now: Vec<Shown> = read
                .into_iter()
                .map(|(entries, queue)| {
                    let doing = activity(&queue.id);
                    (queue, entries, doing)
                })
                .collect();
            if manager.shown.borrow().as_ref() != Some(&now) {
                manager.draw(&now);
                *manager.shown.borrow_mut() = Some(now);
            }
        });
    }

    fn draw(self: &Rc<Self>, queues: &[Shown]) {
        let focused = self.focused();
        let old: Vec<gtk4::Widget> =
            std::iter::successors(self.list.first_child(), |w| w.next_sibling()).collect();
        if let Err(why) = sandbox() {
            self.list.append(&note(&why, "warning"));
        }
        for shown in queues {
            let group = self.queue_group(shown);
            self.list.append(&group);
            let again = focused
                .as_deref()
                .and_then(|name| descendant_named(group.upcast_ref(), name));
            if let Some(widget) = again {
                widget.grab_focus();
            }
        }
        for widget in old {
            self.list.remove(&widget);
        }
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

    fn queue_group(self: &Rc<Self>, (queue, entries, doing): &Shown) -> adw::PreferencesGroup {
        let waiting = entries.iter().filter(|e| !e.state.is_final()).count();
        let into = &queue.settings.collecting;
        let name = project_name(&queue.settings.repo);
        let running = matches!(doing, Activity::Running | Activity::Stopping);
        let run = gtk4::Button::builder()
            .label(if running { "Stop" } else { "Start" })
            .name(format!("queue-{}-run", queue.id))
            .valign(gtk4::Align::Center)
            .build();
        run.set_tooltip_text(Some(if running {
            "Stop the tests that run now; their branch keeps its place"
        } else {
            "Merge and test the branches that wait"
        }));
        let (weak, id) = (Rc::downgrade(self), queue.id.clone());
        run.connect_clicked(move |_| act(&weak, &id, running));
        let change = gtk4::Button::builder()
            .label("Settings…")
            .name(format!("queue-{}-settings", queue.id))
            .valign(gtk4::Align::Center)
            .build();
        let (weak, settings) = (Rc::downgrade(self), queue.settings.clone());
        change.connect_clicked(move |_| {
            if let Some(manager) = weak.upgrade() {
                manager.settings(settings.repo.clone(), Some(settings.clone()));
            }
        });
        let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        buttons.append(&change);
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
            group.add(&self.entry_row(entry, doing));
        }
        group
    }

    /// Builds an entry's row, which opens on the end of its output when it has some.
    fn entry_row(self: &Rc<Self>, entry: &MergeEntry, doing: &Activity) -> gtk4::Widget {
        let words = entry_words(entry, doing);
        if entry.output_tail.trim().is_empty() {
            return adw::ActionRow::builder()
                .use_markup(false)
                .title(&entry.branch)
                .subtitle(&words)
                .name(format!("queue-entry-{}", entry.id))
                .build()
                .upcast();
        }
        let row = adw::ExpanderRow::builder()
            .use_markup(false)
            .title(&entry.branch)
            .subtitle(&words)
            .name(format!("queue-entry-{}", entry.id))
            .expanded(self.open.borrow().contains(&entry.id))
            .build();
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
        output.update_property(&[gtk4::accessible::Property::Label(&format!(
            "End of the test output of {}",
            entry.branch
        ))]);
        let buffer = output.buffer();
        buffer.set_text(entry.output_tail.trim_end());
        buffer.place_cursor(&buffer.end_iter());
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
        let Some(window) = self.window.upgrade() else {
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
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let imp = window.imp();
        let dir = imp
            .selected_page()
            .and_then(|page| imp.with_page_tab(&page, |t| t.remote.is_none().then(|| t.repo_dir())))
            .flatten();
        let weak = Rc::downgrade(self);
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
            match (repo, weak.upgrade()) {
                (Ok(repo), Some(manager)) => manager.settings(repo, None),
                (Err(why), Some(_)) => {
                    present_message_over(&window, "Can't Set Up a Merge Queue", &redact(&why));
                }
                (_, None) => {}
            }
        });
    }
}

/// Stops or starts a queue from the list.
fn act(manager: &Weak<Manager>, queue: &str, stop: bool) {
    let (manager, queue) = (manager.clone(), queue.to_owned());
    glib::spawn_future_local(async move {
        let done = set_stopped(&queue, stop).await;
        let Some(manager) = manager.upgrade() else {
            return;
        };
        if let (Err(why), Some(window)) = (done, manager.window.upgrade()) {
            present_message_over(&window, "Could Not Change the Merge Queue", &redact(&why));
        }
        manager.refresh();
    });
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
            if !git_or_skip() {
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
            };
            let id = store.save_merge_queue(&settings).unwrap();
            store.merge_queue(&id).unwrap().unwrap()
        }

        fn candidate(&self, branch: &str) -> Candidate {
            Candidate {
                branch: branch.into(),
                repo: self.main.clone(),
                worktree: self.root.join(branch),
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
        activity(queue) == Activity::Idle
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

        imp.queue_branch(project.candidate("good"), Vec::new(), false);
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

        imp.queue_branch(project.candidate("bad"), Vec::new(), false);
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
        imp.queue_branch(project.candidate("good"), Vec::new(), false);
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
            activity(&queue.id),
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
}
