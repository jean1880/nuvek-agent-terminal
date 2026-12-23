use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use agent_core::event::ChangeRecord;
use agent_core::remote::is_remote_cwd;
use rusqlite::{params, OptionalExtension};
use serde_json::Value;

use super::{schema_v11, Result, Store};
use crate::session_worktrees::lease_of;

const MAX_OTHER_THREADS: usize = 200;
const MAX_THREAD_ROWS: usize = 20_000;
const MAX_OWN_ROWS: usize = 40_000;
const MAX_OTHER_ROWS: usize = 60_000;

/// One stored event that says who worked in a folder.
#[derive(Debug, Clone, PartialEq)]
pub enum Work {
    TurnStarted,
    TurnEnded,
    SessionStarted(Option<String>),
    SessionEnded,
    Edit { item: String, input: Value },
    Done { item: String, completed: bool },
    Changes(ChangeRecord),
}

/// A [`Work`] with when it was stored, in milliseconds.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkRow {
    pub at: i64,
    pub work: Work,
}

/// What one thread did, oldest first, read whole from `whole_from` on.
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadWork {
    pub folder: Option<PathBuf>,
    pub last_at: i64,
    pub whole_from: i64,
    pub rows: Vec<WorkRow>,
}

/// What a thread with its workers and every other thread did, the others all read from `others_from` on.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkHistory {
    pub own: Vec<ThreadWork>,
    pub others: Vec<ThreadWork>,
    pub others_from: i64,
    pub created_at: Option<i64>,
}

/// Whose work to read and from when: `since`, or when the thread was made if that is earlier and `from_creation` is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkAsk {
    pub thread: Option<String>,
    pub since: i64,
    pub from_creation: bool,
    pub running_since: i64,
}

/// The rows a read of several threads may still take.
struct Budget(usize);

impl Store {
    /// What the asked thread, its workers and every other thread did, in one read.
    pub fn work_history(&self, ask: &WorkAsk) -> Result<WorkHistory> {
        self.work_history_within(ask, MAX_OTHER_THREADS, MAX_OTHER_ROWS)
    }

    fn work_history_within(
        &self,
        ask: &WorkAsk,
        max_others: usize,
        other_rows: usize,
    ) -> Result<WorkHistory> {
        let scope = self.scope(rusqlite::TransactionBehavior::Deferred)?;
        let created_at = match &ask.thread {
            Some(thread) => self
                .conn
                .query_row(
                    "SELECT created_at FROM threads WHERE id = ?1",
                    params![thread],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?,
            None => None,
        };
        let lower = match created_at {
            Some(created) if ask.from_creation => ask.since.min(created),
            _ => ask.since,
        };
        let own_threads = match &ask.thread {
            Some(thread) => self.own_threads(thread)?,
            None => Vec::new(),
        };
        let mut budget = Budget(MAX_OWN_ROWS);
        let mut own = Vec::new();
        for (id, lease) in &own_threads {
            let Some((cwd, last_at)) = self.folder_and_last(id)? else {
                continue;
            };
            own.push(self.thread_work(id, lease.clone().or(cwd), last_at, lower, &mut budget)?);
        }
        let mine: HashSet<&str> = own_threads.iter().map(|(id, _)| id.as_str()).collect();
        let leases = self.worker_leases()?;
        let mut stmt = self.conn.prepare(
            "SELECT id, cwd, updated_at FROM threads WHERE updated_at >= ?1
             ORDER BY updated_at DESC, id",
        )?;
        let mut rows = stmt.query(params![lower.min(ask.running_since)])?;
        let mut budget = Budget(other_rows);
        let mut others = Vec::new();
        let mut others_from = i64::MIN;
        while let Some(row) = rows.next()? {
            let (id, cwd, last_at): (String, String, i64) = (row.get(0)?, row.get(1)?, row.get(2)?);
            if mine.contains(id.as_str()) || is_remote_cwd(&cwd) {
                continue;
            }
            if others.len() >= max_others || budget.0 == 0 {
                others_from = last_at.saturating_add(1);
                break;
            }
            let folder = leases.get(&id).cloned().or_else(|| absolute(&cwd));
            others.push(self.thread_work(&id, folder, last_at, lower, &mut budget)?);
        }
        drop(rows);
        drop(stmt);
        scope.commit()?;
        Ok(WorkHistory {
            own,
            others,
            others_from,
            created_at,
        })
    }

    /// A thread and the backing threads of all its workers, newest worker first, each with its leased folder.
    fn own_threads(&self, thread: &str) -> Result<Vec<(String, Option<PathBuf>)>> {
        let mut out = vec![(thread.to_owned(), None)];
        let mut stmt = self.conn.prepare_cached(
            "SELECT w.backing_thread_id, w.workspace_json FROM delegation_workers w
             JOIN delegation_roots r ON r.id = w.root_id
             WHERE r.root_thread_id = ?1 AND w.backing_thread_id IS NOT NULL
               AND w.backing_thread_id <> ?1
             ORDER BY w.created_at DESC, w.rowid DESC",
        )?;
        let rows = stmt.query_map(params![thread], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, workspace) = row?;
            out.push((id, lease_of(&workspace).map(|(path, _)| path)));
        }
        Ok(out)
    }

    /// The folder each worker's backing thread was leased.
    fn worker_leases(&self) -> Result<HashMap<String, PathBuf>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT backing_thread_id, workspace_json FROM delegation_workers
             WHERE backing_thread_id IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = HashMap::new();
        for row in rows {
            let (id, workspace) = row?;
            if let Some((path, _)) = lease_of(&workspace) {
                out.insert(id, path);
            }
        }
        Ok(out)
    }

    /// A thread's stored folder and when it was last written.
    fn folder_and_last(&self, thread: &str) -> Result<Option<(Option<PathBuf>, i64)>> {
        Ok(self
            .conn
            .prepare_cached("SELECT cwd, updated_at FROM threads WHERE id = ?1")?
            .query_row(params![thread], |r| {
                Ok((absolute(&r.get::<_, String>(0)?), r.get(1)?))
            })
            .optional()?)
    }

    /// One thread's work back to the turn boundary before `lower`, within `budget`.
    fn thread_work(
        &self,
        thread: &str,
        folder: Option<PathBuf>,
        last_at: i64,
        lower: i64,
        budget: &mut Budget,
    ) -> Result<ThreadWork> {
        let limit = MAX_THREAD_ROWS.min(budget.0);
        let mut stmt = self.conn.prepare_cached(&work_sql())?;
        let mut found = stmt.query(params![thread])?;
        let mut rows: Vec<WorkRow> = Vec::new();
        let mut taken = 0;
        let mut oldest = last_at;
        let mut whole_from = i64::MIN;
        while let Some(row) = found.next()? {
            if taken >= limit {
                whole_from = oldest.saturating_add(1);
                break;
            }
            taken += 1;
            let at: i64 = row.get(0)?;
            oldest = at;
            let kind: String = row.get(1)?;
            let item: String = row.get::<_, Option<String>>(2)?.unwrap_or_default();
            let detail: Option<String> = row.get(3)?;
            let Some(work) = read_work(&kind, item, detail.as_deref()) else {
                continue;
            };
            let boundary = matches!(
                work,
                Work::TurnStarted | Work::TurnEnded | Work::SessionEnded
            );
            rows.push(WorkRow { at, work });
            if boundary && at < lower {
                whole_from = lower;
                break;
            }
        }
        budget.0 -= taken;
        rows.reverse();
        Ok(ThreadWork {
            folder,
            last_at,
            whole_from,
            rows,
        })
    }

    /// Makes sure the partial index over the events that say who worked in a folder exists.
    pub fn ensure_work_index(&self) -> Result<()> {
        if self.has_objects(&[schema_v11::WORK_INDEX])? {
            return Ok(());
        }
        let tx = self.write_txn()?;
        self.conn.execute_batch(&schema_v11::work_index_sql())?;
        tx.commit()
    }
}

/// `path` when it is absolute.
fn absolute(path: &str) -> Option<PathBuf> {
    Some(PathBuf::from(path)).filter(|p| p.is_absolute())
}

/// The query for one thread's work, newest first, repeating the index's term literally.
fn work_sql() -> String {
    format!(
        "SELECT at, json_extract(envelope_json, '$.event.type'),
                json_extract(envelope_json, '$.item'),
                CASE json_extract(envelope_json, '$.event.type')
                    WHEN 'session_started' THEN json_extract(envelope_json, '$.event.cwd')
                    WHEN 'item_started' THEN json_extract(envelope_json, '$.event.input')
                    WHEN 'item_completed' THEN json_extract(envelope_json, '$.event.status')
                    WHEN 'turn_changes' THEN json_extract(envelope_json, '$.event.record')
                END
         FROM events WHERE thread_id = ?1 AND {}
         ORDER BY seq DESC",
        schema_v11::WORK_TERM
    )
}

/// Reads one row's work; `None` for one that says nothing.
fn read_work(kind: &str, item: String, detail: Option<&str>) -> Option<Work> {
    Some(match kind {
        "turn_started" => Work::TurnStarted,
        "turn_completed" => Work::TurnEnded,
        "session_started" => Work::SessionStarted(detail.map(str::to_owned)),
        "session_exited" => Work::SessionEnded,
        "item_started" => Work::Edit {
            item,
            input: serde_json::from_str(detail?).ok()?,
        },
        "item_completed" => Work::Done {
            item,
            completed: detail == Some("completed"),
        },
        "turn_changes" => Work::Changes(serde_json::from_str(detail?).ok()?),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::event::{Envelope, Event, ItemKind, ItemStatus, TurnState};

    fn put(s: &Store, thread: &str, row: &Envelope, at: i64) {
        s.append_event(thread, None, row).expect("append");
        s.conn
            .execute(
                "UPDATE events SET at = ?1 WHERE seq = (SELECT MAX(seq) FROM events)",
                params![at],
            )
            .expect("date the event");
        s.conn
            .execute(
                "UPDATE threads SET updated_at = ?1 WHERE id = ?2",
                params![at, thread],
            )
            .expect("date the thread");
    }

    fn turn(s: &Store, thread: &str, since: i64, until: i64) {
        let command = Envelope::item_started("c", ItemKind::Command, "Bash", None, None);
        put(
            s,
            thread,
            &Envelope::new(Event::TurnStarted { model: None }),
            since,
        );
        put(s, thread, &command, since);
        put(
            s,
            thread,
            &Envelope::turn_completed(TurnState::Completed, None),
            until,
        );
    }

    fn ask(thread: &str, since: i64) -> WorkAsk {
        WorkAsk {
            thread: Some(thread.to_owned()),
            since,
            from_creation: false,
            running_since: i64::MAX,
        }
    }

    fn times(work: &ThreadWork) -> Vec<i64> {
        work.rows.iter().map(|r| r.at).collect()
    }

    fn changes(record: Option<ChangeRecord>) -> Envelope {
        Envelope::new(Event::TurnChanges {
            files: 1,
            added: 1,
            deleted: 0,
            paths: vec!["a.rs".into()],
            after: None,
            record,
        })
    }

    #[test]
    fn a_history_holds_each_threads_work_and_no_remote_one() {
        let s = Store::open_in_memory().expect("open");
        let own = s.create_thread("/w", None).expect("own");
        let other = s.create_thread("/w", None).expect("other");
        let remote = s.create_thread("ssh://box/w", None).expect("remote");
        for thread in [&own, &other, &remote] {
            turn(&s, thread, 10, 20);
        }
        let record = ChangeRecord {
            toplevel: "/w".into(),
            since: 10,
            until: 21,
            paths: vec!["a.rs".into()],
        };
        let input = serde_json::json!({"file_path": "a.rs"});
        let rows = [
            Envelope::item_started("e", ItemKind::FileChange, "Edit", Some(input.clone()), None),
            Envelope::item_completed("e", ItemStatus::Declined, None, None),
            changes(Some(record.clone())),
            changes(None),
        ];
        for row in rows {
            put(&s, &own, &row, 30);
        }
        let history = s.work_history(&ask(&own, i64::MIN)).expect("read");
        assert_eq!(history.own.len(), 1);
        assert_eq!(history.others.len(), 1);
        assert_eq!(history.own[0].folder, Some(PathBuf::from("/w")));
        let work: Vec<Work> = history.own[0].rows.iter().map(|r| r.work.clone()).collect();
        assert_eq!(
            work,
            [
                Work::TurnStarted,
                Work::TurnEnded,
                Work::Edit {
                    item: "e".into(),
                    input,
                },
                Work::Done {
                    item: "e".into(),
                    completed: false,
                },
                Work::Changes(record),
            ]
        );
        assert_eq!(history.others_from, i64::MIN);
        assert_eq!(history.own[0].whole_from, i64::MIN);

        let nobody = WorkAsk {
            thread: None,
            ..ask("", i64::MIN)
        };
        let history = s.work_history(&nobody).expect("read");
        assert!(history.own.is_empty());
        assert_eq!(history.others.len(), 2);
    }

    #[test]
    fn a_read_stops_at_the_turn_before_its_start_and_says_what_it_left_out() {
        let s = Store::open_in_memory().expect("open");
        let own = s.create_thread("/w", None).expect("own");
        for n in 0..5 {
            turn(&s, &own, n * 100, n * 100 + 50);
        }
        let history = s.work_history(&ask(&own, 320)).expect("read");
        assert_eq!(times(&history.own[0]), [300, 350, 400, 450]);
        assert_eq!(history.own[0].whole_from, 320);

        for _ in 0..3 {
            let other = s.create_thread("/w", None).expect("other");
            turn(&s, &other, 10, 20);
        }
        let all = ask(&own, 0);
        let history = s.work_history_within(&all, 2, 100).expect("read");
        assert_eq!(history.others.len(), 2);
        assert!(history.others_from > 0, "the third was not read");
        let history = s.work_history_within(&all, 9, 3).expect("read");
        assert_eq!(history.others.len(), 2);
        assert_eq!(history.others[1].whole_from, 21, "its start was cut");
        assert!(history.others_from > 0);
    }

    #[test]
    fn the_work_index_serves_its_query() {
        let s = Store::open_in_memory().expect("open");
        s.ensure_work_index().expect("index");
        s.ensure_work_index().expect("again");
        let plan: Vec<String> = s
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {}", work_sql()))
            .expect("prepare")
            .query_map(params!["t"], |r| r.get::<_, String>(3))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("plan");
        assert!(
            plan.iter().any(|step| step.contains("events_work")),
            "{plan:?}"
        );
        assert!(!plan.iter().any(|step| step.contains("TEMP B-TREE")));
    }
}
