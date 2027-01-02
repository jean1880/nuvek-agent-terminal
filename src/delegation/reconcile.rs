use super::services::AppServices;
use super::supervisor::Supervisor;
use agent_core::delegation::authority::WorkspaceScope;
use agent_core::delegation::ToolError;
use agent_core::delegation::{ProcessGeneration, RunId, WorkerId};
use std::path::PathBuf;
/// The capabilities a child's launch record declared.
fn stored_capabilities(
    launch: &serde_json::Value,
) -> Option<Vec<agent_core::delegation::authority::Capability>> {
    match launch.get("capabilities") {
        None | Some(serde_json::Value::Null) => None,
        Some(declared) => Some(serde_json::from_value(declared.clone()).unwrap_or_default()),
    }
}

/// Returns whether a child's launch record limits it to reading and changing files.
fn stored_for_merge(launch: &serde_json::Value) -> bool {
    launch
        .get("for_merge")
        .is_some_and(|v| v.as_bool().unwrap_or(true))
}

/// Returns git's folder for a child's worktree from its launch record; one that cannot be read matches none.
fn stored_admin(launch: &serde_json::Value) -> Option<PathBuf> {
    launch
        .get("worktree_admin")
        .map(|admin| PathBuf::from(admin.as_str().unwrap_or_default()))
}

pub(super) async fn startup(services: &AppServices) -> Result<(), ToolError> {
    services
        .durable("reconcile delegation startup", |s| {
            s.reconcile_delegation_after_restart()
        })
        .await?;
    Ok(())
}

impl Supervisor {
    /// Restores descriptions and native resume ids.
    pub(super) async fn restore_children(&self, root: &WorkerId) {
        let rows = {
            let state = self.state.borrow();
            state
                .workers
                .iter()
                .filter(|(_, w)| {
                    &w.root == root
                        && w.row.parent_id.is_some()
                        && w.session.is_none()
                        && w.row.state != "closed"
                })
                .map(|(id, w)| (id.clone(), w.row.clone()))
                .collect::<Vec<_>>()
        };
        let profiles = (self.services.profiles)();
        for (worker, row) in rows {
            let Some(profile) = profiles.iter().find(|p| p.id == row.profile_id).cloned() else {
                continue;
            };
            let (Some(thread), Some(parent), Some(driver), Some(mode)) = (
                row.backing_thread_id.clone(),
                row.parent(),
                row.driver_kind(),
                row.task_mode_kind(),
            ) else {
                continue;
            };
            let query_thread = thread.clone();
            let query_worker = worker.clone();
            let loaded = self
                .services
                .read(move |s| {
                    let cwd = s
                        .thread_summary(&query_thread)?
                        .map(|t| PathBuf::from(t.cwd));
                    let providers = s.provider_threads(&query_thread)?;
                    let last = s.last_delegation_run_in(query_worker.as_str(), &query_thread)?;
                    Ok::<_, agent_kit::store::StoreError>((cwd, providers, last))
                })
                .await;
            let Some(Ok((Some(cwd), providers, last))) = loaded else {
                continue;
            };
            let launch =
                serde_json::from_str::<serde_json::Value>(&row.launch_json).unwrap_or_default();
            let provider = providers
                .into_iter()
                .find(|p| p.driver == driver.info().key);
            let lease = launch
                .get("source_repo")
                .and_then(|p| p.as_str())
                .zip(launch.get("branch").and_then(|p| p.as_str()))
                .zip(launch.get("base_commit").and_then(|p| p.as_str()))
                .map(|((repo, branch), base)| super::workspace::WorktreeLease {
                    source_repo: PathBuf::from(repo),
                    worktree: cwd.clone(),
                    admin: stored_admin(&launch),
                    branch: branch.into(),
                    base_commit: base.into(),
                });
            let scope = lease
                .as_ref()
                .map(super::workspace::scope)
                .unwrap_or_else(|| WorkspaceScope::Shared {
                    root: cwd.to_string_lossy().into_owned(),
                });
            let capabilities = stored_capabilities(&launch);
            let for_merge = stored_for_merge(&launch);
            let env = (self.services.resolve)(&profile).map(|r| r.env);
            let sandboxed = super::child::sandboxed_for(
                (self.services.sandboxed_commands)(),
                driver,
                mode,
                &scope,
                capabilities.as_deref(),
                Some(profile.args.as_slice()),
                env.as_ref(),
            )
            .filter(|_| !for_merge);
            let spec = super::child::ChildSpec {
                sandboxed,
                sandbox_since: super::authority::sandbox_withdrawals(),
                worker: worker.clone(),
                root: root.clone(),
                parent,
                depth: row.depth as u8,
                profile,
                driver,
                mode,
                capabilities,
                model: launch
                    .get("model")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
                effort: launch
                    .get("effort")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
                scope,
                cwd: cwd.clone(),
                thread,
                provider: provider.as_ref().map(|p| p.id.clone()).unwrap_or_default(),
                resume: provider.and_then(|p| p.native_id),
                lease,
                for_merge,
            };
            let mut state = self.state.borrow_mut();
            if let Some(w) = state.workers.get_mut(&worker) {
                w.cwd = cwd;
                if let Some(run) = last {
                    w.generation = ProcessGeneration::from_stored(run.process_generation);
                    w.last_run = RunId::parse(&run.id).ok();
                }
            }
            state.child_specs.insert(worker, spec);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{stored_capabilities, stored_for_merge};
    use agent_core::delegation::authority::Capability;
    use serde_json::json;

    #[test]
    fn a_limit_to_files_is_restored_and_one_that_cannot_be_read_holds() {
        for limited in [json!(true), json!("no"), json!(0), json!(null)] {
            assert!(
                stored_for_merge(&json!({ "for_merge": limited })),
                "{limited}"
            );
        }
        for free in [json!({}), json!({"for_merge": false})] {
            assert!(!stored_for_merge(&free), "{free}");
        }
    }

    #[test]
    fn a_restored_declaration_never_widens() {
        assert_eq!(stored_capabilities(&json!({})), None);
        assert_eq!(stored_capabilities(&json!({"capabilities": null})), None);
        assert_eq!(
            stored_capabilities(&json!({"capabilities": ["exec"]})),
            Some(vec![Capability::Exec])
        );
        for unreadable in [json!(["exec", "everything"]), json!("exec"), json!(3)] {
            assert_eq!(
                stored_capabilities(&json!({ "capabilities": unreadable })),
                Some(vec![])
            );
        }
    }
}
