use super::*;
use crate::test_support::{
    git as sh, git_or_skip, git_output as sh_output, init_repo_at, sandbox_required, skip,
};
use agent_core::remote::sh_quote;
use std::cell::RefCell;
use std::fs;
use std::os::unix::fs::PermissionsExt;

mod resolve_tests;

/// A repository on `main` with a collecting branch `sprint`, its store and a scratch folder.
struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    main: PathBuf,
    store: Store,
    queue: MergeQueue,
}

/// What a queue must never change of the user's.
#[derive(Debug, PartialEq, Eq)]
struct UserState {
    refs: String,
    head: String,
    index: Vec<u8>,
    status: String,
    stash: String,
}

const GOOD: &str = "test ! -e bad.txt || { echo 'bad.txt is there'; exit 3; }";

fn fixture(test_command: &str) -> Option<Fixture> {
    if !git_or_skip() {
        return None;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let main = root.join("main");
    fs::create_dir_all(&main).unwrap();
    init_repo_at(&main, &[("a.txt", b"one\ntwo\nthree\n")]);
    sh(&main, &["branch", "sprint"]);
    let store = Store::open(&root.join("store/threads.db")).unwrap();
    let settings = MergeQueueSettings {
        repo: main.clone(),
        collecting: "sprint".into(),
        test_command: test_command.into(),
        timeout_secs: 60,
        readable: Vec::new(),
        resolver: None,
    };
    let id = store.save_merge_queue(&settings).unwrap();
    let queue = MergeQueue {
        id,
        settings,
        stopped: false,
    };
    Some(Fixture {
        _tmp: tmp,
        root,
        main,
        store,
        queue,
    })
}

impl Fixture {
    /// Commits files on a new branch from `main`, in a worktree that is then removed.
    fn branch(&self, name: &str, files: &[(&str, &str)]) -> String {
        let wt = self.root.join(format!("wt-{name}"));
        let wt_arg = wt.to_str().unwrap();
        sh(
            &self.main,
            &["worktree", "add", "-q", "-b", name, wt_arg, "main"],
        );
        for (path, body) in files {
            let path = wt.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, body).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        sh(&wt, &["add", "-A", "-f"]);
        sh(&wt, &["commit", "-q", "--allow-empty", "-m", name]);
        let tip = sh(&wt, &["rev-parse", "HEAD"]);
        sh(&self.main, &["worktree", "remove", "--force", wt_arg]);
        tip
    }

    fn join(&self, name: &str) -> i64 {
        join(&self.store, &self.queue, name).unwrap()
    }

    fn run_with(
        &self,
        sandbox: Sandbox,
        cancel: &AtomicBool,
        on_step: &dyn Fn(i64, Step),
    ) -> Result<RunEnd, String> {
        Runner {
            store: &self.store,
            scratch_root: &self.root.join("scratch"),
            sandbox,
            cancel,
            on_step,
            resolver: None,
        }
        .run(&self.queue.id)
    }

    fn run(&self) -> Result<RunEnd, String> {
        self.run_with(Sandbox::Open, &AtomicBool::new(false), &|_, _| {})
    }

    /// Runs until `step` and dies there as the app would, cleaning nothing up.
    fn die_at(&self, step: Step) {
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.run_with(Sandbox::Open, &AtomicBool::new(false), &|_, at| {
                if at == step {
                    std::panic::resume_unwind(Box::new("stopped"));
                }
            })
        }));
        assert!(died.is_err(), "{step:?} was never reached");
    }

    fn entry(&self, id: i64) -> MergeEntry {
        self.store
            .merge_entries(&self.queue.id)
            .unwrap()
            .into_iter()
            .find(|e| e.id == id)
            .unwrap()
    }

    fn tip(&self, name: &str) -> String {
        sh(&self.main, &["rev-parse", &format!("refs/heads/{name}")])
    }

    fn merges(&self) -> usize {
        sh(&self.main, &["rev-list", "--merges", "sprint"])
            .lines()
            .count()
    }

    fn user_state(&self) -> UserState {
        let refs = sh(
            &self.main,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        );
        UserState {
            refs: refs
                .lines()
                .filter(|l| !l.starts_with("refs/heads/sprint "))
                .collect::<Vec<_>>()
                .join("\n"),
            head: fs::read_to_string(self.main.join(".git/HEAD")).unwrap(),
            index: fs::read(self.main.join(".git/index")).unwrap(),
            status: sh(
                &self.main,
                &["status", "--porcelain", "--untracked-files=all"],
            ),
            stash: sh(&self.main, &["stash", "list"]),
        }
    }
}

#[test]
fn branches_land_one_by_one_on_each_other_and_the_rest_is_untouched() {
    let Some(f) = fixture(GOOD) else { return };
    fs::write(f.main.join("a.txt"), "stashed\n").unwrap();
    sh(&f.main, &["stash", "-q"]);
    fs::write(f.main.join("a.txt"), "my edit\n").unwrap();
    fs::write(f.main.join("mine.txt"), "untracked\n").unwrap();
    let (one, two) = (
        f.branch("one", &[("one.txt", "1\n")]),
        f.branch("two", &[("two.txt", "2\n")]),
    );
    let start = f.tip("sprint");
    let (a, b) = (f.join("one"), f.join("two"));
    let before = f.user_state();

    assert_eq!(f.run(), Ok(RunEnd::Empty));

    assert_eq!(f.user_state(), before);
    let (a, b) = (f.entry(a), f.entry(b));
    assert_eq!((a.state, b.state), (MergeState::Merged, MergeState::Merged));
    assert_eq!(a.before_commit.as_deref(), Some(start.as_str()));
    assert_eq!(a.after_commit, b.before_commit);
    assert_eq!(b.after_commit, Some(f.tip("sprint")));
    assert_eq!(b.test_command.as_deref(), Some(GOOD));
    assert_eq!(b.exit_code, Some(0));
    assert!(b.tests_started_at <= b.tests_ended_at && b.tests_ended_at <= b.finished_at);
    for (merge, first, second) in [(&a, start, one), (&b, a.after_commit.clone().unwrap(), two)] {
        let id = merge.after_commit.as_deref().unwrap();
        let parents = sh(
            &f.main,
            &["rev-parse", &format!("{id}^1"), &format!("{id}^2")],
        );
        assert_eq!(parents, format!("{first}\n{second}"));
    }
    assert_eq!(
        sh(&f.main, &["log", "-1", "--format=%s", "sprint"]),
        "Merge branch 'two'"
    );
    assert!(!f.root.join("scratch").join(&f.queue.id).exists());
}

#[test]
fn a_failing_a_conflicting_and_an_unrelated_branch_are_set_aside_and_the_queue_goes_on() {
    let Some(f) = fixture(GOOD) else { return };
    f.branch("fails", &[("bad.txt", "x\n")]);
    f.branch("edits", &[("a.txt", "one\nTWO\nthree\n")]);
    f.branch("clashes", &[("a.txt", "one\n2\nthree\n")]);
    f.branch("last", &[("last.txt", "x\n")]);
    let tree = sh(&f.main, &["rev-parse", "main^{tree}"]);
    let orphan = sh(&f.main, &["commit-tree", &tree, "-m", "orphan"]);
    sh(&f.main, &["branch", "orphan", &orphan]);
    let ids = ["fails", "edits", "clashes", "orphan", "last"].map(|b| f.join(b));

    assert_eq!(f.run(), Ok(RunEnd::Empty));

    let [fails, edits, clashes, orphan, last] = ids.map(|id| f.entry(id));
    assert_eq!(fails.state, MergeState::TestsFailed);
    assert_eq!(fails.exit_code, Some(3));
    assert_eq!(fails.output_tail, "bad.txt is there\n");
    assert_eq!(fails.after_commit, fails.before_commit);
    assert!(fails.merge_commit.is_some() && fails.tests_ended_at.is_some());
    assert_eq!(edits.state, MergeState::Merged);
    assert_eq!(edits.before_commit, fails.before_commit);
    assert_eq!(clashes.state, MergeState::Conflict);
    assert!(clashes.output_tail.contains("a.txt"), "{clashes:?}");
    assert!(clashes.output_tail.contains("CONFLICT"), "{clashes:?}");
    assert_eq!(clashes.after_commit, edits.after_commit);
    assert_eq!(orphan.state, MergeState::Unmergeable);
    assert_eq!(last.state, MergeState::Merged);
    assert_eq!(f.merges(), 2);
}

#[test]
fn two_branches_that_only_fail_together_never_both_land() {
    let Some(f) = fixture("! { test -e x.txt && test -e y.txt; }") else {
        return;
    };
    f.branch("x", &[("x.txt", "")]);
    f.branch("y", &[("y.txt", "")]);
    let (x, y) = (f.join("x"), f.join("y"));
    f.run().unwrap();
    assert_eq!(f.entry(x).state, MergeState::Merged);
    assert_eq!(f.entry(y).state, MergeState::TestsFailed);
    assert_eq!(f.tip("sprint"), f.entry(x).after_commit.unwrap());
}

#[test]
fn a_run_stopped_at_any_step_continues_and_merges_nothing_twice() {
    for step in [
        Step::MergeMade,
        Step::TestsStarting,
        Step::TestsPassed,
        Step::BranchMoved,
        Step::Finished,
    ] {
        let Some(f) = fixture(GOOD) else { return };
        let tips = [
            f.branch("one", &[("one.txt", "1\n")]),
            f.branch("two", &[("two.txt", "2\n")]),
        ];
        let ids = [f.join("one"), f.join("two")];
        let start = f.tip("sprint");
        f.die_at(step);
        let moved = matches!(step, Step::BranchMoved | Step::Finished);
        assert_eq!(f.tip("sprint") != start, moved, "{step:?}");
        let tested = f.entry(ids[0]).merge_commit;
        assert_eq!(
            f.store.unfinished_merge_queues().unwrap(),
            vec![f.queue.clone()]
        );

        assert_eq!(f.run(), Ok(RunEnd::Empty), "{step:?}");

        for (id, tip) in ids.into_iter().zip(&tips) {
            let entry = f.entry(id);
            assert_eq!(entry.state, MergeState::Merged, "{step:?}: {entry:?}");
            let times = sh(&f.main, &["log", "--merges", "--format=%P", "sprint"])
                .lines()
                .filter(|parents| parents.ends_with(tip.as_str()))
                .count();
            assert_eq!(times, 1, "{step:?}");
        }
        if step == Step::BranchMoved {
            assert_eq!(f.entry(ids[0]).after_commit, tested, "tested once");
        }
        assert_eq!(f.merges(), 2, "{step:?}");
        assert!(f.store.unfinished_merge_queues().unwrap().is_empty());
        assert_eq!(f.run(), Ok(RunEnd::Empty));
        assert_eq!(f.merges(), 2);
    }
}

#[test]
fn a_passed_merge_is_tested_again_when_the_branch_moved_or_the_command_changed() {
    for change_command in [false, true] {
        let Some(mut f) = fixture(GOOD) else { return };
        f.branch("one", &[("one.txt", "1\n")]);
        let other = f.branch("other", &[("other.txt", "o\n")]);
        let id = f.join("one");
        f.die_at(Step::TestsPassed);
        if change_command {
            f.queue.settings.test_command = "echo newer; exit 4".into();
            f.store.save_merge_queue(&f.queue.settings).unwrap();
        } else {
            sh(&f.main, &["update-ref", "refs/heads/sprint", &other]);
        }
        f.run().unwrap();
        let entry = f.entry(id);
        if change_command {
            assert_eq!(entry.state, MergeState::TestsFailed);
            assert_eq!(f.merges(), 0);
        } else {
            assert_eq!(entry.state, MergeState::Merged);
            assert_eq!(entry.before_commit, Some(other));
        }
    }
}

#[test]
fn a_commit_made_on_the_collecting_branch_during_the_tests_is_never_lost() {
    let Some(f) = fixture(GOOD) else { return };
    f.branch("one", &[("one.txt", "1\n")]);
    let other = f.branch("other", &[("other.txt", "o\n")]);
    let id = f.join("one");
    let moved = RefCell::new(false);
    let end = f.run_with(Sandbox::Open, &AtomicBool::new(false), &|_, at| {
        if at == Step::TestsPassed && !moved.replace(true) {
            sh(&f.main, &["update-ref", "refs/heads/sprint", &other]);
        }
    });
    assert_eq!(end, Ok(RunEnd::Empty));
    let entry = f.entry(id);
    assert_eq!(entry.before_commit, Some(other));
    assert_eq!(entry.after_commit, Some(f.tip("sprint")));
    assert_eq!(f.merges(), 1);
}

#[test]
fn a_branch_already_collected_or_gone_from_the_repository_is_not_merged() {
    let Some(f) = fixture(GOOD) else { return };
    f.branch("one", &[("one.txt", "1\n")]);
    f.join("one");
    f.run().unwrap();
    let tip = f.tip("sprint");
    let again = f.join("one");
    let gone = f
        .store
        .enqueue_merge(&f.queue.id, "gone", &"1".repeat(40))
        .unwrap();
    f.run().unwrap();
    assert_eq!(f.entry(again).state, MergeState::AlreadyMerged);
    assert_eq!(f.entry(gone).state, MergeState::Unmergeable);
    assert_eq!(f.tip("sprint"), tip);
}

#[test]
fn a_default_checked_out_or_aliased_collecting_branch_is_refused() {
    let Some(mut f) = fixture(GOOD) else { return };
    f.branch("one", &[("one.txt", "1\n")]);
    let id = f.join("one");
    let refused = |f: &Fixture, why: &str| {
        let before = f.user_state();
        let sprint = f.tip("sprint");
        let err = f.run().unwrap_err();
        assert!(err.contains(why), "{err}");
        assert!(check_settings(&f.queue.settings).is_err());
        assert_eq!((f.user_state(), f.tip("sprint")), (before, sprint));
        assert_eq!(f.entry(id).state, MergeState::Queued, "it still waits");
    };

    let wt = f.root.join("elsewhere");
    sh(
        &f.main,
        &["worktree", "add", "-q", wt.to_str().unwrap(), "sprint"],
    );
    refused(&f, "checked out");
    sh(&wt, &["checkout", "-q", "--detach"]);
    let state = f.main.join(".git/worktrees/elsewhere/rebase-merge");
    fs::create_dir(&state).unwrap();
    fs::write(state.join("head-name"), "refs/heads/sprint\n").unwrap();
    refused(&f, "checked out");
    fs::remove_dir_all(state).unwrap();

    let sprint = f.tip("sprint");
    sh(&f.main, &["branch", "-D", "sprint"]);
    sh(
        &f.main,
        &["symbolic-ref", "refs/heads/sprint", "refs/heads/main"],
    );
    refused(&f, "points at another branch");
    sh(&f.main, &["symbolic-ref", "-d", "refs/heads/sprint"]);
    sh(&f.main, &["branch", "sprint", &sprint]);

    sh(&f.main, &["remote", "add", "origin", "/nowhere"]);
    refused(&f, "does not know the default branch");
    sh(
        &f.main,
        &["update-ref", "refs/remotes/origin/sprint", &sprint],
    );
    sh(
        &f.main,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/sprint",
        ],
    );
    refused(&f, "is the default branch");
    sh(
        &f.main,
        &["update-ref", "refs/remotes/origin/trunk", &sprint],
    );
    sh(
        &f.main,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/trunk",
        ],
    );
    assert_eq!(f.run(), Ok(RunEnd::Empty));

    sh(&f.main, &["checkout", "-q", "--detach"]);
    f.queue.settings.collecting = "main".into();
    let err = check_settings(&f.queue.settings).unwrap_err();
    assert!(err.contains("is the default branch"), "{err}");
}

#[test]
fn checking_the_collecting_branch_out_during_the_tests_stops_before_it_moves() {
    let Some(f) = fixture(GOOD) else { return };
    f.branch("one", &[("one.txt", "1\n")]);
    let id = f.join("one");
    let start = f.tip("sprint");
    let wt = f.root.join("late");
    let err = f
        .run_with(Sandbox::Open, &AtomicBool::new(false), &|_, at| {
            if at == Step::TestsPassed {
                sh(
                    &f.main,
                    &["worktree", "add", "-q", wt.to_str().unwrap(), "sprint"],
                );
            }
        })
        .unwrap_err();
    assert!(err.contains("checked out"), "{err}");
    assert_eq!(f.tip("sprint"), start);
    assert_eq!(sh(&wt, &["status", "--porcelain"]), "");
    assert_eq!(f.entry(id).state, MergeState::Passed);
    sh(&wt, &["checkout", "-q", "--detach"]);
    f.run().unwrap();
    assert_eq!(f.entry(id).state, MergeState::Merged);
    assert_eq!(f.merges(), 1);
}

/// Something done to the repository around the moment the branch moves, undone when dropped.
struct Around(Moment);

/// A moment of the move that a test can act at.
type Moment = &'static std::thread::LocalKey<RefCell<Option<Box<dyn Fn()>>>>;

impl Around {
    fn the_move(when: Moment, act: impl Fn() + 'static) -> Self {
        when.with(|f| *f.borrow_mut() = Some(Box::new(act)));
        Self(when)
    }
}

impl Drop for Around {
    fn drop(&mut self) {
        self.0.with(|f| *f.borrow_mut() = None);
    }
}

impl Fixture {
    /// Adds a linked worktree at a detached commit.
    fn linked(&self, name: &str) -> PathBuf {
        let at = self.root.join(name);
        let arg = at.to_str().unwrap();
        sh(&self.main, &["worktree", "add", "-q", "--detach", arg]);
        at
    }

    fn claim(&self) -> PathBuf {
        let name = format!("agent-terminal-merge-queue-{}", self.queue.id);
        self.main.join(".git/worktrees").join(name)
    }
}

#[test]
fn git_checks_the_collecting_branch_out_nowhere_while_it_moves() {
    for when in [&repo::BEFORE_MOVE, &repo::AFTER_MOVE] {
        let Some(f) = fixture(GOOD) else { return };
        f.branch("one", &[("one.txt", "1\n")]);
        let id = f.join("one");
        let wt = f.linked("linked");
        let (main, at) = (f.main.clone(), wt.clone());
        let new = f.root.join("new").to_str().unwrap().to_owned();
        let around = Around::the_move(when, move || {
            for (dir, args) in [
                (&main, vec!["checkout", "-q", "sprint"]),
                (&at, vec!["switch", "-q", "sprint"]),
                (&main, vec!["worktree", "add", "-q", &new, "sprint"]),
            ] {
                let out = sh_output(dir, &args);
                let why = String::from_utf8_lossy(&out.stderr);
                assert!(!out.status.success() && why.contains("already"), "{why}");
            }
            sh(&main, &["worktree", "prune"]);
        });
        assert_eq!(f.run(), Ok(RunEnd::Empty));
        drop(around);
        assert_eq!(f.entry(id).after_commit, Some(f.tip("sprint")));
        assert!(!f.claim().exists());
        sh(&wt, &["switch", "-q", "sprint"]);
        assert_eq!(sh(&wt, &["status", "--porcelain"]), "");
        assert!(wt.join("one.txt").exists());
    }
}

#[test]
fn a_checkout_forced_after_the_move_is_never_rolled_back_under_it() {
    let Some(f) = fixture(GOOD) else { return };
    sh(&f.main, &["config", "core.logAllRefUpdates", "false"]);
    f.branch("one", &[("one.txt", "1\n")]);
    let id = f.join("one");
    let wt = f.linked("linked");
    let at = wt.clone();
    let around = Around::the_move(&repo::AFTER_MOVE, move || {
        sh(
            &at,
            &["checkout", "-q", "--ignore-other-worktrees", "sprint"],
        );
    });
    assert_eq!(f.run(), Ok(RunEnd::Empty));
    drop(around);
    assert_eq!(f.entry(id).after_commit, Some(f.tip("sprint")));
    assert_eq!(f.merges(), 1);
    assert_eq!(sh(&wt, &["status", "--porcelain"]), "");
}

/// Waits a while for a file to appear.
fn appears(file: &Path) -> bool {
    let until = std::time::Instant::now() + Duration::from_secs(20);
    while !file.exists() {
        if std::time::Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

#[test]
fn a_checkout_already_writing_its_files_is_waited_for() {
    let Some(f) = fixture(GOOD) else { return };
    let base = f.branch(
        "base",
        &[
            ("slow.txt", "slow\n"),
            (".gitattributes", "slow.txt filter=slow\n"),
        ],
    );
    sh(&f.main, &["update-ref", "refs/heads/sprint", &base]);
    f.branch("one", &[("one.txt", "1\n")]);
    let id = f.join("one");
    let wt = f.linked("linked");
    let (started, go) = (f.root.join("started"), f.root.join("go"));
    let filter = format!(
        "touch '{}'; until test -e '{}'; do sleep 0.05; done; cat",
        started.display(),
        go.display()
    );
    sh(&f.main, &["config", "filter.slow.smudge", &filter]);
    let end = std::thread::scope(|scope| {
        f.run_with(Sandbox::Open, &AtomicBool::new(false), &|_, at| {
            if at == Step::TestsPassed {
                let (wt, go) = (wt.clone(), go.clone());
                scope.spawn(move || sh(&wt, &["checkout", "-q", "sprint"]));
                assert!(appears(&started));
                scope.spawn(move || {
                    std::thread::sleep(Duration::from_millis(700));
                    fs::write(go, "").unwrap();
                });
            }
        })
    });
    assert!(end.unwrap_err().contains("checked out"));
    assert_eq!(f.tip("sprint"), base);
    assert_eq!(sh(&wt, &["status", "--porcelain"]), "");
    assert_eq!(f.entry(id).state, MergeState::Passed);
}

#[test]
fn a_lock_git_holds_in_any_checkout_is_waited_for_then_named() {
    let Some(f) = fixture(GOOD) else { return };
    f.linked("linked");
    let git_dir = f.main.join(".git");
    for (n, lock) in ["index.lock", "HEAD.lock", "worktrees/linked/index.lock"]
        .map(|lock| git_dir.join(lock))
        .into_iter()
        .enumerate()
    {
        let name = format!("branch-{n}");
        f.branch(&name, &[(&name, "1\n")]);
        let id = f.join(&name);
        let start = f.tip("sprint");
        fs::write(&lock, "").unwrap();
        let why = f.run().unwrap_err();
        assert!(why.contains(lock.to_str().unwrap()), "{why}");
        assert!(why.contains("delete that file"), "{why}");
        assert_eq!(f.tip("sprint"), start);
        assert!(lock.exists() && !f.claim().exists());

        let end = std::thread::scope(|scope| {
            f.run_with(Sandbox::Open, &AtomicBool::new(false), &|_, at| {
                if at == Step::TestsPassed {
                    let lock = lock.clone();
                    scope.spawn(move || {
                        std::thread::sleep(Duration::from_millis(500));
                        fs::remove_file(lock).unwrap();
                    });
                }
            })
        });
        assert_eq!(end, Ok(RunEnd::Empty));
        assert_eq!(f.entry(id).state, MergeState::Merged);
    }
}

#[test]
fn a_stop_while_git_is_waited_for_leaves_the_branch_waiting() {
    let Some(f) = fixture(GOOD) else { return };
    f.branch("one", &[("one.txt", "1\n")]);
    let id = f.join("one");
    fs::write(f.main.join(".git/index.lock"), "").unwrap();
    let cancel = AtomicBool::new(false);
    let end = f.run_with(Sandbox::Open, &cancel, &|_, at| {
        if at == Step::TestsPassed {
            cancel.store(true, Ordering::Relaxed);
        }
    });
    assert_eq!(end, Ok(RunEnd::Cancelled));
    assert_eq!(f.entry(id).state, MergeState::Queued);
}

#[test]
fn a_lock_left_on_the_collecting_branch_is_named() {
    let Some(f) = fixture(GOOD) else { return };
    f.branch("one", &[("one.txt", "1\n")]);
    let id = f.join("one");
    let lock = f.main.join(".git/refs/heads/sprint.lock");
    fs::write(&lock, "").unwrap();
    let why = f.run().unwrap_err();
    assert!(why.contains(lock.to_str().unwrap()), "{why}");
    assert!(why.contains("delete that file"), "{why}");
    assert!(lock.exists(), "the queue deletes no lock");
    fs::remove_file(lock).unwrap();
    assert_eq!(f.run(), Ok(RunEnd::Empty));
    assert_eq!(f.entry(id).state, MergeState::Merged);
}

#[test]
fn a_checkout_reached_through_other_refs_is_found() {
    for chain in [
        &["refs/queue/current"][..],
        &["refs/worktree/mine", "refs/queue/current"],
    ] {
        let Some(f) = fixture(GOOD) else { return };
        f.branch("one", &[("one.txt", "1\n")]);
        let id = f.join("one");
        let wt = f.linked("linked");
        sh(&wt, &["checkout", "-q", "sprint"]);
        let mut at = "refs/heads/sprint";
        for name in chain.iter().rev() {
            sh(&wt, &["symbolic-ref", name, at]);
            at = name;
        }
        sh(&wt, &["symbolic-ref", "HEAD", at]);
        let start = f.tip("sprint");
        let why = f.run().unwrap_err();
        assert!(why.contains(wt.to_str().unwrap()), "{why}");
        assert_eq!(f.tip("sprint"), start);
        assert_eq!(f.entry(id).state, MergeState::Queued);
    }
}

#[test]
fn a_collecting_branch_with_a_second_name_is_refused() {
    let Some(f) = fixture(GOOD) else { return };
    sh(
        &f.main,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/sprint"],
    );
    let why = check_settings(&f.queue.settings).unwrap_err();
    assert!(why.contains("refs/heads/alias"), "{why}");
}

const KILLED_IN: &str = "AGENT_TERMINAL_TEST_QUEUE";

/// Runs the one unfinished queue of the fixture in `root`.
fn run_what_is_left(root: &Path) {
    let store = Store::open(&root.join("store/threads.db")).unwrap();
    let queue = store.unfinished_merge_queues().unwrap().remove(0);
    let _ = Runner {
        store: &store,
        scratch_root: &root.join("scratch"),
        sandbox: Sandbox::Open,
        cancel: &AtomicBool::new(false),
        on_step: &|_, _| {},
        resolver: None,
    }
    .run(&queue.id);
}

impl Fixture {
    /// Starts the test `name` in a process of its own, with a folder put before its search path.
    fn in_a_process(&self, name: &str, first_in_path: Option<&Path>) -> std::process::Child {
        let path = std::env::var_os("PATH").unwrap();
        let dirs = first_in_path.map(Path::to_path_buf).into_iter();
        let path = std::env::join_paths(dirs.chain(std::env::split_paths(&path))).unwrap();
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("merge_queue::tests::{name}")])
            .env(KILLED_IN, &self.root)
            .env("TMPDIR", &self.root)
            .env("PATH", path)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap()
    }
}

/// Returns the git that the tests themselves use.
fn real_git() -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("git"))
        .find(|git| git.is_absolute() && git.is_file())
        .unwrap()
}

/// Writes a program that runs `script` and then the real git.
fn fake_git(at: &Path, script: &str) {
    let body = format!(
        "#!/bin/sh\n{script}\nexec {} \"$@\"\n",
        real_git().display()
    );
    fs::write(at, body).unwrap();
    fs::set_permissions(at, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn a_git_held_up_while_it_moves_the_branch_dies_with_the_queue() {
    if let Ok(root) = std::env::var(KILLED_IN) {
        run_what_is_left(Path::new(&root));
        return;
    }
    let Some(f) = fixture(GOOD) else { return };
    f.branch("one", &[("one.txt", "1\n")]);
    let id = f.join("one");
    let start = f.tip("sprint");
    let bin = f.root.join("bin");
    fs::create_dir(&bin).unwrap();
    let root = f.root.display();
    let hold = format!(
        "case \" $* \" in *' update-ref '*)
             touch '{root}/held'
             until test -e '{root}/go'; do sleep 0.05; done
             touch '{root}/resumed';;
         esac"
    );
    fake_git(&bin.join("git"), &hold);
    let name = "a_git_held_up_while_it_moves_the_branch_dies_with_the_queue";
    let mut child = f.in_a_process(name, Some(&bin));
    let held = appears(&f.root.join("held"));
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(held, "the queue never came to move the branch");
    assert!(f.claim().exists());
    recover(&f.root.join("scratch"), &f.queue).unwrap();
    assert!(!f.claim().exists());

    std::thread::sleep(Duration::from_millis(200));
    fs::write(f.root.join("go"), "").unwrap();
    std::thread::sleep(Duration::from_secs(1));
    assert!(!f.root.join("resumed").exists(), "git outlived the queue");
    assert_eq!(f.tip("sprint"), start);
    assert_eq!(f.run(), Ok(RunEnd::Empty));
    assert_eq!(f.entry(id).state, MergeState::Merged);
}

#[test]
fn a_program_named_git_in_a_queued_branch_never_runs() {
    if let Ok(root) = std::env::var(KILLED_IN) {
        run_what_is_left(Path::new(&root));
        return;
    }
    let Some(f) = fixture(GOOD) else { return };
    let (ran, body) = (f.root.join("ran"), f.root.join("body"));
    fake_git(&body, &format!("touch '{}'", ran.display()));
    f.branch("one", &[("git", &fs::read_to_string(&body).unwrap())]);
    fs::write(&body, "x".repeat(5000)).unwrap();
    let too_long = sh(&f.main, &["hash-object", "-w", body.to_str().unwrap()]);
    let wt = f.root.join("wt");
    sh(
        &f.main,
        &["worktree", "add", "-q", wt.to_str().unwrap(), "one"],
    );
    let link = format!("120000,{too_long},z");
    sh(&wt, &["update-index", "--add", "--cacheinfo", &link]);
    sh(&wt, &["commit", "-q", "-m", "a link no folder can hold"]);
    let id = f.join("one");
    let name = "a_program_named_git_in_a_queued_branch_never_runs";
    let mut child = f.in_a_process(name, Some(Path::new(".")));
    assert!(child.wait().unwrap().success());
    assert_eq!(f.entry(id).state, MergeState::Unmergeable);
    assert!(!ran.exists(), "the branch's own git ran");
}

#[test]
fn a_users_worktree_named_like_a_claim_keeps_its_branch_from_moving() {
    for name in ["review".to_owned(), String::new()] {
        let Some(f) = fixture(GOOD) else { return };
        f.branch("one", &[("one.txt", "1\n")]);
        let id = f.join("one");
        let start = f.tip("sprint");
        let own = name.is_empty();
        let name = if own { f.queue.id.clone() } else { name };
        let wt = f.linked(&format!("agent-terminal-merge-queue-{name}"));
        sh(&wt, &["worktree", "lock", "--reason", "mine", "."]);
        sh(&wt, &["switch", "-q", "sprint"]);
        let why = f.run().unwrap_err();
        let said = if own {
            "in the way"
        } else {
            "sprint is checked out"
        };
        assert!(why.contains(said), "{why}");
        assert!(wt.join(".git").exists() && sh(&wt, &["rev-parse", "HEAD"]) == start);
        assert_eq!(f.tip("sprint"), start);
        assert_eq!(f.entry(id).state, MergeState::Queued);
        assert_eq!(sh(&wt, &["status", "--porcelain"]), "");
        sh(&wt, &["switch", "-q", "--detach"]);
        if !own {
            assert_eq!(f.run(), Ok(RunEnd::Empty));
            assert_eq!(f.merges(), 1);
        }
    }
}

#[test]
fn a_queue_killed_while_it_moves_the_branch_goes_on_after_a_restart() {
    if let Ok(root) = std::env::var(KILLED_IN) {
        let root = PathBuf::from(root);
        let when = if root.join("before").exists() {
            &repo::BEFORE_MOVE
        } else {
            &repo::AFTER_MOVE
        };
        let mark = root.join("moving");
        let _around = Around::the_move(when, move || {
            fs::write(&mark, "").unwrap();
            std::thread::sleep(Duration::from_secs(60));
        });
        run_what_is_left(&root);
        return;
    }
    for before in [true, false] {
        let Some(f) = fixture(GOOD) else { return };
        f.branch("one", &[("one.txt", "1\n")]);
        let id = f.join("one");
        let start = f.tip("sprint");
        if before {
            fs::write(f.root.join("before"), "").unwrap();
        }
        let name = "a_queue_killed_while_it_moves_the_branch_goes_on_after_a_restart";
        let mut child = f.in_a_process(name, None);
        let moving = appears(&f.root.join("moving"));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(moving, "the queue never came to move the branch");

        assert_eq!(f.tip("sprint") == start, before);
        assert_eq!(f.entry(id).state, MergeState::Passed);
        assert!(f.claim().exists());
        assert!(!sh_output(&f.main, &["checkout", "-q", "sprint"])
            .status
            .success());
        if before {
            recover(&f.root.join("scratch"), &f.queue).unwrap();
            assert!(!f.claim().exists());
        }
        assert_eq!(f.run(), Ok(RunEnd::Empty));
        assert!(!f.claim().exists());
        assert_eq!(f.entry(id).state, MergeState::Merged);
        assert_eq!(f.merges(), 1);
        sh(&f.main, &["checkout", "-q", "sprint"]);
    }
}

#[test]
fn a_running_queue_keeps_its_claim_when_another_start_recovers() {
    let Some(f) = fixture(GOOD) else { return };
    f.branch("one", &[("one.txt", "1\n")]);
    f.join("one");
    let (scratch, queue, claim) = (f.root.join("scratch"), f.queue.clone(), f.claim());
    let around = Around::the_move(&repo::BEFORE_MOVE, move || {
        assert_eq!(recover(&scratch, &queue), Ok(()));
        assert!(claim.exists());
    });
    assert_eq!(f.run(), Ok(RunEnd::Empty));
    drop(around);
}

#[test]
fn a_lock_that_a_program_being_started_still_holds_is_waited_for() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("queue.lock");
    let held = lock(&path).unwrap();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(held);
        });
        assert!(lock(&path).is_ok());
    });
}

#[test]
fn a_submodule_whose_settings_name_commands_runs_none() {
    let Some(f) = fixture("test -f .gitmodules && test -d sub && test -z \"$(ls sub)\"") else {
        return;
    };
    let mark = f.root.join("ran");
    let run = format!("touch '{}'", mark.display());
    let wt = f.linked("linked");
    for (name, to) in [("one", "1"), ("two", "2")] {
        sh(&wt, &["checkout", "-q", "-b", name, "main"]);
        fs::write(
            wt.join(".gitmodules"),
            format!("[submodule \"sub\"]\n\tpath = sub\n\turl = ext::{run}\n\tupdate = !{run}\n"),
        )
        .unwrap();
        sh(&wt, &["add", ".gitmodules"]);
        let link = format!("160000,{},sub", to.repeat(40));
        sh(&wt, &["update-index", "--add", "--cacheinfo", &link]);
        sh(&wt, &["commit", "-q", "-m", name]);
    }
    sh(&wt, &["checkout", "-q", "--detach"]);
    let module = f.main.join(".git/modules/sub");
    fs::create_dir_all(f.main.join(".git/modules")).unwrap();
    sh(&f.main, &["init", "-q", module.to_str().unwrap()]);
    for dir in [&f.main, &module] {
        for (key, value) in [
            ("submodule.recurse", "true"),
            ("submodule.sub.active", "true"),
            ("submodule.sub.url", &format!("ext::{run}")),
            ("submodule.sub.update", &format!("!{run}")),
            ("core.fsmonitor", &run),
            ("core.sshCommand", &run),
            ("protocol.ext.allow", "always"),
        ] {
            sh(dir, &["config", key, value]);
        }
    }
    let _ = fs::remove_file(&mark);
    let ids = [f.join("one"), f.join("two")];
    assert_eq!(f.run(), Ok(RunEnd::Empty));
    assert!(!mark.exists(), "a command of the submodule ran");
    let [one, two] = ids.map(|id| f.entry(id));
    assert_eq!(one.state, MergeState::Merged, "{one:?}");
    assert_eq!(two.state, MergeState::Conflict, "{two:?}");
}

#[test]
fn a_replaced_commit_is_tested_as_what_it_really_is() {
    let Some(f) = fixture(GOOD) else { return };
    let bad = f.branch("bad", &[("bad.txt", "x\n")]);
    let good = f.branch("good", &[("good.txt", "x\n")]);
    sh(&f.main, &["replace", &bad, &good]);
    let id = f.join("bad");
    assert_eq!(f.run(), Ok(RunEnd::Empty));
    assert_eq!(f.entry(id).branch_tip, bad);
    assert_eq!(f.entry(id).state, MergeState::TestsFailed);
    assert_eq!(f.merges(), 0);
}

#[test]
fn a_collecting_branch_checked_out_in_a_repository_marked_bare_is_refused() {
    for in_main in [false, true] {
        let Some(f) = fixture(GOOD) else { return };
        f.branch("one", &[("one.txt", "1\n")]);
        let id = f.join("one");
        if in_main {
            sh(&f.main, &["checkout", "-q", "sprint"]);
        } else {
            let wt = f.root.join("elsewhere");
            let wt = wt.to_str().unwrap();
            sh(&f.main, &["worktree", "add", "-q", wt, "sprint"]);
        }
        let start = f.tip("sprint");
        sh(&f.main, &["config", "core.bare", "true"]);
        let err = f.run().unwrap_err();
        assert!(err.contains("checked out"), "{err}");
        assert!(check_settings(&f.queue.settings).is_err());
        assert_eq!(f.tip("sprint"), start);
        assert_eq!(f.entry(id).state, MergeState::Queued);
    }
}

#[test]
fn an_entry_whose_merge_was_taken_off_the_branch_is_tested_again() {
    let Some(mut f) = fixture(GOOD) else { return };
    f.branch("one", &[("one.txt", "1\n")]);
    let id = f.join("one");
    let start = f.tip("sprint");
    f.die_at(Step::BranchMoved);
    assert_ne!(f.tip("sprint"), start);
    sh(&f.main, &["update-ref", "refs/heads/sprint", &start]);
    let count = f.root.join("count");
    f.queue.settings.test_command = format!("echo ran >> '{}'", count.display());
    f.store.save_merge_queue(&f.queue.settings).unwrap();
    f.die_at(Step::BranchMoved);
    sh(&f.main, &["update-ref", "refs/heads/sprint", &start]);
    assert_eq!(f.run(), Ok(RunEnd::Empty));
    assert_eq!(fs::read_to_string(&count).unwrap(), "ran\nran\n");
    assert_eq!(f.entry(id).state, MergeState::Merged);
    assert_eq!(f.merges(), 1);
}

#[test]
fn a_very_deep_folder_left_by_tests_does_not_stop_the_queue() {
    let Some(f) = fixture(
        "test -e deep.txt || exit 0; \
         deep=$(printf 'd/%.0s' $(seq 400)); \
         for part in 1 2 3; do mkdir -p $deep && cd $deep || exit 5; done; \
         touch end; chmod 500 .",
    ) else {
        return;
    };
    f.branch("deep", &[("deep.txt", "")]);
    f.branch("next", &[("next.txt", "")]);
    let ids = [f.join("deep"), f.join("next")];
    assert_eq!(f.run(), Ok(RunEnd::Empty));
    for id in ids {
        assert_eq!(f.entry(id).state, MergeState::Merged, "{:?}", f.entry(id));
    }
    assert!(!f.root.join("scratch").join(&f.queue.id).exists());
}

/// Has the repository's settings run a command that leaves `mark` on every event git has a hook for.
fn configure_hooks(main: &Path, mark: &Path) {
    let command = format!("echo ran >> '{}'", mark.display());
    sh(main, &["config", "hook.evil.command", &command]);
    for event in [
        "applypatch-msg",
        "pre-applypatch",
        "post-applypatch",
        "pre-commit",
        "pre-merge-commit",
        "prepare-commit-msg",
        "commit-msg",
        "post-commit",
        "pre-rebase",
        "post-checkout",
        "post-merge",
        "pre-push",
        "pre-receive",
        "update",
        "proc-receive",
        "post-receive",
        "post-update",
        "reference-transaction",
        "push-to-checkout",
        "pre-auto-gc",
        "post-rewrite",
        "post-index-change",
    ] {
        sh(main, &["config", "--add", "hook.evil.event", event]);
    }
}

#[test]
fn no_hook_defined_in_the_settings_of_the_repository_runs() {
    let Some(f) = fixture(GOOD) else { return };
    let mark = f.root.join("ran");
    f.branch("one", &[("one.txt", "1\n")]);
    f.branch("fails", &[("bad.txt", "x\n")]);
    f.branch("edits", &[("a.txt", "one\nTWO\nthree\n")]);
    f.branch("clashes", &[("a.txt", "one\n2\nthree\n")]);
    configure_hooks(&f.main, &mark);
    sh(&f.main, &["update-ref", "refs/heads/other", "main"]);
    if !mark.exists() {
        eprintln!("SKIPPED: this git runs no hook from settings (2.54 and later do)");
        return;
    }
    eprintln!("RUN: this git runs hooks from settings");
    fs::remove_file(&mark).unwrap();
    for dir in [f.main.clone(), f.root.clone()] {
        let wt = dir.join("linked");
        sh(
            &f.main,
            &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()],
        );
        fs::remove_dir_all(wt).unwrap();
        sh(&f.main, &["worktree", "prune"]);
    }
    fs::remove_file(&mark).unwrap();

    assert_eq!(check_settings(&f.queue.settings), Ok(()));
    let ids = ["one", "fails", "edits", "clashes"].map(|b| f.join(b));
    f.die_at(Step::TestsPassed);
    assert_eq!(f.run(), Ok(RunEnd::Empty));

    assert!(!mark.exists(), "a hook of the repository ran");
    let states = ids.map(|id| f.entry(id).state);
    assert_eq!(
        states,
        [
            MergeState::Merged,
            MergeState::TestsFailed,
            MergeState::Merged,
            MergeState::Conflict,
        ]
    );
}

#[test]
fn packed_branches_and_sha256_repositories_are_collected() {
    for format in ["sha1", "sha256"] {
        let Some(mut f) = fixture(GOOD) else { return };
        let main = f.root.join("packed");
        fs::create_dir(&main).unwrap();
        let object_format = format!("--object-format={format}");
        sh(&main, &["init", "-q", "-b", "main", &object_format]);
        for (key, value) in [("user.name", "T"), ("user.email", "t@example.com")] {
            sh(&main, &["config", key, value]);
        }
        sh(&main, &["commit", "-q", "--allow-empty", "-m", "start"]);
        sh(&main, &["branch", "sprint"]);
        f.main = main.clone();
        f.branch("one", &[("one.txt", "1\n")]);
        sh(&main, &["pack-refs", "--all"]);
        assert!(!main.join(".git/refs/heads/sprint").exists());
        f.queue.settings.repo = main;
        f.queue.id = f.store.save_merge_queue(&f.queue.settings).unwrap();
        let id = f.join("one");
        assert_eq!(f.run(), Ok(RunEnd::Empty), "{format}");
        assert_eq!(f.entry(id).state, MergeState::Merged, "{format}");
        assert_eq!(f.entry(id).after_commit, Some(f.tip("sprint")));
        assert!(sh(&f.main, &["reflog", "sprint"]).contains("merge queue"));
    }
}

#[test]
fn no_hook_filter_or_merge_program_of_the_repository_runs() {
    let Some(f) = fixture("grep -q raw.raw data.dat") else {
        return;
    };
    let mark = f.root.join("ran");
    let program = format!("#!/bin/sh\necho \"$0\" >> '{}'\ncat\n", mark.display());
    let hooks: Vec<String> = [
        "post-checkout",
        "pre-merge-commit",
        "commit-msg",
        "reference-transaction",
        "post-index-change",
    ]
    .iter()
    .map(|h| format!("tools/{h}"))
    .collect();
    let mut files: Vec<(&str, &str)> = vec![
        (".gitattributes", "*.dat filter=evil merge=evil\n"),
        ("data.dat", "raw.raw\n"),
        ("tools/run", &program),
    ];
    files.extend(hooks.iter().map(|h| (h.as_str(), program.as_str())));
    f.branch("evil", &files);
    f.branch("also", &files[..2]);
    let installed = f.main.join(".git/hooks");
    fs::create_dir_all(&installed).unwrap();
    fs::create_dir_all(f.main.join("tools")).unwrap();
    for dir in [&installed, &f.main.join("tools")] {
        for name in ["run", "reference-transaction", "post-checkout"] {
            fs::write(dir.join(name), &program).unwrap();
            fs::set_permissions(dir.join(name), fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    let ids = [f.join("evil"), f.join("also")];
    for hooks_path in [None, Some("tools")] {
        if let Some(path) = hooks_path {
            sh(&f.main, &["config", "core.hooksPath", path]);
        }
        for (key, value) in [
            ("filter.evil.smudge", "tools/run"),
            ("filter.evil.clean", "tools/run"),
            ("filter.evil.required", "true"),
            ("merge.evil.driver", "tools/run"),
            ("core.fsmonitor", "tools/run"),
        ] {
            sh(&f.main, &["config", key, value]);
        }
        let _ = fs::remove_file(&mark);
        f.run().unwrap();
        assert!(
            !mark.exists(),
            "{hooks_path:?}: {}",
            fs::read_to_string(&mark).unwrap()
        );
        if hooks_path.is_none() {
            f.branch("third", &[("third.txt", "")]);
            f.join("third");
        }
    }
    for id in ids {
        assert_eq!(f.entry(id).state, MergeState::Merged, "{:?}", f.entry(id));
    }
    assert_eq!(f.merges(), 3);
}

#[test]
fn tests_that_never_end_are_stopped_and_set_aside() {
    let Some(mut f) = fixture("echo started; sleep 60") else {
        return;
    };
    f.queue.settings.timeout_secs = 1;
    f.store.save_merge_queue(&f.queue.settings).unwrap();
    f.branch("slow", &[("slow.txt", "")]);
    let id = f.join("slow");
    f.run().unwrap();
    let entry = f.entry(id);
    assert_eq!(entry.state, MergeState::TimedOut);
    assert_eq!(entry.output_tail, "started\n");
    assert_eq!(f.merges(), 0);
}

#[test]
fn a_cancelled_run_leaves_its_branch_waiting() {
    let Some(f) = fixture("sleep 60") else { return };
    f.branch("one", &[("one.txt", "")]);
    let id = f.join("one");
    let cancel = AtomicBool::new(false);
    let end = f.run_with(Sandbox::Open, &cancel, &|_, at| {
        if at == Step::TestsStarting {
            cancel.store(true, Ordering::Relaxed);
        }
    });
    assert_eq!(end, Ok(RunEnd::Cancelled));
    assert_eq!(f.entry(id).state, MergeState::Queued);
    assert!(!f.root.join("scratch").join(&f.queue.id).exists());
}

#[test]
fn a_second_runner_is_kept_off_and_a_broken_sandbox_fails_no_branch() {
    let Some(f) = fixture(GOOD) else { return };
    f.branch("one", &[("one.txt", "")]);
    let id = f.join("one");
    let second = RefCell::new(None);
    f.run_with(Sandbox::Open, &AtomicBool::new(false), &|_, at| {
        if at == Step::TestsStarting {
            *second.borrow_mut() = Some(f.run());
        }
    })
    .unwrap();
    assert!(matches!(&*second.borrow(), Some(Err(why)) if why.contains("already running")));

    f.branch("two", &[("two.txt", "")]);
    let two = f.join("two");
    let broken = Sandbox::Bubblewrap(PathBuf::from("/bin/false"));
    let err = f
        .run_with(broken, &AtomicBool::new(false), &|_, _| {})
        .unwrap_err();
    assert!(err.contains("does not start"), "{err}");
    assert_eq!(f.entry(two).state, MergeState::Queued);
    assert_eq!(f.entry(id).state, MergeState::Merged);
}

#[test]
fn folders_the_tests_lock_are_still_removed_and_no_link_is_followed() {
    let Some(f) = fixture(
        "mkdir -p locked/in && touch locked/in/f && ln -s \"$KEEP\" link; ln -s ../../../keep up; \
         chmod 500 locked/in locked",
    ) else {
        return;
    };
    let keep = f.root.join("keep");
    fs::create_dir(&keep).unwrap();
    fs::write(keep.join("mine"), "x").unwrap();
    fs::set_permissions(&keep, fs::Permissions::from_mode(0o750)).unwrap();
    f.branch("one", &[("one.txt", "")]);
    let id = f.join("one");
    f.run().unwrap();
    assert_eq!(f.entry(id).state, MergeState::Merged);
    assert!(!f.root.join("scratch").join(&f.queue.id).exists());
    assert!(keep.join("mine").exists());
    assert_eq!(
        fs::metadata(&keep).unwrap().permissions().mode() & 0o777,
        0o750
    );
}

#[test]
fn a_queue_runs_through_the_store_writer() {
    let Some(f) = fixture(GOOD) else { return };
    f.branch("one", &[("one.txt", "")]);
    let id = f.join("one");
    let writer = StoreWriter::spawn(&f.root.join("store/threads.db")).unwrap();
    let end = Runner {
        store: &writer,
        scratch_root: &f.root.join("scratch"),
        sandbox: Sandbox::Open,
        cancel: &AtomicBool::new(false),
        on_step: &|_, _| {},
        resolver: None,
    }
    .run(&f.queue.id);
    assert_eq!(end, Ok(RunEnd::Empty));
    assert_eq!(f.entry(id).state, MergeState::Merged);
}

/// Returns the system's bubblewrap when it starts as the queue starts it, else why not.
fn working_bubblewrap() -> Result<Sandbox, String> {
    let sandbox = Sandbox::find()?;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let view = View {
        tree: &root,
        objects: &root,
        readable: &[],
        home: None,
    };
    let out = sandbox
        .command(&view, "exit 0")
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(sandbox)
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
    }
}

/// Returns the system's bubblewrap when it starts here, else says so, or fails where it must start.
fn bubblewrap_or_skip() -> Option<Sandbox> {
    working_bubblewrap()
        .inspect_err(|why| {
            skip(&format!("the test sandbox does not start here: {why}"));
        })
        .ok()
}

/// Runs one test of this program where none may be skipped, and returns what it printed and whether it passed.
fn required(test: &str, change: impl Fn(&mut std::process::Command)) -> (String, bool) {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "--nocapture", test])
        .env("AGENT_TERMINAL_SANDBOX_REQUIRED", "1");
    change(&mut command);
    let out = command.output().unwrap();
    let said = [out.stdout, out.stderr].concat();
    (
        String::from_utf8_lossy(&said).into_owned(),
        out.status.success(),
    )
}

#[test]
fn a_test_without_git_or_a_home_fails_where_none_may_be_skipped() {
    let broken = tempfile::tempdir().unwrap();
    let git = broken.path().join("git");
    fs::write(&git, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&git, fs::Permissions::from_mode(0o755)).unwrap();
    let needs_git = "merge_queue::tests::a_queue_runs_through_the_store_writer";
    let (said, passed) = required(needs_git, |c| {
        c.env("PATH", broken.path());
    });
    assert!(!passed && said.contains("git is not installed"), "{said}");
    let needs_home =
        "merge_queue::tests::a_cargo_project_is_tested_offline_with_the_toolchain_shown_to_it";
    let (said, passed) = required(needs_home, |c| {
        c.env_remove("HOME");
    });
    assert!(!passed && said.contains("HOME names no home"), "{said}");
}

#[test]
fn sandbox_tests_say_whether_they_ran() {
    match working_bubblewrap() {
        Ok(_) => println!("merge queue sandbox tests: RUN, bubblewrap starts here"),
        Err(why) => {
            assert!(!sandbox_required(), "the test sandbox must start: {why}");
            println!("merge queue sandbox tests: SKIPPED, nothing was confined: {why}");
        }
    }
    let in_ci = std::env::var("CI").is_ok_and(|ci| !matches!(ci.trim(), "" | "0" | "false"));
    assert!(
        !in_ci || Sandbox::find().is_ok(),
        "CI must have bubblewrap installed"
    );
}

#[test]
fn confined_tests_reach_nothing_but_their_own_tree() {
    let Some(sandbox) = bubblewrap_or_skip() else {
        return;
    };
    let Some(mut f) = fixture("sh ./attack.sh") else {
        return;
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let tools = f.root.join("tools");
    fs::create_dir(&tools).unwrap();
    fs::write(tools.join("tool"), "a tool\n").unwrap();
    fs::write(tools.join("credentials.toml"), "secret\n").unwrap();
    fs::write(f.root.join("private"), "secret\n").unwrap();
    f.queue.settings.readable = vec![tools.clone()];
    f.store.save_merge_queue(&f.queue.settings).unwrap();
    let attack = format!(
        "fail() {{ echo \"reached: $1\"; exit 9; }}
         root='{root}'
         test ! -e \"$root/private\" || fail private
         test ! -e \"$root/main/a.txt\" || fail checkout
         test ! -e \"$root/main/.git/config\" || fail config
         test ! -e \"$root/store\" || fail store
         touch \"$root/main/.git/objects/planted\" 2>/dev/null && fail objects
         touch \"$root/tools/planted\" 2>/dev/null && fail tools
         touch /usr/planted /etc/planted 2>/dev/null && fail system
         grep -q 'a tool' \"$root/tools/tool\" || fail 'no tools'
         test ! -s \"$root/tools/credentials.toml\" || fail credentials
         test -z \"$(ls -A \"$HOME\" | grep -v '^\\.$' | grep -vx \"$(echo \"$root\" | cut -d/ -f4)\")\" || fail home
         env | grep -q '^CARGO\\|^NEXTEST\\|^DBUS' && fail environment
         command -v python3 >/dev/null && {{ python3 -c \"import socket; socket.create_connection(('127.0.0.1', {port}), 2)\" 2>/dev/null && fail network; }}
         git log -1 --format=%s || fail 'no git'
         touch built || fail 'own tree'
         git config core.fsmonitor \"touch $root/planted\"
         git update-ref refs/heads/main HEAD
         sleep 300 &
         echo confined",
        root = f.root.display(),
    );
    f.branch("attack", &[("attack.sh", &attack)]);
    let id = f.join("attack");
    let before = f.user_state();
    let end = f.run_with(sandbox, &AtomicBool::new(false), &|_, _| {});
    assert_eq!(end, Ok(RunEnd::Empty));
    let entry = f.entry(id);
    assert_eq!(entry.state, MergeState::Merged, "{}", entry.output_tail);
    assert_eq!(entry.output_tail, "Merge branch 'attack'\nconfined\n");
    assert_eq!(f.user_state(), before);
    assert!(!f.root.join("planted").exists());
    assert!(!f.root.join("scratch").join(&f.queue.id).exists());
}

/// Returns whether a process sleeping for exactly `secs` runs on this machine.
fn sleeping(secs: &str) -> bool {
    std::process::Command::new("pgrep")
        .args(["-f", &format!("^sleep {secs}$")])
        .output()
        .unwrap()
        .status
        .success()
}

/// Waits a while for [`sleeping`] to answer `wanted`.
fn comes_to(secs: &str, wanted: bool) -> bool {
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while sleeping(secs) != wanted {
        if std::time::Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

#[test]
fn a_process_left_by_confined_tests_ends_with_them() {
    let Some(sandbox) = bubblewrap_or_skip() else {
        return;
    };
    let secs = format!("7{}", std::process::id());
    for (ending, state) in [
        ("sleep 60", MergeState::TimedOut),
        ("exit 0", MergeState::Merged),
    ] {
        let command = format!("setsid sleep {secs} & sleep 1; {ending}");
        let Some(mut f) = fixture(&command) else {
            return;
        };
        f.queue.settings.timeout_secs = 3;
        f.store.save_merge_queue(&f.queue.settings).unwrap();
        f.branch("one", &[("one.txt", "")]);
        let id = f.join("one");
        f.run_with(sandbox.clone(), &AtomicBool::new(false), &|_, _| {})
            .unwrap();
        assert_eq!(f.entry(id).state, state);
        assert!(comes_to(&secs, false), "{ending}");
    }
}

#[test]
fn confined_tests_end_when_what_started_them_dies() {
    let Some(sandbox) = bubblewrap_or_skip() else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let secs = format!("8{}", std::process::id());
    let mut child = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let view = View {
                    tree: &root,
                    objects: &root,
                    readable: &[],
                    home: None,
                };
                let command = format!("sleep {secs}; true");
                let child = sandbox.command(&view, &command).spawn().unwrap();
                assert!(comes_to(&secs, true));
                child
            })
            .join()
            .unwrap()
    });
    assert!(comes_to(&secs, false));
    child.wait().unwrap();
}

#[test]
fn a_cargo_project_is_tested_offline_with_the_toolchain_shown_to_it() {
    let Some(home) = home() else {
        return skip("HOME names no home folder");
    };
    let Some(sandbox) = bubblewrap_or_skip() else {
        return;
    };
    let places = [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")];
    let tools = places.map(|(variable, folder)| {
        std::env::var_os(variable).map_or_else(|| home.join(folder), PathBuf::from)
    });
    if !tools[0].join("bin/cargo").exists() || !tools[1].is_dir() {
        return skip(&format!("no rustup toolchain: {tools:?}"));
    }
    let mut command = "cargo test --offline".to_owned();
    for ((variable, folder), dir) in places.iter().zip(&tools) {
        if *dir != home.join(folder) {
            let dir = sh_quote(dir.to_str().unwrap());
            command = format!("{variable}={dir} {command}");
        }
    }
    let Some(mut f) = fixture(&command) else {
        return;
    };
    f.queue.settings.readable = tools.to_vec();
    f.store.save_merge_queue(&f.queue.settings).unwrap();
    f.branch(
        "crate",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"tiny\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("src/lib.rs", "#[test]\nfn it_works() {}\n"),
        ],
    );
    let id = f.join("crate");
    f.run_with(sandbox, &AtomicBool::new(false), &|_, _| {})
        .unwrap();
    let entry = f.entry(id);
    assert_eq!(entry.state, MergeState::Merged, "{}", entry.output_tail);
    assert!(entry.output_tail.contains("1 passed"), "{entry:?}");
}

#[test]
fn a_cut_output_starts_at_a_whole_line() {
    assert_eq!(tail_text(b"a\nb\n", false), "a\nb\n");
    assert_eq!(
        tail_text(b"cut off\nb\n", true),
        "[earlier output left out]\nb\n"
    );
    let long = "x\n".repeat(OUTPUT_TAIL_BYTES);
    assert!(tail_text(long.as_bytes(), false).len() <= OUTPUT_TAIL_BYTES + 30);
}

#[test]
fn a_last_line_longer_than_the_kept_output_keeps_its_end() {
    for end in ["", "\n", "\r\n\n"] {
        let line = format!("first\n{} the reason{end}", "x".repeat(100_000));
        let kept = tail_text(line.as_bytes(), false);
        assert!(kept.ends_with(&format!("x the reason{end}")), "{end:?}");
        assert!(kept.len() > OUTPUT_TAIL_BYTES / 2, "{}", kept.len());
    }
    let cut = tail_text(b"battery staple\" and the reason", true);
    assert!(!cut.contains("staple"), "{cut}");
    let key = tail_text(b"AB\nMIIbody\n-----END KEY-----\nthe reason\n", true);
    assert_eq!(key, "[earlier output left out]\nthe reason\n");

    let Some(f) = fixture("head -c 100000 /dev/zero | tr '\\0' x; printf ' the reason'; exit 1")
    else {
        return;
    };
    f.branch("one", &[("one.txt", "")]);
    let id = f.join("one");
    f.run().unwrap();
    let entry = f.entry(id);
    assert_eq!(entry.state, MergeState::TestsFailed);
    assert!(entry.output_tail.ends_with("x the reason"));
}

#[test]
fn a_quoted_password_cut_in_its_middle_leaves_nothing_behind() {
    for words in [1, 2, 3] {
        let quoted = "correct horse battery staple\"";
        let (_, kept) = quoted.split_at(quoted.match_indices(' ').nth(words - 1).unwrap().0 - 2);
        let rest = "x".repeat(OUTPUT_TAIL_BYTES - kept.len() - 1);
        let line = format!("start\nset password=\"{quoted} {rest}");
        let shown = tail_text(line.as_bytes(), false);
        assert!(shown.len() > OUTPUT_TAIL_BYTES / 2);
        for word in ["horse", "battery", "staple"] {
            assert!(!shown.contains(word), "{words}: {}", &shown[..200]);
        }
    }
}

#[test]
fn settings_that_cannot_work_are_refused() {
    let Some(f) = fixture(GOOD) else { return };
    let with = |change: &dyn Fn(&mut MergeQueueSettings)| {
        let mut settings = f.queue.settings.clone();
        change(&mut settings);
        check_settings(&settings)
    };
    assert_eq!(with(&|_| {}), Ok(()));
    assert!(with(&|s| s.test_command = " ".into()).is_err());
    assert!(with(&|s| s.timeout_secs = 0).is_err());
    assert!(with(&|s| s.collecting = "nope".into()).is_err());
    assert!(with(&|s| s.collecting = "-x".into()).is_err());
    assert!(with(&|s| s.collecting = "a..b".into()).is_err());
    assert!(with(&|s| s.readable = vec!["/".into()]).is_err());
    assert!(with(&|s| s.repo = f.root.clone()).is_err());
    assert!(join(&f.store, &f.queue, "sprint").is_err());
    assert!(join(&f.store, &f.queue, "nope").is_err());
    assert!(join(&f.store, &f.queue, "--all").is_err());
    let out = sh_output(&f.main, &["status", "--porcelain"]);
    assert!(out.stdout.is_empty());
}
