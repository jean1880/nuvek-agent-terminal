//! Hooks hold only a weak supervisor; no session/runtime ownership cycle.
use super::seam::{DelegationHooks, LaunchBinding, TurnBoundary};
use super::supervisor::{GenRt, Supervisor, TokenSlot};
use crate::agent_proc::{ExitWatch, StopPhase};
use agent_core::adapter::{Driver, Mode};
use agent_core::delegation::authority::{ceiling, RevocationEvent};
use agent_core::delegation::correlation::{attestation_arguments, InvocationKey, ObservedCalls};
use agent_core::delegation::{ProcessGeneration, WorkerId};
use agent_core::event::{Envelope, Event};
use gtk4::{gio, glib};
use serde_json::Value;
use std::rc::Weak;
use std::time::Instant;

pub(super) struct Hooks {
    pub supervisor: Weak<Supervisor>,
    pub worker: WorkerId,
}
pub(super) fn sanitise_identity(identity: &mut agent_core::delegation::identity::Identity) {
    for (value, max) in [
        (&mut identity.model, 128usize),
        (&mut identity.effort, 32usize),
    ] {
        for text in [&mut value.requested, &mut value.effective]
            .into_iter()
            .flatten()
        {
            let redacted = agent_core::redact::redact(text);
            *text = agent_core::text::truncate_bytes(&redacted, max).to_owned();
        }
    }
}
impl DelegationHooks for Hooks {
    fn before_spawn(
        &self,
        facts: super::seam::DelegationLaunchFacts,
    ) -> super::seam::LocalFuture<Result<(), String>> {
        let weak = self.supervisor.clone();
        let worker = self.worker.clone();
        Box::pin(async move {
            let sup = weak
                .upgrade()
                .ok_or_else(|| "delegation runtime stopped".to_owned())?;
            let (driver, unbound_root) = {
                let state = sup.state.borrow();
                let w = state
                    .workers
                    .get(&worker)
                    .ok_or_else(|| "delegation principal disappeared".to_owned())?;
                (w.driver, w.row.parent_id.is_none() && w.token.is_none())
            };
            if driver != Driver::Agy {
                return Ok(());
            }
            // Disabling delegation does not disable the user's ordinary root session.
            // There is no bound capability; children and opted-in roots still fail closed.
            if unbound_root && !sup.profile_available(&worker) {
                return Ok(());
            }
            let generation = facts.generation;
            // A revocation still settling (the exit of the process this start replaces) is
            // waited for, briefly, rather than failing the start: it ends on its own.
            let started = std::time::Instant::now();
            let epoch = loop {
                let changed = sup.changed(&worker);
                match sup.epoch(&worker) {
                    Ok(epoch) => break epoch,
                    Err(e)
                        if e.code == agent_core::delegation::ErrorCode::StaleEpoch
                            && started.elapsed() < std::time::Duration::from_secs(5) =>
                    {
                        let left =
                            std::time::Duration::from_secs(5).saturating_sub(started.elapsed());
                        let _ = glib::future_with_timeout(left, changed).await;
                    }
                    Err(e) => return Err(e.message),
                }
            };
            let valid = |sup: &Supervisor, epoch| {
                let state = sup.state.borrow();
                state
                    .workers
                    .get(&worker)
                    .and_then(|w| w.token.as_ref())
                    .is_some_and(|t| {
                        t.generation == generation && t.epoch == epoch && t.pid.is_none()
                    })
            };
            if !valid(&sup, epoch) {
                return Err("delegation launch authority changed".into());
            }
            if let Err(e) = sup.check_agy_launch_facts(facts).await {
                sup.set_status(&worker, "workspace_untrusted", &e.message);
                sup.fail_worker(&worker, e.clone());
                return Err(e.message);
            }
            // Re-read after the proof: a sibling's close or exit moved the epoch on and
            // re-stamped this worker's token with it; a revocation covering this worker killed
            // the token or fenced it, and the launch is refused.
            let epoch = sup
                .settled_epoch_for(&worker, epoch)
                .await
                .map_err(|_| "delegation launch authority changed".to_owned())?;
            if !valid(&sup, epoch) {
                return Err("delegation launch authority changed".into());
            }
            Ok(())
        })
    }
    fn before_root_prompt(&self) -> bool {
        let Some(sup) = self.supervisor.upgrade() else {
            return false;
        };
        let thread = {
            let state = sup.state.borrow();
            let Some(w) = state.workers.get(&self.worker) else {
                return false;
            };
            if w.row.parent_id.is_some() {
                return true;
            }
            state
                .roots
                .get(&w.root)
                .map(|r| r.row.root_thread_id.clone())
        };
        if !sup.profile_available(&self.worker) {
            return true;
        }
        thread.is_some_and(|thread| {
            sup.before_root_turn(&thread) == super::supervisor::RootTurnGate::Proceed
        })
    }
    fn suspending(&self, generation: ProcessGeneration) -> bool {
        let Some(sup) = self.supervisor.upgrade() else {
            return false;
        };
        // Only with nothing delegated live below it: a rotation must not cut work short.
        let (child, thread) = {
            let state = sup.state.borrow();
            let Some(w) = state.workers.get(&self.worker) else {
                return false;
            };
            if w.generation != generation {
                return false;
            }
            (
                w.row.parent_id.is_some(),
                state
                    .roots
                    .get(&w.root)
                    .map(|r| r.row.root_thread_id.clone()),
            )
        };
        // A child pauses only when the supervisor finds it idle too (no run, no pending input,
        // nothing put to the user, no live descendant): the same rotation as a root's, so its
        // authority and epoch stay as they are and its next instruction resumes it.
        if child {
            if !sup.child_suspendable(&self.worker) {
                return false;
            }
            sup.rotate_before_stop(&self.worker, generation);
            return true;
        }
        let Some(thread) = thread else {
            return false;
        };
        // Busy work, and also idle sub-agents whose processes are up: a rotation cuts the
        // root's live link to them.
        if sup.root_busy(&thread) || sup.root_has_live_children(&thread) {
            return false;
        }
        sup.rotate_before_stop(&self.worker, generation);
        true
    }
    fn holds_restart(&self) -> bool {
        let Some(sup) = self.supervisor.upgrade() else {
            return false;
        };
        let thread = {
            let state = sup.state.borrow();
            let Some(w) = state.workers.get(&self.worker) else {
                return false;
            };
            if w.row.parent_id.is_some() {
                return false;
            }
            state
                .roots
                .get(&w.root)
                .map(|r| r.row.root_thread_id.clone())
        };
        thread.is_some_and(|thread| sup.root_busy(&thread) || sup.root_has_live_children(&thread))
    }
    fn root_stopped(&self) {
        let Some(sup) = self.supervisor.upgrade() else {
            return;
        };
        // Roots only: a child's own card stops its own turn, not its root.
        let thread = {
            let state = sup.state.borrow();
            let Some(w) = state.workers.get(&self.worker) else {
                return;
            };
            if w.row.parent_id.is_some() {
                return;
            }
            state
                .roots
                .get(&w.root)
                .map(|r| r.row.root_thread_id.clone())
        };
        if let Some(thread) = thread {
            sup.root_stop(&thread);
        }
    }
    fn binding(&self, driver: Driver, generation: ProcessGeneration) -> Option<LaunchBinding> {
        let sup = self.supervisor.upgrade()?;
        let epoch = sup.epoch(&self.worker).ok()?;
        let mut state = sup.state.borrow_mut();
        let w = state.workers.get_mut(&self.worker)?;
        // The launch is the truth: a root started on another agent than its record names (a
        // switch that never told the supervisor) runs that agent, unbound, and is judged as it
        // from now on, never by the rules of the agent it left.
        if w.driver != driver && w.row.parent_id.is_none() {
            tracing::warn!(worker = %self.worker, recorded = ?w.driver, launched = ?driver,
                "a root launched another agent than its record; it starts unbound");
            w.driver = driver;
            w.row.driver = super::supervisor::enum_value(&driver);
            w.registration_off = true;
            w.switch_original = None;
            w.token = None;
            w.row.delegation_status = "unavailable".into();
            let stale = [
                w.staged.take().and_then(|b| b.overlay),
                w.pending_overlay.take(),
            ];
            drop(state);
            for path in stale.into_iter().flatten() {
                gio::spawn_blocking(move || super::launch::unlink_overlay(&path));
            }
            sup.notify_registry();
            return None;
        }
        if w.driver != driver
            || w.staged.as_ref()?.generation != generation
            || w.staged.as_ref()?.worker != self.worker
        {
            return None;
        }
        let prep = w.staged.take()?;
        w.token = Some(TokenSlot::new(epoch, generation, prep.token.clone(), None));
        *w.child_mcp.borrow_mut() = prep.child_mcp;
        // The watch is attached only after a successful spawn. Keep the overlay until then. One
        // still pending belongs to an earlier start that never spawned: nothing else removes it.
        let stale = std::mem::replace(&mut w.pending_overlay, prep.overlay);
        w.row.delegation_status = "available".into();
        w.observed = ObservedCalls::new(sup.salt, sup.limits.observed_calls as usize);
        w.seen_calls.clear();
        if let Some(path) = stale {
            gio::spawn_blocking(move || super::launch::unlink_overlay(&path));
        }
        let mut launch = prep.launch;
        // The one final snapshot of the worker's sandboxed commands, taken as its process is about
        // to start (the session withdraws its adapter's sandbox right after, from the same state):
        // the setting may have been turned off, Claude's sandbox found broken, or the session's
        // environment found to load plugins or settings (`build_child`), while the launch was
        // prepared. Then the launch, the startup check and the record all ask for every
        // command, rather than read back a sandbox the process was never given.
        let prepared_sandboxed = state
            .workers
            .get(&self.worker)
            .is_some_and(|w| w.readback.sandboxed());
        let holds = state.child_specs.get(&self.worker).is_some_and(|spec| {
            spec.sandboxed.is_some()
                && sup.sandbox_setting_holds(spec.sandbox_since)
                && !(spec.driver == Driver::Claude && super::authority::claude_sandbox_broken())
                && !super::child::managed_rules_out(spec.driver, spec.mode)
        });
        let lost = prepared_sandboxed && !holds;
        if lost {
            let mode = state.child_specs.get(&self.worker).map(|spec| spec.mode);
            if let Some(spec) = state.child_specs.get_mut(&self.worker) {
                spec.sandboxed = None;
            }
            if let Some(w) = state.workers.get_mut(&self.worker) {
                w.readback.drop_sandbox();
            }
            if driver == Driver::Claude {
                // The binding's own `--settings` is the sandbox block, and nothing else.
                if let Some(at) = launch.argv_tail.iter().position(|a| a == "--settings") {
                    launch
                        .argv_tail
                        .drain(at..(at + 2).min(launch.argv_tail.len()));
                }
                // A plan worker's `Bash` came with its sandbox, and goes with it.
                if let (Some(mode), Some(at)) =
                    (mode, launch.argv_tail.iter().position(|a| a == "--tools"))
                {
                    if let Some(tools) = launch.argv_tail.get_mut(at + 1) {
                        *tools =
                            agent_core::delegation::launch::claude_child_tools_unsandboxed(mode);
                    }
                }
            }
            tracing::info!(worker = %self.worker, "a worker's commands ask again: its sandbox was withdrawn before it started");
        }
        Some(launch)
    }
    fn launch_abandoned(&self, generation: ProcessGeneration) {
        let Some(sup) = self.supervisor.upgrade() else {
            return;
        };
        let overlay = {
            let mut state = sup.state.borrow_mut();
            let Some(w) = state.workers.get_mut(&self.worker) else {
                return;
            };
            // A generation that did start reports its own exit; only an unspawned one is ours.
            if w.generations.contains_key(&generation) {
                return;
            }
            // Its token was never presented by a process: nothing can still be using it.
            if w.token
                .as_ref()
                .is_some_and(|t| t.generation == generation && t.pid.is_none())
            {
                w.token = None;
                w.child_mcp.borrow_mut().clear();
            }
            w.pending_overlay.take()
        };
        if let Some(path) = overlay {
            gio::spawn_blocking(move || super::launch::unlink_overlay(&path));
        }
    }
    fn process_started(&self, generation: ProcessGeneration, pid: Option<i32>, watch: ExitWatch) {
        let Some(sup) = self.supervisor.upgrade() else {
            return;
        };
        {
            let mut state = sup.state.borrow_mut();
            let Some(w) = state.workers.get_mut(&self.worker) else {
                return;
            };
            w.generation = generation;
            if let Some(t) = w.token.as_mut().filter(|t| t.generation == generation) {
                t.pid = pid.and_then(|p| u32::try_from(p).ok());
                t.issued = Instant::now();
            }
            let overlay = w.pending_overlay.take();
            w.generations.insert(
                generation,
                GenRt {
                    watch: watch.clone(),
                    overlay,
                },
            );
        }
        let weak = self.supervisor.clone();
        let worker = self.worker.clone();
        watch.connect_phase(move |p| {
            if p == StopPhase::Exited {
                if let Some(sup) = weak.upgrade() {
                    sup.observed_exit(&worker, generation);
                }
            }
        });
        if watch.phase() == StopPhase::Exited {
            sup.observed_exit(&self.worker, generation);
        }
        let cap = {
            let state = sup.state.borrow();
            state
                .workers
                .get(&self.worker)
                .filter(|w| w.driver == Driver::Agy)
                .and_then(|w| w.token.as_ref().map(|t| t.token.clone()))
        };
        if let Some(cap) = cap {
            sup.arm_agy_hello_window(
                &self.worker,
                generation,
                cap,
                std::time::Duration::from_millis(sup.limits.agy_hello_window_ms),
            );
        }
        // An agy child takes its task only now that its process exists (`Readback::started`).
        let step = sup
            .state
            .borrow_mut()
            .workers
            .get_mut(&self.worker)
            .filter(|w| w.generation == generation && w.row.parent_id.is_some())
            .map_or(super::readback::Step::Wait, |w| w.readback.started());
        sup.readback_step(&self.worker, step);
    }
    fn process_stopping(&self, generation: ProcessGeneration) {
        let Some(sup) = self.supervisor.upgrade() else {
            return;
        };
        let root = {
            let mut state = sup.state.borrow_mut();
            let Some(w) = state.workers.get_mut(&self.worker) else {
                return;
            };
            if w.generation != generation {
                return;
            }
            if w.rotating_generation == Some(generation) {
                w.rotating_generation = None;
                w.token = None;
                return;
            }
            if w.token.take().is_none() {
                return;
            }
            w.root.clone()
        };
        sup.begin_revoke(
            &root,
            RevocationEvent::GenerationExited(self.worker.clone()),
        );
    }
    fn line(&self, generation: ProcessGeneration, line: &str, stderr: bool) {
        if stderr {
            return;
        }
        let Some(sup) = self.supervisor.upgrade() else {
            return;
        };
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let (step, note) = {
            let mut state = sup.state.borrow_mut();
            let Some(w) = state.workers.get_mut(&self.worker) else {
                return;
            };
            if w.generation != generation {
                return;
            }
            observe_calls(
                &mut w.observed,
                &mut w.seen_calls,
                w.driver,
                &v,
                &sup.limits,
            );
            let step = w.readback.line(&v);
            if let Some(inherited) = w.readback.take_inherited_mcp() {
                *w.child_mcp.borrow_mut() = inherited;
            }
            let note = w.readback.take_note().zip(w.session());
            (step, note)
        };
        // Before the step stops the process, and outside the borrow its publication takes.
        if let Some((text, session)) = note {
            session.note(text);
        }
        // A call this line showed may be awaited by its attestation.
        sup.state_changed(&self.worker);
        sup.readback_step(&self.worker, step);
        sup.delivery_echo(&self.worker, &v);
        let identity = {
            use agent_core::delegation::identity::{observe, Identity, IdentityObservation};
            let mut state = sup.state.borrow_mut();
            let Some(w) = state.workers.get_mut(&self.worker) else {
                return;
            };
            let mut identity = w
                .row
                .identity_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<Identity>(s).ok());
            if let Some(identity) = identity.as_mut() {
                let model = match w.driver {
                    Driver::Claude => v.pointer("/message/model").and_then(Value::as_str),
                    Driver::Agy => v.get("model").and_then(Value::as_str),
                    // Codex and the Local runner name no effective model per turn: a turn that
                    // succeeds on the requested one accepts it.
                    Driver::Codex | Driver::Local => None,
                };
                if let Some(model) = model.filter(|m| !m.is_empty() && *m != "unrecognized_model") {
                    observe(identity, IdentityObservation::ReportedModel(model.into()));
                }
                sanitise_identity(identity);
                w.row.identity_json = serde_json::to_string(identity).ok();
            }
            identity
        };
        if let Some(identity) = identity {
            let worker = self.worker.to_string();
            sup.services
                .write("delegated identity", None, false, move |s| {
                    s.set_delegation_worker_identity(&worker, &identity)
                });
        }
    }
    fn observed(&self, generation: ProcessGeneration, env: &Envelope) {
        let Some(sup) = self.supervisor.upgrade() else {
            return;
        };
        if sup
            .state
            .borrow()
            .workers
            .get(&self.worker)
            .is_none_or(|w| w.generation != generation)
        {
            return;
        }
        if let Event::ControlResult { .. } = env.event {
            sup.delivery_control(&self.worker, env);
        }
        if let Event::ItemCompleted { output, error, .. } = &env.event {
            let failed = [output, error]
                .into_iter()
                .flatten()
                .any(|text| agent_core::delegation::sandbox::sandbox_failed(text));
            if failed {
                sup.claude_sandbox_failed(&self.worker);
            }
        }
    }
    fn turn(&self, generation: ProcessGeneration, boundary: TurnBoundary<'_>) {
        let Some(sup) = self.supervisor.upgrade() else {
            return;
        };
        let ended = matches!(boundary, TurnBoundary::Ended { .. });
        let step = {
            let mut state = sup.state.borrow_mut();
            let Some(w) = state.workers.get_mut(&self.worker) else {
                return;
            };
            if w.generation != generation {
                return;
            }
            match boundary {
                TurnBoundary::Ended { state } => w.readback.ended(state),
                TurnBoundary::Started { native_turn } => {
                    // Canonical envelopes provide authoritative turn identity; this callback
                    // is only a lifecycle hint and may precede that envelope.
                    let _ = native_turn;
                    super::readback::Step::Wait
                }
            }
        };
        // A bootstrap completion is published before the real task begins.
        let worker = self.worker.clone();
        let later = sup.clone();
        glib::spawn_future_local(async move {
            glib::timeout_future(std::time::Duration::ZERO).await;
            later.readback_step(&worker, step);
        });
        if ended {
            sup.release_waits(&self.worker);
        }
    }
    fn mode_changed(&self, effective: Mode) {
        let Some(sup) = self.supervisor.upgrade() else {
            return;
        };
        let event = {
            let mut state = sup.state.borrow_mut();
            let Some(w) = state.workers.get_mut(&self.worker) else {
                return;
            };
            let old = w.mode;
            w.mode = effective.delegation_safe();
            if w.row.parent_id.is_none()
                && ceiling(old).iter().any(|m| !ceiling(w.mode).contains(m))
            {
                Some((
                    w.root.clone(),
                    RevocationEvent::RootRestriction { new_mode: w.mode },
                ))
            } else {
                None
            }
        };
        if let Some((root, event)) = event {
            sup.begin_revoke(&root, event);
        }
    }
}
impl Supervisor {
    pub(super) fn arm_agy_hello_window(
        self: &std::rc::Rc<Self>,
        worker: &WorkerId,
        generation: ProcessGeneration,
        cap: agent_core::delegation::CapabilityToken,
        window: std::time::Duration,
    ) {
        let weak = self.weak.clone();
        let worker = worker.clone();
        glib::spawn_future_local(async move {
            glib::timeout_future(window).await;
            let Some(sup) = weak.upgrade() else {
                return;
            };
            let data = {
                let mut state = sup.state.borrow_mut();
                let Some(w) = state.workers.get_mut(&worker).filter(|w| {
                    w.generation == generation
                        && w.token.as_ref().is_some_and(|t| {
                            t.token.ct_eq(cap.expose_secret()) && t.consumed_by.is_none()
                        })
                }) else {
                    return;
                };
                w.token = None;
                (w.root.clone(), w.session())
            };
            tracing::warn!(%worker, "agy bridge never said hello within its window; rebind required");
            sup.set_status(
                &worker,
                "rebind_required",
                "agy bridge hello window expired",
            );
            sup.note_bridge_issue(
                &worker,
                "Delegation bridge did not connect within its hello window; rebind required."
                    .to_owned(),
            );
            sup.begin_revoke(&data.0, RevocationEvent::GenerationExited(worker.clone()));
            if let Some(session) = data.1 {
                session.expire_approvals("agy bridge hello window expired");
                session.rebind_stop();
            }
        });
    }
    /// Same authority, fresh process credentials. A real concurrent revocation still latches
    /// the tree and makes the later authority check fail.
    pub(super) fn rotate_before_stop(&self, worker: &WorkerId, generation: ProcessGeneration) {
        let (conn, session) = {
            let mut state = self.state.borrow_mut();
            let Some(w) = state
                .workers
                .get_mut(worker)
                .filter(|w| w.generation == generation)
            else {
                return;
            };
            w.rotating_generation = Some(generation);
            (w.token.take().and_then(|t| t.live_conn), w.session())
        };
        if let (Some(conn), Some(ipc)) = (conn, self.ipc.borrow().as_ref()) {
            ipc.revoke(
                conn,
                super::supervisor::error(
                    agent_core::delegation::ErrorCode::TransportLost,
                    "process credentials rotated",
                ),
            );
        }
        if let Some(session) = session {
            session.expire_approvals("Delegated process credentials rotated");
        }
    }
    pub(super) fn observed_exit(
        self: &std::rc::Rc<Self>,
        worker: &WorkerId,
        generation: ProcessGeneration,
    ) {
        let (overlay, root, unexpected) = {
            let mut state = self.state.borrow_mut();
            let Some(w) = state.workers.get_mut(worker) else {
                return;
            };
            let Some(g) = w.generations.remove(&generation) else {
                return;
            };
            // An exit with no `SessionExited` envelope still takes its requests with it.
            w.open_requests.clear_generation(generation);
            let unexpected = w.token.as_ref().is_some_and(|t| t.generation == generation);
            if unexpected {
                w.token = None;
            }
            (g.overlay, w.root.clone(), unexpected)
        };
        if let Some(path) = overlay {
            gio::spawn_blocking(move || super::launch::unlink_overlay(&path));
        }
        if unexpected {
            self.begin_revoke(&root, RevocationEvent::GenerationExited(worker.clone()));
        }
        self.notify_registry();
        self.release_closed(&root);
    }
    pub(super) fn readback_step(
        self: &std::rc::Rc<Self>,
        worker: &WorkerId,
        step: super::readback::Step,
    ) {
        match step {
            super::readback::Step::Task => self.dispatch_pending(worker),
            super::readback::Step::Wait => {}
            super::readback::Step::Stop(e) => {
                self.set_status(worker, "unavailable", &e.message);
                self.fail_worker(worker, e);
            }
        }
    }
}
fn observe_calls(
    calls: &mut ObservedCalls,
    seen: &mut std::collections::VecDeque<InvocationKey>,
    driver: Driver,
    v: &Value,
    limits: &agent_core::delegation::Limits,
) {
    let mut record = |key: InvocationKey, name: &str, args: &Value| {
        let name = name.strip_prefix("mcp__agent_terminal__").unwrap_or(name);
        if let Some(tool) = agent_core::delegation::ToolName::parse(name) {
            if let Ok(args) = attestation_arguments(tool, args, limits) {
                if seen.contains(&key) {
                    return;
                }
                if seen.len() >= limits.observed_calls as usize {
                    seen.pop_front();
                }
                seen.push_back(key.clone());
                calls.record(key, tool, &args);
            }
        }
    };
    match driver {
        Driver::Claude => {
            if let Some(a) = v.pointer("/message/content").and_then(Value::as_array) {
                for item in a {
                    if item.get("type").and_then(Value::as_str) == Some("tool_use") {
                        if let (Some(id), Some(name), Some(args)) = (
                            item["id"].as_str(),
                            item["name"].as_str(),
                            item.get("input"),
                        ) {
                            record(
                                InvocationKey::Claude {
                                    tool_use_id: id.into(),
                                },
                                name,
                                args,
                            );
                        }
                    }
                }
            }
        }
        Driver::Codex => {
            if v.get("method")
                .and_then(Value::as_str)
                .is_some_and(|m| m == "item/started" || m == "item/completed")
            {
                let p = &v["params"];
                let item = &p["item"];
                if item["type"] == "mcpToolCall" && item["server"] == "agent_terminal" {
                    if let (Some(thread), Some(id), Some(tool), Some(args)) = (
                        p["threadId"].as_str(),
                        item["id"].as_str(),
                        item["tool"].as_str(),
                        item.get("arguments"),
                    ) {
                        record(
                            InvocationKey::Codex {
                                thread_id: thread.into(),
                                call_id: id.into(),
                            },
                            tool,
                            args,
                        );
                    }
                }
            }
        }
        Driver::Agy => {
            let p = v.get("step_update").unwrap_or(v);
            let params = p.pointer("/tool_info/parameters");
            // agy builds have spelt these parameters in more than one case; any of them is the
            // same call, still only ever read from agy's own stream.
            let param = |names: &[&str]| -> Option<&Value> {
                let params = params?;
                names.iter().find_map(|n| params.get(*n))
            };
            if p.get("tool_name").and_then(Value::as_str) != Some("call_mcp_tool")
                || param(&["ServerName", "server_name", "serverName"]).and_then(Value::as_str)
                    != Some("agent_terminal")
            {
                return;
            }
            if let (Some(c), Some(i), Some(t), Some(a)) = (
                p.get("conversation_id")
                    .or_else(|| v.get("conversation_id"))
                    .and_then(Value::as_str),
                p["step_index"].as_u64(),
                param(&["ToolName", "tool_name", "toolName"]).and_then(Value::as_str),
                param(&["Arguments", "arguments"]),
            ) {
                record(
                    InvocationKey::Agy {
                        conversation_id: c.into(),
                        step_index: i,
                    },
                    t,
                    a,
                );
            }
        }
        // The runner's own canonical item for a delegation call, shown before the call is sent:
        // its item id (minted by the runner, never the model) is the key, with exactly the
        // arguments sent. Only an item naming the app's own server counts.
        Driver::Local => {
            if v.pointer("/event/type").and_then(Value::as_str) != Some("item_started") {
                return;
            }
            let Ok(envelope) = serde_json::from_value::<Envelope>(v.clone()) else {
                return;
            };
            let (
                Event::ItemStarted {
                    kind: agent_core::event::ItemKind::McpTool,
                    input: Some(input),
                    ..
                },
                Some(item),
            ) = (&envelope.event, envelope.item.as_ref())
            else {
                return;
            };
            let key = InvocationKey::Local {
                item_id: item.clone(),
            };
            if input["server"].as_str() != Some(agent_core::delegation::SERVER_NAME)
                || !key.is_well_formed()
            {
                return;
            }
            if let (Some(tool), Some(args)) = (input["tool"].as_str(), input.get("arguments")) {
                if !args.is_null() {
                    record(key, tool, args);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// An agy `call_mcp_tool` step for `params`, at step `index`.
    fn agy_step(index: u64, params: Value) -> Value {
        json!({"event": "step_update", "conversation_id": "c1", "step_update": {
            "conversation_id": "c1", "state": "ACTIVE", "step_index": index,
            "step_type": "tool", "tool_name": "call_mcp_tool",
            "tool_info": {"parameters": params}}})
    }

    /// A fresh salt per run, as the supervisor's own is.
    fn fresh_salt() -> [u8; 16] {
        use std::hash::{BuildHasher, Hasher};
        std::array::from_fn(|i| {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_usize(i);
            h.finish().to_le_bytes()[0]
        })
    }

    fn observed(steps: &[Value]) -> usize {
        let limits = agent_core::delegation::Limits::default();
        let mut calls = ObservedCalls::new(fresh_salt(), limits.observed_calls as usize);
        let mut seen = std::collections::VecDeque::new();
        for step in steps {
            observe_calls(&mut calls, &mut seen, Driver::Agy, step, &limits);
        }
        calls.len()
    }

    /// The Local runner's own item for a delegation call is observed under its item id, and
    /// attests exactly that call; an MCP item of another server, a malformed id, a model's own
    /// tool card or a withheld argument list never is.
    #[test]
    fn local_items_are_observed_under_the_runners_own_key() {
        let limits = agent_core::delegation::Limits::default();
        let mut calls = ObservedCalls::new(fresh_salt(), limits.observed_calls as usize);
        let mut seen = std::collections::VecDeque::new();
        let item = |id: &str, server: &str, args: Value| {
            json!({"event": {"type": "item_started", "kind": "mcp_tool", "title": "cross_agent_list",
                "input": {"server": server, "tool": "cross_agent_list", "arguments": args}},
                "item": id})
        };
        for line in [
            item("call-abcd1234-1", "agent_terminal", json!({})),
            item("call-abcd1234-2", "github", json!({})),
            item("call abcd", "agent_terminal", json!({})),
            item("call-abcd1234-3", "agent_terminal", Value::Null),
            json!({"event": {"type": "item_started", "kind": "tool", "title": "cross_agent_list",
                "input": {"server": "agent_terminal", "tool": "cross_agent_list", "arguments": {}}},
                "item": "call-abcd1234-4"}),
        ] {
            observe_calls(&mut calls, &mut seen, Driver::Local, &line, &limits);
        }
        assert_eq!(calls.len(), 1);
        let args = attestation_arguments(
            agent_core::delegation::ToolName::CrossAgentList,
            &json!({}),
            &limits,
        )
        .unwrap();
        let key = |id: &str| InvocationKey::Local { item_id: id.into() };
        assert_eq!(
            calls.attest(
                Some(&key("call-abcd1234-2")),
                agent_core::delegation::ToolName::CrossAgentList,
                &args
            ),
            agent_core::delegation::correlation::Attestation::Unattested
        );
        assert_eq!(
            calls.attest(
                Some(&key("call-abcd1234-1")),
                agent_core::delegation::ToolName::CrossAgentList,
                &args
            ),
            agent_core::delegation::correlation::Attestation::Attested
        );
    }

    /// The same call is observed whichever case agy spells its parameters in, and a call to
    /// another server never is.
    #[test]
    fn agy_calls_are_observed_in_every_parameter_spelling() {
        let args = json!({"after": "c1"});
        for (server, tool, arguments) in [
            ("ServerName", "ToolName", "Arguments"),
            ("server_name", "tool_name", "arguments"),
            ("serverName", "toolName", "arguments"),
        ] {
            let step = agy_step(
                1,
                json!({server: "agent_terminal", tool: "cross_agent_read", arguments: args}),
            );
            assert_eq!(observed(&[step]), 1, "{server}/{tool}/{arguments}");
        }
        let elsewhere = agy_step(
            2,
            json!({"server_name": "other", "tool_name": "cross_agent_read", "arguments": args}),
        );
        assert_eq!(
            observed(&[elsewhere]),
            0,
            "another server's call is not ours"
        );
    }
}
