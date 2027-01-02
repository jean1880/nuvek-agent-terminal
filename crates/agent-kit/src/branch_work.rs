use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::store::{BranchWork, TaskBranch, TaskRun, WorkSince};

mod reader;
use reader::Reader;

/// A repository and the commits its local branches are at.
struct Repository {
    reader: Reader,
    tips: HashMap<String, String>,
}

/// Each repository asked about, opened once.
struct Repositories<'a> {
    until: Instant,
    user_settings: Option<&'a Path>,
    opened: HashMap<PathBuf, Option<Repository>>,
}

impl Repositories<'_> {
    /// Returns the repository `dir` is in, unless it cannot be read in time.
    fn of(&mut self, dir: &Path) -> Option<&Repository> {
        if !self.opened.contains_key(dir) {
            let open = || {
                let reader = Reader::open(dir, self.until, self.user_settings)?;
                let tips = reader.tips()?;
                Some(Repository { reader, tips })
            };
            let opened = dir.is_absolute().then(open).flatten();
            self.opened.insert(dir.to_path_buf(), opened);
        }
        self.opened.get(dir)?.as_ref()
    }
}

/// Returns whether a worktree that may be gone holds work no commit does, if that is certain.
fn has_uncommitted(reader: &Reader, worktree: &Path) -> Option<bool> {
    match std::fs::symlink_metadata(worktree) {
        Ok(found) if found.is_dir() => reader.has_uncommitted(worktree),
        Err(e) if e.kind() == ErrorKind::NotFound => Some(false),
        _ => None,
    }
}

fn work_on(branch: &TaskBranch, tip: &str, reader: &Reader) -> BranchWork {
    match has_uncommitted(reader, &branch.worktree) {
        None => return BranchWork::Unread,
        Some(true) => return BranchWork::Uncommitted,
        Some(false) => {}
    }
    let Some(base) = &branch.base else {
        return BranchWork::Unbased;
    };
    match reader.is_ahead(base, tip) {
        None => BranchWork::Unread,
        Some(true) => BranchWork::Committed,
        Some(false) => BranchWork::Empty,
    }
}

/// Notes what git says now of the branches in `work`, leaving unread what it has not answered by `until`.
pub fn read_branches(work: &mut WorkSince, until: Instant) {
    read_with(work, until, None);
}

/// Does what [`read_branches`] does, with the user's git settings in the file given, if one is.
fn read_with(work: &mut WorkSince, until: Instant, user_settings: Option<&Path>) {
    let mut repositories = Repositories {
        until,
        user_settings,
        opened: HashMap::new(),
    };
    for queue in &mut work.queues {
        let Some(Repository { tips, .. }) = repositories.of(&queue.repo) else {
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
        let Some(Repository { reader, tips }) = repositories.of(&branch.repo) else {
            continue;
        };
        branch.work = match tips.get(&branch.name) {
            None => BranchWork::Gone,
            Some(tip) => work_on(branch, tip, reader),
        };
        branch.elsewhere = reader.is_elsewhere(&branch.worktree, &branch.name, tips);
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
                elsewhere: false,
            }),
            recent: true,
        }
    }

    /// A repository with one worker's worktree, and a program that leaves a mark when it runs.
    struct Planted {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        main: PathBuf,
        base: String,
    }

    impl Planted {
        fn new() -> Option<Self> {
            use std::os::unix::fs::PermissionsExt;
            if !git_or_skip() {
                return None;
            }
            let tmp = tempfile::tempdir().expect("tmp");
            let root = tmp.path().canonicalize().expect("real");
            let main = root.join("main");
            std::fs::create_dir(&main).expect("dir");
            let files: [(&str, &[u8]); 2] =
                [("a.txt", b"a\n"), (".gitattributes", b"*.txt filter=odd\n")];
            init_repo_at(&main, &files);
            let base = git(&main, &["rev-parse", "HEAD"]);
            let planted = Self {
                _tmp: tmp,
                base,
                main,
                root,
            };
            let at = planted.worktree();
            let at = at.to_str().expect("path");
            git(&planted.main, &["worktree", "add", "-q", "-b", "w", at]);
            let text = format!("#!/bin/sh\ntouch '{}'\ncat\n", planted.mark().display());
            std::fs::write(planted.program(), text).expect("program");
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(planted.program(), mode).expect("mode");
            Some(planted)
        }

        fn worktree(&self) -> PathBuf {
            self.root.join("w")
        }

        fn mark(&self) -> PathBuf {
            self.root.join("ran")
        }

        fn program(&self) -> PathBuf {
            self.root.join("program")
        }

        /// Has the repository in `dir` name the program in its settings.
        fn plant(&self, dir: &Path, key: &str) {
            let program = self.program();
            git(dir, &["config", key, program.to_str().expect("path")]);
        }

        /// Writes a file so that git has to read it again.
        fn write(&self, name: &str, text: &str) {
            let file = self.worktree().join(name);
            std::fs::write(&file, text).expect("write");
            let later = std::time::SystemTime::now() + Duration::from_secs(60);
            let file = std::fs::File::options().write(true).open(file);
            file.expect("open").set_modified(later).expect("time");
        }

        fn read(&self) -> BranchWork {
            self.read_as(None)
        }

        /// Reads the worker's branch with the user's settings in `user_settings`, if given.
        fn read_as(&self, user_settings: Option<&Path>) -> BranchWork {
            self.branch_as(user_settings).work
        }

        /// Returns the worker's branch as it is read with the settings in `user_settings`, if given.
        fn branch_as(&self, user_settings: Option<&Path>) -> TaskBranch {
            let mut work = WorkSince {
                tasks: vec![task(&self.main, "w", &self.base)],
                queues: Vec::new(),
            };
            let until = Instant::now() + Duration::from_secs(60);
            read_with(&mut work, until, user_settings);
            assert!(!self.mark().exists(), "a program of the repository ran");
            work.tasks.remove(0).branch.expect("branch")
        }
    }

    #[test]
    fn commits_off_the_branch_are_noticed_whatever_the_branch_holds() {
        let Some(planted) = Planted::new() else {
            return;
        };
        let at = planted.worktree();
        let read = || {
            let branch = planted.branch_as(None);
            (branch.work, branch.elsewhere)
        };
        let commit = || git(&at, &["commit", "-q", "--allow-empty", "-m", "work"]);
        assert_eq!(read(), (BranchWork::Empty, false));
        git(&at, &["checkout", "-q", "-b", "other"]);
        assert_eq!(read(), (BranchWork::Empty, false), "nothing is there yet");
        commit();
        assert_eq!(read(), (BranchWork::Empty, true));
        git(&at, &["checkout", "-q", "w"]);
        commit();
        assert_eq!(read(), (BranchWork::Committed, false));
        git(&at, &["checkout", "-q", "--detach"]);
        assert_eq!(read(), (BranchWork::Committed, false));
        commit();
        assert_eq!(read(), (BranchWork::Committed, true));
        git(&at, &["checkout", "-q", "w"]);
        git(&at, &["branch", "-m", "w", "renamed"]);
        assert_eq!(read(), (BranchWork::Gone, true));
    }

    #[test]
    fn a_file_monitor_the_repository_names_is_not_run() {
        let Some(planted) = Planted::new() else {
            return;
        };
        planted.plant(&planted.main, "core.fsmonitor");
        assert_eq!(planted.read(), BranchWork::Empty);
        planted.write("new", "x\n");
        assert_eq!(planted.read(), BranchWork::Uncommitted);
    }

    #[test]
    fn a_clean_filter_the_repository_names_is_not_run() {
        let Some(planted) = Planted::new() else {
            return;
        };
        planted.plant(&planted.main, "filter.odd.clean");
        planted.write("a.txt", "a\n");
        assert_eq!(planted.read(), BranchWork::Empty);
        planted.write("a.txt", "b\n");
        assert_eq!(planted.read(), BranchWork::Unread, "only the filter knows");
        planted.write(".gitattributes", "*.txt filter=odd\n*.md text\n");
        assert_eq!(planted.read(), BranchWork::Uncommitted);
    }

    #[test]
    fn a_process_filter_the_repository_names_is_not_run() {
        let Some(planted) = Planted::new() else {
            return;
        };
        planted.plant(&planted.main, "filter.odd.process");
        planted.write("a.txt", "a\n");
        assert_eq!(planted.read(), BranchWork::Empty);
        planted.write("a.txt", "b\n");
        assert_eq!(planted.read(), BranchWork::Unread);
    }

    #[test]
    fn a_worktree_whose_git_file_was_replaced_is_unread_and_runs_nothing() {
        let Some(planted) = Planted::new() else {
            return;
        };
        let at = planted.worktree();
        std::fs::remove_file(at.join(".git")).expect("remove");
        git(&at, &["init", "-q"]);
        planted.plant(&at, "core.fsmonitor");
        assert_eq!(planted.read(), BranchWork::Unread);
        let moved = planted.root.join("other.git");
        std::fs::rename(at.join(".git"), &moved).expect("move");
        std::os::unix::fs::symlink(&moved, at.join(".git")).expect("link");
        assert_eq!(planted.read(), BranchWork::Unread);
        std::fs::remove_file(at.join(".git")).expect("remove");
        let text = format!("gitdir: {}\n", moved.display());
        std::fs::write(at.join(".git"), text).expect("write");
        assert_eq!(planted.read(), BranchWork::Unread);
    }

    #[test]
    fn a_repository_inside_a_worktree_is_not_asked() {
        let Some(planted) = Planted::new() else {
            return;
        };
        let inner = planted.worktree().join("inner");
        std::fs::create_dir(&inner).expect("dir");
        init_repo_at(&inner, &[("b.txt", b"b\n")]);
        planted.plant(&inner, "core.fsmonitor");
        assert_eq!(planted.read(), BranchWork::Uncommitted);
        let link = format!("160000,{},inner", git(&inner, &["rev-parse", "HEAD"]));
        let at = planted.worktree();
        git(&at, &["update-index", "--add", "--cacheinfo", &link]);
        git(&at, &["commit", "-q", "-m", "inner"]);
        assert_eq!(planted.read(), BranchWork::Unread, "it may hold changes");
        std::fs::remove_dir_all(&inner).expect("remove");
        std::fs::create_dir(&inner).expect("dir");
        assert_eq!(planted.read(), BranchWork::Committed);
    }

    #[test]
    fn harmless_settings_still_count_and_a_lead_may_be_in_a_worktree_or_a_folder_below() {
        use std::os::unix::fs::PermissionsExt;
        let Some(mut planted) = Planted::new() else {
            return;
        };
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(planted.worktree().join("a.txt"), mode).expect("mode");
        planted.write(".gitattributes", "*.txt filter=odd\n");
        git(&planted.main, &["config", "core.fileMode", "false"]);
        assert_eq!(planted.read(), BranchWork::Empty);
        let lead = planted.root.join("lead");
        let at = lead.to_str().expect("path");
        git(
            &planted.main,
            &["worktree", "add", "-q", "--detach", at, "HEAD"],
        );
        let below = lead.join("below");
        std::fs::create_dir(&below).expect("dir");
        planted.main = lead;
        assert_eq!(planted.read(), BranchWork::Empty);
        let mut work = WorkSince {
            tasks: vec![task(&below, "w", &planted.base)],
            queues: Vec::new(),
        };
        if let Some(branch) = &mut work.tasks[0].branch {
            branch.worktree = planted.worktree();
        }
        read_branches(&mut work, Instant::now() + Duration::from_secs(60));
        let found = work.tasks[0].branch.as_ref().map(|b| b.work);
        assert_eq!(found, Some(BranchWork::Empty));
    }

    #[test]
    fn a_setting_the_user_has_for_this_repository_alone_counts_and_runs_nothing() {
        let Some(planted) = Planted::new() else {
            return;
        };
        let (ignored, extra) = (planted.root.join("ignored"), planted.root.join("extra"));
        let users = planted.root.join("users");
        std::fs::write(&ignored, "*.log\n").expect("write");
        let text = format!("[core]\n\texcludesFile = {}\n", ignored.display());
        std::fs::write(&extra, text).expect("write");
        let condition = format!("gitdir:{}/", planted.main.display());
        let text = format!(
            "[includeIf \"{condition}\"]\n\tpath = {}\n",
            extra.display()
        );
        std::fs::write(&users, text).expect("write");
        planted.plant(&planted.main, "core.fsmonitor");
        planted.plant(&planted.main, "core.pager");
        planted.plant(&planted.main, "alias.config");
        planted.write("a.log", "x\n");
        assert_eq!(planted.read(), BranchWork::Uncommitted);
        assert_eq!(planted.read_as(Some(&users)), BranchWork::Empty);
    }

    #[test]
    fn a_project_with_a_separate_git_folder_is_unread() {
        let Some(planted) = Planted::new() else {
            return;
        };
        let moved = planted.root.join("kept.git");
        std::fs::rename(planted.main.join(".git"), &moved).expect("move");
        let text = format!("gitdir: {}\n", moved.display());
        std::fs::write(planted.main.join(".git"), text).expect("write");
        assert_eq!(planted.read(), BranchWork::Unread);
    }

    #[test]
    fn a_commit_with_uncommitted_files_beside_it_is_not_called_committed() {
        let Some(planted) = Planted::new() else {
            return;
        };
        let at = planted.worktree();
        git(&at, &["commit", "-q", "--allow-empty", "-m", "done"]);
        assert_eq!(planted.read(), BranchWork::Committed);
        planted.write("new", "x\n");
        assert_eq!(planted.read(), BranchWork::Uncommitted);
        std::fs::remove_dir_all(&at).expect("remove");
        assert_eq!(planted.read(), BranchWork::Committed);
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
