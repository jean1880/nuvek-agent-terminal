mod answer;
mod claim;
mod confine;
mod kept_tests;
mod own_worktree;
mod repo;
mod resolve;
mod rust_items;
mod rust_tokens;
mod scratch;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub use confine::Sandbox;
use confine::{check_readable, secret_folders, View};
pub use own_worktree::OwnWorktree;
use repo::{NotMoved, Repo};
pub use resolve::{Ask, Reply, Resolver, RESOLVE_TIME, RESOLVE_TRIES};
use resolve::{Place, Trouble};
use scratch::{clear, sweep, Made, Scratch};

use crate::exec::{run_command_tailed, TailedEnd};
use crate::store::{MergeEntry, MergeQueue, MergeQueueSettings, MergeState, Store};
use crate::store_writer::StoreWriter;

pub const OUTPUT_TAIL_BYTES: usize = 64 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
const OUTPUT_READ_BYTES: usize = 1024 * 1024;
const LOCK_WAIT: Duration = Duration::from_secs(1);
const RUNNING: &str = "This queue is already running";

type StoreResult<T> = Result<T, crate::store::StoreError>;

/// Somewhere the queue's progress is stored, each write kept before the next step.
pub trait QueueStore {
    /// Runs `job` on the store and waits for its answer.
    fn run<T: Send + 'static>(
        &self,
        what: &'static str,
        job: impl FnOnce(&Store) -> StoreResult<T> + Send + 'static,
    ) -> Result<T, String>;
}

impl QueueStore for Store {
    fn run<T: Send + 'static>(
        &self,
        _what: &'static str,
        job: impl FnOnce(&Store) -> StoreResult<T> + Send + 'static,
    ) -> Result<T, String> {
        self.durably(job).map_err(|e| e.to_string())
    }
}

impl QueueStore for StoreWriter {
    fn run<T: Send + 'static>(
        &self,
        what: &'static str,
        job: impl FnOnce(&Store) -> StoreResult<T> + Send + 'static,
    ) -> Result<T, String> {
        self.durable_call(what, job)
            .recv()
            .map_err(|_| crate::store::StoreError::WriterGone)
            .and_then(|answer| answer)
            .map_err(|e| e.to_string())
    }
}

/// What the queue just did for an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    MergeMade,
    TestsStarting,
    TestsPassed,
    BranchMoved,
    Finished,
    AgentStarting,
    AnswerKept,
}

/// Why a run of the queue ended without an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunEnd {
    Empty,
    Cancelled,
}

/// Where a queue works, how its tests are confined, and who hears of its progress.
pub struct Runner<'a, S> {
    pub store: &'a S,
    pub scratch_root: &'a Path,
    pub sandbox: Sandbox,
    pub cancel: &'a AtomicBool,
    pub on_step: &'a dyn Fn(i64, Step),
    pub resolver: Option<&'a dyn Resolver>,
}

/// Checks what the user chose for a queue, and that its collecting branch may be moved.
pub fn check_settings(settings: &MergeQueueSettings) -> Result<(), String> {
    if settings.test_command.trim().is_empty() {
        return Err("Enter the command that tests the project".to_owned());
    }
    if settings.test_command.contains('\0') {
        return Err("The test command cannot hold a NUL byte".to_owned());
    }
    if settings.timeout_secs == 0 {
        return Err("The tests need some time to run".to_owned());
    }
    let home = home();
    let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
    let secrets = secret_folders(home.as_deref(), &var);
    for dir in &settings.readable {
        check_readable(dir, home.as_deref(), &settings.repo, &secrets)?;
    }
    Repo::open(&settings.repo)?
        .collecting_tip(&settings.collecting)
        .map(|_| ())
}

/// Adds a finished branch to a queue at the commit it is at now.
pub fn join<S: QueueStore>(store: &S, queue: &MergeQueue, branch: &str) -> Result<i64, String> {
    crate::worktree::precheck_name(branch, "branch name")?;
    if branch == queue.settings.collecting {
        return Err(format!("{branch} is the collecting branch itself"));
    }
    let tip = Repo::open(&queue.settings.repo)?.tip(branch)?;
    let (queue, branch) = (queue.id.clone(), branch.to_owned());
    store.run("queue a branch to merge", move |s| {
        s.enqueue_merge(&queue, &branch, &tip)
    })
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute() && home != Path::new("/"))
}

/// Ends what a crash of a queue's run left in the repository, unless the queue runs now.
pub fn recover(scratch_root: &Path, queue: &MergeQueue) -> Result<(), String> {
    match lock(&scratch_root.join(format!("{}.lock", queue.id))) {
        Ok(_lock) => claim::release(&queue.settings.repo.join(".git"), &queue.id),
        Err(why) if why == RUNNING => Ok(()),
        Err(why) => Err(why),
    }
}

/// Returns what follows the first line, unless that is blank.
fn after_first_line(text: &str) -> Option<&str> {
    let (_, rest) = text.split_once('\n')?;
    (!rest.trim().is_empty()).then_some(rest)
}

/// Returns what follows a PEM block whose start was cut off, or the whole text when there is none.
fn past_cut_key(text: &str) -> &str {
    match text.find("-----END ") {
        Some(end) if !text[..end].contains("-----BEGIN ") => {
            text[end..].split_once('\n').map_or("", |(_, rest)| rest)
        }
        _ => text,
    }
}

/// Returns the last of an output as redacted text; `cut` says its first line is not whole.
fn tail_text(bytes: &[u8], cut: bool) -> String {
    let all = String::from_utf8_lossy(bytes);
    let whole = if cut {
        after_first_line(&all).map_or("[a line too long to check for secrets]", past_cut_key)
    } else {
        &all
    };
    let clean = agent_core::redact::redact(whole);
    let from = clean.ceil_char_boundary(clean.len().saturating_sub(OUTPUT_TAIL_BYTES));
    if !cut && from == 0 {
        return clean;
    }
    let kept = &clean[from..];
    let kept = if from == 0 {
        kept
    } else {
        after_first_line(kept).unwrap_or(kept)
    };
    format!("[earlier output left out]\n{kept}")
}

/// Takes the lock that keeps a second runner off the same queue.
fn lock(path: &Path) -> Result<std::fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let failed = |e: &dyn std::fmt::Display| format!("Could not lock {}: {e}", path.display());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| failed(&e))?;
    }
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| failed(&e))?;
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::Error(e)) => return Err(failed(&e)),
            Err(std::fs::TryLockError::WouldBlock) if started.elapsed() >= LOCK_WAIT => {
                return Err(RUNNING.to_owned());
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

impl<S: QueueStore> Runner<'_, S> {
    /// Merges a queue's branches one at a time until none waits; an error leaves the rest waiting.
    pub fn run(&self, queue_id: &str) -> Result<RunEnd, String> {
        let id = queue_id.to_owned();
        let queue = self
            .store
            .run("read a merge queue", move |s| s.merge_queue(&id))?
            .ok_or("This merge queue no longer exists")?;
        let root = self.scratch_root.join(&queue.id);
        let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        if real(self.scratch_root).starts_with(real(&queue.settings.repo)) {
            return Err("The queue's scratch folder is inside the repository".to_owned());
        }
        let _lock = lock(&self.scratch_root.join(format!("{}.lock", queue.id)))?;
        claim::release(&queue.settings.repo.join(".git"), &queue.id)?;
        check_settings(&queue.settings)?;
        let repo = Repo::open(&queue.settings.repo)?;
        sweep(&root);
        let ended = self.drain(&queue, &repo, &root);
        if let Err(why) = clear(&root) {
            tracing::warn!("The merge queue's scratch folder stays: {why}");
        }
        ended
    }

    fn drain(&self, queue: &MergeQueue, repo: &Repo, root: &Path) -> Result<RunEnd, String> {
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                return Ok(RunEnd::Cancelled);
            }
            let id = queue.id.clone();
            let Some(entry) = self
                .store
                .run("read a merge queue", move |s| s.next_merge(&id))?
            else {
                return Ok(RunEnd::Empty);
            };
            self.advance(queue, repo, root, &entry)?;
        }
    }

    /// Takes one entry as far as it goes: merged, set aside, or back in the queue.
    fn advance(
        &self,
        queue: &MergeQueue,
        repo: &Repo,
        root: &Path,
        entry: &MergeEntry,
    ) -> Result<(), String> {
        let settings = &queue.settings;
        let before = repo.collecting_tip(&settings.collecting)?;
        let scratch = Scratch::fresh(repo, root)?;
        if let (MergeState::Passed, Some(merge)) = (entry.state, &entry.merge_commit) {
            if scratch.has_commit(merge)? && scratch.holds(&before, merge)? == Ok(true) {
                return self.merged(entry);
            }
        }
        if !scratch.has_commit(&entry.branch_tip)? {
            let why = "The commit that was queued is no longer in the repository.";
            return self.aside(
                entry,
                MergeState::Unmergeable,
                &before,
                None,
                why.to_owned(),
            );
        }
        match scratch.holds(&before, &entry.branch_tip)? {
            Ok(false) => {}
            Ok(true) => {
                let why = String::new();
                return self.aside(entry, MergeState::AlreadyMerged, &before, None, why);
            }
            Err(why) => return self.aside(entry, MergeState::Unmergeable, &before, None, why),
        }
        let at = Place {
            queue,
            repo,
            root,
            entry,
            before: &before,
        };
        if let (Some(answer), Some(_)) = (&entry.resolution.answer, self.resolving(queue)) {
            if scratch.has_commit(answer)? && scratch.merges(answer, &before, &entry.branch_tip)? {
                self.probe(settings, repo, &scratch)?;
                return self.try_answer(at, answer);
            }
        }
        let merge = match scratch.merge(&before, &entry.branch_tip, &entry.branch)? {
            Made::Commit(merge) => merge,
            Made::Aside(MergeState::Conflict, output) => {
                if self.resolving(queue).is_some() {
                    self.probe(settings, repo, &scratch)?;
                }
                let trouble = Trouble {
                    state: MergeState::Conflict,
                    exit_code: None,
                    output,
                };
                return self.resolve(at, trouble);
            }
            Made::Aside(state, why) => return self.aside(entry, state, &before, None, why),
        };
        (self.on_step)(entry.id, Step::MergeMade);
        self.probe(settings, repo, &scratch)?;
        if let Some(why) = scratch.checkout(&before, &merge)? {
            return self.aside(entry, MergeState::Unmergeable, &before, None, why);
        }
        self.test(at, &scratch, &merge)
    }

    fn view<'v>(
        settings: &'v MergeQueueSettings,
        repo: &'v Repo,
        scratch: &'v Scratch<'_>,
        home: Option<&'v Path>,
    ) -> View<'v> {
        View {
            tree: &scratch.tree,
            objects: &repo.objects,
            readable: &settings.readable,
            home,
        }
    }

    /// Checks that the sandbox starts here, so that its failure is never taken for a test's.
    fn probe(
        &self,
        settings: &MergeQueueSettings,
        repo: &Repo,
        scratch: &Scratch<'_>,
    ) -> Result<(), String> {
        let home = home();
        let view = Self::view(settings, repo, scratch, home.as_deref());
        let ran = run_command_tailed(
            self.sandbox.command(&view, "exit 0"),
            "the test sandbox",
            PROBE_TIMEOUT,
            OUTPUT_READ_BYTES,
            &AtomicBool::new(false),
        )?;
        match ran.end {
            TailedEnd::Exited(status) if status.success() => Ok(()),
            _ => Err(agent_core::redact::redact(&format!(
                "The sandbox for the tests does not start here, so nothing was tested: {}",
                tail_text(&ran.tail, ran.cut).trim()
            ))),
        }
    }

    fn test(&self, at: Place<'_>, scratch: &Scratch<'_>, merge: &str) -> Result<(), String> {
        let Place {
            repo,
            entry,
            before,
            ..
        } = at;
        let settings = &at.queue.settings;
        let id = entry.id;
        let record = (
            before.to_owned(),
            merge.to_owned(),
            settings.test_command.clone(),
        );
        self.store.run("start a merge's tests", move |s| {
            s.start_merge_tests(id, &record.0, &record.1, &record.2)
        })?;
        (self.on_step)(id, Step::TestsStarting);
        let home = home();
        let view = Self::view(settings, repo, scratch, home.as_deref());
        let ran = run_command_tailed(
            self.sandbox.command(&view, &settings.test_command),
            "the tests",
            Duration::from_secs(settings.timeout_secs),
            OUTPUT_READ_BYTES,
            self.cancel,
        )?;
        let output = tail_text(&ran.tail, ran.cut);
        match ran.end {
            TailedEnd::Exited(status) if status.success() => {
                self.store.run("record passed tests", move |s| {
                    s.pass_merge_tests(id, &output)
                })?;
                (self.on_step)(id, Step::TestsPassed);
                self.land(settings, repo, entry, before, merge)
            }
            TailedEnd::Exited(status) => {
                let trouble = Trouble {
                    state: MergeState::TestsFailed,
                    exit_code: status.code(),
                    output,
                };
                self.after_failed_tests(at, merge, trouble)
            }
            TailedEnd::TimedOut => self.aside(entry, MergeState::TimedOut, before, None, output),
            TailedEnd::Cancelled => self.requeue(entry),
        }
    }

    /// Moves the collecting branch to a tested merge, or queues it again when the branch moved.
    fn land(
        &self,
        settings: &MergeQueueSettings,
        repo: &Repo,
        entry: &MergeEntry,
        before: &str,
        merge: &str,
    ) -> Result<(), String> {
        if repo.collecting_tip(&settings.collecting)? != before {
            return self.requeue(entry);
        }
        let commits = (before, merge);
        match repo.advance(&settings.collecting, commits, &entry.queue_id, self.cancel) {
            Ok(()) => {}
            Err(NotMoved::Cancelled) => return self.requeue(entry),
            Err(NotMoved::Stop(why)) => return Err(why),
            Err(NotMoved::Refused(why)) => {
                return match repo.tip(&settings.collecting)? {
                    now if now == merge => self.merged(entry),
                    now if now != before => self.requeue(entry),
                    _ => Err(why),
                }
            }
        }
        (self.on_step)(entry.id, Step::BranchMoved);
        self.merged(entry)
    }

    fn merged(&self, entry: &MergeEntry) -> Result<(), String> {
        let id = entry.id;
        self.store
            .run("record a merge", move |s| s.finish_merged(id))?;
        (self.on_step)(id, Step::Finished);
        Ok(())
    }

    fn requeue(&self, entry: &MergeEntry) -> Result<(), String> {
        let id = entry.id;
        self.store
            .run("queue a merge again", move |s| s.requeue_merge(id))
    }

    fn aside(
        &self,
        entry: &MergeEntry,
        state: MergeState,
        before: &str,
        exit_code: Option<i32>,
        output: String,
    ) -> Result<(), String> {
        let (id, before) = (entry.id, before.to_owned());
        self.store.run("set a branch aside", move |s| {
            s.finish_unmoved(id, state, &before, exit_code, &output)
        })?;
        (self.on_step)(id, Step::Finished);
        Ok(())
    }
}
