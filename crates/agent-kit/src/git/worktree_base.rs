use super::{
    commit_tree, create_ref, diff_against, diff_trees, discover, fresh_snapshot, git_raw, numstat,
    trimmed, DiffOutcome, RepoInfo, QUERY_TIMEOUT_SECS,
};
use crate::diff::{DiffBase, FileStat, SessionStart};
use std::path::Path;

pub const NOTHING_RECORDED: &str = "Nothing recorded for this worktree yet";
pub const NO_LAST_TURN: &str = "No snapshot was taken of this worktree when the last turn started";
pub const WORKTREE_BASE_REF_ROOT: &str = "refs/agent-terminal/worktree-base";

const MAX_REFLOG_ENTRIES: &str = "1000";

/// The ref that keeps worktree baseline `commit` from garbage collection until pruned by age.
pub fn worktree_base_ref(commit: &str) -> String {
    format!("{WORKTREE_BASE_REF_ROOT}/{commit}")
}

/// Records `tree` as a parentless commit held by its own ref.
fn keep(repo: &RepoInfo, tree: &str) -> Result<String, String> {
    let commit = commit_tree(repo, tree, None, "agent-terminal worktree baseline")?;
    hold(repo, &commit)?;
    Ok(commit)
}

/// Creates `commit`'s ref with an empty old value, accepting one that already holds it.
fn hold(repo: &RepoInfo, commit: &str) -> Result<(), String> {
    let refname = worktree_base_ref(commit);
    if let Err(why) = create_ref(repo, &refname, commit) {
        let held = git_raw(
            &repo.toplevel,
            ["rev-parse", "-q", "--verify", &refname],
            &[],
            QUERY_TIMEOUT_SECS,
        )
        .map(|out| trimmed(&out))
        .unwrap_or_default();
        if held != commit {
            return Err(why);
        }
    }
    Ok(())
}

/// The repository whose worktree is at `toplevel`; `None` when it is gone or not one.
fn repo_at(toplevel: &Path) -> Result<Option<RepoInfo>, String> {
    if !toplevel.is_dir() {
        return Ok(None);
    }
    discover(toplevel)
}

/// Rejects a baseline that is not a bare object id, so none reaches git as an option.
fn checked(baseline: &str) -> Result<&str, String> {
    if crate::filediff::is_object_id(baseline) {
        Ok(baseline)
    } else {
        Err(format!("Not a recorded state: {baseline:?}"))
    }
}

/// Snapshots the worktree at `toplevel` as a commit kept by its own ref; `None` outside a repository or when git is busy.
pub fn take_worktree_baseline(toplevel: &Path) -> Result<Option<String>, String> {
    let Some(repo) = repo_at(toplevel)? else {
        return Ok(None);
    };
    match fresh_snapshot(&repo, "worktree-base")? {
        Some(tree) => keep(&repo, &tree).map(Some),
        None => Ok(None),
    }
}

/// The commit the worktree at `toplevel` had out at `since_ms`, or the first it had out when it is newer; `None` outside a repository or with no reflog.
pub fn worktree_commit_at(toplevel: &Path, since_ms: i64) -> Result<Option<String>, String> {
    let Some(repo) = repo_at(toplevel)? else {
        return Ok(None);
    };
    if repo.head.is_none() {
        return Ok(None);
    }
    let log = git_raw(
        &repo.toplevel,
        [
            "log",
            "-g",
            "-n",
            MAX_REFLOG_ENTRIES,
            "--date=unix",
            "--format=%H %gd",
            "HEAD",
            "--",
        ],
        &[],
        QUERY_TIMEOUT_SECS,
    )?;
    Ok(commit_at(&String::from_utf8_lossy(&log), since_ms / 1000))
}

/// The commit of the newest reflog line not after `since`, else that of the oldest line.
fn commit_at(log: &str, since: i64) -> Option<String> {
    let entries = log.lines().filter_map(|line| {
        let (commit, place) = line.split_once(' ')?;
        let at: i64 = place.split_once("@{")?.1.strip_suffix('}')?.parse().ok()?;
        crate::filediff::is_object_id(commit).then_some((commit, at))
    });
    let mut oldest = None;
    for (commit, at) in entries {
        oldest = Some(commit.to_owned());
        if at <= since {
            break;
        }
    }
    oldest
}

/// Snapshots the worktree at `toplevel` as a bare tree id, writing no ref; `None` outside a repository or when git is busy.
pub fn take_worktree_snapshot(toplevel: &Path) -> Result<Option<String>, String> {
    let Some(repo) = repo_at(toplevel)? else {
        return Ok(None);
    };
    fresh_snapshot(&repo, "worktree-turn")
}

/// Whether `tree` is still in `repo`'s object store.
fn tree_exists(repo: &RepoInfo, tree: &str) -> bool {
    git_raw(
        &repo.toplevel,
        ["cat-file", "-e", &format!("{tree}^{{tree}}")],
        &[],
        QUERY_TIMEOUT_SECS,
    )
    .is_ok()
}

/// The diff of the worktree at `toplevel` for `base`, ThisTab from `baseline` and LastTurn between the `last_turn` start and end snapshots, never offering Undo.
pub fn worktree_diff(
    toplevel: &Path,
    base: DiffBase,
    baseline: Option<&str>,
    last_turn: Option<(&str, &str)>,
) -> Result<DiffOutcome, String> {
    let Some(repo) = repo_at(toplevel)? else {
        return Ok(DiffOutcome::NotRepo);
    };
    let (base, start) = match base {
        DiffBase::LastTurn => {
            let Some((from, to)) = last_turn else {
                return Ok(DiffOutcome::Unavailable(NO_LAST_TURN.to_string()));
            };
            let (from, to) = (checked(from)?, checked(to)?);
            if !tree_exists(&repo, from) || !tree_exists(&repo, to) {
                return Ok(DiffOutcome::Unavailable(NO_LAST_TURN.to_string()));
            }
            let mut diff = diff_trees(&repo, from, to)?;
            diff.undo_to = None;
            diff.to_checkpoint = None;
            return Ok(DiffOutcome::Ready(diff));
        }
        DiffBase::ThisTab => match baseline {
            Some(rev) => (base, SessionStart::At(checked(rev)?.to_owned())),
            None => return Ok(DiffOutcome::Unavailable(NOTHING_RECORDED.to_string())),
        },
        DiffBase::Uncommitted | DiffBase::TargetBranch => (base, SessionStart::NotStarted),
    };
    let mut outcome = diff_against(&repo, base, &start, &[], "worktree-diff")?;
    if let DiffOutcome::Ready(diff) = &mut outcome {
        diff.undo_to = None;
        diff.to_checkpoint = None;
    }
    Ok(outcome)
}

/// Lists what changed in the worktree at `toplevel` since `baseline`; `None` outside a repository or when git is busy.
pub fn worktree_changes(toplevel: &Path, baseline: &str) -> Result<Option<Vec<FileStat>>, String> {
    let baseline = checked(baseline)?;
    let Some(repo) = repo_at(toplevel)? else {
        return Ok(None);
    };
    let Some(current) = fresh_snapshot(&repo, "worktree-stat")? else {
        return Ok(None);
    };
    numstat(&repo, baseline, &current).map(Some)
}

#[cfg(test)]
mod tests {
    use super::super::{tab_diff, SessionStat, TabDiff, REF_ROOT};
    use super::*;
    use crate::test_support::{git as sh, git_or_skip, init_repo_at};
    use std::fs;
    use std::path::PathBuf;

    fn repo() -> Option<tempfile::TempDir> {
        if !git_or_skip() {
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        init_repo_at(
            dir.path(),
            &[
                ("a.txt", b"one\n"),
                ("b.txt", b"bee\n"),
                (".gitignore", b"ignored/\n"),
            ],
        );
        Some(dir)
    }

    fn linked(main: &Path, parent: &Path, branch: &str) -> PathBuf {
        let wt = parent.join(branch);
        sh(
            main,
            &["worktree", "add", "-q", "-b", branch, wt.to_str().unwrap()],
        );
        wt
    }

    fn ready(outcome: DiffOutcome) -> TabDiff {
        match outcome {
            DiffOutcome::Ready(diff) => diff,
            other => panic!("expected a diff, got {other:?}"),
        }
    }

    fn paths(diff: &TabDiff) -> Vec<&str> {
        diff.stats.iter().map(|s| s.path.as_str()).collect()
    }

    fn files(dir: &Path, out: &mut Files) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.file_name().is_some_and(|n| n == ".git") {
                continue;
            }
            if path.is_dir() {
                files(&path, out);
            } else {
                out.push((path.clone(), fs::read(&path).unwrap()));
            }
        }
    }

    /// Each file under a worktree with its bytes.
    type Files = Vec<(PathBuf, Vec<u8>)>;

    /// Everything of the user's that a baseline or diff must leave byte-for-byte alone.
    fn user_state(dir: &Path) -> (Vec<u8>, String, String, Files) {
        let index = PathBuf::from(sh(
            dir,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        ));
        let mut tree = Vec::new();
        files(dir, &mut tree);
        tree.sort();
        (
            fs::read(index).unwrap(),
            sh(dir, &["rev-parse", "HEAD"]),
            sh(dir, &["stash", "list", "--format=%H %gs"]),
            tree,
        )
    }

    #[test]
    fn a_linked_worktree_shows_only_what_changed_after_its_baseline() {
        let Some(main) = repo() else { return };
        let parent = tempfile::tempdir().unwrap();
        let wt = linked(main.path(), parent.path(), "side");
        fs::write(wt.join("a.txt"), "before\n").unwrap();
        let base = take_worktree_baseline(&wt).unwrap().unwrap();
        fs::write(wt.join("b.txt"), "after\n").unwrap();
        fs::write(wt.join("new.txt"), "fresh\n").unwrap();
        let diff = ready(worktree_diff(&wt, DiffBase::ThisTab, Some(&base), None).unwrap());
        assert_eq!(paths(&diff), vec!["b.txt", "new.txt"]);
        assert_eq!(diff.undo_to, None);
        assert_eq!(diff.to_checkpoint, None);
        let stat = SessionStat::of(&worktree_changes(&wt, &base).unwrap().unwrap());
        assert_eq!((stat.files, stat.added, stat.deleted), (2, 2, 1));
        assert_eq!(
            sh(main.path(), &["rev-parse", &worktree_base_ref(&base)]),
            base
        );
    }

    #[test]
    fn a_worktree_found_late_starts_at_the_commit_it_had_out_then() {
        let Some(main) = repo() else { return };
        let parent = tempfile::tempdir().unwrap();
        let wt = linked(main.path(), parent.path(), "side");
        let made = sh(&wt, &["rev-parse", "HEAD"]);
        assert_eq!(
            worktree_commit_at(&wt, 0).unwrap().as_deref(),
            Some(made.as_str())
        );
        let (one, two, three) = ("1".repeat(40), "2".repeat(40), "3".repeat(40));
        let log = format!("{three} HEAD@{{300}}\n{two} HEAD@{{200}}\n{one} HEAD@{{100}}\n");
        assert_eq!(commit_at(&log, 250).as_deref(), Some(two.as_str()));
        assert_eq!(commit_at(&log, 300).as_deref(), Some(three.as_str()));
        assert_eq!(commit_at(&log, 50).as_deref(), Some(one.as_str()));
        assert_eq!(commit_at("", 50), None);
        assert_eq!(worktree_commit_at(parent.path(), 0).unwrap(), None);
    }

    #[test]
    fn a_baseline_survives_gc_and_goes_with_age_pruning_and_uninstall() {
        let Some(main) = repo() else { return };
        let dir = main.path();
        fs::write(dir.join("only-here.txt"), "kept\n").unwrap();
        let base = take_worktree_baseline(dir).unwrap().unwrap();
        fs::remove_file(dir.join("only-here.txt")).unwrap();
        sh(dir, &["reflog", "expire", "--expire=now", "--all"]);
        sh(dir, &["gc", "-q", "--prune=now"]);
        sh(dir, &["cat-file", "-e", &format!("{base}:only-here.txt")]);
        let diff = ready(worktree_diff(dir, DiffBase::ThisTab, Some(&base), None).unwrap());
        assert_eq!(paths(&diff), vec!["only-here.txt"]);

        let repo = discover(dir).unwrap().unwrap();
        let entries = super::super::list_refs(&repo).unwrap();
        let ours = worktree_base_ref(&base);
        assert!(entries.iter().any(|e| e.refname == ours), "{entries:?}");
        assert!(super::super::checkpoints_of(&entries, 0).is_empty());
        assert!(!super::super::refs_to_prune(&entries, 0, 50, 0).contains(&ours));
        assert!(super::super::refs_to_prune(&entries, 0, 50, u64::MAX).contains(&ours));
        assert!(ours.starts_with(&format!("{REF_ROOT}/")));
    }

    #[test]
    fn an_identical_baseline_ref_is_accepted_and_a_different_one_is_never_overwritten() {
        let Some(main) = repo() else { return };
        let repo = discover(main.path()).unwrap().unwrap();
        let tree = sh(main.path(), &["rev-parse", "HEAD^{tree}"]);
        let commit = keep(&repo, &tree).unwrap();
        let refname = worktree_base_ref(&commit);
        hold(&repo, &commit).unwrap();
        assert_eq!(sh(main.path(), &["rev-parse", &refname]), commit);
        let head = sh(main.path(), &["rev-parse", "HEAD"]);
        sh(main.path(), &["update-ref", &refname, &head]);
        assert!(hold(&repo, &commit).is_err());
        assert_eq!(sh(main.path(), &["rev-parse", &refname]), head);
    }

    #[test]
    fn no_baseline_and_last_turn_are_unavailable() {
        let Some(main) = repo() else { return };
        assert_eq!(
            worktree_diff(main.path(), DiffBase::ThisTab, None, None).unwrap(),
            DiffOutcome::Unavailable(NOTHING_RECORDED.to_string())
        );
        assert_eq!(
            worktree_diff(main.path(), DiffBase::LastTurn, Some("abc"), None).unwrap(),
            DiffOutcome::Unavailable(NO_LAST_TURN.to_string())
        );
        assert!(worktree_diff(main.path(), DiffBase::ThisTab, Some("--output=x"), None).is_err());
        assert!(worktree_changes(main.path(), "-p").is_err());
    }

    #[test]
    fn last_turn_is_the_last_finished_turn_between_its_snapshots_and_leaves_user_state_alone() {
        let Some(main) = repo() else { return };
        let parent = tempfile::tempdir().unwrap();
        let wt = linked(main.path(), parent.path(), "side");
        let snap = |dir: &Path| take_worktree_snapshot(dir).unwrap().unwrap();
        fs::write(wt.join("a.txt"), "before one\n").unwrap();
        let start_one = snap(&wt);
        fs::write(wt.join("b.txt"), "turn one\n").unwrap();
        let end_one = snap(&wt);
        let start_two = snap(&wt);
        fs::write(wt.join("new.txt"), "turn two, still running\n").unwrap();
        let before = user_state(&wt);
        let last = ready(
            worktree_diff(&wt, DiffBase::LastTurn, None, Some((&start_one, &end_one))).unwrap(),
        );
        assert_eq!(
            paths(&last),
            vec!["b.txt"],
            "turn two's edit is not in turn one's"
        );
        assert_eq!(last.undo_to, None);
        assert_eq!(last.to_checkpoint, None);
        let ended = snap(&wt);
        let two = ready(
            worktree_diff(&wt, DiffBase::LastTurn, None, Some((&start_two, &ended))).unwrap(),
        );
        assert_eq!(paths(&two), vec!["new.txt"]);
        assert_eq!(user_state(&wt), before);
        assert!(fs::read_dir(main.path().join(".git/refs"))
            .unwrap()
            .all(|e| e.unwrap().file_name() != "agent-terminal"));
        assert!(worktree_diff(
            &wt,
            DiffBase::LastTurn,
            None,
            Some(("--output=x", &end_one))
        )
        .is_err());
    }

    #[test]
    fn a_collected_turn_snapshot_is_unavailable_not_an_error() {
        let Some(main) = repo() else { return };
        let gone = "0123456789abcdef0123456789abcdef01234567";
        let here = take_worktree_snapshot(main.path()).unwrap().unwrap();
        assert_eq!(
            worktree_diff(main.path(), DiffBase::LastTurn, None, Some((gone, &here))).unwrap(),
            DiffOutcome::Unavailable(NO_LAST_TURN.to_string())
        );
    }

    #[test]
    fn outside_a_repository_or_gone_there_is_nothing() {
        if !git_or_skip() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let gone = tmp.path().join("gone");
        for dir in [tmp.path(), gone.as_path()] {
            assert_eq!(take_worktree_baseline(dir).unwrap(), None);
            assert_eq!(
                worktree_diff(dir, DiffBase::Uncommitted, None, None).unwrap(),
                DiffOutcome::NotRepo
            );
            assert_eq!(worktree_changes(dir, "abc").unwrap(), None);
        }
    }

    fn leaves_user_state_alone(dir: &Path) {
        fs::write(dir.join("a.txt"), "edited\n").unwrap();
        fs::write(dir.join("b.txt"), "staged\n").unwrap();
        sh(dir, &["add", "b.txt"]);
        fs::write(dir.join("loose.txt"), "untracked\n").unwrap();
        let before = user_state(dir);
        let base = take_worktree_baseline(dir).unwrap().unwrap();
        fs::write(dir.join("later.txt"), "later\n").unwrap();
        let before_diff = user_state(dir);
        for base_kind in DiffBase::ALL {
            worktree_diff(dir, base_kind, Some(&base), None).unwrap();
        }
        worktree_changes(dir, &base).unwrap().unwrap();
        assert_eq!(user_state(dir), before_diff, "a diff touched user state");
        fs::remove_file(dir.join("later.txt")).unwrap();
        assert_eq!(user_state(dir), before, "the baseline touched user state");
    }

    #[test]
    fn baselines_and_diffs_leave_the_users_git_state_alone() {
        let Some(main) = repo() else { return };
        fs::write(main.path().join("a.txt"), "stashed\n").unwrap();
        sh(main.path(), &["stash", "-q"]);
        leaves_user_state_alone(main.path());
        let parent = tempfile::tempdir().unwrap();
        let wt = linked(main.path(), parent.path(), "side");
        leaves_user_state_alone(&wt);
    }

    #[test]
    fn baselines_and_diffs_leave_a_split_index_alone() {
        let Some(main) = repo() else { return };
        sh(main.path(), &["config", "core.splitIndex", "true"]);
        sh(main.path(), &["update-index", "--split-index"]);
        let shared = fs::read_dir(main.path().join(".git"))
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().starts_with("sharedindex."));
        assert!(shared, "fixture did not produce a split index");
        leaves_user_state_alone(main.path());
    }

    #[test]
    fn a_lease_base_commit_shows_branch_commits_and_work_but_no_secret() {
        let Some(main) = repo() else { return };
        let base = sh(main.path(), &["rev-parse", "HEAD"]);
        let parent = tempfile::tempdir().unwrap();
        let wt = linked(main.path(), parent.path(), "lease");
        fs::write(wt.join("committed.txt"), "on the branch\n").unwrap();
        sh(&wt, &["add", "committed.txt"]);
        sh(&wt, &["commit", "-q", "-m", "work"]);
        fs::write(wt.join("a.txt"), "uncommitted\n").unwrap();
        fs::write(wt.join("untracked.txt"), "new\n").unwrap();
        fs::write(wt.join(".env"), "TOKEN=x\n").unwrap();
        fs::create_dir_all(wt.join("ignored")).unwrap();
        fs::write(wt.join("ignored/x.txt"), "x\n").unwrap();
        let diff = ready(worktree_diff(&wt, DiffBase::ThisTab, Some(&base), None).unwrap());
        assert_eq!(
            paths(&diff),
            vec!["a.txt", "committed.txt", "untracked.txt"]
        );
        assert!(!diff.text.contains("TOKEN"), "{}", diff.text);
        assert_eq!(diff.from, base);
        let stat = SessionStat::of(&worktree_changes(&wt, &base).unwrap().unwrap());
        assert_eq!(stat.files, 3);
    }

    #[test]
    fn busy_git_is_unavailable_never_a_wrong_diff() {
        let Some(main) = repo() else { return };
        let base = take_worktree_baseline(main.path()).unwrap().unwrap();
        fs::write(main.path().join("a.txt"), "changed\n").unwrap();
        fs::write(main.path().join(".git/index.lock"), "").unwrap();
        assert_eq!(take_worktree_baseline(main.path()).unwrap(), None);
        assert_eq!(worktree_changes(main.path(), &base).unwrap(), None);
        for kind in [
            DiffBase::Uncommitted,
            DiffBase::TargetBranch,
            DiffBase::ThisTab,
        ] {
            let DiffOutcome::Unavailable(why) =
                worktree_diff(main.path(), kind, Some(&base), None).unwrap()
            else {
                panic!("{kind:?} gave a diff while git was busy");
            };
            assert_eq!(why, super::super::GIT_BUSY);
        }
    }

    #[test]
    fn uncommitted_and_target_branch_match_the_tabs() {
        let Some(main) = repo() else { return };
        let parent = tempfile::tempdir().unwrap();
        let wt = linked(main.path(), parent.path(), "side");
        fs::write(wt.join("c.txt"), "committed\n").unwrap();
        sh(&wt, &["add", "c.txt"]);
        sh(&wt, &["commit", "-q", "-m", "c"]);
        fs::write(wt.join("a.txt"), "edited\n").unwrap();
        fs::write(wt.join("new.txt"), "new\n").unwrap();
        for kind in [DiffBase::Uncommitted, DiffBase::TargetBranch] {
            let ours = ready(worktree_diff(&wt, kind, None, None).unwrap());
            let tabs = ready(tab_diff(&wt, 1, kind, &SessionStart::BeforeFirstCheckpoint).unwrap());
            assert_eq!(ours.stats, tabs.stats, "{kind:?}");
            assert_eq!(ours.text, tabs.text, "{kind:?}");
            assert_eq!(ours.from, tabs.from, "{kind:?}");
        }
        let target = ready(worktree_diff(&wt, DiffBase::TargetBranch, None, None).unwrap());
        assert_eq!(paths(&target), vec!["a.txt", "c.txt", "new.txt"]);
    }
}
