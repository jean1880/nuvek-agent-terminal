use std::collections::{BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};

use agent_core::change_owner::{owner, Evidence, Owner, Party, Range, Recorded, Span};
use agent_core::event::CHANGE_RECORD_PATHS;

use crate::diff::{split_by_file, FileStat};
use crate::git::{discover, git_raw, TabDiff, QUERY_TIMEOUT_SECS, SNAPSHOT_TIMEOUT_SECS};
use crate::session_worktrees::{edited_paths, item_base};
use crate::store::ownership::{ThreadWork, Work, WorkHistory};

const MAX_FLOOR_COMMITS: usize = 500;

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

/// A turn being read: when it began, and whether it worked in the worktree.
#[derive(Clone, Copy)]
struct Open {
    since: i64,
    here: bool,
}

/// Adds what one thread did in `place` to `party`, a turn from before `live_since` ending with the app that ran it.
fn add_thread(party: &mut Party, place: &mut Place, work: &ThreadWork, live_since: i64) {
    party.known_since = party.known_since.max(work.whole_from);
    let mut cwd = work.folder.clone();
    let mut inside = cwd.as_deref().is_some_and(|c| place.dir(c).is_some());
    let mut edits: HashMap<&str, Vec<String>> = HashMap::new();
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
                let files = edited_paths(input, &base)
                    .iter()
                    .filter_map(|p| place.file(p))
                    .collect();
                edits.insert(item, files);
            }
            Work::Done { item, completed } => {
                let files = edits.remove(item.as_str()).unwrap_or_default();
                if *completed && !files.is_empty() {
                    if let Some(turn) = &mut open {
                        turn.here = true;
                    }
                    for file in files {
                        party.edits.entry(file).or_default().push(row.at);
                    }
                }
            }
            Work::Changes(record) => {
                if place.is(Path::new(&record.toplevel)) {
                    let span = Span {
                        since: record.since,
                        until: record.until,
                    };
                    party.turns.push(span);
                    party.records.push(Recorded {
                        span,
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
    let running = open.is_some_and(|t| t.since >= live_since) || work.last_at >= live_since;
    let until = if running { i64::MAX } else { work.last_at };
    close(party, &mut open, until);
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
    let mut found = Evidence {
        own: Party::default(),
        others: Party {
            known_since: history.others_from,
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

/// When each file was last committed, in milliseconds: work from before then is not in a diff against that commit.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Floors {
    files: HashMap<String, i64>,
    unseen: i64,
}

impl Floors {
    /// From when work on the file known by `names` counts.
    fn of(&self, names: &[&str]) -> i64 {
        names
            .iter()
            .map(|n| self.files.get(*n).copied().unwrap_or(self.unseen))
            .max()
            .unwrap_or(self.unseen)
    }
}

/// When each file of the worktree at `toplevel` was last committed up to `rev`; blocking.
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
            "-n",
            &count,
            "-z",
            "--no-renames",
            "--name-only",
            "--format=%x01%ct",
            rev,
            "--",
        ],
        &[],
        SNAPSHOT_TIMEOUT_SECS,
    )?;
    Ok(parse_floors(&log, MAX_FLOOR_COMMITS))
}

/// Reads a NUL-separated log of commit times and names, a log of `cap` commits taken as cut short.
fn parse_floors(log: &[u8], cap: usize) -> Floors {
    let mut found = Floors::default();
    let mut at = 0;
    let mut commits = 0;
    let mut oldest = i64::MAX;
    for field in log.split(|b| *b == 0) {
        let field = String::from_utf8_lossy(field);
        let name = field.trim_start_matches('\n');
        if let Some(time) = name.strip_prefix('\u{1}') {
            let seconds: i64 = time.trim().parse().unwrap_or(0);
            at = seconds.saturating_mul(1000).saturating_add(1000);
            oldest = oldest.min(at);
            commits += 1;
        } else if !name.is_empty() {
            let known = found.files.entry(name.to_owned()).or_insert(at);
            *known = (*known).max(at);
        }
    }
    if commits >= cap {
        found.unseen = oldest;
    }
    found
}

/// When commit `rev` was made, in milliseconds, its second's start; blocking.
pub fn commit_time(toplevel: &Path, rev: &str) -> Result<i64, String> {
    if !crate::filediff::is_object_id(rev) {
        return Err(format!("Not a recorded state: {rev:?}"));
    }
    let out = git_raw(
        toplevel,
        ["log", "-1", "--format=%ct", rev, "--"],
        &[],
        QUERY_TIMEOUT_SECS,
    )?;
    let seconds: i64 = String::from_utf8_lossy(&out)
        .trim()
        .parse()
        .map_err(|_| format!("git gave no time for {rev}"))?;
    Ok(seconds.saturating_mul(1000))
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
            range.since = floors.of(names);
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
            HashMap::from([("sub/a.rs".to_owned(), vec![12])])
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
    fn floors_are_each_files_last_commit() {
        let log = b"\x01300\0\na.rs\0\0\x01200\0\na.rs\0b.rs\0";
        let whole = parse_floors(log, 3);
        assert_eq!(whole.of(&["a.rs"]), 301_000);
        assert_eq!(whole.of(&["b.rs"]), 201_000);
        assert_eq!(whole.of(&["new.rs"]), 0, "never committed");
        assert_eq!(whole.of(&["new.rs", "b.rs"]), 201_000);
        assert_eq!(parse_floors(log, 2).of(&["old.rs"]), 201_000, "log cut");
    }

    #[test]
    fn floors_and_times_are_read_from_git() {
        if !git_or_skip() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        init_repo_at(tmp.path(), &[("a.txt", b"a\n"), ("sub/b.txt", b"b\n")]);
        let head = git(tmp.path(), &["rev-parse", "HEAD"]);
        let at = commit_time(tmp.path(), &head).unwrap();
        assert!(at > 0);
        let found = floors(tmp.path(), &head).unwrap();
        assert_eq!(found.of(&["a.txt"]), at + 1000);
        assert_eq!(found.of(&["sub/b.txt"]), at + 1000);
        assert_eq!(found.of(&["new.txt"]), 0);
        assert!(commit_time(tmp.path(), "--output=x").is_err());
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
                .map(|(p, at)| ((*p).to_owned(), vec![*at]))
                .collect(),
            ..Party::default()
        };
        Judge {
            evidence: Some(Evidence {
                own: turn(100, 200, &[("mine", 110), ("both", 120)]),
                others: turn(150, 250, &[("theirs", 160), ("both", 170)]),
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
    fn a_file_counts_only_from_its_last_commit() {
        let mut judge = two_threads();
        judge.floors = Some(Floors {
            files: HashMap::from([("mine".to_owned(), 115)]),
            unseen: 0,
        });
        assert_eq!(judge.owner(&["mine"]), Owner::Uncertain);
        assert_eq!(judge.owner(&["both"]), Owner::Shared);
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
