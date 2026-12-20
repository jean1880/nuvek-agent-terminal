use super::*;
use crate::chat::ChatBackend;

/// A worker whose task has completed, its process up and idle, spawned by `caller`.
async fn idle_worker(sup: &Rc<Supervisor>, caller: &WorkerId, key: &str) -> WorkerId {
    let receipt = sup
        .spawn_worker(caller, spawn_request(key))
        .await
        .expect("spawn");
    let worker = spawned(&receipt);
    pump_until(|| {
        let state = sup.state.borrow();
        let w = &state.workers[&worker];
        assert_ne!(w.row.state, "failed", "{:?}", w.row.delegation_reason);
        w.row.state == "completed"
            && w.run.is_none()
            && w.pending.is_none()
            && !w.dispatching
            && !w.generations.is_empty()
            && w.session().is_some_and(|s| !s.status().running_turn)
    })
    .await;
    worker
}

fn live(sup: &Rc<Supervisor>, worker: &WorkerId) -> bool {
    !sup.state.borrow().workers[worker].generations.is_empty()
}

/// Runs `fut` on the main context beside the test.
fn run_beside<T: 'static>(
    fut: impl std::future::Future<Output = T> + 'static,
) -> Rc<RefCell<Option<T>>> {
    let out: Rc<RefCell<Option<T>>> = Rc::default();
    let slot = out.clone();
    glib::spawn_future_local(async move {
        let value = fut.await;
        *slot.borrow_mut() = Some(value);
    });
    out
}

/// Spawns `n` idle workers under `root`.
async fn idle_table(sup: &Rc<Supervisor>, root: &WorkerId, key: &str, n: usize) -> Vec<WorkerId> {
    let mut workers = Vec::new();
    for i in 0..n {
        workers.push(idle_worker(sup, root, &format!("{key}-{i}")).await);
    }
    workers
}

fn frames(dir: &tempfile::TempDir) -> String {
    std::fs::read_to_string(dir.path().join("frames.ndjson")).unwrap_or_default()
}

/// Checks that turning the setting off during launch preparation makes the worker ask.
#[test]
fn the_setting_turned_off_while_a_launch_is_prepared_starts_the_worker_asking() {
    in_context(async {
        TEST_SANDBOX.with(|s| s.set(true));
        let (dir, sup, root) = harness();
        agent_kit::test_support::init_repo_at(dir.path(), &[("README.md", b"x\n")]);
        sup.state.borrow_mut().workers.get_mut(&root).unwrap().mode = Mode::AcceptEdits;
        let mut request = spawn_request("held-sandbox");
        request.task_mode = TaskMode::AcceptEdits;
        request.workspace = WorkspaceRequest::IsolatedWorktree { base: None };
        let launches = || {
            std::fs::read_to_string(dir.path().join("launches.ndjson"))
                .unwrap_or_default()
                .lines()
                .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()["sandbox"] == true)
                .collect::<Vec<_>>()
        };
        let hold = Rc::new(std::cell::Cell::new(true));
        sup.state.borrow_mut().hold_launch = Some(hold.clone());
        let out = {
            let (sup, root) = (sup.clone(), root.clone());
            run_beside(async move { sup.spawn_worker(&root, request).await })
        };
        pump_until(|| !sup.state.borrow().child_specs.is_empty()).await;
        glib::timeout_future(Duration::from_millis(50)).await;
        assert!(sup
            .state
            .borrow()
            .child_specs
            .values()
            .all(|spec| spec.sandboxed.is_some()));
        assert!(launches().is_empty());
        TEST_SANDBOX.with(|s| s.set(false));
        crate::delegation::withdraw_worker_sandboxes();
        hold.set(false);
        pump_until(|| out.borrow().is_some()).await;
        let worker = spawned(out.borrow().as_ref().unwrap().as_ref().expect("spawn"));
        pump_until(|| {
            let state = sup.state.borrow();
            let w = &state.workers[&worker];
            assert_ne!(w.row.state, "failed", "{:?}", w.row.delegation_reason);
            w.row.state == "completed" && w.run.is_none() && !w.generations.is_empty()
        })
        .await;
        assert_eq!(launches(), vec![false]);
        assert_eq!(sup.state.borrow().child_specs[&worker].sandboxed, None);
        stop(&sup).await;
    });
}

/// Checks that a plugin folder in a worker's environment makes it ask for every command.
#[test]
fn a_plugin_folder_in_the_workers_environment_starts_it_asking() {
    in_context(async {
        TEST_SANDBOX.with(|s| s.set(true));
        let (dir, sup, root) = harness();
        agent_kit::test_support::init_repo_at(dir.path(), &[("README.md", b"x\n")]);
        sup.state.borrow_mut().workers.get_mut(&root).unwrap().mode = Mode::AcceptEdits;
        let request = |key: &str| {
            let mut request = spawn_request(key);
            request.task_mode = TaskMode::AcceptEdits;
            request.workspace = WorkspaceRequest::IsolatedWorktree { base: None };
            request
        };
        let launches = || {
            std::fs::read_to_string(dir.path().join("launches.ndjson"))
                .unwrap_or_default()
                .lines()
                .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()["sandbox"] == true)
                .collect::<Vec<_>>()
        };
        let finished = |worker: &WorkerId| {
            let state = sup.state.borrow();
            let w = &state.workers[worker];
            assert_ne!(w.row.state, "failed", "{:?}", w.row.delegation_reason);
            w.row.state == "completed" && w.run.is_none() && !w.generations.is_empty()
        };
        let hold = Rc::new(std::cell::Cell::new(true));
        sup.state.borrow_mut().hold_launch = Some(hold.clone());
        let out = {
            let (sup, root, request) = (sup.clone(), root.clone(), request("env-at-launch"));
            run_beside(async move { sup.spawn_worker(&root, request).await })
        };
        pump_until(|| !sup.state.borrow().child_specs.is_empty()).await;
        glib::timeout_future(Duration::from_millis(50)).await;
        assert!(sup
            .state
            .borrow()
            .child_specs
            .values()
            .all(|spec| spec.sandboxed.is_some()));
        std::fs::write(dir.path().join("plugin-dirs"), b"").unwrap();
        hold.set(false);
        pump_until(|| out.borrow().is_some()).await;
        let worker = spawned(out.borrow().as_ref().unwrap().as_ref().expect("spawn"));
        pump_until(|| finished(&worker)).await;
        assert_eq!(launches(), vec![false]);
        assert_eq!(sup.state.borrow().child_specs[&worker].sandboxed, None);
        sup.state.borrow_mut().hold_launch = None;
        let later = spawned(
            &sup.spawn_worker(&root, request("env-at-spawn"))
                .await
                .expect("spawn"),
        );
        assert_eq!(sup.state.borrow().child_specs[&later].sandboxed, None);
        pump_until(|| finished(&later)).await;
        assert_eq!(launches(), vec![false, false]);
        stop(&sup).await;
    });
}

/// Checks that a launch waits out a sibling's revocation instead of failing.
#[test]
fn a_launch_waits_out_a_siblings_revocation_instead_of_failing() {
    in_context(async {
        let (dir, sup, root) = harness();
        let hold = Rc::new(std::cell::Cell::new(true));
        sup.state.borrow_mut().hold_launch = Some(hold.clone());
        let out = {
            let (sup, root) = (sup.clone(), root.clone());
            run_beside(async move {
                sup.spawn_worker(&root, spawn_request("sibling-close"))
                    .await
            })
        };
        pump_until(|| {
            sup.state
                .borrow()
                .launch_slots
                .values()
                .any(Option::is_some)
        })
        .await;
        glib::timeout_future(Duration::from_millis(30)).await;
        sup.state
            .borrow_mut()
            .roots
            .get_mut(&root)
            .unwrap()
            .revoking = true;
        hold.set(false);
        glib::timeout_future(Duration::from_millis(100)).await;
        let any_child_live = || {
            sup.state
                .borrow()
                .workers
                .values()
                .any(|w| w.row.parent_id.is_some() && !w.generations.is_empty())
        };
        assert!(
            !any_child_live(),
            "it waits while the revocation is committed"
        );
        sup.state
            .borrow_mut()
            .roots
            .get_mut(&root)
            .unwrap()
            .revoking = false;
        pump_until(|| out.borrow().is_some()).await;
        let worker = spawned(out.borrow().as_ref().unwrap().as_ref().expect("spawn"));
        pump_until(|| live(&sup, &worker) && frames(&dir).contains("do the task")).await;
        stop(&sup).await;
    });
}

/// Checks that spawns are admitted whatever their number or depth.
#[test]
fn spawns_are_admitted_whatever_their_number_or_depth() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let workers = idle_table(&sup, &root, "many", 12).await;
        for w in &workers {
            assert!(live(&sup, w), "{w} was paused for room");
        }
        assert_eq!(sup.live_processes(), 12);
        let mut parent = workers[0].clone();
        for depth in 2..=4 {
            let receipt = sup
                .spawn_worker(&parent, spawn_request(&format!("deep-{depth}")))
                .await
                .unwrap_or_else(|e| panic!("depth {depth}: {e:?}"));
            parent = spawned(&receipt);
            assert_eq!(sup.state.borrow().workers[&parent].row.depth, depth);
        }
        stop(&sup).await;
    });
}

/// Checks that managed settings that could loosen the sandbox rule out a plan worker.
#[test]
fn managed_settings_that_could_loosen_it_rule_a_claude_plan_workers_commands_out() {
    use agent_core::delegation::sandbox::SandboxedCommands;
    in_context(async {
        TEST_SANDBOX.with(|s| s.set(true));
        let managed = tempfile::tempdir().expect("tempdir");
        let file = managed.path().join("managed-settings.json");
        let dir_d = managed.path().join("managed-settings.d");
        crate::delegation::managed::TEST_PATHS
            .with(|p| *p.borrow_mut() = (file.clone(), dir_d.clone()));
        let (_dir, sup, root) = harness();
        assert_eq!(
            sup.state.borrow().workers[&root].driver,
            agent_core::adapter::Driver::Claude
        );
        std::fs::write(&file, r#"{"sandbox":{"enabled":true}}"#).unwrap();
        let first = spawned(
            &sup.spawn_worker(&root, spawn_request("managed-ok"))
                .await
                .expect("spawn"),
        );
        assert_eq!(
            sup.state.borrow().child_specs[&first].sandboxed,
            Some(SandboxedCommands { network: false })
        );
        std::fs::create_dir(&dir_d).unwrap();
        std::fs::write(
            dir_d.join("50-loose.json"),
            r#"{"sandbox":{"filesystem":{"disabled":true}}}"#,
        )
        .unwrap();
        let second = spawned(
            &sup.spawn_worker(&root, spawn_request("managed-loose"))
                .await
                .expect("spawn"),
        );
        assert_eq!(sup.state.borrow().child_specs[&second].sandboxed, None);
        let mut spec = sup.state.borrow().child_specs[&first].clone();
        sup.narrow_sandbox(&mut spec);
        assert_eq!(spec.sandboxed, None);
        std::fs::write(dir_d.join("50-loose.json"), "{").unwrap();
        let third = spawned(
            &sup.spawn_worker(&root, spawn_request("managed-broken"))
                .await
                .expect("spawn"),
        );
        assert_eq!(sup.state.borrow().child_specs[&third].sandboxed, None);
        stop(&sup).await;
    });
}
