use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use agent_core::adapter::{Driver, Mode};
use agent_core::delegation::authority::{Capability, TaskMode};
use agent_core::delegation::wake::WakePolicy;
use agent_core::delegation::wire::{CloseRequest, SpawnRequest, WorkspaceRequest};
use agent_core::delegation::{ErrorCode, IdempotencyKey, ProfileId, ToolError, WorkerId};
use agent_kit::merge_queue::{Ask, Reply, RESOLVE_TIME};
use agent_kit::store::delegation_typed::NewRoot;
use agent_kit::store::StoreError;
use gtk4::glib;

use super::supervisor::{error, opted_in, RootRt, Supervisor};
use crate::config::{profile_driver, Profile};

const POLL: Duration = Duration::from_millis(250);
const ASKS_FOR: Duration = Duration::from_millis(1500);
const NAME_CHARS: usize = 80;

/// Where an agent's work on a merge stands.
enum Work {
    Goes,
    Asks,
    Done,
    Over,
}

/// Returns whether a profile's agent can resolve a merge: it must read files without running a command.
pub(crate) fn can_resolve(profile: &Profile) -> bool {
    opted_in(profile) && profile_driver(profile).is_some_and(|d| d != Driver::Codex)
}

impl Supervisor {
    /// Has one agent work on a merge in a worktree of its own where it may only edit, and says how that ended.
    pub(crate) async fn resolve_merge(
        self: &Rc<Self>,
        ask: &Ask,
        cancel: &AtomicBool,
    ) -> Result<Reply, String> {
        self.resolve_merge_within(ask, cancel, RESOLVE_TIME).await
    }

    /// Runs [`Self::resolve_merge`] with a time limit.
    pub(super) async fn resolve_merge_within(
        self: &Rc<Self>,
        ask: &Ask,
        cancel: &AtomicBool,
        most: Duration,
    ) -> Result<Reply, String> {
        const CLOSING: &str = "The app is closing.";
        let closing = || self.state.borrow().shutting_down;
        let (worker, run) = match self.start_on_merge(ask).await {
            Ok(started) => started,
            Err(_) if closing() => return Err(CLOSING.to_owned()),
            Err(e) => {
                let why = format!("The agent could not be started: {}.", e.message);
                return Ok(Reply::GaveUp(why));
            }
        };
        let began = Instant::now();
        let mut asks = None;
        let end = loop {
            glib::timeout_future(POLL).await;
            if closing() {
                return Err(CLOSING.to_owned());
            }
            if cancel.load(Ordering::Relaxed) {
                break Reply::Cancelled;
            }
            let work = self.merge_work(&worker);
            if !matches!(work, Work::Asks) {
                asks = None;
            }
            match work {
                Work::Done => {
                    if let Some(lease) = self.child_lease(&worker) {
                        return Ok(Reply::Worked(lease.worktree));
                    }
                    break Reply::GaveUp("The agent has no worktree.".to_owned());
                }
                Work::Over => break Reply::GaveUp(self.why_it_ended(&worker, run).await),
                Work::Asks if asks.get_or_insert_with(Instant::now).elapsed() >= ASKS_FOR => {
                    let why = "The agent asked for something only you can answer or allow, so it \
                               was stopped.";
                    break Reply::GaveUp(why.to_owned());
                }
                Work::Goes | Work::Asks if began.elapsed() >= most => {
                    let why = format!(
                        "The agent was not done after {} minutes, so it was stopped.",
                        most.as_secs() / 60
                    );
                    break Reply::GaveUp(why);
                }
                Work::Goes | Work::Asks => {}
            }
        };
        self.close_merge_worker(&worker);
        Ok(end)
    }

    /// Closes the agent that worked in a merge's worktree; a changed worktree is kept.
    pub(crate) fn merge_worktree_read(self: &Rc<Self>, worktree: &Path) {
        let worker = self
            .state
            .borrow()
            .child_specs
            .iter()
            .find(|(_, spec)| spec.lease.as_ref().is_some_and(|l| l.worktree == worktree))
            .map(|(id, _)| id.clone());
        if let Some(worker) = worker {
            self.close_merge_worker(&worker);
        }
    }

    fn close_merge_worker(self: &Rc<Self>, worker: &WorkerId) {
        self.act_as_parent(worker, |sup, caller, worker, key| async move {
            let r = CloseRequest {
                worker_id: worker,
                expected_authority_epoch: None,
                idempotency_key: key,
            };
            sup.close_worker_call(&caller, r).await
        });
    }

    fn merge_work(&self, worker: &WorkerId) -> Work {
        let state = self.state.borrow();
        let Some(w) = state.workers.get(worker) else {
            return Work::Over;
        };
        if w.waiting_on_user() {
            return Work::Asks;
        }
        if w.run.is_some() || w.pending.is_some() || w.preparing || w.dispatching {
            return Work::Goes;
        }
        match w.row.state.as_str() {
            "completed" => Work::Done,
            _ => Work::Over,
        }
    }

    /// Returns why an agent's work ended without an answer, as the store tells it.
    async fn why_it_ended(&self, worker: &WorkerId, run: Option<String>) -> String {
        let id = worker.to_string();
        let said = self
            .services
            .durable("read why an agent ended", move |s| {
                let of_run = match run {
                    Some(run) => s.delegation_run(&run)?.and_then(|r| r.terminal_reason),
                    None => None,
                };
                let of_worker = s.delegation_worker(&id)?.and_then(|w| w.delegation_reason);
                Ok(of_run.or(of_worker))
            })
            .await;
        match said {
            Ok(Some(why)) => format!("The agent ended without an answer: {why}"),
            _ => "The agent ended without an answer.".to_owned(),
        }
    }

    /// Makes a thread for one try at a merge and starts its agent there, as any sub-agent is started.
    async fn start_on_merge(
        self: &Rc<Self>,
        ask: &Ask,
    ) -> Result<(WorkerId, Option<String>), ToolError> {
        let unavailable = |text| error(ErrorCode::ProviderUnavailable, text);
        let invalid = |_| error(ErrorCode::InternalError, "a name is not valid");
        let profile = (self.services.profiles)()
            .into_iter()
            .find(|p| p.id == ask.profile && can_resolve(p))
            .ok_or_else(|| unavailable("the chosen agent is not available for delegation"))?;
        let driver =
            profile_driver(&profile).ok_or_else(|| unavailable("the profile has no agent"))?;
        let profile_id = ProfileId::parse(&profile.id).map_err(invalid)?;
        let caller = self
            .merge_root(ask, &profile, driver, profile_id.clone())
            .await?;
        let request = SpawnRequest {
            profile_id,
            name: short(&format!("Resolve {}", ask.branch)),
            task: ask.task.clone(),
            task_mode: TaskMode::AcceptEdits,
            capabilities: Some(vec![Capability::Edit]),
            model: None,
            effort: None,
            workspace: WorkspaceRequest::IsolatedWorktree {
                base: Some(ask.start.clone()),
            },
            wake: Some(WakePolicy::None),
            expected_authority_epoch: None,
            idempotency_key: IdempotencyKey::parse(&format!(
                "merge-queue-{}-{}",
                ask.entry, ask.attempt
            ))
            .map_err(invalid)?,
        };
        let receipt = self
            .spawn_worker_in(
                &caller,
                request,
                super::workspace::create_lease_without_hooks,
            )
            .await?;
        let worker = receipt["worker_id"]
            .as_str()
            .and_then(|id| WorkerId::parse(id).ok())
            .ok_or_else(|| error(ErrorCode::InternalError, "the agent has no id"))?;
        Ok((worker, receipt["run_id"].as_str().map(str::to_owned)))
    }

    /// Registers a new thread, which has no process, as the parent of a merge's agent.
    async fn merge_root(
        &self,
        ask: &Ask,
        profile: &Profile,
        driver: Driver,
        profile_id: ProfileId,
    ) -> Result<WorkerId, ToolError> {
        let cwd = ask.repo.to_string_lossy().into_owned();
        let title = format!("Merge queue: {} into {}", ask.branch, ask.collecting);
        let name = profile.name.clone();
        let (root, row) = self
            .services
            .durable("make a thread for a merge", move |s| {
                let thread = s.create_thread(&cwd, Some(&title))?;
                s.set_thread_profile(&thread, Some(profile_id.as_str()))?;
                let made = s.create_delegation_root(&NewRoot {
                    thread,
                    driver,
                    profile_id,
                    name,
                    policy_json: "{}".into(),
                })?;
                let root = s.delegation_root(&made.root)?;
                let row = s.delegation_worker(made.worker.as_str())?;
                root.zip(row).ok_or(StoreError::WriterGone)
            })
            .await?;
        let id = WorkerId::parse(&row.id)
            .map_err(|_| error(ErrorCode::InternalError, "the thread has no id"))?;
        let mut runtime = self.worker_rt(row, id.clone(), PathBuf::from(&ask.repo));
        runtime.mode = Mode::AcceptEdits;
        let mut state = self.state.borrow_mut();
        state
            .threads
            .insert(root.root_thread_id.clone(), id.clone());
        state.roots.insert(id.clone(), RootRt::new(root));
        state.workers.insert(id.clone(), runtime);
        Ok(id)
    }
}

/// Returns a text cut to the length a worker's name may have.
fn short(text: &str) -> String {
    text.chars().take(NAME_CHARS).collect()
}
