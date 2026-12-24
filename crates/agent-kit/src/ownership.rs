use std::collections::{BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use agent_core::change_owner::{owner, Evidence, Owner, Party, Range, Recorded, Span};
use agent_core::event::{FolderState, CHANGE_RECORD_PATHS};

use crate::diff::{split_by_file, FileStat};
use crate::git::{
    discover, git_raw, TabDiff, AUTHOR_EMAIL, QUERY_TIMEOUT_SECS, SNAPSHOT_TIMEOUT_SECS,
};
use crate::session_worktrees::{edited_paths, item_base};
use crate::store::ownership::{LostWork, ThreadWork, Work, WorkHistory};

const MAX_FLOOR_COMMITS: usize = 500;
const MAX_LINE_COMMITS: usize = 5_000;
const MAX_LINE_HEADS: usize = 200;

/// A stretch of work in a folder by something that is no stored thread, such as an agent in a terminal page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Visit {
    pub folder: PathBuf,
    pub span: Span,
}

/// One worktree, answering which of its files a path names.
struct Place {
    top: PathBuf,
    dirs: HashMap<PathBuf, Option<PathBuf>>,
}

/// Where a folder is, seen from a worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Where {
    Inside,
    Outside,
    Unknown,
}

impl Place {
    fn new(toplevel: &Path) -> Self {
        Self {
            top: toplevel
                .canonicalize()
                .unwrap_or_else(|_| toplevel.to_path_buf()),
            dirs: HashMap::new(),
        }
    }

    /// `dir` below the worktree's top; `None` when it is outside, in a repository of its own or cannot be followed.
    fn dir(&mut self, dir: &Path) -> Option<PathBuf> {
        if let Some(known) = self.dirs.get(dir) {
            return known.clone();
        }
        let found = followed(dir).and_then(|real| {
            let below = real.strip_prefix(&self.top).ok()?.to_path_buf();
            real.ancestors()
                .take_while(|a| *a != self.top)
                .all(|a| !a.join(".git").exists())
                .then_some(below)
        });
        self.dirs.insert(dir.to_path_buf(), found.clone());
        found
    }

    /// Where `dir` is.
    fn relation(&mut self, dir: &Path) -> Where {
        match self.dir(dir) {
            Some(_) => Where::Inside,
            None if followed(dir).is_none() => Where::Unknown,
            None => Where::Outside,
        }
    }

    /// The files of `paths` in the worktree, and whether any was or may have been in it.
    fn files(&mut self, paths: &[PathBuf]) -> (Vec<String>, bool) {
        let mut files = Vec::new();
        let mut here = false;
        for path in paths {
            match self.file(path) {
                Some(file) => files.push(file),
                None => {
                    let dangling = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink())
                        && path.canonicalize().is_err();
                    here |= dangling
                        || path
                            .parent()
                            .is_none_or(|p| self.relation(p) == Where::Unknown);
                }
            }
        }
        here |= !files.is_empty();
        (files, here)
    }

    /// The name git gives the file at `path`, a link followed to its target; `None` outside the worktree or when it cannot be followed.
    fn file(&mut self, path: &Path) -> Option<String> {
        let link = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink());
        let path = match path.file_name() {
            Some(_) if !link => path.to_path_buf(),
            _ => path.canonicalize().ok()?,
        };
        let dir = self.dir(path.parent()?)?;
        Some(dir.join(path.file_name()?).to_string_lossy().into_owned())
    }

    /// Whether `toplevel` names this worktree.
    fn is(&self, toplevel: &Path) -> bool {
        toplevel == self.top || toplevel.canonicalize().is_ok_and(|t| t == self.top)
    }
}

/// The absolute `path` as the system follows it, each link before the `..` after it; a tail not there is kept, `None` when a part cannot be followed.
fn followed(path: &Path) -> Option<PathBuf> {
    let mut real = PathBuf::new();
    let mut missing = false;
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if missing => return None,
            Component::ParentDir => {
                real.pop();
            }
            Component::Normal(name) => {
                real.push(name);
                if missing {
                    continue;
                }
                match std::fs::symlink_metadata(&real) {
                    Ok(meta) if meta.is_symlink() => {
                        real = real.canonicalize().ok()?;
                    }
                    Ok(meta) if !meta.is_dir() => return None,
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => missing = true,
                    Err(_) => return None,
                }
            }
            other => real.push(other),
        }
    }
    real.is_absolute().then_some(real)
}

/// Where the file at `path` really is, every link followed; `None` when it cannot be followed.
fn real_file(path: &Path) -> Option<PathBuf> {
    let link = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta.is_symlink(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => return None,
    };
    match path.file_name() {
        Some(name) if !link => Some(followed(path.parent()?)?.join(name)),
        _ => path.canonicalize().ok(),
    }
}

/// Where each edited file really is, one that cannot be followed left out.
#[derive(Debug, Clone, Default)]
pub struct EditTargets(HashMap<PathBuf, PathBuf>);

impl EditTargets {
    /// Follows every link of `paths`; blocking.
    pub fn follow(paths: impl IntoIterator<Item = PathBuf>) -> Self {
        Self(
            paths
                .into_iter()
                .filter_map(|path| real_file(&path).map(|real| (path, real)))
                .collect(),
        )
    }

    /// Where the file edited at `path` really is.
    pub(crate) fn of(&self, path: &Path) -> Option<&Path> {
        self.0.get(path).map(PathBuf::as_path)
    }
}

/// A turn being read: when it began, and whether it worked in the worktree.
#[derive(Clone, Copy)]
struct Open {
    since: i64,
    here: bool,
}

/// Marks the open turn as having worked in the worktree when `here` is set.
fn reach_here(open: &mut Option<Open>, here: bool) {
    if let Some(turn) = open {
        turn.here |= here;
    }
}

/// Adds a finished edit of `files` to `party`, the turn it was made in then working here.
fn add_edits(
    party: &mut Party,
    open: &mut Option<Open>,
    files: Vec<String>,
    since: i64,
    until: i64,
) {
    reach_here(open, !files.is_empty());
    for file in files {
        let edits = party.edits.entry(file).or_default();
        edits.push(Span { since, until });
    }
}

/// Adds what one thread did in `place` to `party`, a turn from before `live_since` ending with the app that ran it.
fn add_thread(party: &mut Party, place: &mut Place, work: &ThreadWork, live_since: i64) {
    if !work.gone {
        party.known_since = party.known_since.max(work.whole_from);
    }
    let mut cwd = work.folder.clone();
    let mut inside = cwd.as_deref().is_some_and(|c| place.dir(c).is_some());
    let mut edits: HashMap<&str, (i64, Vec<String>)> = HashMap::new();
    let mut last = i64::MIN;
    let mut previous = i64::MIN;
    let mut bounded = false;
    let cut = work.whole_from > i64::MIN;
    let mut open = cut.then_some(Open {
        since: i64::MIN,
        here: inside,
    });
    let close = |party: &mut Party, open: &mut Option<Open>, until: i64| {
        if let Some(turn) = open.take().filter(|t| t.here) {
            party.turns.push(Span {
                since: turn.since,
                until,
            });
        }
    };
    for row in &work.rows {
        match &row.work {
            Work::TurnStarted => {
                if !bounded {
                    open = None;
                }
                bounded = true;
                if open.is_none() {
                    open = Some(Open {
                        since: row.at,
                        here: inside,
                    });
                }
            }
            Work::TurnEnded => {
                let mut turn = open.or(Some(Open {
                    since: last,
                    here: inside,
                }));
                close(party, &mut turn, row.at);
                open = None;
                bounded = true;
                last = row.at;
            }
            Work::SessionStarted(folder) => {
                if open.is_some_and(|t| t.since < live_since && row.at >= live_since) {
                    close(party, &mut open, previous);
                    last = previous;
                }
                if let Some(folder) = folder.as_deref().map(Path::new).filter(|f| f.is_absolute()) {
                    cwd = Some(folder.to_path_buf());
                    inside = place.dir(folder).is_some();
                    if let Some(turn) = &mut open {
                        turn.here |= inside;
                    }
                }
            }
            Work::SessionEnded => {
                close(party, &mut open, row.at);
                bounded = true;
                last = row.at;
            }
            Work::Edit { item, input } => {
                let base = item_base(input, cwd.as_deref().unwrap_or(Path::new("/")));
                let (files, here) = place.files(&edited_paths(input, &base));
                reach_here(&mut open, here);
                edits.insert(item, (row.at, files));
            }
            Work::Done { item, completed } => {
                if let Some((since, files)) = edits.remove(item.as_str()).filter(|_| *completed) {
                    add_edits(party, &mut open, files, since, row.at);
                }
            }
            Work::Edited { since, paths } => {
                let (files, here) = place.files(paths);
                reach_here(&mut open, here);
                add_edits(party, &mut open, files, *since, row.at);
            }
            Work::Reached(paths) => reach_here(&mut open, place.files(paths).1),
            Work::Changes(record) => {
                if place.is(Path::new(&record.toplevel)) {
                    let span = Span {
                        since: record.since,
                        until: record.until,
                    };
                    party.turns.push(span);
                    party.records.push(Recorded {
                        span,
                        begun: record
                            .states
                            .first()
                            .map_or(record.since, |s| s.at.saturating_add(1)),
                        seen: record.states.last().map_or(record.until, |s| s.at),
                        whole: record.paths.len() < CHANGE_RECORD_PATHS,
                        paths: record.paths.iter().cloned().collect(),
                    });
                }
            }
        }
        previous = row.at;
    }
    if !bounded && open.is_some() && work.rows.is_empty() {
        open = None;
    }
    let running =
        !work.gone && open.is_some_and(|t| t.since >= live_since || work.last_at >= live_since);
    let until = if running { i64::MAX } else { work.last_at };
    close(party, &mut open, until);
}

/// From when no work done in `place` was lost with its threads.
fn lost_since(place: &mut Place, lost: &LostWork) -> i64 {
    lost.folders
        .iter()
        .filter(|(folder, _)| place.relation(folder) != Where::Outside)
        .map(|(_, until)| *until)
        .chain(lost.everywhere)
        .max()
        .map_or(i64::MIN, |until| until.saturating_add(1))
}

/// What `history` and `visits` say of who worked in the worktree at `toplevel`; blocking.
pub fn evidence(
    toplevel: &Path,
    history: &WorkHistory,
    visits: &[Visit],
    live_since: i64,
    alone_is_own: bool,
) -> Evidence {
    let mut place = Place::new(toplevel);
    let lost = lost_since(&mut place, &history.lost);
    let mut found = Evidence {
        own: Party {
            known_since: lost,
            ..Party::default()
        },
        others: Party {
            known_since: history.others_from.max(lost),
            ..Party::default()
        },
        alone_is_own,
    };
    for work in &history.own {
        add_thread(&mut found.own, &mut place, work, live_since);
    }
    for work in &history.others {
        add_thread(&mut found.others, &mut place, work, live_since);
    }
    for visit in visits {
        if place.dir(&visit.folder).is_some() {
            found.others.turns.push(visit.span);
        }
    }
    found
}

/// The commits a diff's left side holds and the files each changed, with the states the worktree was seen in.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Floors {
    commits: HashMap<String, usize>,
    parents: Vec<Vec<String>>,
    files: HashMap<String, Vec<usize>>,
    cut: bool,
    seen: Vec<Seen>,
}

/// A worktree's state at one time, with which of the commits its own had behind it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    state: FolderState,
    reach: Arc<Vec<bool>>,
}

impl Floors {
    /// From when work on the file known by `names` may be in the diff, and from when it certainly is.
    fn of(&self, names: &[&str]) -> (i64, i64) {
        let touched: Vec<usize> = names
            .iter()
            .filter_map(|n| self.files.get(*n))
            .flatten()
            .copied()
            .collect();
        let clean = |seen: &&Seen| {
            let dirty = seen.state.dirty.as_ref();
            dirty.is_some_and(|d| !names.iter().any(|n| d.iter().any(|p| p == n)))
        };
        let since = self
            .seen
            .iter()
            .filter(clean)
            .map(|s| s.state.at.saturating_add(1))
            .max()
            .unwrap_or(0);
        let settled = if touched.is_empty() && !self.cut {
            i64::MIN
        } else {
            self.seen
                .iter()
                .filter(|s| touched.iter().all(|c| s.reach[*c]))
                .map(|s| s.state.at)
                .min()
                .unwrap_or(i64::MAX)
        };
        (since, settled)
    }

    /// The floors with the states `history` recorded of the worktree at `toplevel` and `live` ones; blocking.
    pub fn seen(mut self, toplevel: &Path, history: &WorkHistory, live: &[FolderState]) -> Self {
        let states = states_of(toplevel, history, live);
        let mut reaches: HashMap<&str, Arc<Vec<bool>>> = HashMap::new();
        for state in &states {
            let Some(start) = self.commits.get(&state.head) else {
                continue;
            };
            let reach = reaches
                .entry(&state.head)
                .or_insert_with(|| Arc::new(reach(&self.commits, &self.parents, *start)))
                .clone();
            self.seen.push(Seen {
                state: state.clone(),
                reach,
            });
        }
        self
    }
}

/// Which commits are `start` or behind it.
fn reach(commits: &HashMap<String, usize>, parents: &[Vec<String>], start: usize) -> Vec<bool> {
    let mut found = vec![false; parents.len()];
    let mut next = vec![start];
    while let Some(at) = next.pop() {
        if !std::mem::replace(&mut found[at], true) {
            next.extend(parents[at].iter().filter_map(|p| commits.get(p)));
        }
    }
    found
}

/// The states `history` recorded of the worktree at `toplevel` and `live` ones, oldest first; blocking.
fn states_of(toplevel: &Path, history: &WorkHistory, live: &[FolderState]) -> Vec<FolderState> {
    let place = Place::new(toplevel);
    let mut states: Vec<FolderState> = history
        .own
        .iter()
        .chain(&history.others)
        .flat_map(|w| &w.rows)
        .filter_map(|row| match &row.work {
            Work::Changes(record) if place.is(Path::new(&record.toplevel)) => Some(record),
            _ => None,
        })
        .flat_map(|record| &record.states)
        .chain(live)
        .cloned()
        .collect();
    states.sort_by_key(|s| s.at);
    states
}

/// When the worktree at `toplevel` was first seen after its last checkout or reset off the commit it had out, up to `until`: work from before may be gone; blocking.
pub fn moved(
    toplevel: &Path,
    history: &WorkHistory,
    live: &[FolderState],
    until: i64,
) -> Result<i64, String> {
    let mut seen: Vec<(i64, String)> = Vec::new();
    for state in states_of(toplevel, history, live) {
        let known = seen.last().is_some_and(|(_, head)| *head == state.head);
        if state.at <= until && !known && crate::filediff::is_object_id(&state.head) {
            seen.push((state.at, state.head));
        }
    }
    if seen.is_empty() {
        return Ok(i64::MIN);
    }
    if until == i64::MAX {
        let head = discover(toplevel)?.and_then(|repo| repo.head);
        let Some(head) = head else {
            return Ok(i64::MAX);
        };
        if seen.last().is_some_and(|(_, last)| *last != head) {
            seen.push((i64::MAX, head));
        }
    }
    let older = seen.len().saturating_sub(MAX_LINE_HEADS);
    let cut = if older > 0 { seen[older].0 } else { i64::MIN };
    let seen = &seen[older..];
    if seen.len() < 2 {
        return Ok(cut);
    }
    let count = MAX_LINE_COMMITS.to_string();
    let mut args = vec!["rev-list", "--ignore-missing", "--parents", "-n", &count];
    args.extend(seen.iter().map(|(_, head)| head.as_str()));
    args.push("--");
    let log = git_raw(toplevel, args, &[], SNAPSHOT_TIMEOUT_SECS)?;
    Ok(cut.max(last_move(&String::from_utf8_lossy(&log), seen)))
}

/// When the last of the commits `seen` out in turn does not have the one before it behind it, as far as the parents in `log` say.
fn last_move(log: &str, seen: &[(i64, String)]) -> i64 {
    let mut commits = HashMap::new();
    let mut parents = Vec::new();
    for line in log.lines() {
        let mut ids = line.split_whitespace().map(str::to_owned);
        let commit = ids.next().unwrap_or_default();
        commits.insert(commit, parents.len());
        parents.push(ids.collect());
    }
    let behind = |head: &str, before: &str| match (commits.get(head), commits.get(before)) {
        (Some(head), Some(before)) => reach(&commits, &parents, *head)[*before],
        _ => false,
    };
    seen.windows(2)
        .rev()
        .find(|pair| !behind(&pair[1].1, &pair[0].1))
        .map_or(i64::MIN, |pair| pair[1].0)
}

/// The commits up to `rev` of the worktree at `toplevel`, at most a fixed number; blocking.
pub fn floors(toplevel: &Path, rev: &str) -> Result<Floors, String> {
    let Some(repo) = discover(toplevel)? else {
        return Ok(Floors::default());
    };
    if repo.head.is_none() || !crate::filediff::is_object_id(rev) {
        return Ok(Floors::default());
    }
    let count = MAX_FLOOR_COMMITS.to_string();
    let log = git_raw(
        &repo.toplevel,
        [
            "log",
            "--topo-order",
            "-n",
            &count,
            "-z",
            "-c",
            "--no-renames",
            "--name-only",
            "--format=%x01%H %P",
            rev,
            "--",
        ],
        &[],
        SNAPSHOT_TIMEOUT_SECS,
    )?;
    Ok(parse_floors(&log, MAX_FLOOR_COMMITS))
}

/// Reads a NUL-separated log of commits, their parents and names, a log of `cap` commits taken as cut short.
fn parse_floors(log: &[u8], cap: usize) -> Floors {
    let mut found = Floors::default();
    for field in log.split(|b| *b == 0) {
        let field = String::from_utf8_lossy(field);
        let name = field.trim_start_matches('\n');
        if let Some(ids) = name.strip_prefix('\u{1}') {
            let mut ids = ids.split_whitespace().map(str::to_owned);
            let commit = ids.next().unwrap_or_default();
            found.commits.insert(commit, found.parents.len());
            found.parents.push(ids.collect());
        } else if let Some(commit) = found
            .parents
            .len()
            .checked_sub(1)
            .filter(|_| !name.is_empty())
        {
            let files = found.files.entry(name.to_owned()).or_default();
            files.push(commit);
        }
    }
    found.cut = found.parents.len() >= cap;
    found
}

/// When this app made commit `rev`, in milliseconds, its second's start; `None` for anyone else's; blocking.
pub fn checkpoint_time(toplevel: &Path, rev: &str) -> Result<Option<i64>, String> {
    if !crate::filediff::is_object_id(rev) {
        return Err(format!("Not a recorded state: {rev:?}"));
    }
    let out = git_raw(
        toplevel,
        ["log", "-1", "--format=%ct %ce", rev, "--"],
        &[],
        QUERY_TIMEOUT_SECS,
    )?;
    let line = String::from_utf8_lossy(&out);
    let (seconds, by) = line.trim().split_once(' ').unwrap_or_default();
    if by != AUTHOR_EMAIL {
        return Ok(None);
    }
    let seconds: i64 = seconds
        .parse()
        .map_err(|_| format!("git gave no time for {rev}"))?;
    Ok(Some(seconds.saturating_mul(1000)))
}

/// The names a turn's record keeps: every changed file's, a renamed one's old name too, at most a fixed number.
pub fn recorded_paths(stats: &[FileStat]) -> Vec<String> {
    stats
        .iter()
        .flat_map(|s| s.old_path.iter().chain([&s.path]))
        .take(CHANGE_RECORD_PATHS)
        .cloned()
        .collect()
}

/// Says whose each file of one diff is; with no evidence, nobody's for certain.
#[derive(Debug, Clone)]
pub struct Judge {
    pub evidence: Option<Evidence>,
    pub range: Range,
    pub floors: Option<Floors>,
}

impl Judge {
    /// A judge with nothing to go by.
    pub fn unknown() -> Self {
        Self {
            evidence: None,
            range: Range::from(i64::MIN),
            floors: None,
        }
    }

    /// Whose the file known by `names` is.
    pub fn owner(&self, names: &[&str]) -> Owner {
        let Some(evidence) = &self.evidence else {
            return Owner::Uncertain;
        };
        let mut range = self.range;
        if let Some(floors) = &self.floors {
            let (since, settled) = floors.of(names);
            range.since = since;
            range.base = since;
            range.settled = range.settled.max(settled);
        }
        owner(names, range, evidence)
    }

    fn of(&self, stat: &FileStat) -> Owner {
        match &stat.old_path {
            Some(old) => self.owner(&[&stat.path, old]),
            None => self.owner(&[&stat.path]),
        }
    }

    /// The files of `stats` that are the thread's; `None` when that cannot be said.
    pub fn own(&self, stats: Vec<FileStat>) -> Option<Vec<FileStat>> {
        if stats.is_empty() {
            return Some(stats);
        }
        self.evidence.as_ref()?;
        Some(stats.into_iter().filter(|s| self.of(s).is_own()).collect())
    }
}

impl Judge {
    /// The files of `stats` that are the thread's, and whether any of the rest may be.
    pub fn sort(&self, stats: Vec<FileStat>) -> (Vec<FileStat>, bool) {
        let mut unsure = false;
        let own = stats.into_iter().filter(|stat| {
            let owner = self.of(stat);
            unsure |= owner == Owner::Uncertain;
            owner.is_own()
        });
        let own = own.collect();
        (own, unsure)
    }
}

/// A diff's files by whose they are, those only another thread changed taken out of it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Shares {
    pub maybe: BTreeSet<String>,
    pub shared: BTreeSet<String>,
    pub hidden: usize,
    pub unknown: bool,
}

/// Takes the files only another thread changed out of `diff` and says which of the rest are not certain to be the thread's or are both threads'.
pub fn divide(mut diff: TabDiff, judge: &Judge) -> (TabDiff, Shares) {
    let owners: Vec<Owner> = diff.stats.iter().map(|s| judge.of(s)).collect();
    let named = |wanted: Owner| {
        diff.stats
            .iter()
            .zip(&owners)
            .filter(|(_, o)| **o == wanted)
            .map(|(s, _)| s.path.clone())
            .collect::<BTreeSet<_>>()
    };
    let shares = Shares {
        maybe: named(Owner::Uncertain),
        shared: named(Owner::Shared),
        hidden: owners.iter().filter(|o| **o == Owner::Other).count(),
        unknown: judge.evidence.is_none(),
    };
    if shares.hidden > 0 {
        let chunks = split_by_file(&diff.text);
        diff.text = chunks
            .iter()
            .enumerate()
            .filter(|(i, _)| owners.get(*i) != Some(&Owner::Other))
            .map(|(_, chunk)| *chunk)
            .collect();
        let mut keep = owners.iter().map(|o| *o != Owner::Other);
        diff.stats.retain(|_| keep.next().unwrap_or(true));
    }
    if !owners.contains(&Owner::Own) {
        diff.undo_to = None;
    }
    (diff, shares)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::ownership::WorkRow;
    use crate::test_support::{git, git_or_skip, init_repo_at};
    use agent_core::event::ChangeRecord;
    use serde_json::json;

    const LIVE: i64 = 1_000;

    fn thread(folder: &Path, rows: Vec<(i64, Work)>) -> ThreadWork {
        ThreadWork {
            folder: Some(folder.to_path_buf()),
            last_at: rows.last().map_or(0, |(at, _)| *at),
            whole_from: i64::MIN,
            gone: false,
            rows: rows
                .into_iter()
                .map(|(at, work)| WorkRow { at, work })
                .collect(),
        }
    }

    fn history(own: Vec<ThreadWork>, others: Vec<ThreadWork>) -> WorkHistory {
        WorkHistory {
            own,
            others,
            others_from: i64::MIN,
            lost: LostWork::default(),
            created_at: None,
        }
    }

    fn edit(item: &str, path: &str) -> Work {
        Work::Edit {
            item: item.into(),
            input: json!({ "file_path": path }),
        }
    }

    fn done(item: &str, completed: bool) -> Work {
        Work::Done {
            item: item.into(),
            completed,
        }
    }

    fn span(since: i64, until: i64) -> Span {
        Span { since, until }
    }

    fn stat(path: &str) -> FileStat {
        FileStat {
            path: path.into(),
            old_path: None,
            added: Some(1),
            deleted: Some(0),
        }
    }

    fn read(top: &Path, others: Vec<ThreadWork>) -> Party {
        evidence(top, &history(Vec::new(), others), &[], LIVE, true).others
    }

    #[test]
    fn a_thread_counts_its_turns_and_finished_edits_in_the_worktree_only() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        let away = top.join("sub/repo");
        std::fs::create_dir_all(away.join(".git")).unwrap();
        std::fs::create_dir(top.join("sub/x")).unwrap();
        let work = thread(
            &top.join("sub"),
            vec![
                (10, Work::TurnStarted),
                (11, edit("a", "x/../a.rs")),
                (12, done("a", true)),
                (13, edit("b", "/elsewhere/b.rs")),
                (14, done("b", true)),
                (15, edit("c", "c.rs")),
                (16, done("c", false)),
                (17, edit("d", "repo/d.rs")),
                (18, done("d", true)),
                (20, Work::TurnEnded),
            ],
        );
        let party = read(&top, vec![work]);
        assert_eq!(party.turns, [span(10, 20)]);
        assert_eq!(
            party.edits,
            HashMap::from([("sub/a.rs".to_owned(), vec![span(11, 12)])])
        );
        let visits = thread(
            Path::new("/elsewhere"),
            vec![
                (10, Work::TurnStarted),
                (11, edit("a", &top.join("a.rs").to_string_lossy())),
                (12, done("a", true)),
                (20, Work::TurnEnded),
                (30, Work::TurnStarted),
                (40, Work::TurnEnded),
            ],
        );
        assert_eq!(read(&top, vec![visits]).turns, [span(10, 20)]);
    }

    #[test]
    fn an_edits_path_is_followed_as_the_system_follows_it() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(top.join("dir/deep")).unwrap();
        std::fs::write(top.join("x"), "theirs").unwrap();
        std::os::unix::fs::symlink("dir/deep", top.join("link")).unwrap();
        std::os::unix::fs::symlink("nowhere", top.join("dangling")).unwrap();
        let edited = |path: &str| {
            let rows = vec![(11, edit("a", path)), (12, done("a", true))];
            let mut files: Vec<_> = read(&top, vec![thread(&top, rows)])
                .edits
                .into_keys()
                .collect();
            files.sort();
            files
        };
        assert_eq!(edited("link/../x"), ["dir/x"]);
        assert_eq!(edited("dir/../x"), ["x"]);
        assert_eq!(edited("link/new.rs"), ["dir/deep/new.rs"]);
        assert_eq!(edited("made/later/new.rs"), ["made/later/new.rs"]);
        for unknown in ["gone/../x", "x/../x", "dangling", "dangling/x"] {
            assert!(edited(unknown).is_empty(), "{unknown}");
        }
    }

    #[test]
    fn a_link_in_a_folder_that_cannot_be_searched_is_not_followed() {
        use std::os::unix::fs::PermissionsExt;
        if crate::fsutil::effective_uid() == 0 {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        let closed = top.join("closed");
        std::fs::create_dir(&closed).unwrap();
        std::fs::write(top.join("x.rs"), "x").unwrap();
        let link = closed.join("link.rs");
        std::os::unix::fs::symlink(top.join("x.rs"), &link).unwrap();
        let mode = |mode| {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(&closed, mode).unwrap();
        };
        let mut found = Vec::new();
        for closed in [0o600, 0o000] {
            mode(closed);
            found.push(real_file(&link));
        }
        mode(0o700);
        assert_eq!(found, [None, None]);
        assert_eq!(real_file(&link), Some(top.join("x.rs")));
        let removed = closed.join("removed.rs");
        assert_eq!(real_file(&removed), Some(removed.clone()));
    }

    #[test]
    fn a_turn_ends_when_it_can_no_longer_be_running() {
        let top = tempfile::tempdir().unwrap();
        let top = top.path();
        let turns = |rows| read(top, vec![thread(top, rows)]).turns;
        assert_eq!(
            turns(vec![(2_000, Work::TurnStarted)]),
            [span(2_000, i64::MAX)],
            "it runs"
        );
        assert_eq!(
            turns(vec![(10, Work::TurnStarted), (20, done("x", true))]),
            [span(10, 20)],
            "its app is gone"
        );
        assert_eq!(
            turns(vec![
                (10, Work::TurnStarted),
                (20, done("x", true)),
                (2_000, Work::SessionStarted(None)),
                (2_010, Work::TurnStarted),
                (2_020, Work::TurnEnded),
            ]),
            [span(10, 20), span(2_010, 2_020)],
            "a new process took over"
        );
        assert_eq!(
            turns(vec![
                (10, Work::TurnStarted),
                (20, Work::TurnStarted),
                (30, Work::SessionEnded)
            ]),
            [span(10, 30)]
        );
        assert_eq!(turns(vec![(20, Work::TurnEnded)]), [span(i64::MIN, 20)]);
    }

    #[test]
    fn a_thread_read_in_part_may_have_been_running() {
        let top = tempfile::tempdir().unwrap();
        let top = top.path();
        let mut work = thread(top, vec![(2_000, done("x", true))]);
        work.whole_from = 1_990;
        let party = read(top, vec![work.clone()]);
        assert_eq!(party.turns, [span(i64::MIN, i64::MAX)]);
        assert_eq!(party.known_since, 1_990);
        work.rows.insert(
            0,
            WorkRow {
                at: 1_995,
                work: Work::TurnStarted,
            },
        );
        assert_eq!(read(top, vec![work]).turns, [span(1_995, i64::MAX)]);
    }

    #[test]
    fn a_record_and_a_terminal_visit_count_in_their_own_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path();
        let record = |toplevel: &Path| {
            Work::Changes(ChangeRecord {
                toplevel: toplevel.to_string_lossy().into_owned(),
                since: 10,
                until: 20,
                paths: vec!["gen.rs".into()],
                states: Vec::new(),
            })
        };
        let rows = vec![(20, record(top)), (21, record(Path::new("/elsewhere")))];
        let party = read(top, vec![thread(Path::new("/elsewhere"), rows)]);
        assert_eq!(party.records.len(), 1);
        assert_eq!(party.turns, [span(10, 20)]);
        let visit = |folder: &Path| Visit {
            folder: folder.to_path_buf(),
            span: span(1, 2),
        };
        let visits = [visit(top), visit(Path::new("/elsewhere"))];
        let found = evidence(top, &history(vec![], vec![]), &visits, LIVE, true);
        assert_eq!(found.others.turns, [span(1, 2)]);
    }

    #[test]
    fn an_edit_that_may_have_been_here_makes_its_turn_count() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        std::fs::write(top.join("x"), "").unwrap();
        let turns = |work: Vec<(i64, Work)>| {
            let mut rows = vec![(10, Work::TurnStarted)];
            rows.extend(work);
            rows.push((20, Work::TurnEnded));
            read(&top, vec![thread(Path::new("/elsewhere"), rows)]).turns
        };
        let at = |path: &str| top.join(path).to_string_lossy().into_owned();
        let here = [span(10, 20)];
        assert_eq!(turns(vec![(11, edit("a", &at("gone/../x")))]), here);
        assert_eq!(turns(vec![(11, edit("a", &at("x")))]), here, "cut off");
        assert_eq!(turns(vec![(11, Work::Reached(vec![top.join("x")]))]), here);
        assert!(turns(vec![(11, edit("a", "/elsewhere/x"))]).is_empty());
    }

    #[test]
    fn work_lost_in_the_worktree_is_unknown_and_elsewhere_changes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().canonicalize().unwrap();
        let known = |lost: LostWork| {
            let mut history = history(vec![], vec![]);
            history.lost = lost;
            let found = evidence(&top, &history, &[], LIVE, true);
            assert_eq!(found.own.known_since, found.others.known_since);
            found.others.known_since
        };
        let folder = |folder: PathBuf| LostWork {
            everywhere: None,
            folders: [(folder, 70)].into(),
        };
        assert_eq!(known(folder("/elsewhere".into())), i64::MIN);
        assert_eq!(known(folder(top.join("gone/sub"))), 71);
        assert_eq!(known(folder(top.clone())), 71);
        let everywhere = LostWork {
            everywhere: Some(80),
            ..folder(top.clone())
        };
        assert_eq!(known(everywhere), 81);
    }

    #[test]
    fn a_commit_no_longer_behind_the_one_out_is_a_move() {
        let log = "d c\ne c\nc b\nb a\na\n";
        let at = |heads: &[&str]| {
            let seen: Vec<(i64, String)> = heads
                .iter()
                .zip(1..)
                .map(|(head, at)| (at, (*head).to_owned()))
                .collect();
            last_move(log, &seen)
        };
        assert_eq!(at(&["a", "b", "d"]), i64::MIN, "commits only");
        assert_eq!(at(&["d", "c"]), 2, "a reset");
        assert_eq!(at(&["d", "c", "d"]), 2, "and back");
        assert_eq!(at(&["d", "e", "e"]), 2, "another branch");
        assert_eq!(at(&["a", "gone", "b"]), 3, "a commit git no longer has");
    }

    fn state(at: i64, head: &str, dirty: &[&str]) -> FolderState {
        FolderState {
            at,
            head: head.into(),
            dirty: Some(dirty.iter().map(|d| (*d).to_owned()).collect()),
        }
    }

    fn seen(floors: &Floors, states: &[FolderState]) -> Floors {
        let none = history(Vec::new(), Vec::new());
        floors.clone().seen(Path::new("/w"), &none, states)
    }

    const LOG: &[u8] = b"\x01c3 c2\0\na.rs\0\0\x01c2 c1\0\nb.rs\0\0\x01c1 \0\na.rs\0b.rs\0";

    #[test]
    fn a_file_counts_from_when_it_was_last_seen_as_committed() {
        let floors = parse_floors(LOG, 4);
        assert_eq!(floors.of(&["a.rs"]), (0, i64::MAX), "nothing recorded");
        assert_eq!(floors.of(&["new.rs"]), (0, i64::MIN), "never committed");
        let states = [state(100, "c2", &["a.rs"]), state(200, "c3", &["b.rs"])];
        let floors = seen(&floors, &states);
        assert_eq!(floors.of(&["a.rs"]), (201, 200));
        assert_eq!(floors.of(&["b.rs"]), (101, 100));
        assert_eq!(floors.of(&["a.rs", "b.rs"]), (0, 200));
        let elsewhere = seen(&parse_floors(LOG, 4), &[state(300, "other", &[])]);
        assert_eq!(elsewhere.of(&["a.rs"]), (0, i64::MAX));
        let cut = parse_floors(LOG, 3);
        assert_eq!(cut.of(&["old.rs"]), (0, i64::MAX), "log cut");
        let unknown = FolderState {
            dirty: None,
            ..state(200, "c3", &[])
        };
        let unknown = seen(&parse_floors(LOG, 4), &[unknown]);
        assert_eq!(unknown.of(&["a.rs"]), (0, 200), "too many files to say");
    }

    #[test]
    fn a_folders_state_and_commits_are_read_from_git_whatever_their_dates() {
        if !git_or_skip() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        init_repo_at(tmp.path(), &[("a.txt", b"a\n"), ("sub/b.txt", b"b\n")]);
        let head = git(tmp.path(), &["rev-parse", "HEAD"]);
        std::fs::write(tmp.path().join("a.txt"), "changed\n").unwrap();
        std::fs::write(tmp.path().join("new.txt"), "new\n").unwrap();
        let (_, state) = crate::filediff::take_turn_start(tmp.path(), 9, "t", true)
            .unwrap()
            .unwrap();
        let state = state.unwrap();
        assert_eq!(state.head, head);
        assert_eq!(
            state.dirty,
            Some(vec!["a.txt".to_owned(), "new.txt".to_owned()])
        );
        let floors = seen(
            &floors(tmp.path(), &head).unwrap(),
            std::slice::from_ref(&state),
        );
        assert_eq!(floors.of(&["a.txt"]), (0, state.at));
        assert_eq!(floors.of(&["sub/b.txt"]), (state.at + 1, state.at));
        assert_eq!(floors.of(&["new.txt"]), (0, i64::MIN));
        assert_eq!(checkpoint_time(tmp.path(), &head), Ok(None));
        let refname = crate::git::checkpoint_ref(9, 1);
        let taken = git(tmp.path(), &["rev-parse", &refname]);
        assert!(checkpoint_time(tmp.path(), &taken).unwrap().is_some());
        assert!(checkpoint_time(tmp.path(), "--output=x").is_err());
    }

    fn diff(paths: &[&str]) -> TabDiff {
        TabDiff {
            stats: paths.iter().map(|p| stat(p)).collect(),
            text: paths
                .iter()
                .map(|p| format!("diff --git a/{p} b/{p}\n+{p}\n"))
                .collect(),
            omitted_lines: 0,
            too_large: false,
            undo_to: Some("c0ffee".into()),
            from: "c0ffee".into(),
            to_checkpoint: None,
        }
    }

    fn two_threads() -> Judge {
        let turn = |since, until, paths: &[(&str, i64)]| Party {
            turns: vec![span(since, until)],
            edits: paths
                .iter()
                .map(|(p, at)| ((*p).to_owned(), vec![span(*at, *at)]))
                .collect(),
            ..Party::default()
        };
        Judge {
            evidence: Some(Evidence {
                own: turn(100, 200, &[("mine", 110), ("both", 120)]),
                others: turn(105, 250, &[("theirs", 160), ("both", 170)]),
                alone_is_own: true,
            }),
            range: Range::from(100),
            floors: None,
        }
    }

    #[test]
    fn a_diff_drops_another_threads_files_and_sets_the_uncertain_apart() {
        let all = ["both", "mine", "shell", "theirs"];
        let (kept, shares) = divide(diff(&all), &two_threads());
        let paths: Vec<_> = kept.stats.iter().map(|s| s.path.as_str()).collect();
        assert_eq!(paths, ["both", "mine", "shell"]);
        assert!(!kept.text.contains("theirs"));
        assert_eq!(split_by_file(&kept.text).len(), 3);
        assert_eq!(shares.maybe, BTreeSet::from(["shell".to_owned()]));
        assert_eq!(shares.shared, BTreeSet::from(["both".to_owned()]));
        assert_eq!((shares.hidden, shares.unknown), (1, false));
        assert!(kept.undo_to.is_some());
        let (kept, _) = divide(diff(&["both", "shell", "theirs"]), &two_threads());
        assert_eq!(kept.undo_to, None, "nothing here is this thread's alone");
        let own = two_threads().own(all.iter().map(|p| stat(p)).collect());
        assert_eq!(own.map(|o| o.len()), Some(2));
        let (own, unsure) = two_threads().sort(all.iter().map(|p| stat(p)).collect());
        assert_eq!((own.len(), unsure), (2, true));
        assert_eq!(two_threads().sort(vec![stat("theirs")]), (vec![], false));
    }

    #[test]
    fn with_no_evidence_nothing_is_the_threads() {
        let (kept, shares) = divide(diff(&["a", "b"]), &Judge::unknown());
        assert_eq!(kept.stats.len(), 2);
        assert_eq!(shares.maybe.len(), 2);
        assert!(shares.unknown);
        assert_eq!(kept.undo_to, None);
        assert_eq!(Judge::unknown().own(vec![stat("a")]), None);
        assert_eq!(Judge::unknown().own(Vec::new()), Some(Vec::new()));
    }

    #[test]
    fn work_from_before_a_file_was_seen_as_committed_is_left_out() {
        let mut judge = two_threads();
        let log = b"\x01c1 \0\nmine\0both\0";
        judge.floors = Some(seen(
            &parse_floors(log, 4),
            &[state(115, "c1", &["both"]), state(130, "c1", &["mine"])],
        ));
        assert_eq!(judge.owner(&["mine"]), Owner::Uncertain);
        assert_eq!(judge.owner(&["both"]), Owner::Other);
        let dirty = state(115, "c1", &["both"]);
        judge.floors = Some(seen(&parse_floors(log, 4), &[dirty]));
        assert_eq!(judge.owner(&["both"]), Owner::Shared);
        judge.floors = Some(parse_floors(log, 4));
        assert_eq!(judge.owner(&["both"]), Owner::Uncertain);
    }

    #[test]
    fn a_turns_record_keeps_both_names_of_a_rename_and_is_bounded() {
        let renamed = FileStat {
            old_path: Some("old.rs".into()),
            ..stat("new.rs")
        };
        assert_eq!(recorded_paths(&[renamed]), ["old.rs", "new.rs"]);
        let many: Vec<_> = (0..600).map(|n| stat(&n.to_string())).collect();
        assert_eq!(recorded_paths(&many).len(), CHANGE_RECORD_PATHS);
    }
}
