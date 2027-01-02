use super::*;
use agent_core::event::{Decision, Envelope, Event, ResponseCapability};
use agent_kit::merge_queue::{join, Ask, Reply, Resolver, RunEnd, Runner, Sandbox};
use agent_kit::store::{MergeEntry, MergeQueueSettings, MergeState};
use agent_kit::test_support::{git, git_or_skip, init_repo_at, sandbox_required};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender, TryRecvError};

const FILE_TOOLS: [&str; 6] = ["Read", "Glob", "Grep", "Edit", "Write", "NotebookEdit"];

/// A repository with a hook that would run on the host, and the commit an agent starts on.
fn project(dir: &std::path::Path) -> Ask {
    let repo = dir.join("project");
    std::fs::create_dir(&repo).unwrap();
    init_repo_at(&repo, &[("a.txt", b"<<<<<<< one\n")]);
    std::fs::create_dir(repo.join("hooks")).unwrap();
    let hook = repo.join("hooks/post-checkout");
    std::fs::write(
        &hook,
        format!("#!/bin/sh\ntouch '{}'\n", dir.join("hooked").display()),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    git(&repo, &["add", "hooks"]);
    git(&repo, &["commit", "-q", "-m", "hooks"]);
    git(&repo, &["config", "core.hooksPath", "hooks"]);
    Ask {
        queue: "q".into(),
        entry: 7,
        attempt: 1,
        profile: "fixture".into(),
        start: git(&repo, &["rev-parse", "HEAD"]).trim().to_owned(),
        repo,
        collecting: "sprint".into(),
        branch: "feat/one".into(),
        task: "make one of two".into(),
    }
}

fn worker_of(sup: &Rc<Supervisor>) -> Option<WorkerId> {
    let state = sup.state.borrow();
    let mut children = state.child_specs.keys();
    children.next().cloned()
}

/// Returns the tools each scripted agent started in `dir` said it had.
fn tools_told(dir: &Path) -> Vec<Value> {
    let frames = std::fs::read_to_string(dir.join("frames.ndjson")).unwrap();
    let frames = frames
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["frame"].take());
    frames
        .filter(|frame| frame["subtype"] == "init")
        .map(|mut frame| frame["tools"].take())
        .collect()
}

/// What the queue's thread asks of the thread the sub-agents run on.
enum Asked {
    Work(Box<Ask>, Sender<Result<Reply, String>>),
    Read(PathBuf),
}

/// A resolver that hands what it is asked to another thread.
struct HandsOver(Sender<Asked>);

impl Resolver for HandsOver {
    fn ask(&self, ask: &Ask, _cancel: &AtomicBool) -> Result<Reply, String> {
        let (told, answer) = channel();
        self.0
            .send(Asked::Work(Box::new(ask.clone()), told))
            .unwrap();
        answer.recv().map_err(|e| e.to_string())?
    }

    fn done(&self, worktree: &Path) {
        self.0.send(Asked::Read(worktree.to_path_buf())).unwrap();
    }
}

fn tests_of(names: &[&str]) -> String {
    let test = |name: &&str| format!("\n#[test]\nfn {name}() {{\n    check_{name}();\n}}\n");
    names.iter().map(test).collect()
}

#[test]
fn only_an_agent_whose_every_call_is_judged_is_offered_for_a_merge() {
    for (command, offered) in [
        ("claude", true),
        ("agy", false),
        ("codex", false),
        ("agent-terminal-local", false),
    ] {
        let profile = Profile {
            command: command.into(),
            available_for_delegation: true,
            ..Default::default()
        };
        assert!(crate::config::profile_driver(&profile).is_some());
        let can = crate::delegation::can_resolve(&profile);
        assert_eq!(can, offered, "{command}");
    }
}

#[test]
fn a_chosen_agent_that_is_no_longer_offered_is_not_started() {
    if !git_or_skip() {
        return;
    }
    in_context(async {
        let (dir, sup, _) = harness_with("agy");
        let ask = project(dir.path());
        let reply = sup.resolve_merge(&ask, &AtomicBool::new(false)).await;
        let Ok(Reply::NotStarted(why)) = reply else {
            panic!("{reply:?}");
        };
        assert!(why.contains("the same as Off"), "{why}");
        assert!(worker_of(&sup).is_none());
        stop(&sup).await;
    });
}

#[test]
fn a_conflict_goes_to_an_agent_and_its_second_answer_is_proven_and_merged() {
    if !git_or_skip() {
        return;
    }
    let Ok(sandbox) = Sandbox::find() else {
        let must = crate::testutil::in_ci() || sandbox_required();
        assert!(!must, "bubblewrap is not installed");
        return;
    };
    in_context(async {
        let (dir, sup, _) = harness();
        let root = dir.path().canonicalize().unwrap();
        let repo = root.join("project");
        std::fs::create_dir(&repo).unwrap();
        let file = |number: u8, tests: &[&str]| {
            format!("fn n() -> u8 {{ {number} }}\n{}", tests_of(tests))
        };
        init_repo_at(&repo, &[("lib.rs", file(1, &["base"]).as_bytes())]);
        git(&repo, &["branch", "sprint"]);
        for (branch, number) in [("one", 2), ("two", 3)] {
            git(&repo, &["checkout", "-q", "-b", branch, "main"]);
            std::fs::write(repo.join("lib.rs"), file(number, &["base", branch])).unwrap();
            git(&repo, &["commit", "-q", "-a", "-m", branch]);
        }
        git(&repo, &["checkout", "-q", "main"]);

        let db = root.join("queue.db");
        let store = Store::open(&db).unwrap();
        let id = store
            .save_merge_queue(&MergeQueueSettings {
                repo: repo.clone(),
                collecting: "sprint".into(),
                test_command: "grep -q 'fn base' lib.rs && ! grep -q '<<<<' lib.rs".into(),
                timeout_secs: 60,
                readable: Vec::new(),
                resolver: Some("fixture".into()),
            })
            .unwrap();
        let queue = store.merge_queue(&id).unwrap().unwrap();
        for branch in ["one", "two"] {
            join(&store, &queue, branch).unwrap();
        }
        let (asks, asked) = channel();
        let scratch = root.join("scratch");
        let run = std::thread::spawn(move || {
            Runner {
                store: &Store::open(&db).unwrap(),
                scratch_root: &scratch,
                sandbox,
                cancel: &AtomicBool::new(false),
                on_step: &|_, _| {},
                resolver: Some(&HandsOver(asks)),
            }
            .run(&id)
        });
        let answers = [file(4, &["base", "one"]), file(4, &["base", "one", "two"])];
        let mut worktrees = Vec::new();
        loop {
            match asked.try_recv() {
                Ok(Asked::Work(ask, told)) => {
                    let answer = &answers[ask.attempt as usize - 1];
                    let edits = serde_json::json!({ "lib.rs": answer }).to_string();
                    std::fs::write(dir.path().join("task-edits"), edits).unwrap();
                    let reply = sup.resolve_merge(&ask, &AtomicBool::new(false)).await;
                    told.send(reply).unwrap();
                }
                Ok(Asked::Read(worktree)) => {
                    sup.merge_worktree_read(&worktree);
                    worktrees.push(worktree);
                }
                Err(TryRecvError::Empty) => {
                    glib::timeout_future(Duration::from_millis(20)).await;
                }
                Err(TryRecvError::Disconnected) => break,
            }
        }
        let ended = run.join().unwrap();
        if let Err(why) = &ended {
            if why.contains("The sandbox for the tests does not start here") {
                assert!(!sandbox_required(), "{why}");
                eprintln!("SKIPPED: {why}");
                return stop(&sup).await;
            }
        }
        assert_eq!(ended, Ok(RunEnd::Empty));
        let entries: Vec<MergeEntry> = store.merge_entries(&queue.id).unwrap();
        let states: Vec<MergeState> = entries.iter().map(|e| e.state).collect();
        assert_eq!(states, [MergeState::Merged; 2], "{entries:?}");
        assert_eq!(entries[1].resolution.tries, 2);
        assert_eq!(entries[1].resolution.answer, entries[1].merge_commit);
        assert_eq!(worktrees.len(), 2);
        let merged = git(&repo, &["show", "sprint:lib.rs"]);
        assert_eq!(merged.trim(), answers[1].trim());
        let parents = git(&repo, &["rev-parse", "sprint^2", "two"]);
        let parents: Vec<&str> = parents.lines().collect();
        assert_eq!(parents[0], parents[1]);
        assert!(tools_told(dir.path())
            .iter()
            .all(|tools| *tools == serde_json::json!(FILE_TOOLS)));
        stop(&sup).await;
    });
}

#[test]
fn a_merges_agent_has_only_file_tools_also_after_a_restart_and_starts_no_other() {
    if !git_or_skip() {
        return;
    }
    TEST_SANDBOX.with(|s| s.set(true));
    in_context(async {
        let (dir, sup, _) = harness();
        let ask = project(dir.path());
        let reply = sup.resolve_merge(&ask, &AtomicBool::new(false)).await;
        assert!(matches!(reply, Ok(Reply::Worked(_))), "{reply:?}");
        let worker = worker_of(&sup).unwrap();
        let told = tools_told(dir.path());
        assert!(!told.is_empty());
        for tools in told {
            assert_eq!(tools, serde_json::json!(FILE_TOOLS));
        }
        let refused = sup.spawn_worker(&worker, spawn_request("another")).await;
        let refused = refused.unwrap_err();
        assert_eq!(refused.code, ErrorCode::AuthorityDenied);
        assert!(refused.message.contains("starts no other"), "{refused:?}");

        let (root, session) = {
            let state = sup.state.borrow();
            let w = &state.workers[&worker];
            (w.root.clone(), w.session().unwrap())
        };
        session.shutdown(true);
        pump_until(|| sup.state.borrow().workers[&worker].generations.is_empty()).await;
        drop(session);
        let thread = {
            let mut state = sup.state.borrow_mut();
            state.child_specs.remove(&worker);
            state.workers.remove(&worker);
            state.workers.remove(&root);
            state.roots.remove(&root).unwrap().row.root_thread_id
        };
        let profile = (sup.services.profiles)().remove(0);
        let hooks = sup.prepare_root(&thread, &profile, Driver::Claude).await;
        assert!(hooks.is_some());
        {
            let state = sup.state.borrow();
            let spec = &state.child_specs[&worker];
            assert!(spec.for_merge && spec.sandboxed.is_none());
            assert!(spec.capabilities.is_some());
        }
        let before = tools_told(dir.path()).len();
        connect(&sup, &root, ConnId(41)).await;
        {
            let mut state = sup.state.borrow_mut();
            state.workers.get_mut(&root).unwrap().mode = Mode::AcceptEdits;
        }
        let more = instruction(&worker, "go on", "more");
        tool(&sup, ConnId(41), 1, ToolRequest::Send(more)).await;
        pump_until(|| tools_told(dir.path()).len() > before + 1).await;
        for tools in tools_told(dir.path()) {
            assert_eq!(tools, serde_json::json!(FILE_TOOLS));
        }
        stop(&sup).await;
    });
    TEST_SANDBOX.with(|s| s.set(false));
}

#[test]
fn a_merges_agent_edits_its_own_worktree_and_may_do_nothing_else() {
    if !git_or_skip() {
        return;
    }
    in_context(async {
        let (dir, sup, _) = harness();
        let ask = project(dir.path());
        std::fs::write(dir.path().join("task-edits"), r#"{"a.txt": "both\n"}"#).unwrap();
        let reply = sup.resolve_merge(&ask, &AtomicBool::new(false)).await;
        let Ok(Reply::Worked(worktree)) = reply else {
            panic!("{reply:?}");
        };
        assert_eq!(
            std::fs::read_to_string(worktree.join("a.txt")).unwrap(),
            "both\n"
        );
        assert_eq!(git(&worktree, &["status", "--porcelain"]).trim(), "M a.txt");
        assert!(!dir.path().join("hooked").exists(), "a hook ran");
        let worker = worker_of(&sup).unwrap();
        {
            let state = sup.state.borrow();
            let spec = &state.child_specs[&worker];
            assert_eq!(spec.mode, TaskMode::AcceptEdits);
            assert_eq!(
                spec.capabilities.as_deref(),
                Some(&[agent_core::delegation::authority::Capability::Edit][..])
            );
            assert_ne!(spec.cwd, ask.repo);
            let root = &state.roots[&spec.root].row.root_thread_id;
            let thread = sup.services.handle.reader().thread_summary(root).unwrap();
            let title = thread.unwrap().title;
            assert_eq!(title, "Merge queue: feat/one into sprint");
        }
        sup.merge_worktree_read(&worktree);
        pump_until(|| {
            let stored = sup.services.handle.reader();
            let row = stored.delegation_worker(worker.as_str()).unwrap().unwrap();
            row.state == "closed"
        })
        .await;
        assert!(worktree.join("a.txt").exists(), "changed work is kept");
        stop(&sup).await;
    });
}

#[test]
fn a_merges_agent_that_asks_hangs_or_is_cancelled_is_stopped() {
    if !git_or_skip() {
        return;
    }
    in_context(async {
        let (dir, sup, _) = harness();
        let mut ask = project(dir.path());
        ask.task = "hold".into();
        let waiting = sup.clone();
        glib::spawn_future_local(async move {
            let running = || {
                worker_of(&waiting).filter(|id| {
                    let state = waiting.state.borrow();
                    let run = state.workers.get(id).and_then(|w| w.opened_run.clone());
                    run.is_some()
                })
            };
            while running().is_none() {
                glib::timeout_future(Duration::from_millis(10)).await;
            }
            let worker = running().unwrap();
            let asked = Envelope::new(Event::ApprovalRequested {
                tool: "Bash".into(),
                title: None,
                input: Value::Null,
                reason: None,
                options: vec![Decision::Allow, Decision::Deny],
                response: ResponseCapability::Live,
                remembers: None,
            })
            .request("r1");
            let scope = waiting.scope(&worker).unwrap();
            waiting.on_child_envelope(&worker, scope, asked, 1, false);
        });
        let reply = sup.resolve_merge(&ask, &AtomicBool::new(false)).await;
        let Ok(Reply::GaveUp(why)) = reply else {
            panic!("{reply:?}");
        };
        assert!(why.contains("only you can answer"), "{why}");

        let late = sup
            .resolve_merge_within(&ask, &AtomicBool::new(false), Duration::from_secs(1))
            .await;
        let Ok(Reply::GaveUp(why)) = late else {
            panic!("{late:?}");
        };
        assert!(why.contains("not done after"), "{why}");

        let cancel = Rc::new(AtomicBool::new(false));
        let stops = cancel.clone();
        glib::spawn_future_local(async move {
            glib::timeout_future(Duration::from_millis(600)).await;
            stops.store(true, Ordering::Relaxed);
        });
        assert_eq!(sup.resolve_merge(&ask, &cancel).await, Ok(Reply::Cancelled));
        pump_until(|| sup.state.borrow().child_specs.is_empty()).await;
        stop(&sup).await;
    });
}

#[test]
fn a_merges_agent_that_fails_or_is_not_offered_says_why_and_a_closing_app_is_no_answer() {
    if !git_or_skip() {
        return;
    }
    in_context(async {
        let (dir, sup, _) = harness();
        let mut ask = project(dir.path());
        ask.task = "[fail: out of quota]".into();
        let reply = sup.resolve_merge(&ask, &AtomicBool::new(false)).await;
        let Ok(Reply::GaveUp(why)) = reply else {
            panic!("{reply:?}");
        };
        assert!(why.contains("ended without an answer"), "{why}");

        std::fs::write(dir.path().join("opted-out"), "").unwrap();
        let reply = sup.resolve_merge(&ask, &AtomicBool::new(false)).await;
        let Ok(Reply::NotStarted(why)) = reply else {
            panic!("{reply:?}");
        };
        assert!(why.contains("can no longer be used"), "{why}");
        std::fs::remove_file(dir.path().join("opted-out")).unwrap();

        for (attempt, other_tool) in [(3, "bad-init"), (4, "bridge-tool")] {
            std::fs::write(dir.path().join(other_tool), "").unwrap();
            ask.attempt = attempt;
            let reply = sup.resolve_merge(&ask, &AtomicBool::new(false)).await;
            let Ok(Reply::NotStarted(why)) = reply else {
                panic!("{other_tool}: {reply:?}");
            };
            assert!(why.contains("could not be started"), "{why}");
            std::fs::remove_file(dir.path().join(other_tool)).unwrap();
        }

        let closing = sup.clone();
        ask.task = "hold".into();
        glib::spawn_future_local(async move {
            glib::timeout_future(Duration::from_millis(600)).await;
            closing.shutdown();
        });
        let reply = sup.resolve_merge(&ask, &AtomicBool::new(false)).await;
        assert!(reply.is_err(), "{reply:?}");
        stop(&sup).await;
    });
}
