//! How many workers run is never limited: every spawn starts its own process, and nothing is
//! paused to make room. The idle sweep pauses a worker idle long enough (losslessly, nothing
//! revoked), and a paused worker resumes its own session on its next instruction. A worker with
//! anything under way, or a live sub-agent of its own, is never paused.
use super::*;
use crate::chat::ChatBackend;
use agent_core::event::{Envelope, Event, Question, QuestionSource};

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

/// Marks `worker` as last active `minutes` ago.
fn idle_for(sup: &Rc<Supervisor>, worker: &WorkerId, minutes: u64) {
    let at = Instant::now()
        .checked_sub(Duration::from_secs(minutes * 60))
        .expect("a past instant");
    sup.state
        .borrow_mut()
        .workers
        .get_mut(worker)
        .expect("worker")
        .last_active = at;
}

fn live(sup: &Rc<Supervisor>, worker: &WorkerId) -> bool {
    !sup.state.borrow().workers[worker].generations.is_empty()
}

fn question(request: &str) -> Envelope {
    Envelope::new(Event::QuestionRequested {
        questions: vec![Question {
            id: "q".into(),
            header: "h".into(),
            question: "Which?".into(),
            options: Vec::new(),
            multi_select: false,
        }],
        source: QuestionSource::Agent,
    })
    .request(request)
}

/// A worker with anything under way (a question to the user, a dispatch, a launch being
/// prepared, a run) is never paused by the idle sweep, however long it has been quiet; an idle
/// one beside them is.
#[test]
fn the_idle_sweep_never_pauses_a_busy_worker() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let workers = idle_table(&sup, &root, "busy", 5).await;
        let scope = sup.scope(&workers[0]).expect("scope");
        sup.on_child_envelope(&workers[0], scope, question("q1"), (1, None), false, None);
        {
            let mut state = sup.state.borrow_mut();
            state.workers.get_mut(&workers[1]).unwrap().dispatching = true;
            state.workers.get_mut(&workers[2]).unwrap().preparing = true;
            state.workers.get_mut(&workers[3]).unwrap().run =
                Some(agent_core::delegation::RunId::parse("r_capacityRun1").unwrap());
        }
        assert_eq!(sup.stop_idle_children(15), 1);
        pump_until(|| !live(&sup, &workers[4])).await;
        for w in &workers[..4] {
            assert!(live(&sup, w), "{w} was paused while busy");
        }
        {
            let mut state = sup.state.borrow_mut();
            state.workers.get_mut(&workers[1]).unwrap().dispatching = false;
            state.workers.get_mut(&workers[2]).unwrap().preparing = false;
            state.workers.get_mut(&workers[3]).unwrap().run = None;
        }
        stop(&sup).await;
    });
}

#[test]
fn the_idle_sweep_pauses_a_worker_idle_past_the_threshold_and_never_at_zero() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let long = idle_worker(&sup, &root, "idle-long").await;
        let short = idle_worker(&sup, &root, "idle-short").await;
        idle_for(&sup, &long, 20);
        idle_for(&sup, &short, 5);
        let epoch = sup.epoch(&root).unwrap();

        assert_eq!(sup.stop_idle_children(0), 0, "0 is never");
        assert!(live(&sup, &long) && live(&sup, &short));

        assert_eq!(sup.stop_idle_children(15), 1);
        pump_until(|| !live(&sup, &long)).await;
        assert!(live(&sup, &short), "idle under the threshold: kept");
        assert_eq!(sup.epoch(&root).unwrap(), epoch, "nothing was revoked");
        {
            let state = sup.state.borrow();
            assert!(state.token_current(&state.workers[&short]));
            assert_eq!(state.workers[&long].row.state, "completed");
        }
        assert_eq!(
            sup.stop_idle_children(15),
            0,
            "a paused worker has nothing to stop"
        );
        stop(&sup).await;
    });
}

#[test]
fn a_worker_with_a_live_sub_agent_is_never_paused() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let middle = idle_worker(&sup, &root, "middle").await;
        let leaf = idle_worker(&sup, &middle, "leaf").await;
        idle_for(&sup, &middle, 60);
        idle_for(&sup, &leaf, 60);
        sup.state
            .borrow_mut()
            .workers
            .get_mut(&leaf)
            .unwrap()
            .dispatching = true;
        assert_eq!(sup.stop_idle_children(15), 0);
        assert!(live(&sup, &middle), "its sub-agent is at work");

        // The sub-agent idle, its process up: still a live link through the middle worker.
        sup.state
            .borrow_mut()
            .workers
            .get_mut(&leaf)
            .unwrap()
            .dispatching = false;
        idle_for(&sup, &leaf, 60);
        assert_eq!(sup.stop_idle_children(15), 1, "only the sub-agent");
        pump_until(|| !live(&sup, &leaf)).await;
        assert!(live(&sup, &middle));
        stop(&sup).await;
    });
}

/// Runs `fut` on the main context beside the test; its result lands in the cell.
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

/// `n` idle workers, least recently active in that order, each idle for over an hour.
async fn idle_table(sup: &Rc<Supervisor>, root: &WorkerId, key: &str, n: usize) -> Vec<WorkerId> {
    let mut workers = Vec::new();
    for i in 0..n {
        workers.push(idle_worker(sup, root, &format!("{key}-{i}")).await);
    }
    for (i, w) in workers.iter().enumerate() {
        idle_for(sup, w, 100 - i as u64);
    }
    workers
}

fn frames(dir: &tempfile::TempDir) -> String {
    std::fs::read_to_string(dir.path().join("frames.ndjson")).unwrap_or_default()
}

/// An instruction whose acceptance is still in flight holds its recipient: the idle sweep pauses
/// the other idle worker, never it, and the instruction is delivered, never failed.
#[test]
fn a_worker_an_instruction_is_on_its_way_to_is_never_paused() {
    in_context(async {
        let (dir, sup, root) = harness();
        let workers = idle_table(&sup, &root, "held", 2).await;
        let hold = Rc::new(std::cell::Cell::new(true));
        sup.state.borrow_mut().hold_send_accept = Some(hold.clone());
        let send = {
            let (sup, target) = (sup.clone(), workers[0].clone());
            let root = root.clone();
            run_beside(async move {
                sup.send_worker(&root, instruction(&target, "HELD_SEND", "held-send"))
                    .await
            })
        };
        pump_until(|| sup.state.borrow().delivery_holds.contains_key(&workers[0])).await;

        assert_eq!(sup.stop_idle_children(15), 1);
        pump_until(|| !live(&sup, &workers[1])).await;
        assert!(live(&sup, &workers[0]), "the recipient was not paused");

        hold.set(false);
        pump_until(|| send.borrow().is_some() && frames(&dir).contains("HELD_SEND")).await;
        assert!(send.borrow_mut().take().unwrap().is_ok());
        assert!(
            sup.state.borrow().delivery_holds.is_empty(),
            "the hold was let go"
        );
        stop(&sup).await;
    });
}

/// A recipient whose process went away while its instruction was being accepted is started
/// again and given it, never handed a write it cannot take.
#[test]
fn an_instruction_to_a_worker_paused_during_its_acceptance_resumes_it() {
    in_context(async {
        let (dir, sup, root) = harness();
        let target = idle_worker(&sup, &root, "paused-anyway").await;
        let hold = Rc::new(std::cell::Cell::new(true));
        sup.state.borrow_mut().hold_send_accept = Some(hold.clone());
        let send = {
            let (sup, target, root) = (sup.clone(), target.clone(), root.clone());
            run_beside(async move {
                sup.send_worker(&root, instruction(&target, "AFTER_PAUSE", "paused-send"))
                    .await
            })
        };
        pump_until(|| sup.state.borrow().delivery_holds.contains_key(&target)).await;
        // Paused anyway (as if the hold were not there).
        sup.state.borrow_mut().delivery_holds.clear();
        let session = sup.state.borrow().workers[&target].session().unwrap();
        assert!(session.suspend_child_if_idle());
        pump_until(|| !live(&sup, &target)).await;

        hold.set(false);
        pump_until(|| send.borrow().is_some() && frames(&dir).contains("AFTER_PAUSE")).await;
        assert!(send.borrow_mut().take().unwrap().is_ok());
        assert!(live(&sup, &target), "resumed for it");
        stop(&sup).await;
    });
}

/// The setting turned off while a worker's next launch is being prepared: the launch, the
/// adapter and the startup check are all taken from one snapshot as its process starts, so it
/// starts asking for every command and takes its instruction, rather than be read back for a
/// sandbox it was never given and fail. Its first launch is sandboxed although the arguments
/// the profile resolves to are not on the allowlist: only the profile's own arguments (none
/// here) are judged, never what the app adds, such as a model server's overlay.
#[test]
fn the_setting_turned_off_while_a_launch_is_prepared_starts_the_worker_asking() {
    use agent_core::delegation::sandbox::SandboxedCommands;
    in_context(async {
        TEST_SANDBOX.with(|s| s.set(true));
        let (dir, sup, root) = harness();
        agent_kit::test_support::init_repo_at(dir.path(), &[("README.md", b"x\n")]);
        sup.state.borrow_mut().workers.get_mut(&root).unwrap().mode = Mode::AcceptEdits;
        let mut request = spawn_request("held-sandbox");
        request.task_mode = TaskMode::AcceptEdits;
        request.workspace = WorkspaceRequest::IsolatedWorktree { base: None };
        let worker = spawned(&sup.spawn_worker(&root, request).await.expect("spawn"));
        pump_until(|| {
            let state = sup.state.borrow();
            let w = &state.workers[&worker];
            assert_ne!(w.row.state, "failed", "{:?}", w.row.delegation_reason);
            w.row.state == "completed" && w.run.is_none() && !w.generations.is_empty()
        })
        .await;
        let launches = || {
            std::fs::read_to_string(dir.path().join("launches.ndjson"))
                .unwrap_or_default()
                .lines()
                .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()["sandbox"] == true)
                .collect::<Vec<_>>()
        };
        // Eligible at spawn: started with its sandbox, which it reported on.
        assert_eq!(
            sup.state.borrow().child_specs[&worker].sandboxed,
            Some(SandboxedCommands { network: false })
        );
        assert_eq!(launches(), vec![true]);
        idle_for(&sup, &worker, 1000);
        assert_eq!(sup.stop_idle_children(500), 1);
        pump_until(|| !live(&sup, &worker)).await;
        let hold = Rc::new(std::cell::Cell::new(true));
        sup.state.borrow_mut().hold_launch = Some(hold.clone());
        sup.send_worker(&root, instruction(&worker, "AFTER_HELD_OFF", "held-off"))
            .await
            .expect("send");
        // At the launch barrier, past its last check before it: still sandboxed.
        glib::timeout_future(Duration::from_millis(50)).await;
        assert!(!live(&sup, &worker));
        assert!(sup.state.borrow().child_specs[&worker].sandboxed.is_some());
        // Turned off (the switch's callback with it) while the launch is held.
        TEST_SANDBOX.with(|s| s.set(false));
        crate::delegation::withdraw_worker_sandboxes();
        hold.set(false);
        pump_until(|| frames(&dir).contains("AFTER_HELD_OFF")).await;
        // Started without its sandbox, read back so, and recorded so.
        assert_eq!(launches(), vec![true, false]);
        assert_eq!(sup.state.borrow().child_specs[&worker].sandboxed, None);
        assert_ne!(sup.state.borrow().workers[&worker].row.state, "failed");
        stop(&sup).await;
    });
}

/// The environment a Claude worker's process gets is judged where its session fixes it: a
/// plugin folder its profile's environment names by the time its launch is built starts it
/// asking for every command (the launch's final snapshot drops the sandbox it was prepared
/// with), and one named before it is spawned makes it ineligible from the start.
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
        // Eligible at spawn; the plugin folder appears while its launch is prepared.
        let hold = Rc::new(std::cell::Cell::new(true));
        sup.state.borrow_mut().hold_launch = Some(hold.clone());
        let out = {
            let (sup, root, request) = (sup.clone(), root.clone(), request("env-at-launch"));
            run_beside(async move { sup.spawn_worker(&root, request).await })
        };
        // At the launch barrier, past its last check before it: still sandboxed.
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
        // Named before the spawn: never eligible.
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

/// A worker idle since its run ended is as recent as that end, however quiet the run was.
#[test]
fn a_run_ending_makes_its_worker_recently_active() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let mut quiet = spawn_request("quiet-run");
        quiet.task = "hold".into();
        let long = spawned(&sup.spawn_worker(&root, quiet).await.unwrap());
        pump_until(|| sup.state.borrow().workers[&long].row.state == "running").await;
        let other = idle_worker(&sup, &root, "finished-meanwhile").await;
        // The run stays quiet a while after the other worker finished.
        glib::timeout_future(Duration::from_millis(50)).await;
        let ended_at = Instant::now();
        let scope = sup.scope(&long).expect("scope");
        sup.on_child_envelope(
            &long,
            scope,
            Envelope::turn_completed(agent_core::event::TurnState::Completed, None),
            (1, None),
            false,
            None,
        );
        let (long_at, other_at) = {
            let state = sup.state.borrow();
            (
                state.workers[&long].last_active,
                state.workers[&other].last_active,
            )
        };
        assert!(long_at >= ended_at, "stamped by its run's end");
        assert!(long_at > other_at);
        let order: Vec<WorkerId> = sup.idle_children().into_iter().map(|(id, _)| id).collect();
        assert_eq!(
            order,
            vec![other.clone(), long.clone()],
            "least recently active first"
        );
        stop(&sup).await;
    });
}

/// A worker whose overdue steer still waits for a late answer is never paused: only its
/// process can give that answer. Once the steer is settled it can be.
#[test]
fn a_worker_awaiting_a_late_steer_answer_is_never_paused() {
    in_context(async {
        let (_dir, sup, root) = harness();
        let workers = idle_table(&sup, &root, "late-steer", 2).await;
        let awaiting = workers[0].clone();
        // An overdue steer kept for its late answer (`arm_steer_settle`), its run since ended.
        let entry = crate::delegation::deferred::Delivery {
            worker: awaiting.clone(),
            input: crate::delegation::seam::DelegatedInput {
                operation: OperationId::from_suffix("latesteerop").unwrap(),
                epoch: sup.epoch(&root).unwrap(),
                source: crate::delegation::seam::InputSource::Task,
                from: root.clone(),
                from_label: "root".into(),
                text: "steer".into(),
                plan: agent_core::delegation::mailbox::DeliveryPlan::StartTurn,
                tag: "late-tag".into(),
            },
            policy: agent_core::delegation::wire::Delivery::Auto,
            reserved: true,
        };
        sup.state
            .borrow_mut()
            .late_steers
            .push_back(("late-tag".into(), entry));
        assert!(sup.state.borrow().workers[&awaiting].run.is_none());
        assert!(!sup.child_suspendable(&awaiting));

        assert_eq!(sup.stop_idle_children(15), 1);
        pump_until(|| !live(&sup, &workers[1])).await;
        assert!(live(&sup, &awaiting), "its steer's answer can still come");

        sup.state.borrow_mut().late_steers.clear();
        assert!(
            sup.child_suspendable(&awaiting),
            "settled: it may be paused now"
        );
        stop(&sup).await;
    });
}

/// A paused worker's instruction resumes it while a sibling's revocation is still being
/// committed as the launch is prepared. Neither end was covered: the launch waits the
/// revocation out and the instruction is delivered.
#[test]
fn a_resume_waits_out_a_siblings_revocation_instead_of_failing() {
    in_context(async {
        let (dir, sup, root) = harness();
        let target = idle_worker(&sup, &root, "sibling-close").await;
        idle_for(&sup, &target, 1000);
        assert_eq!(sup.stop_idle_children(500), 1);
        pump_until(|| !live(&sup, &target)).await;
        let hold = Rc::new(std::cell::Cell::new(true));
        sup.state.borrow_mut().hold_launch = Some(hold.clone());
        sup.send_worker(
            &root,
            instruction(&target, "AFTER_SIBLING", "after-sibling"),
        )
        .await
        .expect("send");
        // The launch about to be prepared.
        pump_until(|| {
            sup.state
                .borrow()
                .launch_slots
                .values()
                .any(|w| w.as_ref() == Some(&target))
        })
        .await;
        // Past its slot and settled epoch, it now waits at the launch barrier.
        glib::timeout_future(Duration::from_millis(30)).await;
        // A sibling's close is latched and not yet committed as the launch is prepared.
        sup.state
            .borrow_mut()
            .roots
            .get_mut(&root)
            .unwrap()
            .revoking = true;
        hold.set(false);
        glib::timeout_future(Duration::from_millis(100)).await;
        assert!(
            !live(&sup, &target),
            "it waits while the revocation is committed"
        );
        // Committed, covering neither the root nor the target.
        sup.state
            .borrow_mut()
            .roots
            .get_mut(&root)
            .unwrap()
            .revoking = false;
        pump_until(|| live(&sup, &target) && frames(&dir).contains("AFTER_SIBLING")).await;
        stop(&sup).await;
    });
}

/// More workers than any earlier cap all start, each with its own process, and none is paused
/// to make room for another; a chain of them goes deeper than any earlier cap too.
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

/// A Claude plan worker keeps its read-only sandboxed commands only while the machine's managed
/// settings leave that sandbox alone: read at spawn and again before every process. One that
/// could loosen it rules the worker out (its commands are refused) from the start, and narrows
/// a worker spawned earlier from its next process.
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
        // Harmless managed settings: eligible.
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
        // A drop-in that turns the filesystem rules off: a new plan worker is ruled out.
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
        // The earlier worker's next process: narrowed by the same verdict.
        let mut spec = sup.state.borrow().child_specs[&first].clone();
        sup.narrow_sandbox(&mut spec);
        assert_eq!(spec.sandboxed, None);
        // An unparseable document rules it out too.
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
