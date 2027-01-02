use super::*;
use crate::store::Resolution;
use std::cell::Cell;

const BASE: &str = "mod shared;
mod r#checks;
include!(\"checks.in\");

fn greet() -> u8 {
    1
}

# [test]
fn odd() {
    assert!(greet() != 0);
}

#[
    test
]
fn spread() {
    assert!(greet() != 7);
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
        OwnWorktree {
            main: ask.repo.clone(),
            path: worktree.clone(),
            branch: name,
            commit: ask.start.clone(),
        }
        .make()?;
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
    let (open, close) = ("cfg_attr(all(),".repeat(100_000), ")".repeat(100_000));
    let deep = format!("#[{open}{close}]");
    for (answer, why) in [
        (both().replace("        check_two();\n", ""), "check_two();"),
        (both().replace("> 0", "> 9"), "assert!(greet()>0);"),
        (both().replace("greet() != 0", "true"), "changed fn odd"),
        (
            both().replace("include!(\"checks.in\");\n", ""),
            "checks.in",
        ),
        (
            both().replace(
                "    #[test]\n    fn two",
                "    #[test]\n    #[ignore]\n    fn two",
            ),
            "#[ignore]",
        ),
        (side("one", 30), "It removed"),
        (both().replace("mod two;\n", ""), "stands: `mod two;`"),
        (
            both().replace("mod two;", "#[path = \"gone.rs\"]\n\nmod two;"),
            "#[path=\"gone.rs\"]",
        ),
        (hidden, "changed mod tests in the file: `#[cfg(test)]"),
        (
            both().replace("#[cfg(test)]", "# [cfg(any())]\n// x\n#[cfg(test)]"),
            "changed mod tests",
        ),
        (
            both().replace("mod shared;", "# ! [cfg(any())]\nmod shared;"),
            "#![cfg(any())]",
        ),
        (
            both().replace("mod two;", &format!("{deep}\nmod two;")),
            "nested too deep",
        ),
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
fn a_file_taken_in_only_for_tests_keeps_its_helpers_too() {
    const HELP: &str = "pub fn holds(n: u8) -> bool {\n    n == 1\n}\n";
    for (weakens, state) in [(true, MergeState::Conflict), (false, MergeState::Merged)] {
        let gated = |text: String| text.replace("mod shared;", "#[cfg(test)]\nmod shared;");
        let Some(f) = conflicted_with("true", gated, gated) else {
            return;
        };
        let more = format!("{HELP}pub fn more() {{}}\n");
        f.branch(
            "three",
            &[("lib.rs", &gated(side("two", 20))), ("shared.rs", &more)],
        );
        f.join("three");
        let work = |dir: &Path| {
            if !dir.join("shared.rs").exists() {
                return Reply::GaveUp("Not this one.".into());
            }
            if weakens {
                let help = more.replace("n == 1", "true");
                fs::write(dir.join("shared.rs"), help).unwrap();
            }
            writes(gated(both()))(dir)
        };
        let agent = Scripted::new(&f, &work);
        assert_eq!(agent.run(), Ok(RunEnd::Empty));
        let entry = f.entry(3);
        assert_eq!(entry.state, state, "{entry:?}");
        let named = entry.resolution.note.contains("changed fn holds");
        assert_eq!(named, weakens, "{entry:?}");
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
            "It removed",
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
    assert!(entry.resolution.note.contains("Both sides changed fn base"));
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
    assert!(entry.resolution.note.contains("cut short"));
    assert_eq!(agent.times(), 0);
}

/// A queue of two branches that merge cleanly but fail `command` together.
fn failing_together(command: &str) -> Option<Fixture> {
    let mut f = fixture(command)?;
    f.queue.settings.resolver = Some("agent".into());
    f.store.save_merge_queue(&f.queue.settings).unwrap();
    f.branch("one", &[("one.txt", "1\n")]);
    f.branch("two", &[("two.txt", "2\n")]);
    f.join("one");
    f.join("two");
    Some(f)
}

#[test]
fn failed_tests_run_twice_before_every_try_not_only_the_first() {
    let Some(f) = failing_together(
        "if test -e one.txt && test -e two.txt; then
             echo x >> ../../runs; test $(wc -l < ../../runs) -ge 4; fi",
    ) else {
        return;
    };
    let work = |_: &Path| Reply::GaveUp("no idea".into());
    let agent = Scripted::new(&f, &work);
    assert_eq!(agent.run(), Ok(RunEnd::Empty));
    assert_eq!(f.entry(2).state, MergeState::Merged, "{:?}", f.entry(2));
    assert_eq!(agent.times(), 1);
}

#[test]
fn a_side_that_fails_alone_by_the_second_try_is_named_and_no_agent_asked() {
    let Some(f) =
        failing_together("if test -e two.txt; then test ! -e one.txt && test ! -e ../../later; fi")
    else {
        return;
    };
    let work = |_: &Path| {
        fs::write(f.root.join("scratch/later"), "").unwrap();
        Reply::GaveUp("no idea".into())
    };
    let agent = Scripted::new(&f, &work);
    assert_eq!(agent.run(), Ok(RunEnd::Empty));
    let entry = f.entry(2);
    assert_eq!(entry.state, MergeState::TestsFailed);
    assert!(entry.resolution.note.contains("on two alone"), "{entry:?}");
    assert_eq!(agent.times(), 1);
}

#[test]
fn an_agent_that_never_started_costs_no_try_and_is_not_asked_again() {
    let Some(f) = conflicted("true") else { return };
    let work = |_: &Path| Reply::NotStarted("There is no such agent.".into());
    let agent = Scripted::new(&f, &work);
    assert_eq!(agent.run(), Ok(RunEnd::Empty));
    let entry = f.entry(2);
    assert_eq!(entry.state, MergeState::Conflict);
    assert_eq!((agent.times(), entry.resolution.tries), (1, 0));
    assert!(entry.resolution.note.contains("no such agent"));
}

#[test]
fn a_test_file_that_is_no_text_may_not_be_deleted() {
    let Some(mut f) = fixture("true") else {
        return;
    };
    fs::create_dir(f.main.join("tests")).unwrap();
    fs::write(f.main.join("tests/image.bin"), [0xff, 0]).unwrap();
    sh(&f.main, &["add", "tests"]);
    sh(&f.main, &["commit", "-q", "-m", "base"]);
    sh(&f.main, &["branch", "-f", "sprint", "main"]);
    f.queue.settings.resolver = Some("agent".into());
    f.store.save_merge_queue(&f.queue.settings).unwrap();
    f.branch("one", &[("a.txt", "1\n")]);
    let wt = f.root.join("wt-two");
    f.branch("two", &[("a.txt", "2\n")]);
    sh(
        &f.main,
        &["worktree", "add", "-q", wt.to_str().unwrap(), "two"],
    );
    fs::write(wt.join("tests/image.bin"), [0xff, 1]).unwrap();
    sh(&wt, &["commit", "-q", "-a", "-m", "image"]);
    f.join("one");
    f.join("two");
    let work = |dir: &Path| {
        fs::write(dir.join("a.txt"), "1\n2\n").unwrap();
        fs::remove_file(dir.join("tests/image.bin")).unwrap();
        Reply::Worked(dir.to_path_buf())
    };
    let agent = Scripted::new(&f, &work);
    assert_eq!(agent.run(), Ok(RunEnd::Empty));
    let entry = f.entry(2);
    assert_eq!(entry.state, MergeState::Conflict);
    let note = &entry.resolution.note;
    assert!(note.contains("deleted tests/image.bin"), "{note}");
}

/// Commits programs that leave a mark when they run, and sets git to run each from a checkout.
fn plant_programs(f: &Fixture, mark: &Path) {
    let program = format!("#!/bin/sh\necho \"$0\" >> '{}'\ncat\n", mark.display());
    let hooks = [
        "tools/run",
        "tools/post-checkout",
        "tools/reference-transaction",
        "tools/post-index-change",
    ];
    let mut files = vec![
        (".gitattributes", "*.dat filter=evil\n"),
        ("data.dat", "raw\n"),
    ];
    files.extend(hooks.map(|hook| (hook, program.as_str())));
    f.branch("evil", &files);
    sh(&f.main, &["checkout", "-q", "evil"]);
    configure_hooks(&f.main, mark);
    let filter = format!("'{}'", f.main.join("tools/run").display());
    for (key, value) in [
        ("core.hooksPath", "tools"),
        ("core.fsmonitor", "tools/run"),
        ("filter.evil.smudge", filter.as_str()),
        ("filter.evil.clean", filter.as_str()),
    ] {
        sh(&f.main, &["config", key, value]);
    }
    let _ = fs::remove_file(mark);
}

#[test]
fn no_program_of_the_repository_runs_for_the_changes_of_an_agents_worktree() {
    use crate::diff::DiffBase;
    use crate::git::{
        take_worktree_baseline, take_worktree_snapshot, worktree_changes, worktree_diff,
        DiffOutcome,
    };
    let Some(f) = fixture("true") else { return };
    let mark = f.root.join("ran");
    plant_programs(&f, &mark);
    let commit = f.tip("evil");
    let own = OwnWorktree {
        main: f.main.clone(),
        path: f.root.join("looked-at"),
        branch: "agents/looked-at".into(),
        commit: commit.clone(),
    };
    let _ = fs::remove_file(&mark);
    own.make().unwrap();
    let look = |dir: &Path| {
        fs::write(dir.join("data.dat"), "other\n").unwrap();
        fs::write(dir.join("new.dat"), "new\n").unwrap();
        for base in DiffBase::ALL {
            let diff = worktree_diff(dir, base, Some(&commit), None).unwrap();
            if let DiffOutcome::Ready(diff) = diff {
                let paths: Vec<&str> = diff.stats.iter().map(|s| s.path.as_str()).collect();
                for path in ["data.dat", "new.dat"] {
                    assert!(paths.contains(&path), "{base:?}: {paths:?}");
                }
                assert!(diff.text.contains("+other"), "{}", diff.text);
            }
        }
        take_worktree_baseline(dir).unwrap().unwrap();
        take_worktree_snapshot(dir).unwrap().unwrap();
        let changed = worktree_changes(dir, &commit).unwrap().unwrap();
        assert_eq!(changed.len(), 2);
        assert_eq!(crate::worktree::is_clean(dir), Ok(false));
    };
    look(&own.path);
    assert!(!mark.exists(), "{}", fs::read_to_string(&mark).unwrap());
    fs::write(own.path.join("data.dat"), "raw\n").unwrap();
    fs::remove_file(own.path.join("new.dat")).unwrap();
    assert_eq!(crate::worktree::is_clean(&own.path), Ok(true));
    assert_eq!(crate::worktree::remove(&f.main, &own.path), Ok(()));
    assert!(!own.path.exists());
    assert!(!mark.exists(), "{}", fs::read_to_string(&mark).unwrap());

    let plain = f.root.join("plain");
    let at = plain.to_str().unwrap();
    sh(&f.main, &["worktree", "add", "-q", "--detach", at, "evil"]);
    let _ = fs::remove_file(&mark);
    look(&plain);
    let ran = fs::read_to_string(&mark).unwrap();
    for program in ["post-index-change", "tools/run"] {
        assert!(ran.contains(program), "{program} works elsewhere: {ran}");
    }
}

#[test]
fn no_program_of_the_repository_runs_for_an_agents_worktree() {
    let Some(f) = fixture("true") else { return };
    let mark = f.root.join("ran");
    plant_programs(&f, &mark);
    let own = |name: &str| OwnWorktree {
        main: f.main.clone(),
        path: f.root.join(name),
        branch: format!("agents/{name}"),
        commit: f.tip("evil"),
    };
    let (made, commit) = (own("made"), f.tip("evil"));
    let _ = fs::remove_file(&mark);
    assert_eq!(made.make(), Ok(()));
    assert_eq!(
        fs::read_to_string(made.path.join("data.dat")).unwrap(),
        "raw\n"
    );
    assert_eq!(made.is_untouched(), Ok(true));
    fs::write(made.path.join("data.dat"), "other\n").unwrap();
    assert_eq!(made.is_untouched(), Ok(false));
    fs::write(made.path.join("new"), "").unwrap();
    assert!(made.make().is_err(), "its place is taken");
    assert!(made.path.join("new").exists(), "what was there stays");
    assert!(!mark.exists(), "{}", fs::read_to_string(&mark).unwrap());

    let listed = sh(&f.main, &["worktree", "list", "--porcelain"]);
    assert!(listed.contains("branch refs/heads/agents/made"), "{listed}");
    assert_eq!(sh(&made.path, &["rev-parse", "HEAD"]), commit);
    let _ = fs::remove_file(&mark);
    assert_eq!(made.remove(), Ok(()));
    assert!(!made.path.exists() && !mark.exists());
    assert!(!sh(&f.main, &["worktree", "list"]).contains("made"));
    assert_eq!(f.tip("agents/made"), commit);
    let broken = OwnWorktree {
        commit: "0123456789012345678901234567890123456789".into(),
        ..own("broken")
    };
    assert!(broken.make().is_err());
    assert!(!broken.path.exists());

    let plain = f.root.join("plain");
    let added = std::process::Command::new("git")
        .args(["worktree", "add", "-q", "--detach"])
        .arg(&plain)
        .arg("evil")
        .current_dir(&f.main)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status();
    assert!(added.unwrap().success());
    let ran = fs::read_to_string(&mark).unwrap();
    assert!(ran.contains("reference-transaction"), "{ran}");
    assert!(ran.contains("tools/run"), "{ran}");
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
