use std::path::PathBuf;
use std::rc::Rc;

use agent_core::adapter::OpenSession;

use super::seam::SessionOptions;
use super::seam::{AuthorityParams, ChildPolicy, DelegatedInput, InputSource, LiveAuthority};
use super::supervisor::{error, opted_in, Supervisor};
use crate::chat::session::{ChatSession, SessionStore};
use crate::chat::EnvelopeSink;
use crate::config::Profile;
use agent_core::adapter::Driver;
use agent_core::delegation::authority::{InheritedAuthority, TaskMode, WorkspaceScope};
use agent_core::delegation::identity::{observe, Identity, IdentityObservation};
use agent_core::delegation::wire::*;
use agent_core::delegation::{AuthorityEpoch, ErrorCode, ProcessGeneration, ToolError, WorkerId};
use agent_kit::store::delegation_typed::*;

#[derive(Clone)]
pub(super) struct ChildSpec {
    pub worker: WorkerId,
    pub root: WorkerId,
    pub parent: WorkerId,
    pub depth: u8,
    pub profile: Profile,
    pub driver: Driver,
    pub mode: TaskMode,
    pub capabilities: Option<Vec<agent_core::delegation::authority::Capability>>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub scope: WorkspaceScope,
    pub cwd: PathBuf,
    pub thread: String,
    pub provider: String,
    pub lease: Option<super::workspace::WorktreeLease>,
    pub resume: Option<String>,
    pub for_merge: bool,
    pub sandboxed: Option<agent_core::delegation::sandbox::SandboxedCommands>,
    pub sandbox_since: u64,
}

const STARTUP_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);

const CONNECTED_RELEASE: std::time::Duration = std::time::Duration::from_secs(10);

const STARTUP_TICK: std::time::Duration = std::time::Duration::from_millis(250);

const CLAUDE_MCP_TIMEOUT_VAR: &str = "MCP_TIMEOUT";

const CLAUDE_MCP_TIMEOUT_MS: &str = "5000";

pub(super) const CLAUDE_SANDBOX_BROKEN_NOTICE: &str =
    "Claude's command sandbox cannot run on this system, so Claude sub-agents' commands ask \
     again, and Claude plan sub-agents' commands are refused.";

/// Returns [`ChildSpec::sandboxed`] for a worker from the setting and its profile.
pub(super) fn sandboxed_for(
    setting: bool,
    driver: Driver,
    mode: TaskMode,
    scope: &WorkspaceScope,
    capabilities: Option<&[agent_core::delegation::authority::Capability]>,
    profile_args: Option<&[String]>,
    env: Option<&crate::agent_proc::AgentEnv>,
) -> Option<agent_core::delegation::sandbox::SandboxedCommands> {
    agent_core::delegation::sandbox::sandboxed_commands(
        setting,
        driver,
        mode,
        matches!(scope, WorkspaceScope::Lease { .. }),
        capabilities,
        profile_args,
    )
    .filter(|_| env.is_some_and(|env| env_keeps_sandbox(driver, env, inherited_var)))
}

/// Whether the last read of the machine's managed settings rules out a plan worker's sandbox.
pub(super) fn managed_rules_out(driver: Driver, mode: TaskMode) -> bool {
    driver == Driver::Claude
        && mode == TaskMode::Plan
        && super::managed::claude_managed_blocked().is_some()
}

/// The app's own value of `name`.
fn inherited_var(name: &str) -> Option<String> {
    std::env::var_os(name).map(|v| v.to_string_lossy().into_owned())
}

/// Limits how long a Claude worker waits for each MCP server, unless the user set a limit.
fn bound_mcp_wait(env: &mut crate::agent_proc::AgentEnv) {
    if env
        .lookup(CLAUDE_MCP_TIMEOUT_VAR)
        .is_none_or(|v| v.trim().is_empty())
    {
        env.env
            .push((CLAUDE_MCP_TIMEOUT_VAR.into(), CLAUDE_MCP_TIMEOUT_MS.into()));
    }
}

/// Whether the environment a worker's process gets.
pub(super) fn env_keeps_sandbox(
    driver: Driver,
    env: &crate::agent_proc::AgentEnv,
    inherited: impl Fn(&str) -> Option<String>,
) -> bool {
    let value = |name: &str| {
        env.env
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
            .or_else(|| {
                (!env.unset.iter().any(|n| n == name))
                    .then(|| inherited(name))
                    .flatten()
            })
    };
    let blocking = agent_core::delegation::sandbox::env_blocks_sandbox(driver, value);
    if let Some(name) = blocking {
        tracing::info!(%name, "a worker's environment keeps its commands asking");
    }
    blocking.is_none()
}
impl Supervisor {
    /// Makes `worker` ready to take `input`, starting a new generation if needed.
    pub(super) async fn ensure_child(
        self: &Rc<Self>,
        worker: &WorkerId,
        input: &mut DelegatedInput,
    ) -> Result<(), ToolError> {
        input.epoch = self
            .settled_delivery_epoch(&input.from, worker, input.epoch)
            .await?;
        self.dispatch_check(&input.from, worker, input.epoch, None, Some(&input.source))?;
        self.epoch(worker)?;
        let (session, ready, generation) = {
            let state = self.state.borrow();
            let w = state
                .workers
                .get(worker)
                .ok_or_else(|| error(ErrorCode::NotFound, "unknown worker"))?;
            (
                w.session(),
                w.token.is_some()
                    && w.readback.ready
                    && !w.generations.is_empty()
                    && w.row.delegation_status != "rebind_required"
                    && state.token_current(w),
                w.generation.next(),
            )
        };
        if ready {
            return Ok(());
        }
        let restart = {
            let state = self.state.borrow();
            state
                .workers
                .get(worker)
                .map(|w| (w.root.clone(), w.generations.is_empty()))
        };
        let _slot = restart.map(|_| self.reserve_launch());
        if let Some(slot) = &_slot {
            slot.bind(worker);
            input.epoch = self
                .settled_delivery_epoch(&input.from, worker, input.epoch)
                .await?;
        }
        let mut spec = self
            .state
            .borrow()
            .child_specs
            .get(worker)
            .cloned()
            .ok_or_else(|| {
                error(
                    ErrorCode::ProviderUnavailable,
                    "child launch must be restored before receiving work",
                )
            })?;
        if let Some(live_profile) = (self.services.profiles)()
            .into_iter()
            .find(|p| p.id == spec.profile.id)
        {
            spec.profile = live_profile;
        } else {
            spec.profile.child_mcp_servers.clear();
            spec.profile.share_mcp_with_workers = false;
        }
        if spec.sandboxed.is_some() && spec.driver == Driver::Claude && spec.mode == TaskMode::Plan
        {
            if let Some(why) = super::managed::refresh_claude_managed().await {
                self.managed_notice(&spec.root, &why);
            }
        }
        self.narrow_sandbox(&mut spec);
        let child_mcp = if spec.for_merge {
            Default::default()
        } else {
            snapshot_child_mcp(spec.driver, &spec.profile)?
        };
        if spec.provider.is_empty() {
            let thread = spec.thread.clone();
            let driver = spec.driver;
            spec.provider = self
                .services
                .durable("restore child provider thread", move |s| {
                    s.add_provider_thread(&thread, driver.info().key, "default")
                })
                .await?;
            self.state
                .borrow_mut()
                .child_specs
                .insert(worker.clone(), spec.clone());
        }
        self.prepare_launch(&spec, generation, child_mcp.clone())
            .await?;
        input.epoch = self
            .settled_delivery_epoch(&input.from, worker, input.epoch)
            .await?;
        self.dispatch_check(&input.from, worker, input.epoch, None, Some(&input.source))?;
        let fresh_readback = || -> Result<(), ToolError> {
            let mut state = self.state.borrow_mut();
            let w = state
                .workers
                .get_mut(worker)
                .ok_or_else(|| error(ErrorCode::NotFound, "worker closed"))?;
            let staged_mcp = w
                .staged
                .as_ref()
                .map(|p| p.child_mcp.clone())
                .unwrap_or_else(|| child_mcp.clone());
            w.readback = super::readback::Readback::child(spec.driver, spec.mode)
                .with_capabilities(spec.capabilities.clone())
                .with_child_mcp(staged_mcp)
                .with_shared_mcp(self.codex_mcp_folder(&spec).is_some())
                .with_sandboxed(spec.sandboxed)
                .with_files_only(spec.for_merge);
            Ok(())
        };
        let session = if let Some(session) = session {
            self.rotate_before_stop(worker, session.process_generation());
            if let Some(watch) = session.rebind_stop() {
                if !super::capacity::wait_exit(&watch).await {
                    return Err(error(
                        ErrorCode::RuntimeUnavailable,
                        "the worker's previous process has not exited",
                    ));
                }
            }
            self.recheck_lease(worker).await?;
            input.epoch = self
                .settled_delivery_epoch(&input.from, worker, input.epoch)
                .await?;
            self.dispatch_check(&input.from, worker, input.epoch, None, Some(&input.source))?;
            fresh_readback()?;
            session.share_child_mcp(self.codex_mcp_folder(&spec));
            session.set_project_instructions(self.project_instructions(worker));
            session.set_real_folders(self.real_folders(worker));
            session.rebind_start();
            let notices = self
                .state
                .borrow_mut()
                .workers
                .get_mut(worker)
                .map(|w| std::mem::take(&mut w.pending_notices))
                .unwrap_or_default();
            for notice in notices {
                session.note(notice);
            }
            session
        } else {
            fresh_readback()?;
            self.build_child(&spec)?
        };
        if spec.driver == Driver::Claude {
            let mut bootstrap = input.clone();
            bootstrap.source = InputSource::Bootstrap;
            bootstrap.text =
                "agent-terminal startup check: reply with exactly OK and do not use any tool."
                    .into();
            bootstrap.plan = agent_core::delegation::mailbox::DeliveryPlan::StartTurn;
            let _ = session.deliver_delegated(bootstrap);
        }
        self.arm_startup(worker, generation);
        let give_up = self.startup_deadline() + STARTUP_TICK * 4;
        let start = std::time::Instant::now();
        loop {
            input.epoch = self
                .settled_delivery_epoch(&input.from, worker, input.epoch)
                .await?;
            let (ready, failed, why) = {
                let state = self.state.borrow();
                let w = &state.workers[worker];
                let failed = w.row.state == "failed";
                let why = w.row.delegation_reason.clone().filter(|_| failed);
                (w.readback.ready, failed, why)
            };
            if ready {
                return Ok(());
            }
            if let Some(why) = why {
                return Err(error(ErrorCode::ProviderUnavailable, &why));
            }
            if failed || start.elapsed() > give_up {
                return Err(error(
                    ErrorCode::ProviderUnavailable,
                    "child startup read-back failed",
                ));
            }
            gtk4::glib::timeout_future(std::time::Duration::from_millis(10)).await;
        }
    }
    pub(super) async fn spawn_worker(
        self: &Rc<Self>,
        caller: &WorkerId,
        r: SpawnRequest,
    ) -> Result<serde_json::Value, ToolError> {
        self.spawn_worker_as(caller, r, false).await
    }

    /// Starts a worker; one `for_merge` only reads and changes files, and starts no other.
    pub(super) async fn spawn_worker_as(
        self: &Rc<Self>,
        caller: &WorkerId,
        r: SpawnRequest,
        for_merge: bool,
    ) -> Result<serde_json::Value, ToolError> {
        let resolves = {
            let state = self.state.borrow();
            let spec = state.child_specs.get(caller);
            spec.is_some_and(|spec| spec.for_merge)
        };
        if resolves {
            return Err(error(
                ErrorCode::AuthorityDenied,
                "an agent that resolves a merge starts no other agent",
            ));
        }
        if let Some(v) = self
            .existing(caller, &ToolRequest::Spawn(r.clone()))
            .await?
        {
            return Ok(v);
        }
        let epoch = self.epoch(caller)?;
        if !agent_core::delegation::authority::permits(self.principal_mode(caller), r.task_mode) {
            return Err(error(
                ErrorCode::AuthorityDenied,
                "requested child mode exceeds the caller's live authority",
            ));
        }
        agent_core::delegation::authority::workspace_allowed(r.task_mode, &r.workspace)
            .map_err(|c| error(c, "workspace does not support the task mode"))?;
        let profile = (self.services.profiles)()
            .into_iter()
            .find(|p| p.id == r.profile_id.as_str() && opted_in(p))
            .ok_or_else(|| {
                error(
                    ErrorCode::ProviderUnavailable,
                    "profile unavailable for delegation",
                )
            })?;
        let resolved = (self.services.resolve)(&profile).ok_or_else(|| {
            error(
                ErrorCode::ProviderUnavailable,
                "agent executable unavailable",
            )
        })?;
        let driver = crate::config::profile_driver(&profile)
            .ok_or_else(|| error(ErrorCode::ProviderUnavailable, "profile has no adapter"))?;
        if for_merge && !super::queue_agent::keeps_to_files(driver) {
            return Err(error(
                ErrorCode::ProviderUnavailable,
                "this agent cannot be limited to files",
            ));
        }
        let child_mcp = if for_merge {
            Default::default()
        } else {
            snapshot_child_mcp(driver, &profile)?
        };
        let (parent_driver, root, cwd, depth) = {
            let state = self.state.borrow();
            let w = &state.workers[caller];
            (w.driver, w.root.clone(), w.cwd.clone(), w.row.depth + 1)
        };
        let route = self
            .routes
            .admit(&agent_core::delegation::route::RouteQuery {
                parent: parent_driver,
                child: driver,
                task_mode: r.task_mode,
                child_bridge: agent_core::delegation::route::ChildBridge::WithBridge,
            });
        if route.status != agent_core::delegation::route::RouteStatus::Verified {
            return Err(error(
                ErrorCode::RouteUnverified,
                "provider route lacks reviewed evidence",
            )
            .with_detail("route_status", serde_json::json!(route.status))
            .with_detail("blockers", serde_json::json!(route.blockers)));
        }
        if depth > i64::from(u8::MAX) {
            return Err(error(
                ErrorCode::AuthorityDenied,
                "the caller is as deep as a tree can be counted",
            ));
        }
        let slot = self.reserve_launch();
        let parent_capabilities = self
            .state
            .borrow()
            .child_specs
            .get(caller)
            .and_then(|spec| spec.capabilities.clone());
        let capabilities = agent_core::delegation::authority::inherit_capabilities(
            parent_capabilities.as_deref(),
            r.capabilities.clone(),
            r.task_mode,
        )
        .map_err(|code| error(code, "requested capabilities exceed the caller's own"))?;
        let model = r.model.clone().or(resolved.default_model.clone());
        if model.is_none() && resolved.source.is_some() {
            return Err(error(
                ErrorCode::ProviderUnavailable,
                "the profile's model server has listed no model yet; name a model",
            ));
        }
        let effort = r.effort.clone().or(resolved.default_effort.clone());
        if model
            .iter()
            .chain(effort.iter())
            .any(|value| agent_core::redact::redact(value) != *value)
        {
            return Err(error(
                ErrorCode::InvalidArgument,
                "model or effort contains protected text",
            ));
        }
        let models = crate::model_catalog::ModelCatalog::shared()
            .models_for(driver, resolved.source.as_ref());
        if driver == Driver::Claude
            && effort.as_ref().is_some_and(|e| {
                !models
                    .iter()
                    .any(|m| Some(&m.id) == model.as_ref() && m.efforts.contains(e))
            })
        {
            return Err(error(
                ErrorCode::UnsupportedEffort,
                "Claude effort is not listed by the model catalogue",
            ));
        }
        let mut warnings = Vec::new();
        let (effort, ignored_effort) = if driver == Driver::Local {
            if effort.is_some() {
                warnings.push(Warning::new(
                    "effort_not_supported",
                    "The Local agent has no effort setting; it was ignored.",
                ));
            }
            (None, effort)
        } else {
            (effort, None)
        };
        if driver == Driver::Local {
            if let Some(model) = &model {
                if !models.is_empty() && !models.iter().any(|m| &m.id == model) {
                    return Err(error(
                        ErrorCode::ProviderUnavailable,
                        "the profile's model server does not list this model",
                    ));
                }
                if models
                    .iter()
                    .any(|m| &m.id == model && crate::model_catalog::cannot_call_tools(m))
                {
                    return Err(error(
                        ErrorCode::ProviderUnavailable,
                        "this model cannot call tools, and a delegated Local agent needs them",
                    ));
                }
            }
        }
        if driver == Driver::Codex
            && effort.as_ref().is_some_and(|e| {
                !models
                    .iter()
                    .any(|m| Some(&m.id) == model.as_ref() && m.efforts.contains(e))
            })
        {
            warnings.push(Warning::new(
                "effort_not_listed",
                "The provider has not listed this effort.",
            ));
        }
        let model = if driver == Driver::Agy {
            if effort.as_ref().is_some_and(|e| {
                models
                    .iter()
                    .any(|m| Some(&m.id) == model.as_ref() && !m.efforts.contains(e))
            }) {
                warnings.push(Warning::new(
                    "effort_not_listed",
                    "The provider has not listed this effort; the model's default is used.",
                ));
            }
            super::catalog_info::agy_launch_model(&models, model, effort.as_deref())
        } else {
            model
        };
        let lease_plan = if let WorkspaceRequest::IsolatedWorktree { base } = &r.workspace {
            let namespace =
                WorkerId::from_suffix(&gtk4::glib::uuid_string_random().replace('-', ""))
                    .map_err(|_| error(ErrorCode::InternalError, "cannot allocate lease name"))?;
            let cwd = cwd.clone();
            let base = base.clone().unwrap_or_else(|| "HEAD".into());
            Some(
                gtk4::gio::spawn_blocking(move || {
                    if for_merge {
                        super::workspace::plan_merge_lease(&cwd, &base, &namespace)
                    } else {
                        super::workspace::plan_lease(&cwd, &base, &namespace, None)
                    }
                })
                .await
                .map_err(|_| {
                    error(ErrorCode::InternalError, "workspace planning worker failed")
                })??,
            )
        } else {
            None
        };
        let child_cwd = lease_plan.as_ref().map(|l| l.path.clone()).unwrap_or(cwd);
        if lease_plan.as_ref().is_some_and(|l| l.dirty_parent) {
            warnings.push(Warning::new("parent_changes_absent","The child worktree starts at the selected commit and does not include uncommitted parent changes."));
        }
        let workspace = WorkspaceInfo {
            kind: r.workspace.kind(),
            path: Some(child_cwd.to_string_lossy().into_owned()),
            base_commit: lease_plan.as_ref().map(|p| p.base_commit.clone()),
        };
        let mut identity = Identity::new(driver, r.profile_id.clone());
        observe(
            &mut identity,
            IdentityObservation::Launched {
                model: model.clone(),
                effort: effort.clone(),
            },
        );
        if ignored_effort.is_some() {
            identity.effort = agent_core::delegation::identity::ValueProvenance {
                requested: ignored_effort,
                effective: None,
                source: agent_core::delegation::identity::Provenance::Unsupported,
            };
        }
        super::attest::sanitise_identity(&mut identity);
        let plan=SpawnPlan{driver,identity,workspace,launch_json:serde_json::json!({"model":model,"effort":effort,"capabilities":capabilities,"for_merge":for_merge,"cwd":child_cwd,"source_repo":lease_plan.as_ref().map(|l|&l.source_repo),"branch":lease_plan.as_ref().map(|l|&l.branch),"base_commit":lease_plan.as_ref().map(|l|&l.base_commit)}).to_string(),cwd:child_cwd.to_string_lossy().into_owned(),state:SpawnState::Starting,process_generation:1};
        let accept = self.accept_request(
            caller,
            ToolRequest::Spawn(r.clone()),
            agent_core::delegation::operation::Resolution {
                target: None,
                bound_runs: Vec::new(),
                base_commit: lease_plan.as_ref().map(|l| l.base_commit.clone()),
            },
            AcceptPlan::Spawn(Box::new(plan)),
            warnings,
        );
        let (accepted, _) = self.accept(accept, true).await?;
        let accepted = match accepted {
            Accepted::Replay(r) => return super::ops::replay_value(r),
            Accepted::New(a) => a,
        };
        let worker = accepted
            .worker
            .clone()
            .ok_or_else(|| error(ErrorCode::InternalError, "spawn accepted without a worker"))?;
        tracing::info!(
            %worker,
            parent = %caller,
            ?driver,
            mode = ?r.task_mode,
            run = ?accepted.run.as_ref().map(|r| r.to_string()),
            "delegated worker spawned"
        );
        slot.bind(&worker);
        #[cfg(test)]
        {
            let hold = self.state.borrow().hold_before_insert.clone();
            while hold.as_ref().is_some_and(|h| h.get()) {
                gtk4::glib::timeout_future(std::time::Duration::from_millis(5)).await;
            }
        }
        let lease = if let Some(plan) = lease_plan {
            let make = move || {
                if for_merge {
                    super::workspace::create_merge_lease(&plan)
                } else {
                    super::workspace::create_lease(&plan)
                }
            };
            match gtk4::gio::spawn_blocking(make).await {
                Ok(Ok(l)) => Some(l),
                _ => {
                    self.persist_worker_failure(
                        worker.clone(),
                        accepted.run.clone(),
                        Some(accepted.operation.clone()),
                        error(
                            ErrorCode::UnsupportedWorkspace,
                            "cannot create child worktree",
                        ),
                        true,
                    )
                    .await;
                    return Ok(accepted.receipt);
                }
            }
        } else {
            None
        };
        let wid = worker.clone();
        let admin = lease.as_ref().and_then(|lease| lease.admin.clone());
        let prepared = self
            .services
            .durable("prepare child backing thread", move |s| {
                if let Some(admin) = &admin {
                    s.set_delegation_worktree_admin(wid.as_str(), admin)?;
                }
                let row = s
                    .delegation_worker(wid.as_str())?
                    .ok_or(agent_kit::store::StoreError::WriterGone)?;
                let thread = row
                    .backing_thread_id
                    .as_deref()
                    .ok_or(agent_kit::store::StoreError::WriterGone)?;
                let provider = s.add_provider_thread(thread, driver.info().key, "default")?;
                Ok((row, provider))
            })
            .await;
        let (row, provider) = match prepared {
            Ok(prepared) => prepared,
            Err(e) => {
                self.persist_worker_failure(
                    worker.clone(),
                    accepted.run.clone(),
                    Some(accepted.operation.clone()),
                    e,
                    true,
                )
                .await;
                return Ok(accepted.receipt);
            }
        };
        let scope = lease
            .as_ref()
            .map(super::workspace::scope)
            .unwrap_or_else(|| WorkspaceScope::Shared {
                root: child_cwd.to_string_lossy().into_owned(),
            });
        let sandboxed = sandboxed_for(
            (self.services.sandboxed_commands)(),
            driver,
            r.task_mode,
            &scope,
            capabilities.as_deref(),
            Some(profile.args.as_slice()),
            Some(&resolved.env),
        );
        let sandboxed = self
            .managed_keeps(&root, driver, r.task_mode, sandboxed.filter(|_| !for_merge))
            .await;
        let spec = ChildSpec {
            worker: worker.clone(),
            root: root.clone(),
            parent: caller.clone(),
            depth: depth as u8,
            profile,
            driver,
            mode: r.task_mode,
            capabilities,
            model,
            effort,
            scope,
            cwd: child_cwd,
            thread: row.backing_thread_id.clone().unwrap_or_default(),
            provider,
            lease,
            resume: None,
            for_merge,
            sandboxed,
            sandbox_since: super::authority::sandbox_withdrawals(),
        };
        let mut runtime = self.worker_rt(row, root, spec.cwd.clone());
        runtime.run = accepted.run.clone();
        runtime.readback = super::readback::Readback::child(driver, r.task_mode)
            .with_capabilities(spec.capabilities.clone())
            .with_child_mcp(child_mcp.clone())
            .with_shared_mcp(self.codex_mcp_folder(&spec).is_some())
            .with_sandboxed(spec.sandboxed)
            .with_files_only(for_merge);
        runtime.pending = Some(DelegatedInput {
            operation: accepted.operation.clone(),
            epoch,
            source: InputSource::Task,
            from: caller.clone(),
            from_label: self.state.borrow().workers[caller].row.name.clone(),
            text: agent_core::redact::redact(&r.task),
            plan: agent_core::delegation::mailbox::DeliveryPlan::StartTurn,
            tag: accepted.operation.to_string(),
        });
        {
            let mut state = self.state.borrow_mut();
            state.workers.insert(worker.clone(), runtime);
            state.child_specs.insert(worker.clone(), spec.clone());
            state.dispatching.insert(accepted.operation.clone());
        }
        if let Some(run) = &accepted.run {
            self.note_run_started(run);
        }
        self.notify_registry();
        self.notify_spoke(caller, &worker);
        let prepared = self
            .prepare_launch(&spec, ProcessGeneration(1), child_mcp)
            .await;
        match prepared {
            Ok(()) => {
                if let Err(e) =
                    self.dispatch_check(caller, &worker, epoch, accepted.run.as_ref(), None)
                {
                    self.fail_worker(&worker, e);
                } else {
                    if let Err(e) = self.build_child(&spec) {
                        self.fail_worker(&worker, e);
                        return Ok(accepted.receipt);
                    }
                    if driver == Driver::Claude {
                        self.send_bootstrap(&worker);
                    }
                    self.arm_startup(&worker, ProcessGeneration(1));
                }
            }
            Err(e) => self.fail_worker(&worker, e),
        }
        drop(slot);
        self.notify_registry();
        Ok(accepted.receipt)
    }
    /// Returns the root thread's folder.
    pub(super) fn root_folder(&self, root: &WorkerId) -> Option<String> {
        let state = self.state.borrow();
        let cwd = state.workers.get(root)?.cwd.to_str()?;
        std::path::Path::new(cwd)
            .is_absolute()
            .then(|| cwd.to_owned())
    }

    /// The folder to share MCP servers into, for a Codex child that takes them.
    fn codex_mcp_folder(&self, spec: &ChildSpec) -> Option<String> {
        shares_codex_mcp(
            spec.driver,
            spec.mode,
            &spec.profile,
            spec.capabilities.as_deref(),
        )
        .then(|| self.root_folder(&spec.root))
        .flatten()
    }

    /// What [`Supervisor::load_project_instructions`] read for this worker's next process.
    fn project_instructions(&self, worker: &WorkerId) -> Option<String> {
        self.state
            .borrow()
            .workers
            .get(worker)
            .and_then(|w| w.project_instructions.clone())
    }

    /// What [`Supervisor::resolve_codex_folder`] read for this worker's next process.
    fn real_folders(&self, worker: &WorkerId) -> Vec<String> {
        self.state
            .borrow()
            .workers
            .get(worker)
            .map(|w| w.real_folders.clone())
            .unwrap_or_default()
    }

    /// Reads where a Codex worker's folder really is, or refuses the launch.
    async fn resolve_codex_folder(&self, spec: &ChildSpec) -> Result<(), ToolError> {
        if spec.driver != Driver::Codex {
            return Ok(());
        }
        let cwd = spec.cwd.to_string_lossy().into_owned();
        let read = gtk4::gio::spawn_blocking(move || {
            agent_core::delegation::launch::codex_real_folders(&cwd, cfg!(windows), |folder| {
                let real = std::fs::canonicalize(folder).ok()?;
                real.to_str().map(str::to_owned)
            })
        })
        .await
        .unwrap_or_else(|_| Err("the worker's folder could not be read".to_owned()));
        let folders = read.map_err(|why| error(ErrorCode::UnsupportedWorkspace, &why))?;
        if let Some(w) = self.state.borrow_mut().workers.get_mut(&spec.worker) {
            w.real_folders = folders;
        }
        Ok(())
    }

    /// The supervisor's record of the worktree a worker runs in.
    fn lease_holding(&self, spec: &ChildSpec) -> Option<super::workspace::WorktreeLease> {
        spec.lease.clone().or_else(|| {
            self.state
                .borrow()
                .child_specs
                .values()
                .filter_map(|other| other.lease.as_ref())
                .find(|lease| spec.cwd.starts_with(&lease.worktree))
                .cloned()
        })
    }

    /// Reads a Codex worker's repository instruction files.
    pub(super) async fn load_project_instructions(&self, spec: &ChildSpec) {
        if spec.driver != Driver::Codex {
            return;
        }
        let (Some(resolved), Some(folder)) = (
            (self.services.resolve)(&spec.profile),
            self.root_folder(&spec.root),
        ) else {
            return;
        };
        let (env, cwd, lease) = (resolved.env, spec.cwd.clone(), self.lease_holding(spec));
        let read = gtk4::gio::spawn_blocking(move || {
            let child = crate::codex_home::child_env(&crate::codex_home::Inputs {
                inherited: std::env::vars().collect(),
                shell_path: None,
                env_file: env.env,
                clear: env.unset,
            });
            let home = crate::codex_home::resolve(&child).ok();
            agent_kit::codex_docs::codex_project_instructions(
                home.as_deref(),
                std::path::Path::new(&folder),
                &cwd,
                lease.as_ref().map(|l| agent_kit::codex_docs::WorkerTree {
                    worktree: &l.worktree,
                    source_repo: &l.source_repo,
                }),
            )
        })
        .await;
        let Ok(mut read) = read else {
            tracing::warn!("reading a worker's repository instructions failed");
            return;
        };
        if let Some(w) = self.state.borrow_mut().workers.get_mut(&spec.worker) {
            w.project_instructions = read.text.take();
            w.pending_notices.append(&mut read.notices);
        }
    }

    pub(super) async fn prepare_launch(
        self: &Rc<Self>,
        spec: &ChildSpec,
        generation: ProcessGeneration,
        child_mcp: agent_core::delegation::launch::ChildMcpGrants,
    ) -> Result<(), ToolError> {
        #[cfg(test)]
        {
            let hold = self.state.borrow().hold_launch.clone();
            while hold.as_ref().is_some_and(|h| h.get()) {
                gtk4::glib::timeout_future(std::time::Duration::from_millis(5)).await;
            }
        }
        self.recheck_lease(&spec.worker).await?;
        #[cfg(test)]
        {
            let hold = self.state.borrow().hold_checked_launch.clone();
            while hold.as_ref().is_some_and(|h| h.get()) {
                gtk4::glib::timeout_future(std::time::Duration::from_millis(5)).await;
            }
        }
        self.resolve_codex_folder(spec).await?;
        if spec.driver == Driver::Agy {
            self.recheck_agy(&spec.worker).await?;
        }
        self.stage_with_child_mcp(&spec.worker, generation, &spec.profile, child_mcp)
            .await?;
        self.load_project_instructions(spec).await;
        self.recheck_lease(&spec.worker).await
    }
    /// Verifies the worktree a worker is about to start in, and records which one it is.
    pub(super) async fn recheck_lease(&self, worker: &WorkerId) -> Result<(), ToolError> {
        let held = {
            let state = self.state.borrow();
            let spec = state.child_specs.get(worker);
            spec.and_then(|spec| Some((spec.lease.clone()?, spec.for_merge)))
        };
        let Some((mut lease, for_merge)) = held else {
            return Ok(());
        };
        let unrecorded = lease.admin.is_none();
        let admin = gtk4::gio::spawn_blocking(move || {
            let admin = super::workspace::admin_of(&lease)?;
            lease.admin = Some(admin.clone());
            super::workspace::verify_launch(&lease, for_merge).map(|()| admin)
        })
        .await
        .map_err(|_| {
            error(
                ErrorCode::UnsupportedWorkspace,
                "lease verification worker failed",
            )
        })??;
        if unrecorded {
            if let Some(lease) = self
                .state
                .borrow_mut()
                .child_specs
                .get_mut(worker)
                .and_then(|spec| spec.lease.as_mut())
            {
                lease.admin = Some(admin.clone());
            }
            let worker = worker.clone();
            self.services
                .write("record a worker's worktree", None, true, move |s| {
                    s.set_delegation_worktree_admin(worker.as_str(), &admin)
                });
        }
        Ok(())
    }
    pub(super) fn build_child(
        self: &Rc<Self>,
        spec: &ChildSpec,
    ) -> Result<Rc<ChatSession>, ToolError> {
        let resolved = (self.services.resolve)(&spec.profile).ok_or_else(|| {
            error(
                ErrorCode::ProviderUnavailable,
                "child environment is unavailable",
            )
        })?;
        let sandboxed = spec
            .sandboxed
            .filter(|_| env_keeps_sandbox(spec.driver, &resolved.env, inherited_var));
        if sandboxed.is_none() && spec.sandboxed.is_some() {
            if let Some(stored) = self.state.borrow_mut().child_specs.get_mut(&spec.worker) {
                stored.sandboxed = None;
            }
        }
        let weak = self.weak.clone();
        let worker = spec.worker.clone();
        let epoch = self.epoch(&spec.parent).unwrap_or(AuthorityEpoch(u64::MAX));
        let root = spec.root.clone();
        let parent = spec.parent.clone();
        let policy_revision = self
            .state
            .borrow()
            .roots
            .get(&root)
            .map_or(0, |r| r.row.policy_revision.max(0) as u64);
        let inherited = InheritedAuthority {
            worker: worker.clone(),
            root,
            parent: Some(parent.clone()),
            epoch,
            policy_revision,
            mode_ceiling: spec.mode.as_mode(),
            depth: spec.depth,
            workspace: spec.scope.clone(),
        };
        let live_worker = worker.clone();
        let live = Rc::new(move || {
            let Some(s) = weak.upgrade() else {
                return LiveAuthority {
                    valid: false,
                    bootstrap: false,
                    parent_mode: agent_core::adapter::Mode::Plan,
                    root_bypass: false,
                };
            };
            let current = s.epoch(&live_worker).ok();
            let valid = current.is_some()
                && current
                    == s.state
                        .borrow()
                        .workers
                        .get(&live_worker)
                        .and_then(|w| w.token.as_ref().map(|t| t.epoch));
            let (ready, bootstrap) = {
                let state = s.state.borrow();
                state
                    .workers
                    .get(&live_worker)
                    .map(|w| (w.readback.ready, w.readback.bootstrap))
                    .unwrap_or((false, false))
            };
            LiveAuthority {
                valid: valid && ready,
                bootstrap,
                parent_mode: s.principal_mode(&parent),
                root_bypass: s.root_bypass(&live_worker),
            }
        });
        let child_mcp = self
            .state
            .borrow()
            .workers
            .get(&worker)
            .map(|w| w.child_mcp.clone())
            .unwrap_or_default();
        let gate = Rc::new(super::authority::ChildAuthority::new(AuthorityParams {
            inherited,
            driver: spec.driver,
            task_mode: spec.mode,
            capabilities: spec.capabilities.clone(),
            files_only: spec.for_merge,
            home: authority_home(&resolved.env),
            live,
            child_mcp,
            sandboxed,
            sandbox_live: self.sandbox_live(&worker),
            claude_sandbox_broken: Rc::new(super::authority::claude_sandbox_broken),
        }));
        let publisher = Rc::new(super::publish::Publisher::new(
            self.weak.clone(),
            worker.clone(),
        ));
        let sink: EnvelopeSink = Rc::new(|_| {});
        let mut env = resolved.env;
        for name in agent_core::delegation::env::STRIP_ON_SPAWN {
            if !env.unset.iter().any(|n| n == name) {
                env.unset.push(name.into());
            }
        }
        if spec.driver == Driver::Claude {
            bound_mcp_wait(&mut env);
        }
        if spec.for_merge {
            env.env.extend(agent_kit::git::quiet_env());
        }
        let open = OpenSession {
            program: resolved.program.clone(),
            extra_args: resolved.extra_args,
            cwd: spec.cwd.to_string_lossy().into_owned(),
            model: spec.model.clone(),
            effort: spec.effort.clone(),
            mode: spec.mode.as_mode(),
            resume: spec.resume.clone(),
            new_session_id: (spec.driver == Driver::Claude && spec.resume.is_none())
                .then(|| gtk4::glib::uuid_string_random().to_string()),
            forced_permissive: false,
            delegation: None,
        };
        let generation_base = self.state.borrow().workers[&worker].generation;
        let adapter: Box<dyn agent_core::adapter::Adapter> = match spec.driver {
            Driver::Local => Box::new(
                agent_core::local_agent::LocalAdapter::new()
                    .with_context(
                        resolved
                            .local_context
                            .clone()
                            .unwrap_or_default()
                            .for_delegated_child(),
                    )
                    .with_child_policy(agent_core::local_agent::LocalChildPolicy {
                        task_mode: spec.mode,
                        capabilities: spec.capabilities.clone(),
                    }),
            ),
            driver => (self.services.make_adapter)(driver, &resolved.program),
        };
        let session = ChatSession::with_options(
            adapter,
            open,
            SessionStore {
                handle: self.services.handle.clone(),
                provider: Some(Some(spec.provider.clone())),
            },
            spec.thread.clone(),
            sink,
            env,
            SessionOptions {
                generation_base,
                hooks: Some(Rc::new(super::attest::Hooks {
                    supervisor: self.weak.clone(),
                    worker: worker.clone(),
                })),
                child: Some(ChildPolicy {
                    gate,
                    publish: publisher,
                    mode: spec.mode.as_mode(),
                    sandboxed: sandboxed.map(|commands| super::seam::ChildSandbox {
                        commands,
                        live: self.sandbox_live(&worker),
                        withdrawn: self.sandbox_withdrawn(&worker),
                    }),
                }),
            },
        );
        session.set_delegation_worker(worker.clone());
        session.share_child_mcp(self.codex_mcp_folder(spec));
        session.set_project_instructions(self.project_instructions(&spec.worker));
        session.set_real_folders(self.real_folders(&spec.worker));
        session.set_launched_server(resolved.source.clone().map(|source| source.provider));
        session.set_launched_free(resolved.free);
        let notices = if let Some(w) = self.state.borrow_mut().workers.get_mut(&worker) {
            w.session = Some(session.clone());
            std::mem::take(&mut w.pending_notices)
        } else {
            Vec::new()
        };
        for notice in notices {
            session.note(notice);
        }
        Ok(session)
    }
    pub(super) fn send_bootstrap(&self, worker: &WorkerId) {
        let data = {
            let state = self.state.borrow();
            state
                .workers
                .get(worker)
                .and_then(|w| Some((w.session()?, w.pending.clone()?)))
        };
        if let Some((session, mut input)) = data {
            input.source = InputSource::Bootstrap;
            input.text =
                "agent-terminal startup check: reply with exactly OK and do not use any tool."
                    .into();
            let _ = session.deliver_delegated(input);
        }
    }
    pub(super) fn arm_startup(self: &Rc<Self>, worker: &WorkerId, generation: ProcessGeneration) {
        let deadline = self.startup_deadline();
        let startup = {
            let mut state = self.state.borrow_mut();
            let Some(w) = state.workers.get_mut(worker) else {
                return;
            };
            w.startups += 1;
            w.startups
        };
        let sup = self.weak.clone();
        let worker = worker.clone();
        let started = std::time::Instant::now();
        gtk4::glib::spawn_future_local(async move {
            loop {
                gtk4::glib::timeout_future(STARTUP_TICK).await;
                let Some(s) = sup.upgrade() else {
                    return;
                };
                let step = {
                    let mut state = s.state.borrow_mut();
                    let Some(w) = state
                        .workers
                        .get_mut(&worker)
                        .filter(|w| w.generation <= generation && w.startups == startup)
                        .filter(|w| !w.readback.settled())
                    else {
                        return;
                    };
                    let hello = w.token.as_ref().is_some_and(|t| t.live_conn.is_some());
                    let elapsed = started.elapsed();
                    if elapsed >= deadline {
                        w.readback.hello_timeout(hello)
                    } else if elapsed >= CONNECTED_RELEASE {
                        w.readback.release_connected(hello)
                    } else {
                        super::readback::Step::Wait
                    }
                };
                s.readback_step(&worker, step);
            }
        });
    }

    /// How long a child has to become ready.
    fn startup_deadline(&self) -> std::time::Duration {
        self.state
            .borrow()
            .startup_deadline
            .unwrap_or(STARTUP_DEADLINE)
    }

    /// Claims the one report `run`'s end gets, or returns false if it was claimed.
    pub(super) fn claim_run_end(
        &self,
        worker: &WorkerId,
        run: &agent_core::delegation::RunId,
    ) -> bool {
        let mut state = self.state.borrow_mut();
        let Some(w) = state.workers.get_mut(worker) else {
            return true;
        };
        w.told_run.replace(run.clone()).as_ref() != Some(run)
    }
    /// Claims the one report a worker's failure or death gets, with its open run's if it has one.
    pub(super) fn claim_failure(
        &self,
        worker: &WorkerId,
        run: Option<&agent_core::delegation::RunId>,
    ) -> bool {
        let fresh = {
            let mut state = self.state.borrow_mut();
            let Some(w) = state.workers.get_mut(worker) else {
                return true;
            };
            let generation = w.generation;
            w.told_generation.replace(generation) != Some(generation)
        };
        match run {
            Some(run) => self.claim_run_end(worker, run),
            None => fresh,
        }
    }
    /// Stores a worker's failure, with a report of it when `tell` is set.
    pub(super) async fn persist_worker_failure(
        self: &Rc<Self>,
        worker: WorkerId,
        run: Option<agent_core::delegation::RunId>,
        operation: Option<agent_core::delegation::OperationId>,
        e: ToolError,
        tell: bool,
    ) {
        let reason = format!("worker failed: {}", e.message);
        let notice = self.publication(
            &worker,
            agent_core::event::Envelope::new(agent_core::event::Event::Notice {
                text: reason.clone(),
            }),
            Some(EventCategory::Lifecycle),
        );
        let failed = self
            .services
            .durable("fail delegated worker", move |s| {
                let at = super::supervisor::now();
                let mut parent = None;
                if let Some(run) = run {
                    s.end_delegation_run_if_open(run.as_str(), "failed", Some(&e.message), at)?;
                }
                if s.delegation_worker(worker.as_str())?
                    .is_some_and(|w| w.state != "closed")
                {
                    s.set_delegation_worker_state(worker.as_str(), "failed", Some(&e.message), at)?;
                    if let Some(notice) = &notice {
                        s.publish_delegation_event(notice)?;
                    }
                    if tell {
                        let text = format!("[The worker failed: {}]", e.message);
                        parent = s.report_worker_trouble(&worker, &text)?;
                    }
                }
                if let Some(operation) = operation {
                    s.record_delegation_dispatch(&operation, &DispatchFact::Failed(e))?;
                }
                Ok(parent)
            })
            .await;
        if let Ok(Some(parent)) = &failed {
            self.notify_reports(parent);
        }
        if failed.is_err() {
            (self.services.report)("Delegated worker stopped, but its failure state could not be committed. Its durable outcome remains unknown.");
        }
    }
    /// Ends the open run of each stopped worker as interrupted.
    pub(super) fn interrupt_open_runs(self: &Rc<Self>, workers: &[WorkerId]) {
        let ended: Vec<_> = {
            let mut state = self.state.borrow_mut();
            workers
                .iter()
                .filter_map(|id| {
                    let w = state.workers.get_mut(id)?;
                    let run = w.run.take()?;
                    w.last_run = Some(run.clone());
                    Some((id.clone(), run))
                })
                .collect()
        };
        if ended.is_empty() {
            return;
        }
        for (worker, run) in &ended {
            self.log_run_end(
                worker,
                run,
                agent_core::delegation::lifecycle::RunState::Interrupted,
                None,
                None,
            );
        }
        let runs: Vec<_> = ended.into_iter().map(|(_, run)| run).collect();
        let sup = self.clone();
        gtk4::glib::spawn_future_local(async move {
            let ended = sup
                .services
                .durable("interrupt stopped delegated runs", move |s| {
                    let at = super::supervisor::now();
                    for run in &runs {
                        s.end_delegation_run_if_open(
                            run.as_str(),
                            "interrupted",
                            Some("stopped"),
                            at,
                        )?;
                    }
                    Ok(())
                })
                .await;
            if ended.is_err() {
                (sup.services.report)("Delegated workers stopped, but their runs could not be closed. Their durable outcome remains unknown.");
            }
        });
    }
    /// Tells `worker`'s read-back that its session withdrew its sandbox.
    pub(super) fn sandbox_withdrawn(&self, worker: &WorkerId) -> Rc<dyn Fn()> {
        let weak = self.weak.clone();
        let worker = worker.clone();
        Rc::new(move || {
            let tell = {
                let weak = weak.clone();
                let worker = worker.clone();
                move || {
                    let Some(s) = weak.upgrade() else {
                        return true;
                    };
                    let Ok(mut state) = s.state.try_borrow_mut() else {
                        return false;
                    };
                    if let Some(w) = state.workers.get_mut(&worker) {
                        w.readback.sandbox_withdrawn();
                    }
                    true
                }
            };
            if !tell() {
                gtk4::glib::idle_add_local_full(gtk4::glib::Priority::HIGH, move || {
                    if tell() {
                        gtk4::glib::ControlFlow::Break
                    } else {
                        gtk4::glib::ControlFlow::Continue
                    }
                });
            }
        })
    }

    /// Whether `worker`'s sandboxed commands still hold, read live by its gate and its session.
    pub(super) fn sandbox_live(&self, worker: &WorkerId) -> Rc<dyn Fn() -> bool> {
        let weak = self.weak.clone();
        let worker = worker.clone();
        Rc::new(move || {
            let Some(s) = weak.upgrade() else {
                return false;
            };
            let Ok(state) = s.state.try_borrow() else {
                return (s.services.sandboxed_commands)();
            };
            state.child_specs.get(&worker).is_some_and(|spec| {
                spec.sandboxed.is_some() && s.sandbox_setting_holds(spec.sandbox_since)
            })
        })
    }

    /// The setting is on, and has not been turned off.
    pub(super) fn sandbox_setting_holds(&self, since: u64) -> bool {
        (self.services.sandboxed_commands)() && super::authority::sandbox_withdrawals() == since
    }

    /// Before a worker's next process.
    pub(super) fn narrow_sandbox(&self, spec: &mut ChildSpec) {
        if spec.sandboxed.is_none() {
            return;
        }
        let env = (self.services.resolve)(&spec.profile).map(|r| r.env);
        let holds = self.sandbox_setting_holds(spec.sandbox_since)
            && !(spec.driver == Driver::Claude && super::authority::claude_sandbox_broken())
            && !managed_rules_out(spec.driver, spec.mode)
            && sandboxed_for(
                true,
                spec.driver,
                spec.mode,
                &spec.scope,
                spec.capabilities.as_deref(),
                Some(spec.profile.args.as_slice()),
                env.as_ref(),
            )
            .is_some();
        if !holds {
            tracing::info!(worker = %spec.worker, "a worker's commands ask again from its next process");
            spec.sandboxed = None;
            self.state
                .borrow_mut()
                .child_specs
                .insert(spec.worker.clone(), spec.clone());
        }
    }

    /// A Claude plan worker's sandboxed commands, if managed settings allow them.
    pub(super) async fn managed_keeps(
        &self,
        root: &WorkerId,
        driver: Driver,
        mode: TaskMode,
        sandboxed: Option<agent_core::delegation::sandbox::SandboxedCommands>,
    ) -> Option<agent_core::delegation::sandbox::SandboxedCommands> {
        if sandboxed.is_none() || driver != Driver::Claude || mode != TaskMode::Plan {
            return sandboxed;
        }
        match super::managed::refresh_claude_managed().await {
            None => sandboxed,
            Some(why) => {
                self.managed_notice(root, &why);
                None
            }
        }
    }

    /// Tells `root`'s thread that managed settings refuse plan workers' commands.
    fn managed_notice(&self, root: &WorkerId, why: &str) {
        let Some(text) = super::managed::notice(root.as_str(), why) else {
            return;
        };
        let session = self
            .state
            .borrow()
            .workers
            .get(root)
            .and_then(|w| w.session());
        if let Some(session) = session {
            session.note(text);
        }
    }

    /// A command result of `worker` says Claude's command sandbox cannot run on this system.
    pub(super) fn claude_sandbox_failed(self: &Rc<Self>, worker: &WorkerId) {
        let root_session = {
            let state = self.state.borrow();
            let sandboxed = state
                .child_specs
                .get(worker)
                .is_some_and(|spec| spec.driver == Driver::Claude && spec.sandboxed.is_some());
            if !sandboxed {
                return;
            }
            state
                .workers
                .get(worker)
                .and_then(|w| state.workers.get(&w.root))
                .and_then(|root| root.session())
        };
        if !super::authority::mark_claude_sandbox_broken() {
            return;
        }
        tracing::warn!(%worker, "Claude's command sandbox cannot run on this system; worker commands ask again, plan workers' are refused");
        if let Some(session) = root_session {
            session.note(CLAUDE_SANDBOX_BROKEN_NOTICE.to_owned());
        }
    }

    pub(super) fn fail_worker(self: &Rc<Self>, worker: &WorkerId, e: ToolError) {
        tracing::warn!(%worker, code = %e.code, reason = %e.message, "delegated worker failed");
        let data = {
            let mut state = self.state.borrow_mut();
            state.workers.get_mut(worker).map(|w| {
                let is_root = w.row.parent_id.is_none();
                w.row.state = "failed".into();
                w.row.delegation_reason = Some(e.message.clone());
                w.row.last_activity = Some(e.message.clone());
                let run = w.run.take();
                w.last_run = run.clone();
                w.token = None;
                w.child_mcp.borrow_mut().clear();
                if is_root {
                    w.registration_off = true;
                }
                let root_session = is_root.then(|| w.session()).flatten();
                (run, w.pending.take(), w.root.clone(), root_session)
            })
        };
        if let Some((run, pending, root, root_session)) = data {
            let tell = self.claim_failure(worker, run.as_ref());
            if let Some(session) = &root_session {
                session.note(format!(
                    "Sub-agents are unavailable in this thread: {}. The agent keeps running \
                     without them.",
                    e.message
                ));
            }
            if let Some(run) = &run {
                self.log_run_end(
                    worker,
                    run,
                    agent_core::delegation::lifecycle::RunState::Failed,
                    None,
                    None,
                );
            }
            let sessions = {
                let state = self.state.borrow();
                state
                    .workers
                    .iter()
                    .filter(|(id, _)| self.visible(worker, id, true))
                    .filter(|(_, w)| w.row.parent_id.is_some())
                    .filter_map(|(id, w)| Some((id.clone(), w.session()?)))
                    .collect::<Vec<_>>()
            };
            self.begin_revoke(
                &root,
                agent_core::delegation::authority::RevocationEvent::GenerationExited(
                    worker.clone(),
                ),
            );
            let mut stopped = Vec::with_capacity(sessions.len());
            for (id, session) in sessions {
                session.expire_approvals("Delegated worker failed");
                session.shutdown(true);
                stopped.push(id);
            }
            self.interrupt_open_runs(&stopped);
            let operation = pending.as_ref().map(|p| p.operation.clone());
            if let Some(input) = pending {
                self.state.borrow_mut().dispatching.remove(&input.operation);
            }
            let sup = self.clone();
            let worker = worker.clone();
            gtk4::glib::spawn_future_local(async move {
                sup.persist_worker_failure(worker, run, operation, e, tell)
                    .await;
            });
        }
        self.notify_registry();
    }
}

/// Whether a Codex child inherits the user's MCP servers.
fn shares_codex_mcp(
    driver: Driver,
    mode: TaskMode,
    profile: &Profile,
    declared: Option<&[agent_core::delegation::authority::Capability]>,
) -> bool {
    driver == Driver::Codex
        && profile.share_mcp_with_workers
        && agent_core::delegation::authority::inherits_mcp(mode, declared)
}

/// Validates and freezes the explicit child MCP grants for one Claude child generation.
fn snapshot_child_mcp(
    driver: Driver,
    profile: &Profile,
) -> Result<agent_core::delegation::launch::ChildMcpGrants, ToolError> {
    if driver != Driver::Claude {
        return Ok(agent_core::delegation::launch::ChildMcpGrants::default());
    }
    agent_core::delegation::launch::ChildMcpGrants::try_from_servers(
        profile.child_mcp_servers.clone(),
    )
    .map_err(|reason| error(ErrorCode::InvalidArgument, &reason))
}

/// Resolves the Claude configuration JSON path.
pub(super) fn claude_json_path(env: &crate::agent_proc::AgentEnv) -> Option<PathBuf> {
    let child = crate::agent_home::child_env(env);
    claude_json_path_in_child(&child)
}

fn claude_json_path_in_child(child: &[(String, String)]) -> Option<PathBuf> {
    if let Some(dir) = crate::codex_home::get(child, "CLAUDE_CONFIG_DIR").filter(|s| !s.is_empty())
    {
        let path = PathBuf::from(agent_kit::paths::expand_tilde(dir));
        if path.is_absolute() {
            return Some(path.join(".claude.json"));
        }
    }
    crate::agent_home::home_in_child(child).map(|home| home.join(".claude.json"))
}

/// The home whose dotfiles a child's authority keeps out of automatic grants.
fn authority_home(env: &crate::agent_proc::AgentEnv) -> Option<PathBuf> {
    crate::agent_home::effective_home(env).or_else(|| raw_home(env, std::env::var_os("HOME")))
}

/// The child's `HOME` as given.
fn raw_home(
    env: &crate::agent_proc::AgentEnv,
    inherited: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    env.env
        .iter()
        .rev()
        .find(|(name, _)| name == "HOME")
        .map(|(_, value)| PathBuf::from(value))
        .or_else(|| {
            (!env.unset.iter().any(|name| name == "HOME"))
                .then(|| inherited.map(PathBuf::from))
                .flatten()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_proc::AgentEnv;

    #[test]
    fn an_unprovable_home_keeps_the_raw_value_for_the_dotfile_protection() {
        for value in ["/app/../profile", "relative", ""] {
            let env = AgentEnv {
                env: vec![("HOME".into(), value.into())],
                unset: vec![],
            };
            assert_eq!(crate::agent_home::effective_home(&env), None, "{value}");
            assert_eq!(authority_home(&env), Some(PathBuf::from(value)), "{value}");
        }
        let proven = AgentEnv {
            env: vec![("HOME".into(), "/profile/home".into())],
            unset: vec!["HOME".into()],
        };
        assert_eq!(authority_home(&proven), Some("/profile/home".into()));
    }

    /// A Claude worker is judged on the environment its process gets.
    #[test]
    fn a_claude_worker_is_judged_on_the_environment_it_starts_with() {
        let plugins = "CLAUDE_CODE_PLUGIN_DIRS";
        let none = |_: &str| None;
        let inherited = |name: &str| (name == plugins).then(|| "/plugins".to_owned());
        let env = |env: &[(&str, &str)], unset: &[&str]| AgentEnv {
            env: env
                .iter()
                .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                .collect(),
            unset: unset.iter().map(|n| (*n).to_owned()).collect(),
        };
        let profile = env(&[(plugins, "/plugins")], &[plugins]);
        assert!(!env_keeps_sandbox(Driver::Claude, &profile, none));
        let settings_dir = env(&[("CLAUDE_CONFIG_DIR", "/elsewhere")], &[]);
        assert!(!env_keeps_sandbox(Driver::Claude, &settings_dir, none));
        assert!(!env_keeps_sandbox(
            Driver::Claude,
            &env(&[], &[]),
            inherited
        ));
        let unrelated = env(&[("ANTHROPIC_MODEL", "m"), ("PATH", "/usr/bin")], &[]);
        assert!(env_keeps_sandbox(Driver::Claude, &unrelated, none));
        assert!(env_keeps_sandbox(
            Driver::Claude,
            &env(&[], &[plugins]),
            inherited
        ));
        assert!(env_keeps_sandbox(
            Driver::Claude,
            &env(&[(plugins, "")], &[]),
            inherited
        ));
        assert!(env_keeps_sandbox(Driver::Codex, &profile, inherited));
        let lease = WorkspaceScope::Lease {
            worktree: "/w".into(),
            source_repo: "/r".into(),
            base_commit: "abc".into(),
            allowed_relative: Vec::new(),
        };
        let decide = |e: Option<&AgentEnv>| {
            sandboxed_for(
                true,
                Driver::Claude,
                TaskMode::Ask,
                &lease,
                None,
                Some(&[]),
                e,
            )
        };
        assert!(decide(Some(&profile)).is_none());
        assert!(decide(None).is_none());
        assert!(decide(Some(&env(
            &[],
            &agent_core::delegation::sandbox::CLAUDE_ENV_BLOCKING_SANDBOX
        )))
        .is_some());
    }

    #[test]
    fn the_raw_home_is_the_last_profile_value_else_the_inherited_one_unless_unset() {
        let mut env = AgentEnv::default();
        assert_eq!(raw_home(&env, Some("/app".into())), Some("/app".into()));
        assert_eq!(raw_home(&env, None), None);
        env.unset.push("HOME".into());
        assert_eq!(raw_home(&env, Some("/app".into())), None);
        env.env.push(("HOME".into(), "/first".into()));
        env.env.push(("HOME".into(), "/last".into()));
        assert_eq!(raw_home(&env, Some("/app".into())), Some("/last".into()));
    }

    #[test]
    fn a_claude_childs_wait_for_a_server_is_short_unless_the_user_set_one() {
        let bounded = |env: &[(&str, &str)]| {
            let mut env = crate::agent_proc::AgentEnv {
                env: env
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect(),
                unset: vec![CLAUDE_MCP_TIMEOUT_VAR.into()],
            };
            bound_mcp_wait(&mut env);
            env.lookup(CLAUDE_MCP_TIMEOUT_VAR)
        };
        assert_eq!(bounded(&[]).as_deref(), Some(CLAUDE_MCP_TIMEOUT_MS));
        assert_eq!(
            bounded(&[(CLAUDE_MCP_TIMEOUT_VAR, "")]).as_deref(),
            Some(CLAUDE_MCP_TIMEOUT_MS)
        );
        assert_eq!(
            bounded(&[(CLAUDE_MCP_TIMEOUT_VAR, "20000")]).as_deref(),
            Some("20000")
        );
    }

    #[test]
    fn only_a_codex_child_that_may_use_the_network_takes_the_users_mcp_servers() {
        use agent_core::delegation::authority::Capability::{Edit, Network};
        let on = Profile::default();
        let off = Profile {
            share_mcp_with_workers: false,
            ..Profile::default()
        };
        let shares = |mode, profile: &Profile, declared| {
            shares_codex_mcp(Driver::Codex, mode, profile, declared)
        };
        for mode in [TaskMode::Ask, TaskMode::AcceptEdits] {
            assert!(shares(mode, &on, None), "{mode:?}");
        }
        assert!(!shares(TaskMode::Plan, &on, None));
        for mode in TaskMode::ALL {
            assert!(shares(mode, &on, Some(&[Network])), "{mode:?}");
            assert!(!shares(mode, &on, Some(&[Edit])), "{mode:?}");
            assert!(!shares(mode, &on, Some(&[])), "{mode:?}");
            assert!(!shares(mode, &off, None), "{mode:?}");
        }
        assert!(!shares_codex_mcp(Driver::Claude, TaskMode::Ask, &on, None));
    }

    #[test]
    fn claude_json_path_prefers_claude_config_dir_over_home() {
        let with_dir = vec![
            ("HOME".into(), "/home/alice".into()),
            ("CLAUDE_CONFIG_DIR".into(), "/custom/claude".into()),
        ];
        assert_eq!(
            claude_json_path_in_child(&with_dir),
            Some(PathBuf::from("/custom/claude/.claude.json"))
        );

        let empty_dir = vec![
            ("HOME".into(), "/home/alice".into()),
            ("CLAUDE_CONFIG_DIR".into(), "".into()),
        ];
        assert_eq!(
            claude_json_path_in_child(&empty_dir),
            Some(PathBuf::from("/home/alice/.claude.json"))
        );

        let home_only = vec![("HOME".into(), "/home/alice".into())];
        assert_eq!(
            claude_json_path_in_child(&home_only),
            Some(PathBuf::from("/home/alice/.claude.json"))
        );
    }
}
