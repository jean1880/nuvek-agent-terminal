use super::*;
use crate::store::Resolution;
use std::cell::Cell;

const BASE: &str = "mod shared;

fn greet() -> u8 {
    1
}

#[cfg(test)]
mod tests {
    #[test]
    fn base() {
        assert!(greet() > 0);
    }
}
";

/// An agent that writes what it is told into a worktree like the one the app would give it.
struct Scripted<'a> {
    f: &'a Fixture,
    asked: RefCell<Vec<Ask>>,
    started: RefCell<Vec<String>>,
    let_go: Cell<usize>,
    work: &'a dyn Fn(&Path) -> Reply,
}

impl<'a> Scripted<'a> {
    fn new(f: &'a Fixture, work: &'a dyn Fn(&Path) -> Reply) -> Self {
        Self {
            f,
            asked: RefCell::default(),
            started: RefCell::default(),
            let_go: Cell::new(0),
            work,
        }
    }

    fn run_steps(&self, on_step: &dyn Fn(i64, Step)) -> Result<RunEnd, String> {
        Runner {
            store: &self.f.store,
            scratch_root: &self.f.root.join("scratch"),
            sandbox: Sandbox::Open,
            cancel: &AtomicBool::new(false),
            on_step,
            resolver: Some(self),
        }
        .run(&self.f.queue.id)
    }

    fn run(&self) -> Result<RunEnd, String> {
        self.run_steps(&|_, _| {})
    }

    fn die_at(&self, step: Step) {
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.run_steps(&|_, at| {
                if at == step {
                    std::panic::resume_unwind(Box::new("stopped"));
                }
            })
        }));
        assert!(died.is_err(), "{step:?} was never reached");
    }

    fn times(&self) -> usize {
        self.asked.borrow().len()
    }
}

impl Resolver for Scripted<'_> {
    fn ask(&self, ask: &Ask, _cancel: &AtomicBool) -> Result<Reply, String> {
        let name = format!("agent-{}-{}", ask.entry, ask.attempt);
        let worktree = self.f.root.join(&name);
        crate::worktree::add_empty(&ask.repo, &name, &worktree, &ask.start)?;
        lay_out(&ask.repo, &ask.start, &worktree)?;
        self.started
            .borrow_mut()
            .push(sh(&worktree, &["status", "--porcelain"]));
        self.asked.borrow_mut().push(ask.clone());
        Ok((self.work)(&worktree))
    }

    fn done(&self, worktree: &Path) {
        assert!(worktree.is_dir());
        self.let_go.set(self.let_go.get() + 1);
    }
}

/// A queue whose user chose an agent, with two branches that each change the code and add a test.
fn conflicted(test_command: &str) -> Option<Fixture> {
    conflicted_with(test_command, |ours| ours, |theirs| theirs)
}

fn conflicted_with(
    test_command: &str,
    first: fn(String) -> String,
    second: fn(String) -> String,
) -> Option<Fixture> {
    let mut f = fixture(test_command)?;
    fs::write(f.main.join("lib.rs"), BASE).unwrap();
    sh(&f.main, &["add", "lib.rs"]);
    sh(&f.main, &["commit", "-q", "-m", "base"]);
    sh(&f.main, &["branch", "-f", "sprint", "main"]);
    f.queue.settings.resolver = Some("agent".into());
    f.store.save_merge_queue(&f.queue.settings).unwrap();
    f.branch("one", &[("lib.rs", &first(side("one", 10)))]);
    f.branch("two", &[("lib.rs", &second(side("two", 20)))]);
    f.join("one");
    f.join("two");
    Some(f)
}

/// Returns the file as one side left it: its own module, number and test.
fn side(name: &str, number: u8) -> String {
    let test =
        format!("    }}\n\n    #[test]\n    fn {name}() {{\n        check_{name}();\n    }}\n}}\n");
    BASE.replace("mod shared;", &format!("mod shared;\nmod {name};"))
        .replace("    1\n", &format!("    {number}\n"))
        .replace("    }\n}\n", &test)
}

/// Returns the right answer: both modules, both tests and one number.
fn both() -> String {
    side("one", 30)
        .replace("mod one;", "mod one;\nmod two;")
        .replace(
        "        check_one();\n    }\n",
        "        check_one();\n    }\n\n    #[test]\n    fn two() {\n        check_two();\n    }\n",
    )
}

fn writes(text: String) -> impl Fn(&Path) -> Reply {
    move |dir| {
        fs::write(dir.join("lib.rs"), &text).unwrap();
        Reply::Worked(dir.to_path_buf())
    }
}

#[test]
fn an_answer_that_keeps_both_sides_lands_once_its_tests_pass() {
    let Some(f) = conflicted("grep -q 30 lib.rs || test ! -e two.rs") else {
        return;
    };
    let hook = f.main.join(".git/hooks/post-checkout");
    fs::write(
        &hook,
        format!("#!/bin/sh\ntouch {}/hooked\n", f.root.display()),
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let work = |dir: &Path| {
        let given = fs::read_to_string(dir.join("lib.rs")).unwrap();
        for part in ["<<<<<<< ", "check_one()", "check_two()", "|||||||"] {
            assert!(given.contains(part), "{part}: {given}");
        }
        fs::write(dir.join("lib.rs"), both()).unwrap();
        Reply::Worked(dir.to_path_buf())
    };
    let agent = Scripted::new(&f, &work);
    let sides = (f.tip("one"), f.tip("two"));
    assert_eq!(agent.run(), Ok(RunEnd::Empty));
    let entry = f.entry(2);
    assert_eq!(entry.state, MergeState::Merged, "{entry:?}");
    assert_eq!(entry.resolution.answer, entry.merge_commit);
    assert_eq!(entry.resolution.tries, 1);
    assert!(entry.resolution.test_changes.contains("lib.rs"));
    assert_eq!(f.merges(), 2);
    assert_eq!(sh(&f.main, &["show", "sprint:lib.rs"]), both().trim_end());
    assert_eq!(sh(&f.main, &["rev-parse", "sprint^2"]), sides.1);
    assert_eq!((f.tip("one"), f.tip("two")), sides);
    assert_eq!(
        agent.started.borrow()[..],
        [String::new()],
        "a clean folder"
    );
    assert!(!f.root.join("hooked").exists());
    assert_eq!(agent.let_go.get(), 1);
    let ask = &agent.asked.borrow()[0];
    assert_eq!((ask.profile.as_str(), ask.attempt), ("agent", 1));
    for part in ["- lib.rs", "of two (", "> - one", "> - two"] {
        assert!(ask.task.contains(part), "{part}: {}", ask.task);
    }
}

#[test]
fn an_answer_that_weakens_a_test_or_strays_is_refused_and_tries_end() {
    let hidden = both().replace("#[cfg(test)]", "#[cfg(any())]\n#[cfg(test)]");
    for (answer, why) in [
        (both().replace("        check_two();\n", ""), "check_two();"),
        (both().replace("> 0", "> 9"), "assert!(greet() > 0);"),
        (
            both().replace(
                "    #[test]\n    fn two",
                "    #[test]\n    #[ignore]\n    fn two",
            ),
            "#[ignore]",
        ),
        (side("one", 30), "removed or changed"),
        (both().replace("mod two;\n", ""), "took the module two"),
        (hidden, "could hide tests"),
        (
            both().replace("    30\n", "    30\n>>>>>>> TIP\n"),
            "left a conflict",
        ),
    ] {
        let Some(f) = conflicted("true") else { return };
        let answer = answer.replace("TIP", &f.tip("two"));
        let work = writes(answer);
        let agent = Scripted::new(&f, &work);
        assert_eq!(agent.run(), Ok(RunEnd::Empty));
        let entry = f.entry(2);
        assert_eq!(entry.state, MergeState::Conflict, "{why}: {entry:?}");
        assert!(entry.resolution.note.contains(why), "{why}: {entry:?}");
        assert!(!entry.resolution.test_changes.is_empty(), "{why}");
        assert_eq!(agent.times(), RESOLVE_TRIES as usize);
        assert!(agent.asked.borrow()[1].task.contains(why));
        assert!(!agent.asked.borrow()[0].task.contains("earlier try"));
        assert_eq!(f.merges(), 1);
    }
}

#[test]
fn an_answer_may_not_touch_what_neither_side_did_or_do_nothing() {
    type Work = fn(&Path) -> Reply;
    let cases: [(Work, &str); 5] = [
        (
            |dir| {
                fs::write(dir.join("a.txt"), "other\n").unwrap();
                writes(both())(dir)
            },
            "a.txt, which neither",
        ),
        (|dir| Reply::Worked(dir.to_path_buf()), "changed nothing"),
        (
            |dir| {
                fs::remove_file(dir.join("lib.rs")).unwrap();
                std::os::unix::fs::symlink("/etc/passwd", dir.join("lib.rs")).unwrap();
                Reply::Worked(dir.to_path_buf())
            },
            "what kind of file",
        ),
        (
            |dir| {
                fs::remove_file(dir.join("lib.rs")).unwrap();
                Reply::Worked(dir.to_path_buf())
            },
            "removed or changed",
        ),
        (
            |_| Reply::GaveUp("It asked for a card.".into()),
            "asked for a card",
        ),
    ];
    for (work, why) in cases {
        let Some(f) = conflicted("true") else { return };
        let agent = Scripted::new(&f, &work);
        assert_eq!(agent.run(), Ok(RunEnd::Empty));
        let entry = f.entry(2);
        assert_eq!(entry.state, MergeState::Conflict);
        assert!(entry.resolution.note.contains(why), "{why}: {entry:?}");
        assert_eq!(f.merges(), 1);
    }
}

#[test]
fn failing_tests_refuse_an_answer_and_a_flaky_one_runs_again() {
    let fails = "if grep -q two lib.rs && grep -q one lib.rs; then echo broken; exit 4; fi";
    let Some(f) = conflicted(fails) else { return };
    let work = writes(both());
    let agent = Scripted::new(&f, &work);
    assert_eq!(agent.run(), Ok(RunEnd::Empty));
    let entry = f.entry(2);
    assert_eq!(entry.state, MergeState::Conflict);
    let note = &entry.resolution.note;
    assert!(
        note.contains("exit code 4") && note.contains("broken"),
        "{note}"
    );
    assert_eq!((agent.times(), f.merges()), (2, 1));

    let flaky = "if grep -q two lib.rs && grep -q one lib.rs && test ! -e ../../flake; then
        touch ../../flake; exit 4; fi";
    let Some(f) = conflicted(flaky) else { return };
    let work = writes(both());
    let agent = Scripted::new(&f, &work);
    assert_eq!(agent.run(), Ok(RunEnd::Empty));
    assert_eq!(f.entry(2).state, MergeState::Merged);
    assert_eq!(agent.times(), 1);
}

#[test]
fn an_answer_is_not_blamed_for_tests_that_fail_on_a_side_alone() {
    let Some(f) = conflicted("! grep -q check_two lib.rs") else {
        return;
    };
    let work = writes(both());
    let agent = Scripted::new(&f, &work);
    assert_eq!(agent.run(), Ok(RunEnd::Empty));
    let entry = f.entry(2);
    assert_eq!(entry.state, MergeState::TestsFailed);
    assert!(entry.resolution.note.contains("on two alone"), "{entry:?}");
    assert_eq!((agent.times(), f.merges()), (1, 1));
}

#[test]
fn branches_that_only_fail_together_are_answered_and_one_that_fails_alone_is_not() {
    let command =
        "! { grep -q new one.txt && grep -q old two.txt; } 2>/dev/null && test ! -e bad.txt";
    let Some(mut f) = fixture(command) else {
        return;
    };
    f.queue.settings.resolver = Some("agent".into());
    f.store.save_merge_queue(&f.queue.settings).unwrap();
    f.branch("one", &[("one.txt", "new\n")]);
    f.branch("two", &[("two.txt", "old\n")]);
    f.branch("bad", &[("bad.txt", "x\n")]);
    for name in ["one", "two", "bad"] {
        f.join(name);
    }
    let work = |dir: &Path| {
        fs::write(dir.join("two.txt"), "new\n").unwrap();
        Reply::Worked(dir.to_path_buf())
    };
    let agent = Scripted::new(&f, &work);
    assert_eq!(agent.run(), Ok(RunEnd::Empty));
    assert_eq!(f.entry(2).state, MergeState::Merged, "{:?}", f.entry(2));
    assert!(agent.asked.borrow()[0].task.contains("fails them"));
    let bad = f.entry(3);
    assert_eq!(bad.state, MergeState::TestsFailed);
    assert!(bad.resolution.note.contains("also fail on bad alone"));
    assert_eq!(agent.times(), 1);
}

#[test]
fn a_test_both_sides_changed_is_left_to_the_user() {
    let Some(f) = conflicted_with(
        "true",
        |ours| ours.replace("> 0", "> 1"),
        |theirs| theirs.replace("> 0", "> 2"),
    ) else {
        return;
    };
    let work = writes(both());
    let agent = Scripted::new(&f, &work);
    assert_eq!(agent.run(), Ok(RunEnd::Empty));
    let entry = f.entry(2);
    assert_eq!(entry.state, MergeState::Conflict);
    assert!(entry.resolution.note.contains("same tests in lib.rs"));
    assert_eq!((agent.times(), entry.resolution.tries), (0, 0));
}

#[test]
fn a_queue_without_a_chosen_agent_asks_none() {
    let Some(mut f) = conflicted("true") else {
        return;
    };
    f.queue.settings.resolver = None;
    f.store.save_merge_queue(&f.queue.settings).unwrap();
    let work = writes(both());
    let agent = Scripted::new(&f, &work);
    assert_eq!(agent.run(), Ok(RunEnd::Empty));
    let entry = f.entry(2);
    assert_eq!(entry.state, MergeState::Conflict);
    assert_eq!(entry.resolution, Resolution::default());
    assert_eq!(agent.times(), 0);
}

#[test]
fn a_restart_at_any_step_starts_no_agent_twice_for_a_try_and_merges_once() {
    for (step, asked) in [
        (Step::AgentStarting, 1),
        (Step::AnswerKept, 1),
        (Step::TestsStarting, 1),
        (Step::TestsPassed, 1),
        (Step::BranchMoved, 1),
    ] {
        let Some(f) = conflicted("true") else { return };
        let work = writes(both());
        let agent = Scripted::new(&f, &work);
        assert_eq!(agent.f.run_first(), Ok(()));
        agent.die_at(step);
        assert_eq!(agent.run(), Ok(RunEnd::Empty));
        let entry = f.entry(2);
        assert_eq!(entry.state, MergeState::Merged, "{step:?}: {entry:?}");
        assert_eq!(agent.times(), asked, "{step:?}");
        let tries: Vec<u32> = agent.asked.borrow().iter().map(|a| a.attempt).collect();
        let first = if step == Step::AgentStarting { 2 } else { 1 };
        assert_eq!(tries, [first], "{step:?}");
        assert!(!entry.resolution.working);
        assert_eq!(f.merges(), 2, "{step:?}");
    }
}

#[test]
fn an_app_stopped_in_every_try_sets_the_branch_aside_and_a_fault_leaves_it_waiting() {
    let Some(f) = conflicted("true") else { return };
    let work = writes(both());
    let agent = Scripted::new(&f, &work);
    agent.die_at(Step::AgentStarting);
    agent.die_at(Step::AgentStarting);
    assert!(f.entry(2).resolution.working);
    assert_eq!(agent.run(), Ok(RunEnd::Empty));
    let entry = f.entry(2);
    assert_eq!(entry.state, MergeState::Conflict);
    assert!(entry.resolution.note.contains("The app stopped"));
    assert_eq!(agent.times(), 0);
}

impl Fixture {
    /// Merges the first branch and leaves the second, which conflicts, waiting.
    fn run_first(&self) -> Result<(), String> {
        let cancel = AtomicBool::new(false);
        let end = self.run_with(Sandbox::Open, &cancel, &|id, step| {
            if (id, step) == (1, Step::Finished) {
                cancel.store(true, Ordering::Relaxed);
            }
        })?;
        assert_eq!(end, RunEnd::Cancelled);
        Ok(())
    }
}
