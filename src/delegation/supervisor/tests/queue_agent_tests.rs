use super::*;
use agent_core::event::{Decision, Envelope, Event, ResponseCapability};
use agent_kit::merge_queue::{Ask, Reply};
use agent_kit::test_support::{git, git_or_skip, init_repo_at};
use std::sync::atomic::{AtomicBool, Ordering};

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
        let Ok(Reply::GaveUp(why)) = reply else {
            panic!("{reply:?}");
        };
        assert!(why.contains("not available for delegation"), "{why}");
        std::fs::remove_file(dir.path().join("opted-out")).unwrap();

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
