use std::path::{Path, PathBuf};

use rusqlite::{params, OptionalExtension};

use super::{redact, Result, Store, StoreError};

/// Where a queued branch stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeState {
    Queued,
    Testing,
    Passed,
    Merged,
    AlreadyMerged,
    Conflict,
    TestsFailed,
    TimedOut,
    Unmergeable,
}

impl MergeState {
    pub const ALL: [MergeState; 9] = [
        MergeState::Queued,
        MergeState::Testing,
        MergeState::Passed,
        MergeState::Merged,
        MergeState::AlreadyMerged,
        MergeState::Conflict,
        MergeState::TestsFailed,
        MergeState::TimedOut,
        MergeState::Unmergeable,
    ];

    /// Returns the name the store keeps for this state.
    pub fn as_str(self) -> &'static str {
        match self {
            MergeState::Queued => "queued",
            MergeState::Testing => "testing",
            MergeState::Passed => "passed",
            MergeState::Merged => "merged",
            MergeState::AlreadyMerged => "already_merged",
            MergeState::Conflict => "conflict",
            MergeState::TestsFailed => "tests_failed",
            MergeState::TimedOut => "timed_out",
            MergeState::Unmergeable => "unmergeable",
        }
    }

    /// Reads a stored name.
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.as_str() == raw)
    }

    /// Returns whether the queue has nothing left to do for the branch.
    pub fn is_final(self) -> bool {
        !matches!(
            self,
            MergeState::Queued | MergeState::Testing | MergeState::Passed
        )
    }
}

/// What the user chose for one queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeQueueSettings {
    pub repo: PathBuf,
    pub collecting: String,
    pub test_command: String,
    pub timeout_secs: u64,
    pub readable: Vec<PathBuf>,
    pub resolver: Option<String>,
}

/// One stored queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeQueue {
    pub id: String,
    pub settings: MergeQueueSettings,
    pub stopped: bool,
}

/// What an agent made of a branch that could not be merged, or only with failing tests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resolution {
    pub tries: u32,
    pub working: bool,
    pub answer: Option<String>,
    pub note: String,
    pub test_changes: String,
}

/// One branch in a queue and what became of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeEntry {
    pub id: i64,
    pub queue_id: String,
    pub branch: String,
    pub branch_tip: String,
    pub state: MergeState,
    pub before_commit: Option<String>,
    pub merge_commit: Option<String>,
    pub after_commit: Option<String>,
    pub test_command: Option<String>,
    pub exit_code: Option<i32>,
    pub output_tail: String,
    pub queued_at: i64,
    pub tests_started_at: Option<i64>,
    pub tests_ended_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub resolution: Resolution,
}

const QUEUE_COLUMNS: &str =
    "id, repo, collecting, test_command, timeout_secs, readable, stopped, resolver";

const ENTRY_COLUMNS: &str = "id, queue_id, branch, branch_tip, state, before_commit,
    merge_commit, after_commit, test_command, exit_code, output_tail, queued_at,
    tests_started_at, tests_ended_at, finished_at, resolve_tries, resolving, resolve_commit,
    resolve_note, resolve_diff";

const UNFINISHED: &str = "state IN ('queued', 'testing', 'passed')";

/// Reads a stored text column that must parse, as SQLite's own error when it does not.
fn unreadable(column: usize, why: impl Into<String>) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        column,
        rusqlite::types::Type::Text,
        why.into().into(),
    )
}

fn row_to_queue(r: &rusqlite::Row<'_>) -> rusqlite::Result<MergeQueue> {
    let timeout: i64 = r.get(4)?;
    let readable: String = r.get(5)?;
    Ok(MergeQueue {
        id: r.get(0)?,
        settings: MergeQueueSettings {
            repo: PathBuf::from(r.get::<_, String>(1)?),
            collecting: r.get(2)?,
            test_command: r.get(3)?,
            timeout_secs: u64::try_from(timeout).unwrap_or(1),
            readable: serde_json::from_str(&readable).map_err(|e| unreadable(5, e.to_string()))?,
            resolver: r.get(7)?,
        },
        stopped: r.get(6)?,
    })
}

fn row_to_entry(r: &rusqlite::Row<'_>) -> rusqlite::Result<MergeEntry> {
    let state: String = r.get(4)?;
    Ok(MergeEntry {
        id: r.get(0)?,
        queue_id: r.get(1)?,
        branch: r.get(2)?,
        branch_tip: r.get(3)?,
        state: MergeState::parse(&state)
            .ok_or_else(|| unreadable(4, format!("unknown merge queue state: {state}")))?,
        before_commit: r.get(5)?,
        merge_commit: r.get(6)?,
        after_commit: r.get(7)?,
        test_command: r.get(8)?,
        exit_code: r.get(9)?,
        output_tail: r.get(10)?,
        queued_at: r.get(11)?,
        tests_started_at: r.get(12)?,
        tests_ended_at: r.get(13)?,
        finished_at: r.get(14)?,
        resolution: Resolution {
            tries: r.get(15)?,
            working: r.get(16)?,
            answer: r.get(17)?,
            note: r.get(18)?,
            test_changes: r.get(19)?,
        },
    })
}

/// Returns a path as the text the store keeps.
fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| StoreError::Failed(format!("{} is not valid UTF-8", path.display())))
}

impl Store {
    /// Creates the queue of a repository's collecting branch, or changes its settings.
    pub fn save_merge_queue(&self, settings: &MergeQueueSettings) -> Result<String> {
        if redact(&settings.test_command) != settings.test_command {
            return Err(StoreError::Failed(
                "The test command looks like it holds a secret or token".to_owned(),
            ));
        }
        for path in &settings.readable {
            path_text(path)?;
        }
        let readable = serde_json::to_string(&settings.readable)?;
        let timeout = i64::try_from(settings.timeout_secs)
            .map_err(|_| StoreError::Failed("The test time limit is too long".to_owned()))?;
        let id = self.new_id()?;
        let now = self.now();
        self.conn
            .query_row(
                "INSERT INTO merge_queues
                     (id, repo, collecting, test_command, timeout_secs, readable, created_at,
                      updated_at, resolver)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8)
                 ON CONFLICT (repo, collecting) DO UPDATE SET
                     test_command = excluded.test_command, timeout_secs = excluded.timeout_secs,
                     readable = excluded.readable, updated_at = excluded.updated_at,
                     resolver = excluded.resolver
                 RETURNING id",
                params![
                    id,
                    path_text(&settings.repo)?,
                    settings.collecting,
                    settings.test_command,
                    timeout,
                    readable,
                    now,
                    settings.resolver
                ],
                |r| r.get(0),
            )
            .map_err(Into::into)
    }

    /// Fetches one queue.
    pub fn merge_queue(&self, id: &str) -> Result<Option<MergeQueue>> {
        let sql = format!("SELECT {QUEUE_COLUMNS} FROM merge_queues WHERE id = ?1");
        Ok(self
            .conn
            .query_row(&sql, params![id], row_to_queue)
            .optional()?)
    }

    /// Returns every queue, the one set up or changed last first.
    pub fn merge_queues(&self) -> Result<Vec<MergeQueue>> {
        self.queues_where("ORDER BY updated_at DESC, rowid DESC")
    }

    /// Returns the queues with a branch to merge that the user did not stop, to continue after a restart.
    pub fn unfinished_merge_queues(&self) -> Result<Vec<MergeQueue>> {
        self.queues_where(&format!(
            "WHERE stopped = 0
                 AND id IN (SELECT queue_id FROM merge_queue_entries WHERE {UNFINISHED})
             ORDER BY created_at, id"
        ))
    }

    /// Records whether the user stopped a queue, which then waits until it is started again.
    pub fn set_merge_queue_stopped(&self, id: &str, stopped: bool) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE merge_queues SET stopped = ?2 WHERE id = ?1",
            params![id, stopped],
        )?;
        if changed == 1 {
            Ok(())
        } else {
            Err(StoreError::NotFound(format!("merge queue {id}")))
        }
    }

    /// Returns a text that changes whenever a queue or the state of one of its branches does.
    pub fn merge_queues_mark(&self) -> Result<String> {
        Ok(self.conn.query_row(
            "SELECT COALESCE((SELECT group_concat(id || ' ' || stopped || ' ' || updated_at)
                              FROM merge_queues), '')
                 || '/' ||
                 COALESCE((SELECT group_concat(id || ' ' || state || ' ' || COALESCE(merge_commit, '')
                                               || ' ' || resolve_tries || resolving)
                           FROM merge_queue_entries), '')",
            [],
            |r| r.get(0),
        )?)
    }

    /// Removes a queue the user stopped, with its list of branches.
    pub fn remove_merge_queue(&self, id: &str) -> Result<()> {
        let changed = self.conn.execute(
            "DELETE FROM merge_queues WHERE id = ?1 AND stopped = 1",
            params![id],
        )?;
        if changed == 1 {
            Ok(())
        } else {
            Err(StoreError::NotFound(format!("stopped merge queue {id}")))
        }
    }

    /// Removes a branch from its queue's list, once it is finished or the queue is stopped.
    pub fn remove_merge_entry(&self, entry: i64) -> Result<()> {
        let changed = self.conn.execute(
            &format!(
                "DELETE FROM merge_queue_entries WHERE id = ?1
                     AND (NOT {UNFINISHED}
                          OR queue_id IN (SELECT id FROM merge_queues WHERE stopped = 1))"
            ),
            params![entry],
        )?;
        one_entry(changed, entry)
    }

    fn queues_where(&self, rest: &str) -> Result<Vec<MergeQueue>> {
        let sql = format!("SELECT {QUEUE_COLUMNS} FROM merge_queues {rest}");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_queue)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Adds a branch at `tip` to the end of a queue, or returns its entry still waiting there.
    pub fn enqueue_merge(&self, queue_id: &str, branch: &str, tip: &str) -> Result<i64> {
        self.atomically(|s| {
            let waiting = s
                .conn
                .query_row(
                    &format!(
                        "SELECT id FROM merge_queue_entries
                         WHERE queue_id = ?1 AND branch = ?2 AND branch_tip = ?3 AND {UNFINISHED}"
                    ),
                    params![queue_id, branch, tip],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(id) = waiting {
                return Ok(id);
            }
            s.conn.execute(
                "INSERT INTO merge_queue_entries (queue_id, branch, branch_tip, state, queued_at)
                 VALUES (?1, ?2, ?3, 'queued', ?4)",
                params![queue_id, branch, tip, s.now()],
            )?;
            Ok(s.conn.last_insert_rowid())
        })
    }

    /// Returns every branch of a queue, in the order they joined it.
    pub fn merge_entries(&self, queue_id: &str) -> Result<Vec<MergeEntry>> {
        let sql = format!(
            "SELECT {ENTRY_COLUMNS} FROM merge_queue_entries WHERE queue_id = ?1 ORDER BY id"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![queue_id], row_to_entry)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Returns the oldest branch of a queue that is not finished.
    pub fn next_merge(&self, queue_id: &str) -> Result<Option<MergeEntry>> {
        let sql = format!(
            "SELECT {ENTRY_COLUMNS} FROM merge_queue_entries
             WHERE queue_id = ?1 AND {UNFINISHED} ORDER BY id LIMIT 1"
        );
        Ok(self
            .conn
            .query_row(&sql, params![queue_id], row_to_entry)
            .optional()?)
    }

    /// Records the merge commit whose tests are about to run.
    pub fn start_merge_tests(
        &self,
        entry: i64,
        before: &str,
        merge: &str,
        command: &str,
    ) -> Result<()> {
        let changed = self.conn.execute(
            &format!(
                "UPDATE merge_queue_entries SET state = 'testing', before_commit = ?2,
                     merge_commit = ?3, test_command = ?4, exit_code = NULL, output_tail = '',
                     tests_started_at = ?5, tests_ended_at = NULL
                 WHERE id = ?1 AND {UNFINISHED}"
            ),
            params![entry, before, merge, command, self.now()],
        )?;
        one_entry(changed, entry)
    }

    /// Records that the tests of an entry's merge commit passed.
    pub fn pass_merge_tests(&self, entry: i64, output: &str) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE merge_queue_entries SET state = 'passed', exit_code = 0, output_tail = ?2,
                 tests_ended_at = ?3
             WHERE id = ?1 AND state = 'testing'",
            params![entry, redact(output), self.now()],
        )?;
        one_entry(changed, entry)
    }

    /// Puts an unfinished entry back to be merged and tested again, keeping its place.
    pub fn requeue_merge(&self, entry: i64) -> Result<()> {
        let changed = self.conn.execute(
            &format!(
                "UPDATE merge_queue_entries SET state = 'queued', before_commit = NULL,
                     merge_commit = NULL, test_command = NULL, exit_code = NULL, output_tail = '',
                     tests_started_at = NULL, tests_ended_at = NULL
                 WHERE id = ?1 AND {UNFINISHED}"
            ),
            params![entry],
        )?;
        one_entry(changed, entry)
    }

    /// Records that a passed entry's merge commit is on the collecting branch.
    pub fn finish_merged(&self, entry: i64) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE merge_queue_entries SET state = 'merged', after_commit = merge_commit,
                 finished_at = ?2, resolving = 0
             WHERE id = ?1 AND state = 'passed'",
            params![entry, self.now()],
        )?;
        one_entry(changed, entry)
    }

    /// Finishes an entry that left the collecting branch at `tip`, with its output.
    pub fn finish_unmoved(
        &self,
        entry: i64,
        state: MergeState,
        tip: &str,
        exit_code: Option<i32>,
        output: &str,
    ) -> Result<()> {
        if !state.is_final() || state == MergeState::Merged {
            return Err(StoreError::Failed(format!(
                "{} is not how a branch is set aside",
                state.as_str()
            )));
        }
        let now = self.now();
        let changed = self.conn.execute(
            &format!(
                "UPDATE merge_queue_entries SET
                     tests_ended_at = CASE WHEN state = 'testing' THEN ?6 ELSE tests_ended_at END,
                     state = ?2, before_commit = ?3, after_commit = ?3, exit_code = ?4,
                     output_tail = ?5, finished_at = ?6, resolving = 0
                 WHERE id = ?1 AND {UNFINISHED}"
            ),
            params![entry, state.as_str(), tip, exit_code, redact(output), now],
        )?;
        one_entry(changed, entry)
    }

    /// Counts one more try of an agent at an entry, before the agent is started, up to `most`.
    pub fn start_resolution(&self, entry: i64, most: u32) -> Result<u32> {
        self.conn
            .query_row(
                &format!(
                    "UPDATE merge_queue_entries SET state = 'queued', resolving = 1,
                         resolve_tries = resolve_tries + 1, resolve_commit = NULL
                     WHERE id = ?1 AND {UNFINISHED} AND resolving = 0 AND resolve_tries < ?2
                     RETURNING resolve_tries"
                ),
                params![entry, most],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound(format!("merge queue entry {entry}")))
    }

    /// Keeps the commit an agent's answer became, which the tests still have to pass.
    pub fn keep_answer(&self, entry: i64, commit: &str, test_changes: &str) -> Result<()> {
        let changed = self.conn.execute(
            &format!(
                "UPDATE merge_queue_entries SET resolving = 0, resolve_commit = ?2,
                     resolve_note = '', resolve_diff = ?3
                 WHERE id = ?1 AND {UNFINISHED} AND resolving = 1"
            ),
            params![entry, commit, redact(test_changes)],
        )?;
        one_entry(changed, entry)
    }

    /// Records why an entry has no answer that may be merged, and puts it back in its place.
    pub fn refuse_answer(&self, entry: i64, why: &str, test_changes: Option<&str>) -> Result<()> {
        let changed = self.conn.execute(
            &format!(
                "UPDATE merge_queue_entries SET state = 'queued', resolving = 0,
                     resolve_commit = NULL, resolve_note = ?2,
                     resolve_diff = COALESCE(?3, resolve_diff)
                 WHERE id = ?1 AND {UNFINISHED}"
            ),
            params![entry, redact(why), test_changes.map(redact)],
        )?;
        one_entry(changed, entry)
    }

    /// Takes back an entry's open try, whose agent never started, and records why.
    pub fn take_back_resolution(&self, entry: i64, why: &str) -> Result<()> {
        let changed = self.conn.execute(
            &format!(
                "UPDATE merge_queue_entries SET resolving = 0, resolve_note = ?2,
                     resolve_tries = resolve_tries - 1
                 WHERE id = ?1 AND {UNFINISHED} AND resolving = 1"
            ),
            params![entry, redact(why)],
        )?;
        one_entry(changed, entry)
    }

    /// Returns the first prompt of the newest thread that worked on a branch in a worktree of its own.
    pub fn branch_task(&self, repo: &Path, branch: &str) -> Result<Option<String>> {
        let repo = path_text(repo)?;
        let mut stmt = self.conn.prepare(
            "SELECT t.id FROM threads t
             WHERE t.id IN (SELECT backing_thread_id FROM delegation_workers
                            WHERE json_valid(launch_json)
                              AND json_extract(launch_json, '$.branch') = ?1
                              AND json_extract(launch_json, '$.source_repo') = ?2)
                OR EXISTS (SELECT 1 FROM meta m
                           WHERE m.key = 'thread_worktree:' || t.id AND json_valid(m.value)
                             AND json_extract(m.value, '$.branch') = ?1
                             AND json_extract(m.value, '$.main_toplevel') = ?2)
             ORDER BY t.created_at DESC, t.rowid DESC",
        )?;
        let threads = stmt
            .query_map(params![branch, repo], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for thread in threads {
            if let Some(text) = self.first_prompt(&thread)? {
                return Ok(Some(text));
            }
        }
        Ok(None)
    }

    /// Returns the text of a thread's first user message.
    fn first_prompt(&self, thread: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT json_extract(said.envelope_json, '$.event.text')
                 FROM events asked JOIN events said
                   ON said.thread_id = asked.thread_id AND said.seq > asked.seq
                 WHERE asked.thread_id = ?1
                   AND json_extract(asked.envelope_json, '$.event.type') = 'item_started'
                   AND json_extract(asked.envelope_json, '$.event.kind') = 'user_message'
                   AND json_extract(said.envelope_json, '$.event.type') = 'content_snapshot'
                   AND json_extract(said.envelope_json, '$.item')
                       = json_extract(asked.envelope_json, '$.item')
                 ORDER BY asked.seq, said.seq LIMIT 1",
                params![thread],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten()
            .filter(|text| !text.trim().is_empty()))
    }
}

/// Refuses a write that did not change exactly the entry it was for.
fn one_entry(changed: usize, entry: i64) -> Result<()> {
    if changed == 1 {
        Ok(())
    } else {
        Err(StoreError::NotFound(format!("merge queue entry {entry}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> MergeQueueSettings {
        MergeQueueSettings {
            repo: PathBuf::from("/r/main"),
            collecting: "sprint".into(),
            test_command: "make test".into(),
            timeout_secs: 60,
            readable: vec![PathBuf::from("/opt/tools")],
            resolver: None,
        }
    }

    #[test]
    fn every_state_reads_back_and_the_store_accepts_each() {
        for state in MergeState::ALL {
            match state {
                MergeState::Queued
                | MergeState::Testing
                | MergeState::Passed
                | MergeState::Merged
                | MergeState::AlreadyMerged
                | MergeState::Conflict
                | MergeState::TestsFailed
                | MergeState::TimedOut
                | MergeState::Unmergeable => {}
            }
            assert_eq!(MergeState::parse(state.as_str()), Some(state));
            assert!(crate::store::schema_v15::SCHEMA_V15.contains(&format!("'{}'", state.as_str())));
        }
        assert_eq!(MergeState::parse("other"), None);
    }

    #[test]
    fn a_queue_is_one_per_branch_and_its_settings_change_in_place() {
        let s = Store::open_in_memory().expect("store");
        let id = s.save_merge_queue(&settings()).expect("save");
        let changed = MergeQueueSettings {
            test_command: "make check".into(),
            ..settings()
        };
        assert_eq!(s.save_merge_queue(&changed).expect("again"), id);
        assert_eq!(
            s.merge_queue(&id).expect("read").expect("there").settings,
            changed
        );
        let other = MergeQueueSettings {
            collecting: "other".into(),
            ..settings()
        };
        assert_ne!(s.save_merge_queue(&other).expect("other"), id);
        assert!(s.unfinished_merge_queues().expect("none").is_empty());
    }

    #[test]
    fn a_queue_the_user_stopped_is_not_continued_until_it_is_started() {
        let s = Store::open_in_memory().expect("store");
        let q = s.save_merge_queue(&settings()).expect("save");
        s.enqueue_merge(&q, "feat", "aaa").expect("join");
        s.set_merge_queue_stopped(&q, true).expect("stop");
        assert!(s.unfinished_merge_queues().expect("read").is_empty());
        s.save_merge_queue(&settings()).expect("save again");
        let listed = s.merge_queues().expect("list");
        assert!(listed[0].stopped, "its settings changed, not its state");
        s.set_merge_queue_stopped(&q, false).expect("start");
        assert_eq!(s.unfinished_merge_queues().expect("read").len(), 1);
        assert!(s.set_merge_queue_stopped("gone", true).is_err());
    }

    #[test]
    fn only_finished_branches_and_stopped_queues_are_removed_and_each_change_is_marked() {
        let s = Store::open_in_memory().expect("store");
        let mut marks = vec![s.merge_queues_mark().expect("mark")];
        let mut changed = |s: &Store| {
            let mark = s.merge_queues_mark().expect("mark");
            assert!(!marks.contains(&mark), "{mark}");
            marks.push(mark);
        };
        let q = s.save_merge_queue(&settings()).expect("save");
        changed(&s);
        let done = s.enqueue_merge(&q, "done", "aaa").expect("join");
        let waits = s.enqueue_merge(&q, "waits", "bbb").expect("join");
        changed(&s);
        s.finish_unmoved(done, MergeState::Conflict, "ccc", None, "CONFLICT")
            .expect("aside");
        changed(&s);
        assert!(s.remove_merge_entry(waits).is_err());
        assert!(s.remove_merge_queue(&q).is_err());
        s.remove_merge_entry(done).expect("finished");
        changed(&s);
        s.set_merge_queue_stopped(&q, true).expect("stop");
        changed(&s);
        s.remove_merge_entry(waits).expect("stopped");
        s.enqueue_merge(&q, "again", "ddd").expect("join");
        s.remove_merge_queue(&q).expect("stopped queue");
        assert!(s.merge_queues().expect("list").is_empty());
        assert!(s.merge_entries(&q).expect("entries").is_empty());
    }

    #[test]
    fn a_waiting_commit_joins_once_and_may_join_again_after_it_was_set_aside() {
        let s = Store::open_in_memory().expect("store");
        let q = s.save_merge_queue(&settings()).expect("save");
        let first = s.enqueue_merge(&q, "feat", "aaa").expect("join");
        assert_eq!(s.enqueue_merge(&q, "feat", "aaa").expect("again"), first);
        let newer = s.enqueue_merge(&q, "feat", "bbb").expect("newer");
        assert_ne!(newer, first);
        s.finish_unmoved(first, MergeState::Conflict, "ccc", None, "CONFLICT")
            .expect("aside");
        assert_eq!(
            s.next_merge(&q).expect("next").map(|e| e.id),
            Some(newer),
            "the queue goes on"
        );
        assert_ne!(s.enqueue_merge(&q, "feat", "aaa").expect("retry"), first);
        assert_eq!(s.unfinished_merge_queues().expect("list")[0].id, q);
    }

    #[test]
    fn a_try_is_counted_before_its_agent_and_only_an_open_one_takes_an_answer() {
        let s = Store::open_in_memory().expect("store");
        let q = s.save_merge_queue(&settings()).expect("save");
        let e = s.enqueue_merge(&q, "feat", "aaa").expect("join");
        let read = || s.merge_entries(&q).expect("read").remove(0);
        assert!(s.keep_answer(e, "ccc", "").is_err(), "no agent is at work");
        assert_eq!(s.start_resolution(e, 2).expect("first"), 1);
        s.take_back_resolution(e, "no agent").expect("take back");
        assert!(s.take_back_resolution(e, "twice").is_err());
        assert_eq!(
            (read().resolution.tries, read().resolution.working),
            (0, false)
        );
        assert_eq!(s.start_resolution(e, 2).expect("first again"), 1);
        assert!(read().resolution.working);
        assert!(s.start_resolution(e, 2).is_err(), "one agent for one try");
        let secret = format!("ghp_{}", "a1B2".repeat(9));
        s.refuse_answer(e, &format!("no {secret}"), Some(&format!("+ {secret}")))
            .expect("refuse");
        let refused = read().resolution;
        assert!(!refused.working && refused.answer.is_none());
        assert!(!format!("{refused:?}").contains(&secret));
        assert_eq!(s.start_resolution(e, 2).expect("second"), 2);
        s.keep_answer(e, "ccc", "+ test").expect("keep");
        let kept = read().resolution;
        assert_eq!(kept.answer.as_deref(), Some("ccc"));
        assert_eq!((kept.tries, kept.note.as_str()), (2, ""));
        s.refuse_answer(e, "the tests fail", None).expect("refuse");
        assert_eq!(read().resolution.test_changes, "+ test");
        assert!(s.start_resolution(e, 2).is_err(), "no third try");
        s.finish_unmoved(e, MergeState::Conflict, "b", None, "CONFLICT")
            .expect("aside");
        assert!(s.refuse_answer(e, "late", None).is_err());
        assert_eq!(read().resolution.note, "the tests fail");
    }

    #[test]
    fn a_branchs_task_is_the_first_prompt_of_the_newest_thread_on_it() {
        let s = Store::open_in_memory().expect("store");
        let repo = Path::new("/r/main");
        let thread = |name: &str, branch: &str, main: &str| {
            let id = s.create_thread("/w", Some(name)).expect("thread");
            let info = serde_json::json!({"path": "/w", "branch": branch, "main_toplevel": main});
            s.set_meta(&format!("thread_worktree:{id}"), &info.to_string())
                .expect("meta");
            id
        };
        let said = |id: &str, text: &str| {
            s.append_user_message(id, None, text).expect("prompt");
        };
        let own = thread("own", "feat", "/r/main");
        assert_eq!(s.branch_task(repo, "feat").expect("read"), None);
        said(&own, "Add a door");
        said(&own, "And paint it");
        said(&thread("else", "feat", "/r/other"), "Not this one");
        let found = s.branch_task(repo, "feat").expect("read");
        assert_eq!(found.as_deref(), Some("Add a door"));
        assert_eq!(s.branch_task(repo, "other").expect("read"), None);

        let kid = s.create_thread("/w", Some("kid")).expect("kid");
        said(&kid, "Hang a bell");
        s.conn
            .execute_batch(&format!(
                "BEGIN;
                 INSERT INTO delegation_roots (id, root_thread_id, root_worker_id, task_state,
                     policy_json, continuation_budget, created_at, updated_at)
                     VALUES ('r1', '{own}', 'w_root', 'active', '{{}}', 3, 1, 2);
                 INSERT INTO delegation_workers (id, root_id, parent_id, origin, depth, name,
                     driver, profile_id, launch_json, backing_thread_id, state, workspace_json,
                     delegation_status, created_at, updated_at)
                     VALUES ('w_root', 'r1', NULL, 'root', 0, 'root', 'claude', 'p', '{{}}', NULL,
                             'running', '{{}}', 'available', 1, 2),
                            ('w_kid', 'r1', 'w_root', 'supervised', 1, 'kid', 'codex', 'p',
                             '{{\"branch\":\"bell\",\"source_repo\":\"/r/main\"}}',
                             '{kid}', 'closed', '{{}}', 'available', 1, 2);
                 COMMIT;"
            ))
            .expect("workers");
        let found = s.branch_task(repo, "bell").expect("read");
        assert_eq!(found.as_deref(), Some("Hang a bell"));
    }

    #[test]
    fn output_is_stored_redacted_and_a_finished_entry_never_changes() {
        let s = Store::open_in_memory().expect("store");
        let q = s.save_merge_queue(&settings()).expect("save");
        let e = s.enqueue_merge(&q, "feat", "aaa").expect("join");
        assert!(s.finish_merged(e).is_err(), "never tested");
        s.start_merge_tests(e, "before", "merge", "make test")
            .expect("start");
        let secret = format!("ghp_{}", "a1B2".repeat(9));
        s.pass_merge_tests(e, &format!("token {secret}"))
            .expect("pass");
        s.finish_merged(e).expect("merged");
        let done = &s.merge_entries(&q).expect("read")[0];
        assert!(!done.output_tail.contains(&secret), "{}", done.output_tail);
        assert_eq!(done.after_commit.as_deref(), Some("merge"));
        assert!(done.tests_ended_at >= done.tests_started_at);
        assert!(done.finished_at.is_some());
        assert!(s.requeue_merge(e).is_err());
        assert!(s
            .finish_unmoved(e, MergeState::Conflict, "x", None, "")
            .is_err());
        assert!(s.start_merge_tests(e, "b", "m", "c").is_err());
        assert!(s
            .save_merge_queue(&MergeQueueSettings {
                test_command: format!("T={secret} make"),
                ..settings()
            })
            .is_err());
    }
}
