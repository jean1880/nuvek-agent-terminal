use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::git::{git_raw, QUERY_TIMEOUT_SECS};
use crate::store::{BranchWork, TaskBranch, TaskRun, WorkSince};
use crate::worktree::has_uncommitted;

type Tips = HashMap<String, String>;

/// The local branches of each repository asked about, read once.
struct Branches {
    until: Instant,
    read: HashMap<PathBuf, Option<Tips>>,
}

impl Branches {
    /// Returns the commits a repository's branches are at, unless it cannot be read in time.
    fn of(&mut self, repo: &Path) -> Option<&Tips> {
        if !self.read.contains_key(repo) {
            let tips = (repo.is_absolute() && Instant::now() < self.until)
                .then(|| tips(repo))
                .flatten();
            self.read.insert(repo.to_path_buf(), tips);
        }
        self.read.get(repo)?.as_ref()
    }
}

fn tips(repo: &Path) -> Option<Tips> {
    let format = "--format=%(refname:lstrip=2) %(objectname)";
    let out = git_raw(
        repo,
        ["for-each-ref", format, "refs/heads"],
        &[],
        QUERY_TIMEOUT_SECS,
    )
    .ok()?;
    let text = String::from_utf8_lossy(&out);
    let pairs = text.lines().filter_map(|line| line.rsplit_once(' '));
    Some(pairs.map(|(name, tip)| (name.into(), tip.into())).collect())
}

/// Returns whether `tip` has a commit that `base` has not.
fn is_ahead(repo: &Path, base: &str, tip: &str) -> Option<bool> {
    if base.starts_with('-') {
        return None;
    }
    let range = format!("{base}..{tip}");
    let args = ["rev-list", "-n", "1", range.as_str(), "--"];
    let out = git_raw(repo, args, &[], QUERY_TIMEOUT_SECS).ok()?;
    Some(!out.is_empty())
}

fn work_on(branch: &TaskBranch, tip: &str) -> BranchWork {
    let Some(base) = &branch.base else {
        return BranchWork::Unread;
    };
    match is_ahead(&branch.repo, base, tip) {
        None => BranchWork::Unread,
        Some(true) => BranchWork::Committed,
        Some(false) if !branch.worktree.is_dir() => BranchWork::Empty,
        Some(false) => match has_uncommitted(&branch.worktree) {
            Ok(true) => BranchWork::Uncommitted,
            Ok(false) => BranchWork::Empty,
            Err(_) => BranchWork::Unread,
        },
    }
}

/// Notes what git says now of the branches in `work`, leaving unread what it has not answered by `until`.
pub fn read_branches(work: &mut WorkSince, until: Instant) {
    let mut branches = Branches {
        until,
        read: HashMap::new(),
    };
    for queue in &mut work.queues {
        let Some(tips) = branches.of(&queue.repo) else {
            continue;
        };
        queue.collecting_now = tips.get(&queue.collecting).cloned();
        for entry in &mut queue.entries {
            entry.tip_now = tips.get(&entry.branch).cloned();
        }
    }
    for task in &mut work.tasks {
        let Some(branch) = task.branch.as_mut().filter(|_| task.run != TaskRun::Active) else {
            continue;
        };
        let Some(tips) = branches.of(&branch.repo) else {
            continue;
        };
        branch.work = match tips.get(&branch.name) {
            None => BranchWork::Gone,
            Some(_) if Instant::now() >= until => BranchWork::Unread,
            Some(tip) => work_on(branch, tip),
        };
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::store::{TaskTokens, WorkEntry, WorkQueue, WorkTask};
    use crate::test_support::{git, git_or_skip, init_repo_at};

    fn task(repo: &Path, name: &str, base: &str) -> WorkTask {
        WorkTask {
            thread: "t".into(),
            thread_title: String::new(),
            archived: false,
            worker: Some(name.into()),
            parent: None,
            events_in: String::new(),
            name: name.into(),
            started: true,
            asks: false,
            run: TaskRun::Completed,
            reason: None,
            began_at: 0,
            last_at: 0,
            tokens: TaskTokens::default(),
            branch: Some(TaskBranch {
                name: name.into(),
                repo: repo.to_path_buf(),
                worktree: repo.join("..").join(name),
                base: Some(base.into()),
                work: BranchWork::Unread,
            }),
            recent: true,
        }
    }

    #[test]
    fn git_tells_a_branch_with_commits_from_an_empty_an_uncommitted_and_a_gone_one() {
        if !git_or_skip() {
            return;
        }
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().canonicalize().expect("real");
        let main = root.join("main");
        std::fs::create_dir(&main).expect("dir");
        init_repo_at(&main, &[("a.txt", b"a\n")]);
        let base = git(&main, &["rev-parse", "HEAD"]).trim().to_owned();
        for name in ["done", "empty", "dirty"] {
            let at = root.join(name);
            let at = at.to_str().expect("path");
            git(&main, &["worktree", "add", "-q", "-b", name, at]);
        }
        for name in ["done", "dirty"] {
            std::fs::write(root.join(name).join("new"), "x\n").expect("write");
        }
        git(&root.join("done"), &["add", "new"]);
        git(&root.join("done"), &["commit", "-q", "-m", "new"]);
        let tip = git(&main, &["rev-parse", "done"]).trim().to_owned();

        let names = ["done", "empty", "dirty", "gone"];
        let work = WorkSince {
            tasks: names.map(|name| task(&main, name, &base)).into(),
            queues: vec![WorkQueue {
                id: "q".into(),
                repo: main.clone(),
                collecting: "done".into(),
                collecting_now: None,
                stopped: false,
                timeout_secs: 60,
                last_merge: None,
                entries: vec![WorkEntry {
                    id: 1,
                    branch: "done".into(),
                    branch_tip: base.clone(),
                    tip_now: None,
                    state: "merged".into(),
                    exit_code: None,
                    queued_at: 0,
                    tests_started_at: None,
                    tests_ended_at: None,
                    finished_at: Some(1),
                    merged_at: Some(1),
                    recent: true,
                }],
            }],
        };
        let found = |work: &WorkSince| -> Vec<BranchWork> {
            let branches = work.tasks.iter().filter_map(|t| t.branch.as_ref());
            branches.map(|b| b.work).collect()
        };
        let mut read = work.clone();
        read_branches(&mut read, Instant::now() + Duration::from_secs(60));
        assert_eq!(
            found(&read),
            [
                BranchWork::Committed,
                BranchWork::Empty,
                BranchWork::Uncommitted,
                BranchWork::Gone
            ]
        );
        assert_eq!(read.queues[0].collecting_now.as_ref(), Some(&tip));
        assert_eq!(read.queues[0].entries[0].tip_now.as_ref(), Some(&tip));

        let mut late = work;
        read_branches(&mut late, Instant::now());
        assert_eq!(found(&late), [BranchWork::Unread; 4]);
        assert_eq!(late.queues[0].collecting_now, None);
    }
}
