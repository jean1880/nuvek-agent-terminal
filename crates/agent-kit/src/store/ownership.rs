use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use agent_core::event::ChangeRecord;
use agent_core::redact::redact;
use agent_core::remote::is_remote_cwd;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{schema_v11, Result, Store};
use crate::ownership::EditTargets;
use crate::session_worktrees::{edited_paths, item_base, lease_of};

const MAX_OTHER_THREADS: usize = 200;
const MAX_THREAD_ROWS: usize = 20_000;
const MAX_OWN_ROWS: usize = 40_000;
const MAX_OTHER_ROWS: usize = 60_000;
const DELETED_PREFIX: &str = "deleted_work:";
const DELETED_END: &str = "deleted_work;";
const LOST_KEY: &str = "deleted_work_lost";
const MAX_LOST_FOLDERS: usize = 1_000;
const MAX_DELETED: usize = 200;
const MAX_DELETED_BYTES: usize = 248 * 1024;
const MAX_ALL_DELETED_BYTES: usize = 4 * 1024 * 1024;

/// When this run of the app began, in milliseconds: a turn from before it is no longer running.
pub fn live_since() -> i64 {
    static LIVE: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *LIVE.get_or_init(crate::git::now_ms)
}

/// One stored event that says who worked in a folder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Work {
    TurnStarted,
    TurnEnded,
    SessionStarted(Option<String>),
    SessionEnded,
    Edit { item: String, input: Value },
    Done { item: String, completed: bool },
    Edited { since: i64, paths: Vec<PathBuf> },
    Reached(Vec<PathBuf>),
    Changes(ChangeRecord),
}

/// A [`Work`] with when it was stored, in milliseconds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkRow {
    pub at: i64,
    pub work: Work,
}

/// What one thread did, oldest first, read whole from `whole_from` on; `gone` once it is deleted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadWork {
    pub folder: Option<PathBuf>,
    pub last_at: i64,
    pub whole_from: i64,
    #[serde(default)]
    pub gone: bool,
    pub rows: Vec<WorkRow>,
}

/// Until when work that is no longer known was done, by folder and, where the folder is not known, anywhere.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LostWork {
    #[serde(default)]
    pub everywhere: Option<i64>,
    #[serde(default)]
    pub folders: BTreeMap<PathBuf, i64>,
}

impl LostWork {
    /// Adds work done in `folders` until `until`, or anywhere when there is none, the oldest folders of too many no longer told apart.
    fn add(&mut self, folders: impl IntoIterator<Item = PathBuf>, until: i64, most: usize) {
        let mut placed = false;
        for folder in folders {
            placed = true;
            let known = self.folders.entry(folder).or_insert(until);
            *known = until.max(*known);
        }
        if !placed {
            self.everywhere = self.everywhere.max(Some(until));
        }
        let excess = self.folders.len().saturating_sub(most);
        if excess > 0 {
            let mut times: Vec<i64> = self.folders.values().copied().collect();
            times.sort_unstable();
            let oldest = times[excess - 1];
            self.folders.retain(|_, until| *until > oldest);
            self.everywhere = self.everywhere.max(Some(oldest));
        }
    }
}

/// What is kept of a deleted thread: its work, and the thread it was a worker of.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct DeletedWork {
    root: Option<String>,
    work: ThreadWork,
}

/// Where each worker's backing thread worked and for which thread, read before its delegation is released.
pub(super) struct WorkPlaces {
    leases: HashMap<String, PathBuf>,
    roots: HashMap<String, String>,
}

/// A deleted thread's kept work and every folder it can still matter in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletedFolders {
    pub key: String,
    pub folders: HashSet<PathBuf>,
}

impl DeletedFolders {
    /// Whether every folder is gone with the repository it was in, one on a disk that may only be unmounted taken as still there; blocking.
    pub fn gone(&self) -> bool {
        let missing = |p: &Path| {
            std::fs::symlink_metadata(p).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        };
        self.folders.iter().all(|folder| {
            let mut above = folder.ancestors().skip(1).filter(|p| !missing(p));
            missing(folder)
                && above
                    .clone()
                    .all(|p| std::fs::symlink_metadata(p.join(".git")).is_err())
                && above
                    .next()
                    .and_then(|p| std::fs::read_dir(p).ok())
                    .is_some_and(|mut entries| entries.next().is_some())
        })
    }
}

/// What a thread with its workers and every other thread did, the others all read from `others_from` on but for what is `lost`.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkHistory {
    pub own: Vec<ThreadWork>,
    pub others: Vec<ThreadWork>,
    pub others_from: i64,
    pub lost: LostWork,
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
        let lost = self.deleted_work(ask.thread.as_deref(), lower, &mut own, &mut others)?;
        scope.commit()?;
        Ok(WorkHistory {
            own,
            others,
            others_from,
            lost,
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
            gone: false,
            rows,
        })
    }

    /// Adds the kept work of deleted threads done since `lower`, a worker's to `own` when `thread` was its root, and answers what is lost.
    fn deleted_work(
        &self,
        thread: Option<&str>,
        lower: i64,
        own: &mut Vec<ThreadWork>,
        others: &mut Vec<ThreadWork>,
    ) -> Result<LostWork> {
        let mut lost = self.lost_work()?;
        let mut stmt = self
            .conn
            .prepare_cached("SELECT key, value FROM meta WHERE key >= ?1 AND key < ?2")?;
        let first = deleted_key(lower, "");
        let mut rows = stmt.query(params![first, DELETED_END])?;
        while let Some(row) = rows.next()? {
            let (key, value): (String, String) = (row.get(0)?, row.get(1)?);
            match serde_json::from_str::<DeletedWork>(&value) {
                Ok(kept) if thread.is_some() && kept.root.as_deref() == thread => {
                    own.push(kept.work);
                }
                Ok(kept) => others.push(kept.work),
                Err(e) => {
                    tracing::warn!("A deleted thread's work could not be read: {e}");
                    lost.add([], deleted_at(&key), MAX_LOST_FOLDERS);
                }
            }
        }
        Ok(lost)
    }

    /// What is no longer known of who worked where; before any record, whatever the threads deleted until now did.
    fn lost_work(&self) -> Result<LostWork> {
        let now = crate::git::now_ms();
        let mut lost = LostWork::default();
        match self.meta(LOST_KEY)?.map(|raw| serde_json::from_str(&raw)) {
            Some(Ok(kept)) => return Ok(kept),
            Some(Err(e)) => {
                tracing::warn!("What was lost of deleted threads' work could not be read: {e}");
                lost.add([], now, MAX_LOST_FOLDERS);
            }
            None => match self.forgotten_folders() {
                Ok(folders) if folders.is_empty() => {}
                Ok(folders) => {
                    let mut folders = folders.iter().filter_map(|f| absolute(f)).peekable();
                    if folders.peek().is_some() {
                        lost.add(folders, now, MAX_LOST_FOLDERS);
                    }
                }
                Err(_) => lost.add([], now, MAX_LOST_FOLDERS),
            },
        }
        Ok(lost)
    }

    /// Records what is already lost of deleted threads' work, once.
    pub fn ensure_lost_work(&self) -> Result<()> {
        let tx = self.write_txn()?;
        let kept = self.meta(LOST_KEY)?;
        if kept.is_none_or(|raw| serde_json::from_str::<LostWork>(&raw).is_err()) {
            self.set_meta(LOST_KEY, &serde_json::to_string(&self.lost_work()?)?)?;
        }
        tx.commit()
    }

    /// Records that work done in `folders` until `until` is no longer known, anywhere when there is no folder.
    fn lose(&self, folders: HashSet<PathBuf>, until: i64) -> Result<()> {
        let mut lost = self.lost_work()?;
        lost.add(folders, until, MAX_LOST_FOLDERS);
        self.set_meta(LOST_KEY, &serde_json::to_string(&lost)?)
    }

    /// Deletes the kept work under `key`, recording that it is lost.
    fn drop_deleted_work(&self, key: &str) -> Result<()> {
        let Some(value) = self.meta(key)? else {
            return Ok(());
        };
        let folders = serde_json::from_str::<DeletedWork>(&value)
            .map(|kept| folders_of(kept.work.folder.as_deref(), &kept.work.rows))
            .unwrap_or_default();
        self.lose(folders, deleted_at(key))?;
        self.delete_meta(key)
    }

    /// Where every worker's backing thread worked and for whom.
    pub(super) fn work_places(&self) -> Result<WorkPlaces> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT w.backing_thread_id, r.root_thread_id FROM delegation_workers w
             JOIN delegation_roots r ON r.id = w.root_id
             WHERE w.backing_thread_id IS NOT NULL AND r.root_thread_id IS NOT NULL
               AND w.backing_thread_id <> r.root_thread_id",
        )?;
        let roots = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(WorkPlaces {
            leases: self.worker_leases()?,
            roots,
        })
    }

    /// The files a thread and its workers edited, as each edit named them.
    pub fn edited_files(&self, thread: &str) -> Result<HashSet<PathBuf>> {
        let places = self.work_places()?;
        let mut out = HashSet::new();
        for (id, _) in self.own_threads(thread)? {
            if let Some(work) = self.whole_work(&id, &places)? {
                out.extend(files_edited(&work));
            }
        }
        Ok(out)
    }

    /// Everything one local thread did, as far as it is read; `None` for one on another machine or not stored.
    fn whole_work(&self, thread: &str, places: &WorkPlaces) -> Result<Option<ThreadWork>> {
        let stored: Option<(String, i64)> = self
            .conn
            .query_row(
                "SELECT cwd, updated_at FROM threads WHERE id = ?1",
                params![thread],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((cwd, last_at)) = stored.filter(|(cwd, _)| !is_remote_cwd(cwd)) else {
            return Ok(None);
        };
        let folder = places
            .leases
            .get(thread)
            .cloned()
            .or_else(|| absolute(&cwd));
        let mut budget = Budget(MAX_THREAD_ROWS);
        self.thread_work(thread, folder, last_at, i64::MIN, &mut budget)
            .map(Some)
    }

    /// Keeps what a thread about to be deleted did and where, without any content, an edit missing from `targets` having been anywhere.
    pub(super) fn keep_deleted_work(
        &self,
        thread: &str,
        places: &WorkPlaces,
        targets: &EditTargets,
    ) -> Result<()> {
        let Some(read) = self.whole_work(thread, places)? else {
            return Ok(());
        };
        let astray = files_edited(&read).iter().any(|p| targets.of(p).is_none());
        let mut kept = DeletedWork {
            root: places.roots.get(thread).cloned(),
            work: compact(read, targets, live_since(), crate::git::now_ms()),
        };
        if !kept
            .work
            .rows
            .iter()
            .any(|r| !matches!(r.work, Work::SessionStarted(_) | Work::SessionEnded))
        {
            return Ok(());
        }
        if astray {
            self.lose(HashSet::new(), kept.work.last_at)?;
        }
        if kept.work.whole_from > i64::MIN {
            self.lose(HashSet::new(), kept.work.whole_from)?;
        }
        let mut value = serde_json::to_string(&kept)?;
        let mut dropped = Vec::new();
        while value.len() > MAX_DELETED_BYTES && !kept.work.rows.is_empty() {
            let cut = kept.work.rows.len().div_ceil(2);
            dropped.extend(kept.work.rows.drain(..cut));
            value = serde_json::to_string(&kept)?;
        }
        if let Some(last) = dropped.last() {
            kept.work.whole_from = last.at.saturating_add(1);
            self.lose(folders_of(kept.work.folder.as_deref(), &dropped), last.at)?;
            let cwd = dropped.iter().rev().find_map(|row| match &row.work {
                Work::SessionStarted(Some(cwd)) => Some(cwd.clone()),
                _ => None,
            });
            if let Some(cwd) = cwd {
                let row = WorkRow {
                    at: last.at,
                    work: Work::SessionStarted(Some(cwd)),
                };
                kept.work.rows.insert(0, row);
            }
            value = serde_json::to_string(&kept)?;
        }
        self.set_meta(&deleted_key(kept.work.last_at, thread), &value)?;
        self.prune_deleted_work(MAX_DELETED, MAX_ALL_DELETED_BYTES)
    }

    /// Keeps the newest deleted threads' work within `count` and `bytes`, and records what is lost with the rest.
    fn prune_deleted_work(&self, count: usize, bytes: usize) -> Result<()> {
        let sizes: Vec<(String, usize)> = self
            .conn
            .prepare_cached(
                "SELECT key, length(CAST(value AS BLOB)) FROM meta
                 WHERE key >= ?1 AND key < ?2 ORDER BY key DESC",
            )?
            .query_map(params![DELETED_PREFIX, DELETED_END], |r| {
                Ok((r.get(0)?, r.get::<_, i64>(1)?))
            })?
            .map(|row| row.map(|(key, size)| (key, usize::try_from(size).unwrap_or(usize::MAX))))
            .collect::<rusqlite::Result<_>>()?;
        let mut total = 0_usize;
        let kept = sizes
            .iter()
            .take(count)
            .take_while(|(_, size)| {
                total = total.saturating_add(*size);
                total <= bytes
            })
            .count();
        for (key, _) in &sizes[kept..] {
            self.drop_deleted_work(key)?;
        }
        Ok(())
    }

    /// Every deleted thread's kept work with the folders it is about.
    pub fn deleted_work_folders(&self) -> Result<Vec<DeletedFolders>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT key, value FROM meta WHERE key >= ?1 AND key < ?2")?;
        let rows = stmt.query_map(params![DELETED_PREFIX, DELETED_END], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (key, value) = row?;
            let Ok(kept) = serde_json::from_str::<DeletedWork>(&value) else {
                continue;
            };
            let folders = folders_of(kept.work.folder.as_deref(), &kept.work.rows);
            out.push(DeletedFolders { key, folders });
        }
        Ok(out)
    }

    /// Forgets the kept work under `keys`, recording that it is lost.
    pub fn forget_deleted_work(&self, keys: &[String]) -> Result<()> {
        let tx = self.write_txn()?;
        for key in keys.iter().filter(|k| k.starts_with(DELETED_PREFIX)) {
            self.drop_deleted_work(key)?;
        }
        tx.commit()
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

/// Every folder `rows` say was worked in, and `folder`.
fn folders_of(folder: Option<&Path>, rows: &[WorkRow]) -> HashSet<PathBuf> {
    let mut folders: HashSet<PathBuf> = folder.map(Path::to_path_buf).into_iter().collect();
    for row in rows {
        match &row.work {
            Work::SessionStarted(Some(cwd)) => folders.extend(absolute(cwd)),
            Work::Changes(record) => folders.extend(absolute(&record.toplevel)),
            Work::Edited { paths, .. } | Work::Reached(paths) => {
                folders.extend(
                    paths
                        .iter()
                        .filter_map(|p| p.parent())
                        .map(Path::to_path_buf),
                );
            }
            _ => {}
        }
    }
    folders
}

/// The meta key of the work of a deleted `thread` that ended at `ended`, in the order of its end.
fn deleted_key(ended: i64, thread: &str) -> String {
    format!("{DELETED_PREFIX}{:015}:{thread}", ended.max(0))
}

/// When the deleted thread of `key` ended, the end of time when the key does not say.
fn deleted_at(key: &str) -> i64 {
    key.strip_prefix(DELETED_PREFIX)
        .and_then(|rest| rest.split(':').next())
        .and_then(|at| at.parse().ok())
        .unwrap_or(i64::MAX - 1)
}

/// The files the edits of `work` name.
fn files_edited(work: &ThreadWork) -> HashSet<PathBuf> {
    let mut cwd = work.folder.clone();
    let mut out = HashSet::new();
    for row in &work.rows {
        match &row.work {
            Work::SessionStarted(folder) => {
                cwd = folder.as_deref().and_then(absolute).or(cwd);
            }
            Work::Edit { input, .. } => {
                let base = item_base(input, cwd.as_deref().unwrap_or(Path::new("/")));
                out.extend(edited_paths(input, &base));
            }
            _ => {}
        }
    }
    out
}

/// `work` with each edit as its paths only, as named and where `targets` says they led, a turn cut off by an earlier end of the app closed there.
fn compact(work: ThreadWork, targets: &EditTargets, live_since: i64, now: i64) -> ThreadWork {
    let mut cwd = work.folder.clone();
    let mut edits: HashMap<String, (i64, Vec<PathBuf>)> = HashMap::new();
    let mut rows: Vec<WorkRow> = Vec::new();
    let mut running = work.whole_from > i64::MIN;
    let mut previous = None;
    for row in work.rows {
        let at = row.at;
        let kept = match row.work {
            Work::Edit { item, input } => {
                let base = item_base(&input, cwd.as_deref().unwrap_or(Path::new("/")));
                let mut paths: Vec<PathBuf> = edited_paths(&input, &base)
                    .iter()
                    .flat_map(|p| [Some(p.as_path()), targets.of(p)])
                    .flatten()
                    .map(|p| PathBuf::from(redact(&p.to_string_lossy())))
                    .collect();
                paths.sort();
                paths.dedup();
                edits.insert(item, (at, paths));
                None
            }
            Work::Done { item, completed } => edits
                .remove(&item)
                .filter(|(_, paths)| !paths.is_empty())
                .map(|(since, paths)| {
                    if completed {
                        Work::Edited { since, paths }
                    } else {
                        Work::Reached(paths)
                    }
                }),
            Work::SessionStarted(folder) => {
                if let Some(ended) = previous.filter(|p| running && *p < live_since) {
                    if at >= live_since {
                        rows.push(WorkRow {
                            at: ended,
                            work: Work::SessionEnded,
                        });
                        running = false;
                    }
                }
                cwd = folder.as_deref().and_then(absolute).or(cwd);
                Some(Work::SessionStarted(folder))
            }
            Work::TurnEnded | Work::SessionEnded => {
                running = false;
                let unfinished: Vec<PathBuf> = edits.drain().flat_map(|(_, e)| e.1).collect();
                if !unfinished.is_empty() {
                    let work = Work::Reached(unfinished);
                    rows.push(WorkRow { at, work });
                }
                Some(row.work)
            }
            other => {
                running |= other == Work::TurnStarted;
                Some(other)
            }
        };
        previous = Some(at);
        rows.extend(kept.map(|work| WorkRow { at, work }));
    }
    let unfinished: Vec<PathBuf> = edits.into_values().flat_map(|e| e.1).collect();
    if let Some(at) = previous.filter(|_| !unfinished.is_empty()) {
        let work = Work::Reached(unfinished);
        rows.push(WorkRow { at, work });
    }
    ThreadWork {
        folder: work.folder,
        last_at: if work.last_at >= live_since {
            now.max(work.last_at)
        } else {
            work.last_at
        },
        whole_from: work.whole_from,
        gone: true,
        rows,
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
    use agent_core::event::{Envelope, Event, FolderState, ItemKind, ItemStatus, TurnState};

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
            unsure: false,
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
            states: vec![FolderState {
                at: 9,
                head: "0123456789abcdef0123456789abcdef01234567".into(),
                dirty: Some(vec!["b.rs".into()]),
            }],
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

    fn edit(s: &Store, thread: &str, path: &str, at: i64) {
        let input = serde_json::json!({
            "file_path": path,
            "old_string": "before",
            "new_string": "written words",
        });
        let kind = ItemKind::FileChange;
        put(
            s,
            thread,
            &Envelope::item_started(path, kind, "Edit", Some(input), None),
            at,
        );
        put(
            s,
            thread,
            &Envelope::item_completed(path, ItemStatus::Completed, None, None),
            at + 1,
        );
    }

    fn kept(s: &Store) -> Vec<(String, String)> {
        s.conn
            .prepare("SELECT key, value FROM meta WHERE key LIKE 'deleted_work:%' ORDER BY key")
            .expect("prepare")
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows")
    }

    #[test]
    fn a_deleted_threads_work_is_kept_without_its_content() {
        let s = Store::open_in_memory().expect("open");
        live_since();
        let own = s.create_thread("/w", None).expect("own");
        let other = s.create_thread("/w", None).expect("other");
        turn(&s, &other, 10, 20);
        edit(&s, &other, "a.rs", 12);
        let token = format!("gh{}_{}", "p", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8");
        edit(&s, &other, &format!("/w/{token}"), 14);
        for blank in ["/w", "ssh://box/w"] {
            let blank = s.create_thread(blank, None).expect("blank");
            if s.folder_and_last(&blank)
                .expect("read")
                .is_some_and(|f| f.0.is_none())
            {
                turn(&s, &blank, 10, 20);
            }
            s.delete_thread(&blank).expect("delete");
        }
        s.delete_thread(&other).expect("delete");
        let rows = kept(&s);
        assert_eq!(rows.len(), 1, "a blank and a remote thread leave nothing");
        assert!(!rows[0].1.contains("written words"));
        assert!(!rows[0].1.contains(&token));
        let history = s.work_history(&ask(&own, 0)).expect("read");
        assert_eq!(history.others.len(), 1);
        let work = &history.others[0];
        assert!(work.gone);
        assert_eq!(work.folder, Some(PathBuf::from("/w")));
        assert!(work.rows.contains(&WorkRow {
            at: 13,
            work: Work::Edited {
                since: 12,
                paths: vec![PathBuf::from("/w/a.rs")],
            },
        }));
        assert_eq!(history.others_from, i64::MIN);
        let later = s.work_history(&ask(&own, work.last_at + 1)).expect("read");
        assert!(later.others.is_empty(), "it had ended");
    }

    #[test]
    fn a_turn_its_app_left_open_ends_there_once_deleted() {
        let row = |at, work| WorkRow { at, work };
        let work = ThreadWork {
            folder: None,
            last_at: 1_020,
            whole_from: i64::MIN,
            gone: false,
            rows: vec![
                row(10, Work::TurnStarted),
                row(20, Work::TurnStarted),
                row(1_010, Work::SessionStarted(None)),
                row(1_020, Work::TurnStarted),
            ],
        };
        let kept = compact(work.clone(), &EditTargets::default(), 1_000, 2_000);
        assert_eq!(kept.last_at, 2_000, "it may have written until now");
        assert!(kept.rows.contains(&row(20, Work::SessionEnded)));
        assert_eq!(
            compact(work, &EditTargets::default(), 5_000, 6_000).last_at,
            1_020
        );
    }

    #[test]
    fn kept_work_is_bounded_and_what_is_dropped_is_no_longer_known() {
        let s = Store::open_in_memory().expect("open");
        live_since();
        let own = s.create_thread("/w", None).expect("own");
        for n in 1..=3 {
            let other = s.create_thread("/w", None).expect("other");
            turn(&s, &other, n * 100, n * 100 + 50);
            s.delete_thread(&other).expect("delete");
        }
        s.prune_deleted_work(2, usize::MAX).expect("prune");
        let history = s.work_history(&ask(&own, 0)).expect("read");
        assert_eq!(history.others.len(), 2);
        let lost = |until| LostWork {
            everywhere: None,
            folders: [(PathBuf::from("/w"), until)].into(),
        };
        assert_eq!(history.lost, lost(150));
        assert_eq!(history.others_from, i64::MIN);
        s.prune_deleted_work(9, 1).expect("prune");
        let history = s.work_history(&ask(&own, 0)).expect("read");
        assert_eq!((history.others.len(), history.lost), (0, lost(350)));

        let long = s.create_thread("/w", None).expect("long");
        turn(&s, &long, 400, 401);
        let paths: Vec<String> = (0..500).map(|n| format!("{n:0>400}")).collect();
        for at in 0..4 {
            let record = ChangeRecord {
                toplevel: "/w".into(),
                since: 400,
                until: 401,
                paths: paths.clone(),
                states: Vec::new(),
            };
            put(&s, &long, &changes(Some(record)), 402 + at);
        }
        s.delete_thread(&long).expect("delete");
        let rows = kept(&s);
        assert!(rows[0].1.len() <= MAX_DELETED_BYTES + 8 * 1024);
        let history = s.work_history(&ask(&own, 0)).expect("read");
        assert!(history.others[0].whole_from > 401);
        assert!(history.lost.folders[Path::new("/w")] > 401);
    }

    #[test]
    fn a_trimmed_or_swept_edit_is_lost_where_its_link_led() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let top = tmp.path().canonicalize().expect("real");
        let real = top.join("repo");
        std::fs::create_dir(&real).expect("folder");
        std::fs::write(real.join("x.rs"), "x").expect("file");
        let away = top.join("away");
        for trimmed in [true, false] {
            let s = Store::open_in_memory().expect("open");
            live_since();
            std::fs::create_dir(&away).expect("folder");
            let link = away.join("link.rs");
            std::os::unix::fs::symlink(real.join("x.rs"), &link).expect("link");
            let gone = s.create_thread(&away.to_string_lossy(), None).expect("new");
            turn(&s, &gone, 10, 20);
            edit(&s, &gone, "link.rs", 12);
            if trimmed {
                let paths: Vec<String> = (0..500).map(|n| format!("{n:0>400}")).collect();
                for at in 0..4 {
                    let record = ChangeRecord {
                        toplevel: "/w".into(),
                        since: 10,
                        until: 20,
                        paths: paths.clone(),
                        states: Vec::new(),
                    };
                    put(&s, &gone, &changes(Some(record)), 21 + at);
                }
            }
            s.delete_thread(&gone).expect("delete");
            std::fs::remove_dir_all(&away).expect("remove");
            let found = s.deleted_work_folders().expect("read").remove(0);
            if !trimmed {
                assert!(!found.gone(), "where the link led is still there");
                s.forget_deleted_work(&[found.key]).expect("forget");
            }
            let lost = s.lost_work().expect("read");
            assert!(lost.folders.contains_key(&real), "{trimmed}: {lost:?}");
            assert_eq!(lost.everywhere, None);
        }
    }

    #[test]
    fn an_edit_that_cannot_be_followed_leaves_its_time_unknown_everywhere() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let link = tmp.path().join("link.rs");
        let edited = |s: &Store| {
            let gone = s.create_thread(&tmp.path().to_string_lossy(), None);
            let gone = gone.expect("new");
            turn(s, &gone, 10, 20);
            edit(s, &gone, "link.rs", 12);
            gone
        };
        live_since();
        let s = Store::open_in_memory().expect("open");
        s.delete_thread(&edited(&s)).expect("delete");
        assert_eq!(s.lost_work().expect("read").everywhere, None, "a file gone");
        let late = edited(&s);
        assert_eq!(
            s.edited_files(&late).expect("read"),
            HashSet::from([link.clone()])
        );
        s.delete_thread_followed(&late, &EditTargets::default())
            .expect("delete");
        assert!(s.lost_work().expect("read").everywhere.is_some());

        let s = Store::open_in_memory().expect("open");
        std::os::unix::fs::symlink(tmp.path().join("nowhere/x.rs"), &link).expect("link");
        s.delete_thread(&edited(&s)).expect("delete");
        assert!(s.lost_work().expect("read").everywhere.is_some());
    }

    #[test]
    fn a_deleted_workers_work_stays_its_root_threads_own() {
        let s = Store::open_in_memory().expect("open");
        live_since();
        let own = s.create_thread("/w", None).expect("own");
        let other = s.create_thread("/w", None).expect("other");
        let worker = s.create_thread("/w", None).expect("worker");
        turn(&s, &worker, 10, 20);
        let places = WorkPlaces {
            leases: HashMap::from([(worker.clone(), PathBuf::from("/leased"))]),
            roots: HashMap::from([(worker.clone(), own.clone())]),
        };
        s.keep_deleted_work(&worker, &places, &EditTargets::default())
            .expect("keep");
        s.conn
            .execute("DELETE FROM threads WHERE id = ?1", params![worker])
            .expect("delete");
        let of_root = s.work_history(&ask(&own, 0)).expect("read");
        assert_eq!(of_root.own.len(), 2);
        assert_eq!(of_root.own[1].folder, Some(PathBuf::from("/leased")));
        let of_other = s.work_history(&ask(&other, 0)).expect("read");
        assert_eq!(of_other.own.len(), 1);
        assert!(of_other.others.iter().any(|w| w.gone));
    }

    #[test]
    fn too_many_lost_folders_leave_the_oldest_unknown_everywhere() {
        let mut lost = LostWork::default();
        for n in 1..=5 {
            lost.add([PathBuf::from(format!("/{n}"))], n * 10, 3);
        }
        assert_eq!(lost.everywhere, Some(20));
        assert_eq!(lost.folders.len(), 3);
        lost.add([PathBuf::from("/5")], 1, 3);
        assert_eq!(lost.folders[Path::new("/5")], 50, "never lowered");
    }

    #[test]
    fn threads_deleted_before_any_record_was_kept_are_lost_in_their_folders() {
        let s = Store::open_in_memory().expect("open");
        assert_eq!(s.lost_work().expect("read"), LostWork::default());
        s.remember_folders(&["/w".into()]).expect("remember");
        s.ensure_lost_work().expect("record");
        let lost = s.lost_work().expect("read");
        assert_eq!(lost.everywhere, None);
        assert!(lost.folders[Path::new("/w")] > 0);
        s.remember_folders(&["/later".into()]).expect("remember");
        s.ensure_lost_work().expect("again");
        assert_eq!(s.lost_work().expect("read"), lost, "recorded once");
        s.set_meta(LOST_KEY, "{").expect("write");
        s.ensure_lost_work().expect("again");
        assert!(s.lost_work().expect("read").everywhere.is_some());
    }

    #[test]
    fn an_edit_that_did_not_finish_is_kept_as_a_place_reached() {
        let row = |at, work| WorkRow { at, work };
        let edit = |item: &str| Work::Edit {
            item: item.into(),
            input: serde_json::json!({ "file_path": format!("/w/{item}") }),
        };
        let work = ThreadWork {
            folder: None,
            last_at: 30,
            whole_from: i64::MIN,
            gone: false,
            rows: vec![
                row(10, Work::TurnStarted),
                row(11, edit("a")),
                row(20, Work::TurnEnded),
                row(25, Work::TurnStarted),
                row(26, edit("b")),
            ],
        };
        let kept = compact(work, &EditTargets::default(), 1_000, 2_000).rows;
        assert_eq!(kept[1], row(20, Work::Reached(vec!["/w/a".into()])));
        assert_eq!(kept[2], row(20, Work::TurnEnded));
        assert_eq!(kept[4], row(26, Work::Reached(vec!["/w/b".into()])));
    }

    #[test]
    fn kept_work_that_cannot_be_read_leaves_its_time_unknown() {
        let s = Store::open_in_memory().expect("open");
        let own = s.create_thread("/w", None).expect("own");
        s.set_meta(&deleted_key(70, "t"), "{").expect("write");
        let history = s.work_history(&ask(&own, 0)).expect("read");
        assert_eq!(history.lost.everywhere, Some(70));
        s.prune_deleted_work(0, 0).expect("prune");
        let history = s.work_history(&ask(&own, 0)).expect("read");
        assert_eq!(history.lost.everywhere, Some(70));
    }

    #[test]
    fn kept_work_is_forgotten_once_its_folders_are_gone() {
        let s = Store::open_in_memory().expect("open");
        live_since();
        let tmp = tempfile::tempdir().expect("tempdir");
        let folder = tmp.path().join("repo");
        std::fs::create_dir_all(folder.join("src")).expect("folder");
        std::fs::write(tmp.path().join("beside"), "").expect("beside");
        let gone = s
            .create_thread(&folder.to_string_lossy(), None)
            .expect("gone");
        turn(&s, &gone, 10, 20);
        edit(&s, &gone, "src/a.rs", 12);
        s.delete_thread(&gone).expect("delete");
        let read = || s.deleted_work_folders().expect("read").remove(0);
        assert!(!read().gone());
        std::fs::remove_dir_all(&folder).expect("remove");
        let above = tmp.path().join(".git");
        std::fs::create_dir(&above).expect("repository");
        assert!(!read().gone(), "its changes may be elsewhere in it");
        std::fs::remove_dir(&above).expect("remove");
        assert!(read().gone());
        std::fs::remove_file(tmp.path().join("beside")).expect("remove");
        assert!(!read().gone(), "an empty parent may be an unmounted disk");
        s.set_meta("other", "stays").expect("write");
        s.forget_deleted_work(&[read().key, "other".into()])
            .expect("forget");
        assert!(kept(&s).is_empty());
        let lost = s.lost_work().expect("read");
        assert_eq!(lost.folders.get(&folder), Some(&13));
        assert_eq!(lost.everywhere, None);
        assert!(s.meta("other").expect("read").is_some());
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
