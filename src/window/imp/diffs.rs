use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use agent_core::event::FolderState;
use agent_kit::filediff::{self, TurnBase};
use gtk4::glib;
use tracing::{info, warn};

use super::threads::{off_main, wait_until};
use crate::chat::{DiffAsk, DiffReply, DiffSource};
use crate::diff_tool::{self, DiffTools, NewSide, OpenRequest};

const BASE_WAIT: Duration = Duration::from_secs(10);

/// The path an "Open in tool" request carries.
fn path_to_open(dir: &str, path: &str) -> String {
    let p = Path::new(path);
    if p.is_absolute() {
        path.to_owned()
    } else {
        let dir = Path::new(dir)
            .canonicalize()
            .or_else(|_| std::env::current_dir().map(|cwd| cwd.join(dir)))
            .unwrap_or_else(|_| PathBuf::from(dir));
        dir.join(p).to_string_lossy().into_owned()
    }
}

/// One turn's baseline, filled in off the main thread.
#[derive(Default)]
struct BaseSlot {
    state: RefCell<BaseState>,
    next: RefCell<Option<Rc<BaseSlot>>>,
    at: Cell<i64>,
    folder: RefCell<Option<FolderState>>,
}

/// One turn, held after it ends.
pub(super) struct TurnMark(Rc<BaseSlot>);

impl TurnMark {
    /// The turn's baseline, once known.
    pub(super) async fn base(&self) -> Option<TurnBase> {
        let slot = self.0.clone();
        wait_until(BASE_WAIT, Duration::from_millis(100), || !slot.pending()).await;
        slot.ready()
    }

    /// When the turn started, in milliseconds.
    pub(super) fn since(&self) -> i64 {
        self.0.at.get()
    }

    /// How the folder stood against its commit when the turn started, once known.
    pub(super) fn folder(&self) -> Option<FolderState> {
        self.0.folder.borrow().clone()
    }

    /// The turn that started after this one, if one has.
    pub(super) fn next(&self) -> Option<TurnMark> {
        self.0.next.borrow().clone().map(TurnMark)
    }
}

#[derive(Default, Clone)]
enum BaseState {
    #[default]
    Pending,
    Ready(TurnBase),
    Unavailable,
}

impl BaseSlot {
    fn ready(&self) -> Option<TurnBase> {
        match &*self.state.borrow() {
            BaseState::Ready(b) => Some(b.clone()),
            _ => None,
        }
    }

    fn pending(&self) -> bool {
        matches!(&*self.state.borrow(), BaseState::Pending)
    }
}

type Toast = Rc<dyn Fn(&str)>;

/// Records one worktree's baseline and answers with its rev, `None` when there is nothing to record.
type BaselineTaker = Rc<
    dyn Fn(
        PathBuf,
    )
        -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<String>, String>>>>,
>;

/// Takes a worktree's tree on a worker thread, holding no ref, a panic answering as an error.
fn off_main_snapshot_taker() -> BaselineTaker {
    Rc::new(|toplevel| {
        Box::pin(off_main("recording a worktree's turn", move || {
            agent_kit::git::take_worktree_snapshot(&toplevel)
        }))
    })
}

/// Takes a worktree's baseline on a worker thread, one found after the session started from the commit it had out then, a panic answering as an error.
fn off_main_taker(me: std::rc::Weak<ThreadDiffs>) -> BaselineTaker {
    Rc::new(move |toplevel| {
        let late = me
            .upgrade()
            .and_then(|d| d.worktree_from(&toplevel))
            .filter(|from| from.late)
            .map(|from| from.since);
        Box::pin(off_main("recording a worktree's state", move || {
            if let Some(since) = late {
                if let Some(commit) = agent_kit::git::worktree_commit_at(&toplevel, since)? {
                    return Ok(Some(commit));
                }
            }
            agent_kit::git::take_worktree_baseline(&toplevel)
        }))
    })
}

/// Milliseconds since the epoch.
pub(super) fn now_ms() -> i64 {
    glib::real_time() / 1000
}

/// From when a worktree's baseline counts, whether it was found only after the session had started, and whether the session made it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WorktreeFrom {
    pub since: i64,
    pub late: bool,
    pub made: bool,
}

const WORKTREE_BASES_AT_ONCE: usize = 4;

/// A snapshot to take of a worktree: its first baseline, or its state at the start or end of the numbered turn.
#[derive(Debug, Clone, PartialEq)]
enum SnapshotJob {
    First(PathBuf),
    TurnStart(PathBuf, u64),
    TurnEnd(PathBuf, u64),
}

/// Jobs waiting for their turn, started at most a bounded number at a time.
#[derive(Debug)]
struct BaselineQueue<T> {
    waiting: VecDeque<T>,
    urgent: VecDeque<T>,
    running: usize,
    limit: usize,
}

impl<T> BaselineQueue<T> {
    /// An empty queue running at most `limit` at once.
    fn new(limit: usize) -> Self {
        Self {
            waiting: VecDeque::new(),
            urgent: VecDeque::new(),
            running: 0,
            limit: limit.max(1),
        }
    }

    /// Queues `job` and returns those that may start now.
    fn push(&mut self, job: T) -> Vec<T> {
        self.waiting.push_back(job);
        self.startable()
    }

    /// Queues `job` ahead of every waiting one and returns those that may start now.
    fn push_urgent(&mut self, job: T) -> Vec<T> {
        self.urgent.push_back(job);
        self.startable()
    }

    /// Marks one baseline finished and returns those that may start now.
    fn finished(&mut self) -> Vec<T> {
        self.running = self.running.saturating_sub(1);
        self.startable()
    }

    /// Takes waiting jobs while there is room, counting them as running.
    fn startable(&mut self) -> Vec<T> {
        let mut start = Vec::new();
        while self.running < self.limit {
            let Some(job) = self.urgent.pop_front().or_else(|| self.waiting.pop_front()) else {
                break;
            };
            self.running += 1;
            start.push(job);
        }
        start
    }
}

/// One turn of a worktree: its tree at the start and at the end.
#[derive(Default, Clone)]
struct TurnRecord {
    start: Rc<BaseSlot>,
    end: Rc<BaseSlot>,
}

/// One worktree's records of the current (or latest) turn and of the one before.
struct TurnSnapshots {
    current: TurnRecord,
    last: Option<TurnRecord>,
}

/// The diff plumbing of one thread.
pub(super) struct ThreadDiffs {
    dir: String,
    key: u64,
    label: String,
    bases: RefCell<HashMap<String, Rc<BaseSlot>>>,
    current: RefCell<Option<Rc<BaseSlot>>>,
    session: RefCell<Option<Rc<BaseSlot>>>,
    session_since: Cell<Option<i64>>,
    worktree_bases: RefCell<HashMap<PathBuf, Rc<BaseSlot>>>,
    worktree_froms: RefCell<HashMap<PathBuf, WorktreeFrom>>,
    made_worktrees: RefCell<HashSet<PathBuf>>,
    worktree_queue: RefCell<BaselineQueue<SnapshotJob>>,
    turn_snapshots: RefCell<HashMap<PathBuf, TurnSnapshots>>,
    turn_epoch: Cell<u64>,
    worktree_taker: RefCell<BaselineTaker>,
    turn_taker: RefCell<BaselineTaker>,
    settle_waiters: RefCell<Vec<tokio::sync::oneshot::Sender<()>>>,
    in_turn: Cell<bool>,
    toast: Toast,
    me: std::rc::Weak<ThreadDiffs>,
    remote: bool,
}

impl ThreadDiffs {
    /// The diffs of a thread whose stored folder is `dir`.
    pub(super) fn new(dir: &str, key: u64, label: &str, toast: Toast) -> Rc<Self> {
        super::ownership::live_since();
        Rc::new_cyclic(|me| Self {
            me: me.clone(),
            dir: dir.to_owned(),
            key,
            label: label.to_owned(),
            bases: RefCell::default(),
            current: RefCell::default(),
            session: RefCell::default(),
            session_since: Cell::new(None),
            worktree_bases: RefCell::default(),
            worktree_froms: RefCell::default(),
            made_worktrees: RefCell::default(),
            worktree_queue: RefCell::new(BaselineQueue::new(WORKTREE_BASES_AT_ONCE)),
            turn_snapshots: RefCell::default(),
            turn_epoch: Cell::new(0),
            worktree_taker: RefCell::new(off_main_taker(me.clone())),
            turn_taker: RefCell::new(off_main_snapshot_taker()),
            settle_waiters: RefCell::default(),
            in_turn: Cell::new(false),
            toast,
            remote: agent_core::remote::is_remote_cwd(dir),
        })
    }

    /// Whether this thread's folder is on another machine.
    #[cfg(test)]
    pub(super) fn is_remote(&self) -> bool {
        self.remote
    }

    /// Returns whether any baseline has been started.
    #[cfg(test)]
    pub(super) fn baselines_started(&self) -> bool {
        self.current.borrow().is_some()
    }

    /// Records the baseline when a turn starts.
    pub(super) fn turn_started(&self, keep_ref: bool) {
        if self.remote {
            return;
        }
        if self.in_turn.replace(true) {
            return;
        }
        let slot = Rc::new(BaseSlot::default());
        slot.at.set(now_ms());
        if let Some(previous) = self.current.replace(Some(slot.clone())) {
            *previous.next.borrow_mut() = Some(slot.clone());
        }
        {
            let mut session = self.session.borrow_mut();
            if session
                .as_ref()
                .is_none_or(|s| !s.pending() && s.ready().is_none())
            {
                *session = Some(slot.clone());
                self.session_since.set(Some(slot.at.get()));
            }
        }
        self.snapshot_worktrees_for_turn();
        let (dir, key, label) = (self.dir.clone(), self.key, self.label.clone());
        glib::MainContext::default().spawn_local(async move {
            let taken = gtk4::gio::spawn_blocking(move || {
                filediff::take_turn_start(Path::new(&dir), key, &label, keep_ref)
            })
            .await;
            let state = match taken {
                Ok(Ok(Some((base, folder)))) => {
                    *slot.folder.borrow_mut() = folder;
                    BaseState::Ready(base)
                }
                Ok(Ok(None)) => BaseState::Unavailable,
                Ok(Err(why)) => {
                    warn!("could not record the pre-turn state: {why}");
                    BaseState::Unavailable
                }
                Err(_) => BaseState::Unavailable,
            };
            *slot.state.borrow_mut() = state;
        });
    }

    /// Handles the end of a turn.
    pub(super) fn turn_ended(&self) {
        if self.in_turn.replace(false) && !self.remote {
            self.snapshot_worktrees_after_turn();
        }
    }

    /// Handles the start of a file-change item.
    pub(super) fn item_started(&self, item: &str) {
        if let Some(slot) = self.current.borrow().clone().filter(|_| self.in_turn.get()) {
            self.bases
                .borrow_mut()
                .entry(item.to_owned())
                .or_insert(slot);
        }
    }

    /// The turn in progress or the last one.
    pub(super) fn turn_mark(&self) -> Option<TurnMark> {
        self.current.borrow().clone().map(TurnMark)
    }

    /// When this thread's session started, in milliseconds, once its first turn has.
    pub(super) fn session_since(&self) -> Option<i64> {
        self.session_since.get()
    }

    /// Where this thread's session starts, for "This session".
    pub(super) fn session_start(&self) -> crate::diff::SessionStart {
        match self.session.borrow().as_ref().and_then(|s| s.ready()) {
            Some(base) => crate::diff::SessionStart::At(base.rev),
            None => crate::diff::SessionStart::NotStarted,
        }
    }

    /// From when the baseline of the noted worktree at `toplevel` counts.
    pub(super) fn worktree_from(&self, toplevel: &Path) -> Option<WorktreeFrom> {
        let from = self.worktree_froms.borrow().get(toplevel).copied()?;
        Some(WorktreeFrom {
            made: from.made || self.made_worktrees.borrow().contains(toplevel),
            ..from
        })
    }

    /// Records the worktrees this thread's session made.
    pub(super) fn note_made(&self, worktrees: impl Iterator<Item = PathBuf>) {
        self.made_worktrees.borrow_mut().extend(worktrees);
    }

    /// Records from when a worktree's baseline counts: a lease's from always, one found late from the session's start, otherwise now.
    fn set_worktree_from(&self, toplevel: &Path, lease: bool) {
        let from = match self.session_since.get() {
            _ if lease => WorktreeFrom {
                since: i64::MIN,
                late: false,
                made: true,
            },
            Some(since) => WorktreeFrom {
                since,
                late: true,
                made: false,
            },
            None => WorktreeFrom {
                since: now_ms(),
                late: false,
                made: false,
            },
        };
        self.worktree_froms
            .borrow_mut()
            .insert(toplevel.to_path_buf(), from);
    }

    /// Records each worktree's first baseline: a lease's base commit at once (even over a pending snapshot), otherwise a snapshot off the main thread.
    pub(super) fn note_worktrees(&self, worktrees: Vec<(PathBuf, Option<String>)>) {
        if self.remote {
            return;
        }
        let mut start = Vec::new();
        let mut seen = HashSet::new();
        for (toplevel, commit) in worktrees {
            if !seen.insert(toplevel.clone()) {
                continue;
            }
            let known = self.worktree_bases.borrow().get(&toplevel).cloned();
            if let Some(slot) = known {
                if let Some(rev) = commit.filter(|_| slot.pending()) {
                    self.set_worktree_from(&toplevel, true);
                    *slot.state.borrow_mut() = BaseState::Ready(TurnBase { toplevel, rev });
                    self.wake_settled();
                }
                continue;
            }
            let slot = Rc::new(BaseSlot::default());
            self.set_worktree_from(&toplevel, commit.is_some());
            if let Some(rev) = commit {
                *slot.state.borrow_mut() = BaseState::Ready(TurnBase {
                    toplevel: toplevel.clone(),
                    rev,
                });
                self.worktree_bases.borrow_mut().insert(toplevel, slot);
            } else {
                self.worktree_bases
                    .borrow_mut()
                    .insert(toplevel.clone(), slot);
                start.extend(
                    self.worktree_queue
                        .borrow_mut()
                        .push(SnapshotJob::First(toplevel)),
                );
            }
        }
        for job in start {
            self.run_snapshot(job);
        }
    }

    /// Queues a start snapshot of every known other worktree for the turn that just began, ahead of any first baseline, the previous turn's record becoming the last.
    fn snapshot_worktrees_for_turn(&self) {
        let epoch = self.turn_epoch.get() + 1;
        self.turn_epoch.set(epoch);
        let mut known: Vec<PathBuf> = self.worktree_bases.borrow().keys().cloned().collect();
        known.sort();
        let mut start = Vec::new();
        for toplevel in known {
            match self.turn_snapshots.borrow_mut().entry(toplevel.clone()) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    let entry = entry.get_mut();
                    entry.last = Some(std::mem::take(&mut entry.current));
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(TurnSnapshots {
                        current: TurnRecord::default(),
                        last: None,
                    });
                }
            }
            if let Some(entry) = self.turn_snapshots.borrow().get(&toplevel) {
                entry.current.start.at.set(now_ms());
            }
            start.extend(
                self.worktree_queue
                    .borrow_mut()
                    .push_urgent(SnapshotJob::TurnStart(toplevel, epoch)),
            );
        }
        for job in start {
            self.run_snapshot(job);
        }
    }

    /// Queues an end snapshot of every worktree that has a start one for the turn that just ended, ahead of any first baseline.
    fn snapshot_worktrees_after_turn(&self) {
        let epoch = self.turn_epoch.get();
        let mut known: Vec<PathBuf> = self.turn_snapshots.borrow().keys().cloned().collect();
        known.sort();
        let mut start = Vec::new();
        for toplevel in known {
            start.extend(
                self.worktree_queue
                    .borrow_mut()
                    .push_urgent(SnapshotJob::TurnEnd(toplevel, epoch)),
            );
        }
        for job in start {
            self.run_snapshot(job);
        }
    }

    /// The trees at the start and end of the last finished turn in the worktree at `toplevel`, once both are taken.
    pub(super) fn worktree_last_turn(&self, toplevel: &Path) -> Option<(String, String)> {
        let snapshots = self.turn_snapshots.borrow();
        let entry = snapshots.get(toplevel)?;
        let record = if self.in_turn.get() {
            entry.last.as_ref()?
        } else {
            &entry.current
        };
        Some((record.start.ready()?.rev, record.end.ready()?.rev))
    }

    /// When the snapshots of [`Self::worktree_last_turn`] were asked for and taken, in milliseconds.
    pub(super) fn worktree_last_turn_times(&self, toplevel: &Path) -> Option<(i64, i64)> {
        let snapshots = self.turn_snapshots.borrow();
        let entry = snapshots.get(toplevel)?;
        let record = if self.in_turn.get() {
            entry.last.as_ref()?
        } else {
            &entry.current
        };
        Some((record.start.at.get(), record.end.at.get()))
    }

    /// Whether a turn job still describes the moment it was queued for: a start while its turn runs, an end before the next turn begins.
    fn turn_job_current(&self, job: &SnapshotJob) -> bool {
        match job {
            SnapshotJob::First(_) => true,
            SnapshotJob::TurnStart(_, epoch) => {
                self.turn_epoch.get() == *epoch && self.in_turn.get()
            }
            SnapshotJob::TurnEnd(_, epoch) => {
                self.turn_epoch.get() == *epoch && !self.in_turn.get()
            }
        }
    }

    /// Takes one snapshot off the main thread, then starts the next one waiting while this thread lives.
    fn run_snapshot(&self, job: SnapshotJob) {
        let (toplevel, slot) = match &job {
            SnapshotJob::First(top) => {
                (top.clone(), self.worktree_bases.borrow().get(top).cloned())
            }
            SnapshotJob::TurnStart(top, epoch) | SnapshotJob::TurnEnd(top, epoch) => {
                let now = self.turn_epoch.get();
                let slot = self.turn_snapshots.borrow().get(top).and_then(|entry| {
                    let record = if *epoch == now {
                        Some(&entry.current)
                    } else if epoch.checked_add(1) == Some(now) {
                        entry.last.as_ref()
                    } else {
                        None
                    }?;
                    Some(if matches!(job, SnapshotJob::TurnStart(..)) {
                        record.start.clone()
                    } else {
                        record.end.clone()
                    })
                });
                (top.clone(), slot)
            }
        };
        let Some(slot) = slot else {
            self.finish_snapshot();
            return;
        };
        if !self.turn_job_current(&job) {
            if slot.pending() {
                *slot.state.borrow_mut() = BaseState::Unavailable;
            }
            self.finish_snapshot();
            return;
        }
        let taker = match job {
            SnapshotJob::First(_) => self.worktree_taker.borrow().clone(),
            _ => self.turn_taker.borrow().clone(),
        };
        let taken = taker(toplevel.clone());
        let me = self.me.clone();
        glib::MainContext::default().spawn_local(async move {
            let state = match taken.await {
                Ok(Some(rev)) => BaseState::Ready(TurnBase {
                    toplevel: toplevel.clone(),
                    rev,
                }),
                Ok(None) => BaseState::Unavailable,
                Err(why) => {
                    warn!("could not record {}'s state: {why}", toplevel.display());
                    BaseState::Unavailable
                }
            };
            let current = me.upgrade().is_none_or(|d| d.turn_job_current(&job));
            if slot.pending() {
                if matches!(job, SnapshotJob::TurnEnd(..)) {
                    slot.at.set(now_ms());
                }
                *slot.state.borrow_mut() = if current {
                    state
                } else {
                    BaseState::Unavailable
                };
            }
            if let Some(me) = me.upgrade() {
                me.finish_snapshot();
            }
        });
    }

    /// Wakes the settle waiters and starts the next snapshot waiting.
    fn finish_snapshot(&self) {
        self.wake_settled();
        let next = self.worktree_queue.borrow_mut().finished();
        for job in next {
            self.run_snapshot(job);
        }
    }

    /// The baseline recorded for the worktree at `toplevel`, once it is ready.
    pub(super) fn worktree_start(&self, toplevel: &Path) -> Option<String> {
        self.worktree_bases
            .borrow()
            .get(toplevel)
            .and_then(|slot| slot.ready())
            .map(|base| base.rev)
    }

    /// Whether any noted worktree's first baseline is still being taken.
    fn worktree_bases_pending(&self) -> bool {
        self.worktree_bases
            .borrow()
            .values()
            .any(|slot| slot.pending())
    }

    /// Whether the worktree at `toplevel` was noted and its first baseline is still being taken.
    pub(super) fn worktree_base_pending(&self, toplevel: &Path) -> bool {
        self.worktree_bases
            .borrow()
            .get(toplevel)
            .is_some_and(|slot| slot.pending())
    }

    /// Resolves once no noted worktree's first baseline is still being taken, or this thread is gone.
    pub(super) fn worktree_bases_settled(&self) -> impl std::future::Future<Output = ()> + 'static {
        let waiting = self.worktree_bases_pending().then(|| {
            let (send, answer) = tokio::sync::oneshot::channel();
            self.settle_waiters.borrow_mut().push(send);
            answer
        });
        async move {
            if let Some(answer) = waiting {
                let _ = answer.await;
            }
        }
    }

    /// Wakes every settle waiter once no first baseline is pending.
    fn wake_settled(&self) {
        if self.worktree_bases_pending() {
            return;
        }
        let waiters = std::mem::take(&mut *self.settle_waiters.borrow_mut());
        for waiter in waiters {
            let _ = waiter.send(());
        }
    }

    /// Every worktree noted so far, whether or not its baseline is ready.
    pub(super) fn known_worktrees(&self) -> Vec<PathBuf> {
        let mut known: Vec<PathBuf> = self.worktree_bases.borrow().keys().cloned().collect();
        known.sort();
        known
    }

    /// The item's baseline, once it is known (waits for one still being taken).
    async fn base_of(&self, item: &str) -> Option<TurnBase> {
        let slot = self.bases.borrow().get(item).cloned()?;
        wait_until(BASE_WAIT, Duration::from_millis(100), || !slot.pending()).await;
        slot.ready()
    }

    #[cfg(test)]
    fn bound_items(&self) -> usize {
        self.bases.borrow().len()
    }

    #[cfg(test)]
    fn set_ready_for_test(&self, base: TurnBase) {
        let slot = Rc::new(BaseSlot::default());
        *slot.state.borrow_mut() = BaseState::Ready(base);
        *self.current.borrow_mut() = Some(slot);
        self.in_turn.set(true);
    }
}

impl DiffSource for ThreadDiffs {
    fn load(&self, ask: DiffAsk, done: Box<dyn FnOnce(DiffReply)>) {
        if self.remote {
            done(filediff::agent_edit_only(&ask.input));
            return;
        }
        let Some(me) = self.me.upgrade() else { return };
        let dir = self.dir.clone();
        glib::MainContext::default().spawn_local(async move {
            let base = me.base_of(&ask.item).await;
            let reply = off_main("computing the diff", move || {
                filediff::shown_for_item_in(base.as_ref(), &ask.input, Some(Path::new(&dir)))
            })
            .await;
            done(reply);
        });
    }

    fn open_in_editor(&self, ask: DiffAsk, parent: gtk4::Widget) {
        if self.remote {
            (self.toast)(agent_core::remote::NOT_ON_REMOTE);
            return;
        }
        self.open_first_file_in_editor(ask, parent);
    }

    fn open_location(&self, location: agent_kit::editor::Location, parent: gtk4::Widget) {
        if self.remote {
            (self.toast)(agent_core::remote::NOT_ON_REMOTE);
            return;
        }
        let toast = Rc::clone(&self.toast);
        crate::editor_tool::open_with_toast(
            crate::editor_tool::OpenRequest::at(PathBuf::from(&self.dir), location),
            Some(parent),
            move |why| toast(why),
        );
    }

    fn open_external(&self, ask: DiffAsk) {
        if self.remote {
            (self.toast)(agent_core::remote::NOT_ON_REMOTE);
            return;
        }
        let Some(me) = self.me.upgrade() else { return };
        let dir = self.dir.clone();
        let Some(tool) = DiffTools::shared().get() else {
            (self.toast)(diff_tool::NO_TOOL_HINT);
            return;
        };
        let path = agent_kit::editdiff::paths_from_input(&ask.input)
            .into_iter()
            .next()
            .or_else(|| {
                agent_kit::editdiff::preview_from_input(&ask.input)
                    .into_iter()
                    .next()
                    .map(|e| e.path)
            });
        let Some(path) = path else {
            (self.toast)("This edit names no file to open");
            return;
        };
        glib::MainContext::default().spawn_local(async move {
            let Some(base) = me.base_of(&ask.item).await else {
                (me.toast)(
                    "No checkpoint was taken before this edit, so there is no earlier version \
                     to compare with",
                );
                return;
            };
            let name = tool.name.clone();
            let path =
                match off_main("resolving the path", move || Ok(path_to_open(&dir, &path))).await {
                    Ok(path) => path,
                    Err(why) => {
                        (me.toast)(&why);
                        return;
                    }
                };
            let request = OpenRequest {
                toplevel: base.toplevel.clone(),
                path,
                old_rev: base.rev.clone(),
                new_side: NewSide::Working,
            };
            if let Err(why) = diff_tool::open(tool, request).await {
                info!(tool = name, "the diff tool did not open: {why}");
                (me.toast)(&why);
            }
        });
    }
}

impl ThreadDiffs {
    /// The first file an edit names.
    fn first_path(input: &serde_json::Value) -> Option<String> {
        agent_kit::editdiff::paths_from_input(input)
            .into_iter()
            .next()
            .or_else(|| {
                agent_kit::editdiff::preview_from_input(input)
                    .into_iter()
                    .next()
                    .map(|e| e.path)
            })
    }
}

impl ThreadDiffs {
    /// Opens the edit's first file in the editor.
    fn open_first_file_in_editor(&self, ask: DiffAsk, parent: gtk4::Widget) {
        let Some(me) = self.me.upgrade() else { return };
        let Some(path) = Self::first_path(&ask.input) else {
            (self.toast)("This edit names no file to open");
            return;
        };
        let dir = self.dir.clone();
        glib::MainContext::default().spawn_local(async move {
            let base = me.base_of(&ask.item).await;
            let input = ask.input.clone();
            let folder = dir.clone();
            let line = off_main("finding the changed line", move || {
                Ok(
                    filediff::shown_for_item_in(base.as_ref(), &input, Some(Path::new(&folder)))
                        .ok()
                        .and_then(|shown| agent_kit::diff::first_hunk_line(&shown.text)),
                )
            })
            .await
            .unwrap_or(None);
            let toast = Rc::clone(&me.toast);
            crate::editor_tool::open_with_toast(
                crate::editor_tool::OpenRequest {
                    folder: PathBuf::from(dir),
                    path,
                    line,
                    column: None,
                },
                Some(parent),
                move |why| toast(why),
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diffs() -> Rc<ThreadDiffs> {
        ThreadDiffs::new("/nonexistent", 1, "test", Rc::new(|_| {}))
    }

    /// Checks that a thread on another machine reaches no checkpoint or diff path.
    #[test]
    fn a_remote_thread_takes_no_baseline_and_reads_no_local_file() {
        let repo = tempfile::tempdir().unwrap();
        let local = repo.path().join("app.rs");
        std::fs::write(&local, "LOCAL\n").unwrap();
        let cwd = format!("ssh://box{}", repo.path().display());
        let toasts = Rc::new(RefCell::new(Vec::<String>::new()));
        let seen = Rc::clone(&toasts);
        let d = ThreadDiffs::new(
            &cwd,
            1,
            "test",
            Rc::new(move |t: &str| seen.borrow_mut().push(t.to_owned())),
        );
        assert!(d.is_remote());
        assert!(!diffs().is_remote());
        d.turn_started(true);
        assert!(!d.baselines_started(), "a remote turn takes no baseline");
        assert!(!d.in_turn.get());
        d.item_started("edit");
        assert_eq!(d.bound_items(), 0);
        assert!(
            !repo.path().join(".git").exists(),
            "nothing ran git in the folder"
        );

        let input = serde_json::json!({
            "file_path": local.to_string_lossy(),
            "old_string": "a\n",
            "new_string": "b\n",
        });
        let reply = Rc::new(RefCell::new(None));
        let got = Rc::clone(&reply);
        d.load(
            DiffAsk {
                item: "edit".into(),
                input: input.clone(),
            },
            Box::new(move |r| *got.borrow_mut() = Some(r)),
        );
        let shown = reply
            .borrow_mut()
            .take()
            .expect("answered at once")
            .unwrap();
        assert_eq!(shown.origin, filediff::Origin::AgentEdit);
        assert!(!shown.text.contains("LOCAL"));

        d.open_external(DiffAsk {
            item: "edit".into(),
            input,
        });
        assert_eq!(
            toasts.borrow().as_slice(),
            [agent_core::remote::NOT_ON_REMOTE]
        );
    }

    #[test]
    fn the_baseline_queue_runs_at_most_its_limit_and_starts_the_next_as_one_ends() {
        let mut queue = BaselineQueue::new(2);
        let p = |n: &str| PathBuf::from(format!("/w/{n}"));
        assert_eq!(queue.push(p("a")), vec![p("a")]);
        assert_eq!(queue.push(p("b")), vec![p("b")]);
        assert!(queue.push(p("c")).is_empty());
        assert!(queue.push(p("d")).is_empty());
        assert_eq!(queue.finished(), vec![p("c")]);
        assert_eq!(queue.finished(), vec![p("d")]);
        assert!(queue.finished().is_empty());
        assert!(queue.finished().is_empty());
        assert_eq!(queue.running, 0);
        assert_eq!(queue.push(p("e")), vec![p("e")]);
        assert_eq!(BaselineQueue::<PathBuf>::new(0).limit, 1);
    }

    #[test]
    fn a_lease_base_is_ready_at_once_and_a_worktree_is_never_rebaselined() {
        let d = diffs();
        let lease = PathBuf::from("/w/lease");
        d.note_worktrees(vec![(lease.clone(), Some("abc123".into()))]);
        assert_eq!(d.worktree_start(&lease).as_deref(), Some("abc123"));
        d.note_worktrees(vec![(lease.clone(), Some("def456".into()))]);
        d.turn_started(true);
        d.turn_ended();
        assert_eq!(d.worktree_start(&lease).as_deref(), Some("abc123"));
        assert_eq!(d.known_worktrees(), vec![lease.clone()]);
        assert_eq!(d.worktree_start(Path::new("/w/unknown")), None);
    }

    #[test]
    fn worktree_baselines_queue_beyond_the_limit_and_a_remote_thread_notes_none() {
        let d = diffs();
        let paths: Vec<PathBuf> = (0..6).map(|n| PathBuf::from(format!("/w/{n}"))).collect();
        let mut noted: Vec<_> = paths.iter().map(|p| (p.clone(), None)).collect();
        noted.push((paths[0].clone(), None));
        d.note_worktrees(noted);
        assert_eq!(d.known_worktrees(), paths);
        assert_eq!(d.worktree_queue.borrow().running, WORKTREE_BASES_AT_ONCE);
        assert_eq!(d.worktree_queue.borrow().waiting.len(), 2);
        assert!(paths.iter().all(|p| d.worktree_start(p).is_none()));

        let remote = ThreadDiffs::new("ssh://box/repo", 1, "test", Rc::new(|_| {}));
        remote.note_worktrees(vec![(PathBuf::from("/w/x"), Some("abc".into()))]);
        assert!(remote.known_worktrees().is_empty());
    }

    type Answer = Result<Option<String>, String>;

    /// Baseline takers held open until the test answers each one.
    #[derive(Default)]
    struct Gates {
        asked: RefCell<Vec<PathBuf>>,
        open: RefCell<HashMap<PathBuf, tokio::sync::oneshot::Sender<Answer>>>,
    }

    impl Gates {
        /// Installs a taker on `d` that waits for this test's answer.
        fn install(self: &Rc<Self>, d: &ThreadDiffs) {
            let gates = Rc::downgrade(self);
            let taker: BaselineTaker = Rc::new(move |toplevel: PathBuf| {
                let (send, answer) = tokio::sync::oneshot::channel();
                if let Some(gates) = gates.upgrade() {
                    gates.asked.borrow_mut().push(toplevel.clone());
                    gates.open.borrow_mut().insert(toplevel, send);
                }
                Box::pin(async move { answer.await.unwrap_or(Err("never answered".into())) })
            });
            *d.turn_taker.borrow_mut() = taker.clone();
            *d.worktree_taker.borrow_mut() = taker;
        }

        /// Answers the taker of `toplevel` and runs what that wakes.
        fn answer(&self, toplevel: &str, answer: Answer) {
            let send = self
                .open
                .borrow_mut()
                .remove(Path::new(toplevel))
                .expect("asked");
            let _ = send.send(answer);
            settle();
        }

        fn asked(&self) -> Vec<PathBuf> {
            self.asked.borrow().clone()
        }
    }

    /// Runs every task the default context has ready.
    fn settle() {
        let ctx = glib::MainContext::default();
        while ctx.iteration(false) {}
    }

    fn noted(paths: &[&str]) -> Vec<(PathBuf, Option<String>)> {
        paths.iter().map(|p| (PathBuf::from(p), None)).collect()
    }

    fn paths(paths: &[&str]) -> Vec<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn a_snapshot_answering_after_the_worktree_was_noted_again_does_not_overwrite_it() {
        let d = diffs();
        let gates = Rc::new(Gates::default());
        gates.install(&d);
        d.note_worktrees(noted(&["/w/a"]));
        settle();
        assert_eq!(gates.asked(), paths(&["/w/a"]));
        d.note_worktrees(vec![(PathBuf::from("/w/a"), Some("c0ffee".into()))]);
        assert_eq!(
            d.worktree_start(Path::new("/w/a")).as_deref(),
            Some("c0ffee")
        );
        gates.answer("/w/a", Ok(Some("beef".into())));
        assert_eq!(
            d.worktree_start(Path::new("/w/a")).as_deref(),
            Some("c0ffee")
        );
        assert_eq!(gates.asked(), paths(&["/w/a"]), "never taken again");
    }

    #[test]
    fn a_failed_snapshot_frees_its_place_and_the_next_one_starts() {
        let d = diffs();
        let gates = Rc::new(Gates::default());
        gates.install(&d);
        d.note_worktrees(noted(&["/w/0", "/w/1", "/w/2", "/w/3", "/w/4"]));
        settle();
        assert_eq!(gates.asked(), paths(&["/w/0", "/w/1", "/w/2", "/w/3"]));
        gates.answer("/w/0", Err("git failed".into()));
        assert_eq!(d.worktree_start(Path::new("/w/0")), None);
        assert!(!d.worktree_bases.borrow()[Path::new("/w/0")].pending());
        assert_eq!(gates.asked().last(), Some(&PathBuf::from("/w/4")));
        gates.answer("/w/4", Ok(Some("abc".into())));
        assert_eq!(d.worktree_start(Path::new("/w/4")).as_deref(), Some("abc"));
        assert_eq!(d.worktree_queue.borrow().running, 3);
    }

    #[test]
    fn a_panicked_snapshot_frees_its_place_and_the_next_one_starts() {
        let d = diffs();
        let gates = Rc::new(Gates::default());
        gates.install(&d);
        let gated = d.worktree_taker.borrow().clone();
        *d.worktree_taker.borrow_mut() = Rc::new(move |toplevel: PathBuf| {
            if toplevel == Path::new("/w/panics") {
                Box::pin(off_main("a test snapshot", || -> Answer {
                    panic!("snapshot")
                }))
            } else {
                gated(toplevel)
            }
        });
        d.note_worktrees(noted(&["/w/panics", "/w/1", "/w/2", "/w/3", "/w/4"]));
        let ctx = glib::MainContext::default();
        while gates.asked().len() < 4 {
            ctx.iteration(true);
        }
        assert_eq!(gates.asked(), paths(&["/w/1", "/w/2", "/w/3", "/w/4"]));
        assert_eq!(d.worktree_start(Path::new("/w/panics")), None);
        assert!(!d.worktree_bases.borrow()[Path::new("/w/panics")].pending());
    }

    #[test]
    fn a_thread_gone_while_snapshots_run_starts_no_more() {
        let d = diffs();
        let gates = Rc::new(Gates::default());
        gates.install(&d);
        d.note_worktrees(noted(&["/w/0", "/w/1", "/w/2", "/w/3", "/w/4", "/w/5"]));
        settle();
        assert_eq!(gates.asked().len(), 4);
        let weak = Rc::downgrade(&d);
        drop(d);
        assert!(weak.upgrade().is_none(), "no task keeps the thread alive");
        gates.answer("/w/0", Ok(Some("abc".into())));
        gates.answer("/w/1", Err("failed".into()));
        assert_eq!(
            gates.asked().len(),
            4,
            "a queued worktree started after the thread went"
        );
    }

    /// Spawns `wait` on the default context and returns whether it has finished.
    fn watch(wait: impl std::future::Future<Output = ()> + 'static) -> Rc<Cell<bool>> {
        let done = Rc::new(Cell::new(false));
        let flag = done.clone();
        glib::MainContext::default().spawn_local(async move {
            wait.await;
            flag.set(true);
        });
        settle();
        done
    }

    #[test]
    fn settling_waits_for_every_first_baseline_and_no_longer() {
        let d = diffs();
        let gates = Rc::new(Gates::default());
        gates.install(&d);
        assert!(watch(d.worktree_bases_settled()).get(), "nothing pending");
        d.note_worktrees(noted(&["/w/a", "/w/b"]));
        settle();
        let done = watch(d.worktree_bases_settled());
        assert!(d.worktree_base_pending(Path::new("/w/a")));
        gates.answer("/w/a", Ok(Some("abc".into())));
        assert!(!done.get(), "one still pending");
        gates.answer("/w/b", Err("failed".into()));
        assert!(done.get());
        assert!(!d.worktree_base_pending(Path::new("/w/b")));
    }

    #[test]
    fn settling_ends_when_a_lease_fills_the_slot_or_the_thread_goes() {
        let d = diffs();
        let gates = Rc::new(Gates::default());
        gates.install(&d);
        d.note_worktrees(noted(&["/w/a"]));
        settle();
        let done = watch(d.worktree_bases_settled());
        d.note_worktrees(vec![(PathBuf::from("/w/a"), Some("c0ffee".into()))]);
        settle();
        assert!(done.get(), "a lease's commit settles it");

        let d = diffs();
        gates.install(&d);
        d.note_worktrees(noted(&["/w/never"]));
        settle();
        let done = watch(d.worktree_bases_settled());
        assert!(!done.get());
        drop(d);
        settle();
        assert!(
            done.get(),
            "a snapshot that never answers ends the wait with its thread"
        );
    }

    #[test]
    fn a_relative_path_to_open_is_the_threads_not_the_repository_roots() {
        assert_eq!(path_to_open("/repo/sub", "a.rs"), "/repo/sub/a.rs");
        assert_eq!(path_to_open("/repo/sub", "x/a.rs"), "/repo/sub/x/a.rs");
        assert_eq!(path_to_open("/repo/sub", "/repo/b.rs"), "/repo/b.rs");
    }

    #[test]
    fn a_relative_thread_dir_gives_an_absolute_path_to_the_right_file() {
        let cwd = std::env::current_dir().expect("cwd");
        let got = path_to_open(".", "a.rs");
        assert!(Path::new(&got).is_absolute(), "{got}");
        assert_eq!(
            Path::new(&got),
            cwd.canonicalize().expect("canon").join("a.rs")
        );
        let got = path_to_open("no/such/dir", "a.rs");
        assert_eq!(Path::new(&got), cwd.join("no/such/dir/a.rs"));
    }

    #[test]
    fn a_replayed_item_never_uses_a_later_turn_base() {
        let d = diffs();
        d.set_ready_for_test(TurnBase {
            toplevel: "/r".into(),
            rev: "later".into(),
        });
        assert!(glib::MainContext::new()
            .block_on(d.base_of("replayed"))
            .is_none());
        d.turn_ended();
        d.item_started("outside-a-turn");
        assert_eq!(d.bound_items(), 0);
    }

    #[test]
    fn an_item_of_the_current_turn_uses_its_base() {
        let d = diffs();
        let slot = Rc::new(BaseSlot::default());
        *d.current.borrow_mut() = Some(slot.clone());
        d.in_turn.set(true);
        d.item_started("edit");
        *slot.state.borrow_mut() = BaseState::Ready(TurnBase {
            toplevel: "/r".into(),
            rev: "first".into(),
        });
        d.turn_ended();
        d.set_ready_for_test(TurnBase {
            toplevel: "/r".into(),
            rev: "second".into(),
        });
        d.item_started("edit");
        assert_eq!(
            glib::MainContext::new()
                .block_on(d.base_of("edit"))
                .unwrap()
                .rev,
            "first"
        );
    }

    #[test]
    fn a_file_change_is_tied_to_the_turn_it_started_in_and_a_restart_inside_it_changes_nothing() {
        let d = diffs();
        d.item_started("early");
        assert_eq!(d.bound_items(), 0);

        d.set_ready_for_test(TurnBase {
            toplevel: "/r".into(),
            rev: "aaaa".into(),
        });
        d.item_started("first");
        assert_eq!(d.bound_items(), 1);
        let first = d.bases.borrow().get("first").cloned().expect("bound");
        assert_eq!(first.ready().map(|b| b.rev), Some("aaaa".to_owned()));

        d.set_ready_for_test(TurnBase {
            toplevel: "/r".into(),
            rev: "bbbb".into(),
        });
        d.item_started("second");
        let second = d.bases.borrow().get("second").cloned().expect("bound");
        assert_eq!(second.ready().map(|b| b.rev), Some("bbbb".to_owned()));
        assert_eq!(
            d.bases
                .borrow()
                .get("first")
                .and_then(|s| s.ready())
                .map(|b| b.rev),
            Some("aaaa".to_owned())
        );
    }

    #[test]
    fn a_second_start_inside_one_turn_keeps_the_first_baseline() {
        let d = diffs();
        d.in_turn.set(true);
        d.set_ready_for_test(TurnBase {
            toplevel: "/r".into(),
            rev: "aaaa".into(),
        });
        let before = d.current.borrow().clone().expect("current");
        d.turn_started(true);
        let after = d.current.borrow().clone().expect("current");
        assert!(Rc::ptr_eq(&before, &after));
        d.turn_ended();
        assert!(!d.in_turn.get());
    }

    fn lease(d: &ThreadDiffs, paths: &[&str]) {
        d.note_worktrees(
            paths
                .iter()
                .map(|p| (PathBuf::from(p), Some("l".into())))
                .collect(),
        );
    }

    fn last_turn(d: &ThreadDiffs, path: &str) -> Option<(String, String)> {
        d.worktree_last_turn(Path::new(path))
    }

    fn pair(a: &str, b: &str) -> Option<(String, String)> {
        Some((a.to_owned(), b.to_owned()))
    }

    #[test]
    fn the_last_turn_is_the_last_finished_one_and_rotates_at_the_next_turn_start() {
        let d = diffs();
        let gates = Rc::new(Gates::default());
        gates.install(&d);
        lease(&d, &["/w/a"]);
        assert_eq!(last_turn(&d, "/w/a"), None);
        d.turn_started(false);
        settle();
        gates.answer("/w/a", Ok(Some("s1".into())));
        assert_eq!(last_turn(&d, "/w/a"), None, "no turn has finished");
        d.turn_ended();
        settle();
        assert_eq!(last_turn(&d, "/w/a"), None, "its end is still being taken");
        gates.answer("/w/a", Ok(Some("e1".into())));
        assert_eq!(last_turn(&d, "/w/a"), pair("s1", "e1"));
        d.turn_started(false);
        settle();
        gates.answer("/w/a", Ok(Some("s2".into())));
        assert_eq!(
            last_turn(&d, "/w/a"),
            pair("s1", "e1"),
            "while turn two runs, last turn is still turn one, as the own folder's"
        );
        d.turn_ended();
        settle();
        gates.answer("/w/a", Ok(Some("e2".into())));
        assert_eq!(last_turn(&d, "/w/a"), pair("s2", "e2"));
        assert_eq!(last_turn(&d, "/w/other"), None);
    }

    #[test]
    fn a_snapshot_answering_after_its_moment_is_unavailable_and_stale_jobs_do_not_run() {
        let d = diffs();
        let gates = Rc::new(Gates::default());
        gates.install(&d);
        let all = ["/w/0", "/w/1", "/w/2", "/w/3"];
        lease(&d, &all);
        for _ in 0..3 {
            d.turn_started(false);
            d.turn_ended();
        }
        settle();
        assert_eq!(
            gates.asked(),
            paths(&all),
            "turn one's four run, the rest wait"
        );
        gates.answer("/w/0", Ok(Some("late".into())));
        assert_eq!(
            gates.asked().len(),
            5,
            "only the last turn's end job ran after the stale ones were skipped"
        );
        assert_eq!(gates.asked().last(), Some(&PathBuf::from("/w/0")));
        assert_eq!(last_turn(&d, "/w/0"), None);
        gates.answer("/w/0", Ok(Some("end".into())));
        assert_eq!(last_turn(&d, "/w/0"), None, "its start was never recorded");
    }

    #[test]
    fn a_turn_start_job_waiting_behind_first_baselines_goes_first_and_is_dropped_after_its_turn() {
        let d = diffs();
        let gates = Rc::new(Gates::default());
        gates.install(&d);
        lease(&d, &["/w/0"]);
        d.note_worktrees(noted(&["/w/1", "/w/2", "/w/3", "/w/4", "/w/5"]));
        settle();
        assert_eq!(gates.asked(), paths(&["/w/1", "/w/2", "/w/3", "/w/4"]));
        d.turn_started(false);
        settle();
        assert_eq!(gates.asked().len(), 4, "the start job waits for a place");
        gates.answer("/w/1", Ok(Some("b1".into())));
        assert_eq!(
            gates.asked().last(),
            Some(&PathBuf::from("/w/0")),
            "the turn's job took the freed place before the waiting first baseline"
        );
        d.turn_ended();
        settle();
        gates.answer("/w/0", Ok(Some("after".into())));
        let entries = d.turn_snapshots.borrow();
        let record = &entries[Path::new("/w/0")].current;
        assert!(
            record.start.ready().is_none(),
            "post-turn state is no start"
        );
        assert!(!record.start.pending());
    }

    #[test]
    fn a_start_job_still_queued_when_its_turn_ends_never_runs() {
        let d = diffs();
        let gates = Rc::new(Gates::default());
        gates.install(&d);
        lease(&d, &["/w/0"]);
        d.note_worktrees(noted(&["/w/1", "/w/2", "/w/3", "/w/4"]));
        settle();
        d.turn_started(false);
        d.turn_ended();
        settle();
        gates.answer("/w/1", Ok(Some("b".into())));
        assert_eq!(
            gates.asked().len(),
            5,
            "the stale start took none, the end did"
        );
        assert_eq!(
            gates.asked().last(),
            Some(&PathBuf::from("/w/0")),
            "only the end ran"
        );
        let entries = d.turn_snapshots.borrow();
        let record = &entries[Path::new("/w/0")].current;
        assert!(!record.start.pending() && record.start.ready().is_none());
    }

    #[test]
    fn a_previous_turns_jobs_released_late_leave_the_next_turns_record_alone() {
        let d = diffs();
        let gates = Rc::new(Gates::default());
        gates.install(&d);
        lease(&d, &["/w/0"]);
        d.note_worktrees(noted(&["/w/1", "/w/2", "/w/3", "/w/4"]));
        settle();
        d.turn_started(false);
        d.turn_ended();
        d.turn_started(false);
        settle();
        assert_eq!(gates.asked().len(), 4, "every turn job waits for a place");
        gates.answer("/w/1", Ok(Some("b1".into())));
        assert_eq!(
            gates.asked().last(),
            Some(&PathBuf::from("/w/0")),
            "only the second turn's start ran"
        );
        assert_eq!(gates.asked().len(), 5);
        gates.answer("/w/0", Ok(Some("s2".into())));
        d.turn_ended();
        settle();
        gates.answer("/w/1", Ok(Some("late".into())));
        assert_eq!(gates.asked().last(), Some(&PathBuf::from("/w/0")));
        gates.answer("/w/0", Ok(Some("e2".into())));
        assert_eq!(last_turn(&d, "/w/0"), pair("s2", "e2"));
    }

    #[test]
    fn an_unanswered_turn_snapshot_holds_one_place_and_the_other_worktrees_still_get_theirs() {
        let d = diffs();
        let gates = Rc::new(Gates::default());
        gates.install(&d);
        lease(&d, &["/w/a"]);
        d.turn_started(false);
        d.note_worktrees(noted(&["/w/1", "/w/2", "/w/3", "/w/4", "/w/5"]));
        settle();
        assert_eq!(gates.asked(), paths(&["/w/a", "/w/1", "/w/2", "/w/3"]));
        gates.answer("/w/1", Ok(Some("b1".into())));
        gates.answer("/w/2", Ok(Some("b2".into())));
        gates.answer("/w/3", Ok(Some("b3".into())));
        assert_eq!(gates.asked().len(), 6);
        assert_eq!(d.worktree_start(Path::new("/w/5")), None);
        gates.answer("/w/4", Ok(Some("b4".into())));
        gates.answer("/w/5", Ok(Some("b5".into())));
        assert_eq!(d.worktree_start(Path::new("/w/5")).as_deref(), Some("b5"));
        assert_eq!(d.worktree_queue.borrow().running, 1);
    }
}
