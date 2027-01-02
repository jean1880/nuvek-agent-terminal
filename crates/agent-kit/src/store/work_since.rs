use std::path::PathBuf;

use rusqlite::{params, OptionalExtension};

use super::{thread_worktree_key, Result, Store};
use crate::session_worktrees::lease_of;
use crate::worktree::{worker_branch, WorktreeInfo};

/// How the last run of a task's agent stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskRun {
    Never,
    Active,
    Completed,
    Interrupted,
    Failed,
    Lost,
}

/// What git says of the branch an agent worked on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchWork {
    Unread,
    Gone,
    Unbased,
    Empty,
    Uncommitted,
    Committed,
}

/// The branch an agent has to itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskBranch {
    pub name: String,
    pub repo: PathBuf,
    pub worktree: PathBuf,
    pub base: Option<String>,
    pub work: BranchWork,
    pub elsewhere: bool,
}

/// The tokens an agent's finished turns reported.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TaskTokens {
    pub known: u64,
    pub reported_turns: u32,
    pub silent_turns: u32,
}

/// A delegated worker or a worktree thread, and what it did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkTask {
    pub thread: String,
    pub thread_title: String,
    pub archived: bool,
    pub worker: Option<String>,
    pub parent: Option<String>,
    pub events_in: String,
    pub name: String,
    pub started: bool,
    pub asks: bool,
    pub run: TaskRun,
    pub reason: Option<String>,
    pub began_at: i64,
    pub last_at: i64,
    pub tokens: TaskTokens,
    pub branch: Option<TaskBranch>,
    pub recent: bool,
}

impl WorkTask {
    /// Returns whether `entry` of `queue` is this task's branch.
    pub fn queued_as(&self, queue: &WorkQueue, entry: &WorkEntry) -> bool {
        self.branch.as_ref().is_some_and(|branch| {
            branch.name == entry.branch && (self.worker.is_some() || branch.repo == queue.repo)
        })
    }
}

/// The newest entry of one branch in a merge queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkEntry {
    pub id: i64,
    pub branch: String,
    pub branch_tip: String,
    pub tip_now: Option<String>,
    pub state: String,
    pub exit_code: Option<i32>,
    pub queued_at: i64,
    pub tests_started_at: Option<i64>,
    pub tests_ended_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub merged_at: Option<i64>,
    pub recent: bool,
}

/// A merge queue with the newest entry of each of its branches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkQueue {
    pub id: String,
    pub repo: PathBuf,
    pub collecting: String,
    pub collecting_now: Option<String>,
    pub stopped: bool,
    pub timeout_secs: u64,
    pub last_merge: Option<(i64, String)>,
    pub entries: Vec<WorkEntry>,
}

/// What agents and merge queues did since a time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkSince {
    pub tasks: Vec<WorkTask>,
    pub queues: Vec<WorkQueue>,
}

const ENTRIES_SQL: &str = "
SELECT e.id, e.branch, e.branch_tip, e.state, e.exit_code, e.queued_at, e.tests_started_at,
       e.tests_ended_at, e.finished_at,
       (SELECT MAX(m.finished_at) FROM merge_queue_entries m
        WHERE m.queue_id = e.queue_id AND m.branch = e.branch AND m.state = 'merged')
FROM merge_queue_entries e
WHERE e.id IN (SELECT MAX(id) FROM merge_queue_entries WHERE queue_id = ?1 GROUP BY branch)
ORDER BY e.id";

const WORKERS_SQL: &str = "
SELECT w.id, w.parent_id, w.name, w.state, w.workspace_json, w.backing_thread_id, w.last_activity,
       w.created_at, t.id, t.title, t.archived, t.cwd, r.state, r.terminal_reason, r.created_at,
       r.updated_at,
       CASE WHEN json_valid(w.launch_json) THEN json_extract(w.launch_json, '$.branch') END
FROM delegation_workers w
JOIN delegation_roots d ON d.id = w.root_id
JOIN threads t ON t.id = d.root_thread_id
LEFT JOIN delegation_runs r ON r.id = (SELECT l.id FROM delegation_runs l
    WHERE l.worker_id = w.id ORDER BY l.created_at DESC, l.rowid DESC LIMIT 1)
WHERE w.origin = 'supervised'
ORDER BY w.created_at, w.rowid";

const WORKTREE_THREADS_SQL: &str = "
SELECT t.id, t.title, t.archived, t.created_at, m.value
FROM threads t
JOIN meta m ON m.key = ?1 || t.id
WHERE NOT EXISTS (SELECT 1 FROM delegation_workers w WHERE w.backing_thread_id = t.id)
ORDER BY t.created_at, t.rowid";

const TOKENS_SQL: &str = "
SELECT json_extract(envelope_json, '$.event.usage.input_tokens'),
       json_extract(envelope_json, '$.event.usage.output_tokens')
FROM events
WHERE thread_id = ?1 AND json_extract(envelope_json, '$.event.type') = 'turn_completed'
  AND at >= ?2";

const LAST_TURN_SQL: &str = "
SELECT json_extract(envelope_json, '$.event.type'), json_extract(envelope_json, '$.event.state'),
       json_extract(envelope_json, '$.event.error'), at
FROM events
WHERE thread_id = ?1
  AND json_extract(envelope_json, '$.event.type') IN ('turn_started', 'turn_completed')
ORDER BY seq DESC LIMIT 1";

const STARTED_SQL: &str = "
SELECT EXISTS (SELECT 1 FROM events WHERE thread_id = ?1
    AND json_extract(envelope_json, '$.event.type') = 'turn_started')";

const LAST_EVENT_SQL: &str = "SELECT at FROM events WHERE thread_id = ?1 ORDER BY seq DESC LIMIT 1";

/// A delegated worker's row with its thread and its last run.
struct WorkerFacts {
    id: String,
    parent: Option<String>,
    name: String,
    state: String,
    workspace: String,
    lease_branch: Option<String>,
    backing: Option<String>,
    said: Option<String>,
    created_at: i64,
    thread: String,
    title: String,
    archived: bool,
    cwd: String,
    run: Option<RunFacts>,
}

/// A worker's last run.
struct RunFacts {
    state: String,
    reason: Option<String>,
    began_at: i64,
    changed_at: i64,
}

fn worker_facts(r: &rusqlite::Row<'_>) -> rusqlite::Result<WorkerFacts> {
    let run = match r.get::<_, Option<String>>(12)? {
        Some(state) => Some(RunFacts {
            state,
            reason: r.get(13)?,
            began_at: r.get(14)?,
            changed_at: r.get(15)?,
        }),
        None => None,
    };
    Ok(WorkerFacts {
        id: r.get(0)?,
        parent: r.get(1)?,
        name: r.get(2)?,
        state: r.get(3)?,
        workspace: r.get(4)?,
        lease_branch: r.get(16)?,
        backing: r.get(5)?,
        said: r.get(6)?,
        created_at: r.get(7)?,
        thread: r.get(8)?,
        title: r.get(9)?,
        archived: r.get(10)?,
        cwd: r.get(11)?,
        run,
    })
}

/// Returns how a worker's last run stands, from its stored state and the worker's.
fn run_of(worker: &WorkerFacts) -> TaskRun {
    match worker.run.as_ref().map(|run| run.state.as_str()) {
        Some("reserved" | "starting" | "running" | "stopping") => TaskRun::Active,
        Some("completed") => TaskRun::Completed,
        Some("interrupted") => TaskRun::Interrupted,
        Some("failed") => TaskRun::Failed,
        Some(_) => TaskRun::Lost,
        None if worker.state == "failed" => TaskRun::Failed,
        None => TaskRun::Never,
    }
}

impl Store {
    /// Reads what agents and merge queues did since `since_ms`, and what was unfinished then.
    pub fn work_since(&self, since_ms: i64) -> Result<WorkSince> {
        let scope = self.scope(rusqlite::TransactionBehavior::Deferred)?;
        let queues = self.queues_since(since_ms)?;
        let mut tasks = self.worker_tasks(since_ms)?;
        tasks.extend(self.worktree_thread_tasks(since_ms)?);
        for task in &mut tasks {
            task.recent |= queues.iter().any(|queue| {
                let mut entries = queue.entries.iter();
                entries.any(|entry| entry.recent && task.queued_as(queue, entry))
            });
        }
        tasks.retain(|task| task.recent);
        for task in &mut tasks {
            task.tokens = self.tokens_since(&task.events_in, since_ms)?;
            task.started = task.started || self.has_started(&task.events_in)?;
        }
        scope.commit()?;
        Ok(WorkSince { tasks, queues })
    }

    fn queues_since(&self, since_ms: i64) -> Result<Vec<WorkQueue>> {
        let mut stmt = self.conn.prepare(ENTRIES_SQL)?;
        let mut queues = Vec::new();
        for queue in self.merge_queues()? {
            let rows = stmt.query_map(params![queue.id], |r| {
                let finished_at: Option<i64> = r.get(8)?;
                Ok(WorkEntry {
                    id: r.get(0)?,
                    branch: r.get(1)?,
                    branch_tip: r.get(2)?,
                    tip_now: None,
                    state: r.get(3)?,
                    exit_code: r.get(4)?,
                    queued_at: r.get(5)?,
                    tests_started_at: r.get(6)?,
                    tests_ended_at: r.get(7)?,
                    finished_at,
                    merged_at: r.get(9)?,
                    recent: finished_at.is_none_or(|at| at >= since_ms),
                })
            })?;
            let entries = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            let last_merge = self
                .conn
                .query_row(
                    "SELECT finished_at, after_commit FROM merge_queue_entries
                     WHERE queue_id = ?1 AND state = 'merged' AND finished_at IS NOT NULL
                         AND after_commit IS NOT NULL
                     ORDER BY finished_at DESC, id DESC LIMIT 1",
                    params![queue.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            queues.push(WorkQueue {
                id: queue.id,
                repo: queue.settings.repo,
                collecting: queue.settings.collecting,
                collecting_now: None,
                stopped: queue.stopped,
                timeout_secs: queue.settings.timeout_secs,
                last_merge,
                entries,
            });
        }
        Ok(queues)
    }

    fn worker_tasks(&self, since_ms: i64) -> Result<Vec<WorkTask>> {
        let mut stmt = self.conn.prepare(WORKERS_SQL)?;
        let workers = stmt
            .query_map([], worker_facts)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut tasks = Vec::new();
        for worker in workers {
            let run = run_of(&worker);
            let began_at = worker
                .run
                .as_ref()
                .map_or(worker.created_at, |r| r.began_at);
            let heard = match &worker.backing {
                Some(thread) => self.last_event_at(thread)?,
                None => None,
            };
            let last_at = heard.unwrap_or(0).max(began_at);
            let changed_at = worker.run.as_ref().map_or(0, |run| run.changed_at);
            let branch = lease_of(&worker.workspace).map(|(worktree, base)| TaskBranch {
                name: worker
                    .lease_branch
                    .unwrap_or_else(|| worker_branch(&worker.id)),
                repo: PathBuf::from(&worker.cwd),
                worktree,
                base,
                work: BranchWork::Unread,
                elsewhere: false,
            });
            let said = worker.said.filter(|_| worker.state == "failed");
            tasks.push(WorkTask {
                thread: worker.thread,
                thread_title: worker.title,
                archived: worker.archived,
                parent: worker.parent,
                events_in: worker.backing.unwrap_or_default(),
                name: worker.name,
                started: false,
                asks: run == TaskRun::Active && worker.state == "waiting",
                run,
                reason: worker.run.and_then(|run| run.reason).or(said),
                began_at,
                last_at,
                tokens: TaskTokens::default(),
                branch,
                recent: run == TaskRun::Active || last_at.max(changed_at) >= since_ms,
                worker: Some(worker.id),
            });
        }
        Ok(tasks)
    }

    fn worktree_thread_tasks(&self, since_ms: i64) -> Result<Vec<WorkTask>> {
        let mut stmt = self.conn.prepare(WORKTREE_THREADS_SQL)?;
        let rows = stmt
            .query_map(params![thread_worktree_key("")], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, bool>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut tasks = Vec::new();
        for (thread, title, archived, created_at, worktree) in rows {
            let Ok(info) = serde_json::from_str::<WorktreeInfo>(&worktree) else {
                continue;
            };
            let heard = self.last_event_at(&thread)?;
            let last_at = heard.unwrap_or(0).max(created_at);
            let (run, reason, began_at) = self.last_turn(&thread)?;
            tasks.push(WorkTask {
                events_in: thread.clone(),
                thread,
                thread_title: title.clone(),
                archived,
                worker: None,
                parent: None,
                name: title,
                started: run != TaskRun::Never,
                asks: false,
                run,
                reason,
                began_at: began_at.unwrap_or(created_at),
                last_at,
                tokens: TaskTokens::default(),
                branch: Some(TaskBranch {
                    name: info.branch,
                    repo: info
                        .main_toplevel
                        .canonicalize()
                        .unwrap_or(info.main_toplevel),
                    worktree: info.path,
                    base: info.base,
                    work: BranchWork::Unread,
                    elsewhere: false,
                }),
                recent: last_at >= since_ms,
            });
        }
        Ok(tasks)
    }

    fn last_event_at(&self, thread: &str) -> Result<Option<i64>> {
        Ok(self
            .conn
            .prepare_cached(LAST_EVENT_SQL)?
            .query_row(params![thread], |r| r.get(0))
            .optional()?)
    }

    fn has_started(&self, thread: &str) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(STARTED_SQL)?
            .query_row(params![thread], |r| r.get(0))?)
    }

    /// Returns how a thread's last turn stands, why it failed, and when that was.
    fn last_turn(&self, thread: &str) -> Result<(TaskRun, Option<String>, Option<i64>)> {
        let last = self
            .conn
            .prepare_cached(LAST_TURN_SQL)?
            .query_row(params![thread], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })
            .optional()?;
        let Some((kind, state, error, at)) = last else {
            return Ok((TaskRun::Never, None, None));
        };
        let run = match (kind.as_str(), state.as_deref()) {
            ("turn_started", _) => TaskRun::Active,
            (_, Some("completed")) => TaskRun::Completed,
            (_, Some("failed")) => TaskRun::Failed,
            _ => TaskRun::Interrupted,
        };
        Ok((run, error, Some(at)))
    }

    fn tokens_since(&self, thread: &str, since_ms: i64) -> Result<TaskTokens> {
        let mut tokens = TaskTokens::default();
        let mut stmt = self.conn.prepare_cached(TOKENS_SQL)?;
        let mut rows = stmt.query(params![thread, since_ms])?;
        while let Some(r) = rows.next()? {
            let counts = [r.get::<_, Option<i64>>(0)?, r.get(1)?]
                .map(|n: Option<i64>| n.and_then(|n| u64::try_from(n).ok()));
            if counts == [None, None] {
                tokens.silent_turns += 1;
                continue;
            }
            tokens.reported_turns += 1;
            for count in counts.into_iter().flatten() {
                tokens.known = tokens.known.saturating_add(count);
            }
        }
        Ok(tokens)
    }
}

#[cfg(test)]
mod tests {
    use agent_core::event::{Envelope, Event, TurnState, Usage};

    use super::super::{MergeQueueSettings, MergeState};
    use super::*;

    fn queue(s: &Store) -> String {
        s.save_merge_queue(&MergeQueueSettings {
            repo: PathBuf::from("/r/main"),
            collecting: "sprint".into(),
            test_command: "make test".into(),
            timeout_secs: 60,
            readable: Vec::new(),
            resolver: None,
        })
        .expect("queue")
    }

    /// Adds a supervised worker with a run of `state`, and returns its backing thread.
    fn worker(s: &Store, root: &str, id: &str, state: &str, at: i64) -> String {
        let backing = s.create_thread_at("/wt", None, at).expect("backing");
        s.conn
            .execute_batch(&format!(
                "BEGIN;
                 INSERT OR IGNORE INTO delegation_roots (id, root_thread_id, root_worker_id,
                     task_state, policy_json, continuation_budget, created_at, updated_at)
                     VALUES ('r1', '{root}', 'w_rootworker', 'active', '{{}}', 3, 1, 2);
                 INSERT OR IGNORE INTO delegation_workers (id, root_id, origin, depth, name, driver,
                     profile_id, launch_json, state, workspace_json, delegation_status, created_at,
                     updated_at)
                     VALUES ('w_rootworker', 'r1', 'root', 0, 'root', 'claude', 'p', '{{}}',
                             'running', '{{}}', 'available', 1, 2);
                 INSERT INTO delegation_workers (id, root_id, parent_id, origin, depth, name, driver,
                     profile_id, launch_json, backing_thread_id, state, workspace_json,
                     delegation_status, last_activity, created_at, updated_at)
                     VALUES ('{id}', 'r1', 'w_rootworker', 'supervised', 1, 'task {id}', 'codex',
                             'p', '{{}}', '{backing}', 'running',
                             '{{\"kind\":\"isolated_worktree\",\"path\":\"/wt/{id}\",\"base_commit\":\"abc\"}}',
                             'available', 'said', {at}, {at});
                 INSERT INTO delegation_runs (id, worker_id, process_generation, authority_epoch,
                     state, terminal_reason, created_at, updated_at)
                     VALUES ('r_run' || substr('{id}', 3), '{id}', 0, 0, '{state}', 'why', {at}, {at});
                 COMMIT;"
            ))
            .expect("worker");
        backing
    }

    fn event(s: &Store, thread: &str, event: Event, at: i64) {
        let seq = s
            .append_event(thread, None, &Envelope::new(event))
            .expect("event");
        s.conn
            .execute("UPDATE events SET at = ?2 WHERE seq = ?1", params![seq, at])
            .expect("time");
    }

    fn turn(s: &Store, thread: &str, usage: Option<(u64, u64)>, at: i64) {
        event(s, thread, Event::TurnStarted { model: None }, at - 1);
        let usage = usage.map(|(input, output)| Usage {
            input_tokens: Some(input),
            output_tokens: Some(output),
            ..Usage::default()
        });
        let done = Event::TurnCompleted {
            state: TurnState::Completed,
            usage,
            cost_usd: None,
            error: None,
            model: None,
            billing: None,
        };
        event(s, thread, done, at);
    }

    #[test]
    fn only_work_since_the_time_is_read_and_what_still_runs() {
        let s = Store::open_in_memory().expect("store");
        let root = s.create_thread("/r/main", Some("Lead")).expect("thread");
        worker(&s, &root, "w_old", "completed", 10);
        worker(&s, &root, "w_new", "completed", 200);
        worker(&s, &root, "w_stuck", "starting", 20);
        let heard = worker(&s, &root, "w_heard", "completed", 30);
        turn(&s, &heard, None, 150);
        let found = s.work_since(100).expect("read");
        let ids: Vec<_> = found
            .tasks
            .iter()
            .filter_map(|t| t.worker.as_deref())
            .collect();
        assert_eq!(ids, ["w_stuck", "w_heard", "w_new"]);
        let stuck = &found.tasks[0];
        assert_eq!((stuck.run, stuck.started), (TaskRun::Active, false));
        assert_eq!(
            stuck.last_at, 20,
            "a silent agent was last heard at its start"
        );
        assert!(found.tasks[1].started);
        assert_eq!(found.tasks[1].last_at, 150);
        assert_eq!(stuck.thread_title, "Lead");
        let branch = stuck.branch.as_ref().expect("branch");
        assert_eq!(branch.name, "agent-terminal/w_stuck");
        assert_eq!(branch.base.as_deref(), Some("abc"));
        assert!(s.work_since(1_000).expect("read").tasks.len() == 1);
    }

    #[test]
    fn a_restart_does_not_move_the_time_a_worker_was_last_heard() {
        let s = Store::open_in_memory().expect("store");
        let root = s.create_thread("/r/main", None).expect("thread");
        let backing = worker(&s, &root, "w_cutshort", "running", 10);
        event(&s, &backing, Event::TurnStarted { model: None }, 50);
        s.reconcile_delegation_after_restart().expect("restart");
        let found = s.work_since(1_000).expect("read");
        assert_eq!(found.tasks[0].run, TaskRun::Lost);
        assert_eq!(found.tasks[0].last_at, 50);
    }

    #[test]
    fn tokens_count_turns_since_the_time_and_tell_the_silent_ones() {
        let s = Store::open_in_memory().expect("store");
        let root = s.create_thread("/r/main", None).expect("thread");
        let backing = worker(&s, &root, "w_a", "completed", 10);
        turn(&s, &backing, Some((1_000, 1)), 50);
        turn(&s, &backing, Some((10, 5)), 150);
        turn(&s, &backing, None, 160);
        let tokens = s.work_since(100).expect("read").tasks[0].tokens;
        assert_eq!(
            tokens,
            TaskTokens {
                known: 15,
                reported_turns: 1,
                silent_turns: 1
            }
        );
    }

    #[test]
    fn a_branch_is_read_once_with_its_newest_entry_and_an_earlier_merge() {
        let s = Store::open_in_memory().expect("store");
        let q = queue(&s);
        let first = s.enqueue_merge(&q, "feat", "aaa").expect("join");
        s.start_merge_tests(first, "b", "merge", "make test")
            .expect("test");
        s.pass_merge_tests(first, "").expect("pass");
        s.finish_merged(first).expect("merged");
        let again = s.enqueue_merge(&q, "feat", "aaa").expect("join");
        s.finish_unmoved(again, MergeState::AlreadyMerged, "merge", None, "")
            .expect("already");
        s.enqueue_merge(&q, "waits", "bbb").expect("join");
        let found = s.work_since(0).expect("read");
        let entries = &found.queues[0].entries;
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].state, "already_merged");
        assert!(entries[0].merged_at.is_some());
        assert_eq!(
            found.queues[0].last_merge.as_ref().map(|m| m.1.as_str()),
            Some("merge")
        );
        let later = s.work_since(i64::MAX).expect("read");
        let recent: Vec<bool> = later.queues[0].entries.iter().map(|e| e.recent).collect();
        assert_eq!(recent, [false, true], "what still waits is never left out");
    }

    #[test]
    fn an_old_worker_is_read_when_its_branch_was_merged_since() {
        let s = Store::open_in_memory().expect("store");
        let root = s.create_thread("/r/main", None).expect("thread");
        worker(&s, &root, "w_old", "completed", 10);
        let q = queue(&s);
        s.enqueue_merge(&q, "agent-terminal/w_old", "aaa")
            .expect("join");
        let found = s.work_since(100).expect("read");
        assert_eq!(found.tasks.len(), 1);
        assert!(found.tasks[0].queued_as(&found.queues[0], &found.queues[0].entries[0]));
    }

    #[test]
    fn a_worker_is_read_with_the_branch_its_worktree_was_given() {
        let s = Store::open_in_memory().expect("store");
        let root = s.create_thread("/r/main", None).expect("thread");
        worker(&s, &root, "w_named", "completed", 10);
        s.conn
            .execute(
                "UPDATE delegation_workers SET launch_json = ?1 WHERE id = 'w_named'",
                params![r#"{"branch":"agent-terminal/w_another1"}"#],
            )
            .expect("launch");
        let q = queue(&s);
        s.enqueue_merge(&q, "agent-terminal/w_another1", "aaa")
            .expect("join");
        let found = s.work_since(0).expect("read");
        assert!(found.tasks[0].queued_as(&found.queues[0], &found.queues[0].entries[0]));
    }

    #[test]
    fn a_state_this_build_does_not_know_is_read_as_it_is() {
        let s = Store::open_in_memory().expect("store");
        let q = queue(&s);
        s.enqueue_merge(&q, "feat", "aaa").expect("join");
        s.conn
            .execute_batch(
                "PRAGMA ignore_check_constraints = ON;
                 UPDATE merge_queue_entries SET state = 'being_resolved'",
            )
            .expect("newer");
        let found = s.work_since(0).expect("read");
        assert_eq!(found.queues[0].entries[0].state, "being_resolved");
    }

    #[test]
    fn a_worktree_thread_is_a_task_and_other_threads_are_not() {
        let s = Store::open_in_memory().expect("store");
        s.create_thread("/r/main", Some("Plain")).expect("thread");
        let t = s.create_thread("/r/wt", Some("Tree")).expect("thread");
        let info = WorktreeInfo {
            path: "/r/wt".into(),
            branch: "feat".into(),
            main_toplevel: "/r/main".into(),
            base: Some("main".into()),
        };
        let json = serde_json::to_string(&info).expect("json");
        s.set_meta(&thread_worktree_key(&t), &json).expect("meta");
        s.append_event(&t, None, &Envelope::new(Event::TurnStarted { model: None }))
            .expect("turn");
        let q = queue(&s);
        s.enqueue_merge(&q, "feat", "aaa").expect("join");
        let found = s.work_since(0).expect("read");
        assert_eq!(found.tasks.len(), 1);
        let task = &found.tasks[0];
        assert_eq!((task.name.as_str(), task.run), ("Tree", TaskRun::Active));
        assert!(task.queued_as(&found.queues[0], &found.queues[0].entries[0]));
        s.append_event(
            &t,
            None,
            &Envelope::turn_completed(TurnState::Failed, Some("no quota")),
        )
        .expect("end");
        let task = s.work_since(0).expect("read").tasks.remove(0);
        assert_eq!(task.run, TaskRun::Failed);
        assert_eq!(task.reason.as_deref(), Some("no quota"));
    }
}
