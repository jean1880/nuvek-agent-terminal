//! Inherited authority for supervised children.
//!
//! `judge` runs before every auto-allow path (Bypass, Accept edits, session and Always rules), and
//! `rule_may_apply` filters which remembered rules may match in a child at all. Both read the
//! supervisor's live view on every call, so a revocation or a parent restriction takes effect at
//! the next judgement.

use std::path::{Path, PathBuf};

use agent_core::adapter::Driver;
use agent_core::delegation::authority::{
    inherits_mcp, permits, Capability, TaskMode, WorkspaceScope,
};
use agent_core::delegation::SERVER_NAME;
use serde_json::Value;

use super::seam::{ApprovalGate, AuthorityParams, Effect, GateVerdict, LiveAuthority};
use crate::always_allow::Action;
use crate::tool_policy::{
    canonical_target, classify, classify_call, edit_targets, path_auto_matchable,
    read_auto_matchable, sole_str, ToolClass,
};

/// Argument names agy's MCP tools name their server by (as `always_allow::Action::of`), each
/// matched without regard to case.
pub(crate) const AGY_SERVER_KEYS: [&str; 3] = ["ServerName", "server_name", "server"];

/// Argument names agy's `call_mcp_tool` names its tool by, matched as [`AGY_SERVER_KEYS`] are.
const AGY_TOOL_KEYS: [&str; 2] = ["ToolName", "tool_name"];

/// Our own `show_image`: it only reads an image file in the agent's folder for the user to see
/// (`delegation::show_image`), so it is a read in every mode, plan included.
fn own_tool_effect(name: &str) -> Effect {
    if name == agent_core::delegation::ToolName::ShowImage.as_str() {
        Effect::Read
    } else {
        Effect::Mcp { own: true }
    }
}

/// `mcp__<server>__<tool>` split into `(server, tool)`; `None` for any other shape.
fn parse_mcp_tool(tool: &str) -> Option<(&str, &str)> {
    let (server, name) = tool.strip_prefix("mcp__")?.split_once("__")?;
    if server.is_empty() || name.is_empty() {
        return None;
    }
    Some((server, name))
}

/// `mcp__<server>__<tool>` as an MCP effect (our `show_image` a read); `None` for any other
/// shape.
fn mcp_prefixed(tool: &str) -> Option<Effect> {
    let (server, name) = parse_mcp_tool(tool)?;
    Some(if server == SERVER_NAME {
        own_tool_effect(name)
    } else {
        Effect::Mcp { own: false }
    })
}

/// agy's `call_mcp_tool`, `list_resources` and `read_resource`: ours only when every server
/// argument it carries, matched as agy matches names (without regard to case), names
/// `agent_terminal` and there is at least one; our `show_image` a read.
fn agy_mcp(input: &Value) -> Effect {
    if sole_str(input, &AGY_SERVER_KEYS) != Some(SERVER_NAME) {
        return Effect::Mcp { own: false };
    }
    match sole_str(input, &AGY_TOOL_KEYS) {
        Some(name) => own_tool_effect(name),
        None => Effect::Mcp { own: true },
    }
}

/// Whether a sub-agent call's input names a permission mode under any spelling in use.
fn names_permission_mode(input: &Value) -> bool {
    input.as_object().is_some_and(|fields| {
        fields.iter().any(|(key, value)| {
            let key = key.to_ascii_lowercase().replace(['_', '-'], "");
            !value.is_null() && matches!(key.as_str(), "mode" | "permissionmode" | "permissions")
        })
    })
}

/// Whether a sub-agent call's input names an isolation (`worktree`, `remote`, anything).
fn names_isolation(input: &Value) -> bool {
    input.as_object().is_some_and(|fields| {
        fields
            .iter()
            .any(|(key, value)| key.eq_ignore_ascii_case("isolation") && !value.is_null())
    })
}

/// What a provider tool call does. Anything not listed is `Unknown`.
pub(crate) fn effect(driver: Driver, tool: &str, input: &Value) -> Effect {
    match driver {
        Driver::Claude => match tool {
            "Read" | "Glob" | "Grep" | "LS" | "AskUserQuestion" => Effect::Read,
            // Todo bookkeeping: `TodoWrite` is the older name of the `Task*` list tools.
            "TodoWrite" | "TaskCreate" | "TaskGet" | "TaskList" | "TaskUpdate" => Effect::Read,
            "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => Effect::Edit,
            // `Monitor` runs a shell command; `BashOutput`, `KillShell` and `TaskStop` read or
            // end a background one.
            "Bash" | "BashOutput" | "KillShell" | "Monitor" | "TaskStop" => Effect::Exec,
            "WebFetch" | "WebSearch" => Effect::Network,
            "Task" | "Agent" => Effect::Delegate,
            t => mcp_prefixed(t).unwrap_or(Effect::Unknown),
        },
        Driver::Codex => match tool {
            "file_change" => Effect::Edit,
            t if t == agent_core::codex::PERMISSIONS_TOOL => Effect::Edit,
            "command_execution" => Effect::Exec,
            t => mcp_prefixed(t).unwrap_or(Effect::Unknown),
        },
        Driver::Agy => match tool {
            // Before `classify`, which files these under Exec.
            "run_command" | "send_command_input" => Effect::Exec,
            "read_url_content" | "search_web" => Effect::Network,
            "start_subagent" | "invoke_subagent" | "define_subagent" | "manage_subagents"
            | "send_message" | "browser_subagent" => Effect::Delegate,
            "notebook_execution" | "delete_knowledge" | "generate_image" | "run_workflow"
            | "manage_inbox" => Effect::Exec,
            // Resources are an MCP server's too: before `classify`, which files these as reads.
            "call_mcp_tool" | "list_resources" | "read_resource" => agy_mcp(input),
            "manage_task" => match classify_call(tool, input) {
                ToolClass::Status => Effect::Read,
                _ => Effect::Exec,
            },
            t => match classify(t) {
                ToolClass::ReadOnly => Effect::Read,
                ToolClass::Edit => Effect::Edit,
                ToolClass::Status | ToolClass::Exec | ToolClass::Unknown => Effect::Unknown,
            },
        },
        Driver::Local if tool == agent_core::local_mcp::APPROVAL_TOOL => Effect::Mcp { own: false },
        // Our `show_image`, by the bare name the runner gives its own tools: a read.
        Driver::Local if tool == agent_core::delegation::ToolName::ShowImage.as_str() => {
            Effect::Read
        }
        // The runner's own delegation tools (never carded; if one were, it is ours).
        Driver::Local if agent_core::delegation::ToolName::parse(tool).is_some() => {
            Effect::Mcp { own: true }
        }
        Driver::Local => match agent_core::local_agent::Tool::from_name(tool) {
            Some(agent_core::local_agent::Tool::RunCommand) => Effect::Exec,
            Some(t) if t.writes() => Effect::Edit,
            Some(_) => Effect::Read,
            None => Effect::Unknown,
        },
    }
}

/// Every file an edit names, per provider. Empty: nothing checkable.
fn edit_paths<'a>(driver: Driver, tool: &str, input: &'a Value) -> Vec<&'a str> {
    match driver {
        Driver::Claude => ["file_path", "notebook_path"]
            .iter()
            .filter_map(|k| input.get(*k).and_then(Value::as_str))
            .collect(),
        // The path named and the target the runner resolved it to and will write: both must be
        // inside the lease. Without the resolved target nothing is checkable (it asks).
        Driver::Local => match (
            input.get("file_path").and_then(Value::as_str),
            input
                .get(agent_core::local_agent::RESOLVED_PATH)
                .and_then(Value::as_str),
        ) {
            (Some(named), Some(resolved)) => vec![named, resolved],
            _ => Vec::new(),
        },
        Driver::Codex if tool == "file_change" => {
            crate::always_allow::codex_change_targets(input).unwrap_or_default()
        }
        // A permissions request names no single file: it always asks.
        Driver::Codex => Vec::new(),
        Driver::Agy => edit_targets(input).unwrap_or_default(),
    }
}

/// `target` made absolute: as given when absolute, else against the call's cwd (when it is
/// absolute), else against `root`. `..` is left in place for the containment check to refuse.
fn absolute(target: &str, cwd: Option<&str>, root: &Path) -> PathBuf {
    let t = Path::new(target);
    if t.is_absolute() {
        return t.to_path_buf();
    }
    match cwd.map(Path::new).filter(|c| c.is_absolute()) {
        Some(c) => c.join(t),
        None => root.join(t),
    }
}

/// The target's canonical form (symlinks resolved in its longest existing ancestor) lies in the
/// canonical `root`. Defence in depth on top of the lexical, no-symlink containment check.
fn canonically_inside(target: &Path, root: &Path) -> bool {
    match std::fs::canonicalize(root) {
        Ok(real_root) => canonical_target(target).starts_with(real_root),
        Err(_) => false,
    }
}

/// Set once a command shows that Claude's command sandbox cannot run on this system (a host
/// property, so for the rest of the app's process): Claude workers' commands ask again.
static CLAUDE_SANDBOX_BROKEN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Whether Claude's command sandbox is known not to run on this system.
pub(crate) fn claude_sandbox_broken() -> bool {
    CLAUDE_SANDBOX_BROKEN.load(std::sync::atomic::Ordering::Relaxed)
}

/// Records that Claude's command sandbox cannot run here; `true` only the first time.
pub(crate) fn mark_claude_sandbox_broken() -> bool {
    !CLAUDE_SANDBOX_BROKEN.swap(true, std::sync::atomic::Ordering::Relaxed)
}

/// How many times the user has turned "Run worker commands without asking inside their
/// sandbox" off in this app process. A worker spawned under one count keeps its sandboxed
/// commands only while the count is unchanged, so turning the setting off narrows every running
/// worker at once, and turning it on again reaches only workers spawned afterwards.
static SANDBOX_WITHDRAWALS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The current [`SANDBOX_WITHDRAWALS`] count, recorded by each worker at spawn.
pub(crate) fn sandbox_withdrawals() -> u64 {
    SANDBOX_WITHDRAWALS.load(std::sync::atomic::Ordering::Relaxed)
}

/// The setting was turned off: every running worker's sandboxed commands ask again.
pub(crate) fn withdraw_worker_sandboxes() {
    SANDBOX_WITHDRAWALS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// The gate a supervised child's approvals pass first.
pub(crate) struct ChildAuthority {
    params: AuthorityParams,
}

impl ChildAuthority {
    pub(crate) fn new(params: AuthorityParams) -> Self {
        Self { params }
    }

    fn live(&self) -> LiveAuthority {
        (self.params.live)()
    }

    /// The lease worktree, if this child has one.
    fn worktree(&self) -> Option<PathBuf> {
        match &self.params.inherited.workspace {
            WorkspaceScope::Lease { worktree, .. } => Some(PathBuf::from(worktree)),
            WorkspaceScope::Shared { .. } => None,
        }
    }

    /// Where a read may be matched: the lease worktree, or the shared root.
    fn read_root(&self) -> PathBuf {
        match &self.params.inherited.workspace {
            WorkspaceScope::Lease { worktree, .. } => PathBuf::from(worktree),
            WorkspaceScope::Shared { root } => PathBuf::from(root),
        }
    }

    fn home(&self) -> Option<&Path> {
        self.params.home.as_deref()
    }

    /// Whether the parent's declaration (if any) lets the child use `capability`.
    fn allows(&self, capability: Capability) -> bool {
        self.params
            .capabilities
            .as_ref()
            .is_none_or(|declared| declared.contains(&capability))
    }

    /// Whether `(server, name)` is an exact child MCP tool granted to this Claude generation.
    fn allows_child_mcp(&self, server: &str, name: &str) -> bool {
        self.params.driver == Driver::Claude
            && self.params.child_mcp.borrow().allows_tool(server, name)
    }

    /// Whether `server` is an inherited MCP server on this Claude or Codex generation.
    fn has_inherited_child_mcp(&self, server: &str) -> bool {
        matches!(self.params.driver, Driver::Claude | Driver::Codex)
            && self.params.child_mcp.borrow().has_inherited_server(server)
    }

    /// What a declaration leaves out of `effect`: `None` when allowed (or nothing was
    /// declared), `Some(None)` for a tool no capability names.
    fn undeclared(&self, effect: Effect) -> Option<Option<Capability>> {
        self.params.capabilities.as_ref()?;
        let needed = match effect {
            Effect::Edit => Capability::Edit,
            Effect::Exec => Capability::Exec,
            Effect::Network => Capability::Network,
            Effect::Unknown => return Some(None),
            Effect::Read | Effect::Delegate | Effect::Mcp { .. } => return None,
        };
        (!self.allows(needed)).then_some(Some(needed))
    }

    /// Whether the live authority still holds for this child: valid, not bootstrapping, and the
    /// child's task mode still inside the parent's live ceiling.
    fn holds(&self, live: &LiveAuthority) -> Result<(), String> {
        if !live.valid {
            return Err("this agent's delegated authority is no longer valid".to_owned());
        }
        if live.bootstrap {
            return Err("tools are not allowed during the startup check".to_owned());
        }
        if !permits(live.parent_mode, self.params.task_mode) {
            return Err(format!(
                "the parent's mode no longer allows a {} agent",
                self.params.task_mode.as_str()
            ));
        }
        Ok(())
    }

    /// An edit target may be auto-matched: inside the lease (no `..`, no symlink or extra hard
    /// link on the way, canonically inside too) and not a sensitive file.
    fn edit_matchable(&self, abs: &Path, worktree: &Path) -> bool {
        path_auto_matchable(abs, worktree, self.home()) && canonically_inside(abs, worktree)
    }

    /// A sandboxed Claude worker's `Bash` call that does not ask to leave the sandbox runs unasked
    /// (the sandbox, not a card, keeps it to the worktree). `BashOutput`, `KillShell` and
    /// `TaskStop` start nothing: they read or end a background command the worker already
    /// started, so they follow the same conditions. `Monitor` is not here: its `ws` form opens a
    /// socket itself, so the sandbox cannot be assumed to cover it. Anything else that runs
    /// commands still asks. A plan worker's `Bash` runs in a sandbox with the whole filesystem
    /// read-only (no worktree or `exec` needed: it is a read), and nothing else of its runs.
    fn sandboxed_command(&self, tool: &str, input: &Value) -> bool {
        let fits = if self.params.task_mode.writes() {
            matches!(tool, "Bash" | "BashOutput" | "KillShell" | "TaskStop")
                && self.worktree().is_some()
                && self.allows(Capability::Exec)
        } else {
            tool == "Bash"
        };
        self.params.driver == Driver::Claude
            && fits
            && self.params.sandboxed.is_some()
            && agent_core::delegation::sandbox::claude_bash_stays_sandboxed(input)
            && (self.params.sandbox_live)()
            && !(self.params.claude_sandbox_broken)()
    }

    /// A plan worker's command: run unasked in its read-only sandbox when
    /// [`Self::sandboxed_command`] holds, else refused, never asked (no card, no rule): one that
    /// asks to leave the sandbox, a sandbox that cannot start here, the setting off, or any other
    /// agent's command.
    fn judge_plan_command(&self, tool: &str, input: &Value) -> GateVerdict {
        if self.sandboxed_command(tool, input) {
            return GateVerdict::Allow {
                reason: "a command in this agent's read-only sandbox".to_owned(),
            };
        }
        let claude_sandboxed = self.params.driver == Driver::Claude
            && self.params.sandboxed.is_some()
            && (self.params.sandbox_live)();
        let reason = if claude_sandboxed
            && !agent_core::delegation::sandbox::claude_bash_stays_sandboxed(input)
        {
            "a plan agent's commands cannot leave its read-only sandbox"
        } else if claude_sandboxed && (self.params.claude_sandbox_broken)() {
            "a plan agent's commands run only in a sandbox, and it cannot run on this system"
        } else {
            "a plan agent cannot change files or run commands"
        };
        GateVerdict::Deny {
            reason: reason.to_owned(),
        }
    }

    fn judge_edit(&self, tool: &str, input: &Value, cwd: Option<&str>) -> GateVerdict {
        let Some(worktree) = self.worktree() else {
            return GateVerdict::AskOnly {
                reason: "this agent has no worktree of its own".to_owned(),
            };
        };
        let targets = edit_paths(self.params.driver, tool, input);
        if targets.is_empty() {
            return GateVerdict::AskOnly {
                reason: "the edit names no file that can be checked".to_owned(),
            };
        }
        for t in targets {
            let abs = absolute(t, cwd, &worktree);
            if !self.edit_matchable(&abs, &worktree) {
                let reason = if canonically_inside(&abs, &worktree) {
                    "sensitive file or link in this agent's worktree"
                } else {
                    "outside this agent's worktree"
                };
                return GateVerdict::AskOnly {
                    reason: reason.to_owned(),
                };
            }
        }
        GateVerdict::Defer
    }
}

impl ChildAuthority {
    fn decide(&self, tool: &str, input: &Value, cwd: Option<&str>) -> GateVerdict {
        if let Err(reason) = self.holds(&self.live()) {
            return GateVerdict::Deny { reason };
        }
        let effect = effect(self.params.driver, tool, input);
        // A shell command that launches an agent CLI is a nested sub-agent by another route.
        if effect == Effect::Exec
            && agent_core::agent_command::from_tool_input(tool, input).is_some()
        {
            return GateVerdict::Deny {
                reason: "delegated agents cannot start their own sub-agents".to_owned(),
            };
        }
        match effect {
            // Claude's own sub-agent tool is the one exception, for a writing worker only. The
            // sub-agent's tool calls come back as `can_use_tool` requests on the worker's own
            // stream (tied to it by `agent_id`), so each is judged below like the worker's own.
            //
            // Claude 2.1.346's tool takes no permission mode and ignores one that is passed (a
            // sub-agent's writes still asked), but the call itself is never put to this gate, so a
            // CLI that honoured one would let a sub-agent past it. A call that names one is
            // refused.
            Effect::Delegate
                if self.params.driver == Driver::Claude
                    && self.params.task_mode.writes()
                    && names_permission_mode(input) =>
            {
                return GateVerdict::Deny {
                    reason: "a sub-agent cannot be given a permission mode".to_owned(),
                }
            }
            //
            // `isolation` (`worktree`, `remote`) is refused too. Under `--restricted` in an
            // untrusted folder Claude refuses both ("No worktree made: --restricted needs a
            // trusted folder"), but that is the folder's trust, not the value's: a remote
            // sub-agent would run where none of its calls reach this gate, and a worktree one
            // would work outside the lease.
            Effect::Delegate
                if self.params.driver == Driver::Claude
                    && self.params.task_mode.writes()
                    && names_isolation(input) =>
            {
                return GateVerdict::Deny {
                    reason: "a sub-agent cannot be given its own isolation".to_owned(),
                }
            }
            Effect::Delegate
                if self.params.driver == Driver::Claude && self.params.task_mode.writes() => {}
            Effect::Delegate => {
                return GateVerdict::Deny {
                    reason: "delegated agents cannot start their own sub-agents".to_owned(),
                }
            }
            Effect::Mcp { own: false } => {
                if let Some((server, name)) = parse_mcp_tool(tool) {
                    let explicit = self.allows_child_mcp(server, name);
                    if explicit || self.has_inherited_child_mcp(server) {
                        // An explicit grant is the operator's trust, plan workers included; an
                        // inherited server needs what it was inherited on.
                        let networked = if explicit {
                            self.params.capabilities.is_none() || self.allows(Capability::Network)
                        } else {
                            inherits_mcp(self.params.task_mode, self.params.capabilities.as_deref())
                        };
                        if !networked {
                            return GateVerdict::Deny {
                                reason: "this agent's parent did not allow it network access"
                                    .to_owned(),
                            };
                        }
                        return GateVerdict::Defer;
                    }
                }
                return GateVerdict::Deny {
                    reason: "delegated agents use no MCP server but agent-terminal's".to_owned(),
                };
            }
            _ => {}
        }
        // A plan worker can never be declared `exec`: its commands are reads in a read-only
        // sandbox, or refused.
        if self.params.task_mode == TaskMode::Plan && effect == Effect::Exec {
            return self.judge_plan_command(tool, input);
        }
        // A limit the parent declared is its intent: refused, never asked, so no rule and no
        // dangerous permissive mode can approve past it.
        if let Some(missing) = self.undeclared(effect) {
            return GateVerdict::Deny {
                reason: format!(
                    "this agent's parent did not allow it {}",
                    match missing {
                        Some(Capability::Edit) => "to change files",
                        Some(Capability::Exec) => "to run commands",
                        Some(Capability::Network) => "network access",
                        None => "to use tools it cannot recognise",
                    }
                ),
            };
        }
        // `Monitor`'s `ws` form opens a WebSocket itself (no shell, no sandbox): network too.
        if self.params.driver == Driver::Claude
            && tool == "Monitor"
            && input.get("ws").is_some_and(|ws| !ws.is_null())
            && self.params.capabilities.is_some()
            && !self.allows(Capability::Network)
        {
            return GateVerdict::Deny {
                reason: "this agent's parent did not allow it network access".to_owned(),
            };
        }
        if self.params.task_mode == TaskMode::Plan {
            return match effect {
                Effect::Read | Effect::Mcp { own: true } => GateVerdict::Defer,
                // Read-only is the parent's intent unless it declared the network.
                Effect::Network if self.params.capabilities.is_some() => GateVerdict::AskOnly {
                    reason: "network access from a plan agent".to_owned(),
                },
                Effect::Network => GateVerdict::Deny {
                    reason: "a plan agent has no network access unless its parent allows it"
                        .to_owned(),
                },
                _ => GateVerdict::Deny {
                    reason: "a plan agent cannot change files or run commands".to_owned(),
                },
            };
        }
        match effect {
            Effect::Unknown => GateVerdict::AskOnly {
                reason: "an unrecognised tool is never allowed automatically".to_owned(),
            },
            Effect::Edit => self.judge_edit(tool, input, cwd),
            Effect::Exec if self.sandboxed_command(tool, input) => GateVerdict::Allow {
                reason: "a command in this agent's sandbox, limited to its worktree".to_owned(),
            },
            _ => GateVerdict::Defer,
        }
    }
}

impl ApprovalGate for ChildAuthority {
    fn root_bypass(&self) -> bool {
        self.live().root_bypass
    }
    fn judge(&self, tool: &str, input: &Value, cwd: Option<&str>) -> GateVerdict {
        let verdict = self.decide(tool, input, cwd);
        // The tool name and the reason only: the input may carry file contents or commands.
        match &verdict {
            GateVerdict::Deny { reason } => tracing::info!(
                driver = ?self.params.driver, tool, reason = reason.as_str(),
                "delegated agent's tool call refused"
            ),
            GateVerdict::AskOnly { reason } => tracing::info!(
                driver = ?self.params.driver, tool, reason = reason.as_str(),
                "delegated agent's tool call put to the user"
            ),
            GateVerdict::Allow { .. } => tracing::info!(
                tool,
                "delegated agent's sandboxed command allowed without asking"
            ),
            GateVerdict::Defer => {}
        }
        verdict
    }

    fn rule_may_apply(&self, action: &Action, cwd: Option<&str>) -> bool {
        let live = self.live();
        if self.holds(&live).is_err() {
            return false;
        }
        match action {
            Action::Edit { path } => {
                let Some(worktree) = self.worktree() else {
                    return false;
                };
                // A plan child, or one a restricted parent no longer allows to write, never gets
                // a rule-allowed edit.
                let task = self.params.task_mode;
                if !task.writes()
                    || !permits(live.parent_mode, task)
                    || !self.allows(Capability::Edit)
                {
                    return false;
                }
                let abs = absolute(path, cwd, &worktree);
                self.edit_matchable(&abs, &worktree)
            }
            // The user's shell rules reach a writing child its parent let run commands (`judge`
            // has already refused a command that starts an agent).
            Action::Shell { .. } => {
                let task = self.params.task_mode;
                task.writes() && permits(live.parent_mode, task) && self.allows(Capability::Exec)
            }
            Action::Read { path } => {
                let root = self.read_root();
                let abs = absolute(path, cwd, &root);
                read_auto_matchable(&abs, &root, self.home()) && canonically_inside(&abs, &root)
            }
            // Explicit Claude child MCP grants (within declared network capability) may match
            // saved/session rules in any task mode; inherited MCP servers match rules only for
            // writing workers (plan workers always ask and never auto-allow).
            Action::Mcp { server, tool } => {
                let allowed = self.allows_child_mcp(server, tool)
                    || (self.params.task_mode.writes() && self.has_inherited_child_mcp(server));
                allowed && (self.params.capabilities.is_none() || self.allows(Capability::Network))
            }
            Action::LocalMcp { .. } => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::adapter::Mode;
    use agent_core::delegation::authority::InheritedAuthority;
    use agent_core::delegation::{AuthorityEpoch, WorkerId};
    use serde_json::json;
    use std::cell::Cell;
    use std::rc::Rc;

    const DRIVERS: [Driver; 4] = [Driver::Claude, Driver::Codex, Driver::Agy, Driver::Local];

    fn fixed_live(valid: bool, bootstrap: bool, parent_mode: Mode) -> LiveAuthority {
        LiveAuthority {
            valid,
            bootstrap,
            parent_mode,
            root_bypass: false,
        }
    }

    #[test]
    fn effect_table_claude() {
        let n = json!({});
        for (tool, want) in [
            ("Read", Effect::Read),
            ("Glob", Effect::Read),
            ("Grep", Effect::Read),
            ("LS", Effect::Read),
            ("TodoWrite", Effect::Read),
            ("AskUserQuestion", Effect::Read),
            ("Edit", Effect::Edit),
            ("Write", Effect::Edit),
            ("MultiEdit", Effect::Edit),
            ("NotebookEdit", Effect::Edit),
            ("Bash", Effect::Exec),
            ("BashOutput", Effect::Exec),
            ("KillShell", Effect::Exec),
            ("Monitor", Effect::Exec),
            ("TaskStop", Effect::Exec),
            ("TaskCreate", Effect::Read),
            ("TaskGet", Effect::Read),
            ("TaskList", Effect::Read),
            ("TaskUpdate", Effect::Read),
            ("WebFetch", Effect::Network),
            ("WebSearch", Effect::Network),
            ("Task", Effect::Delegate),
            ("Agent", Effect::Delegate),
            (
                "mcp__agent_terminal__cross_agent_spawn",
                Effect::Mcp { own: true },
            ),
            ("mcp__github__create_issue", Effect::Mcp { own: false }),
            ("mcp__agent_terminal__", Effect::Unknown),
            ("mcp__", Effect::Unknown),
            ("file_change", Effect::Unknown),
            ("run_command", Effect::Unknown),
            ("SomethingNew", Effect::Unknown),
        ] {
            assert_eq!(effect(Driver::Claude, tool, &n), want, "{tool}");
        }
    }

    #[test]
    fn effect_table_codex() {
        let n = json!({});
        for (tool, want) in [
            ("file_change", Effect::Edit),
            (agent_core::codex::PERMISSIONS_TOOL, Effect::Edit),
            ("command_execution", Effect::Exec),
            (
                "mcp__agent_terminal__cross_agent_read",
                Effect::Mcp { own: true },
            ),
            ("mcp__codex_apps__x", Effect::Mcp { own: false }),
            ("Read", Effect::Unknown),
            ("Bash", Effect::Unknown),
            ("web_search", Effect::Unknown),
        ] {
            assert_eq!(effect(Driver::Codex, tool, &n), want, "{tool}");
        }
    }

    #[test]
    fn effect_table_agy() {
        let n = json!({});
        for (tool, want) in [
            ("view_file", Effect::Read),
            ("list_dir", Effect::Read),
            ("grep_search", Effect::Read),
            ("find_by_name", Effect::Read),
            ("codebase_search", Effect::Read),
            ("view_code_item", Effect::Read),
            // No server named: not ours.
            ("read_resource", Effect::Mcp { own: false }),
            ("list_resources", Effect::Mcp { own: false }),
            ("replace_file_content", Effect::Edit),
            ("multi_replace_file_content", Effect::Edit),
            ("write_to_file", Effect::Edit),
            ("sed_file", Effect::Edit),
            ("notebook_edit", Effect::Edit),
            ("run_command", Effect::Exec),
            ("send_command_input", Effect::Exec),
            ("read_url_content", Effect::Network),
            ("search_web", Effect::Network),
            ("start_subagent", Effect::Delegate),
            ("invoke_subagent", Effect::Delegate),
            ("define_subagent", Effect::Delegate),
            ("manage_subagents", Effect::Delegate),
            ("browser_subagent", Effect::Delegate),
            ("Bash", Effect::Unknown),
            ("mcp__agent_terminal__x", Effect::Unknown),
        ] {
            assert_eq!(effect(Driver::Agy, tool, &n), want, "{tool}");
        }
        let own = json!({"ServerName": "agent_terminal", "ToolName": "cross_agent_read"});
        assert_eq!(
            effect(Driver::Agy, "call_mcp_tool", &own),
            Effect::Mcp { own: true }
        );
        for foreign in [
            json!({"ServerName": "github"}),
            json!({}),
            json!({"ServerName": "agent_terminal", "server": "github"}),
            json!({"ServerName": 7}),
            // agy matches names without regard to case and the last one wins.
            json!({"ServerName": "agent_terminal", "serverName": "github"}),
            json!({"servername": "github"}),
            json!({"SERVER_NAME": "github", "ServerName": "agent_terminal"}),
        ] {
            for tool in ["call_mcp_tool", "list_resources", "read_resource"] {
                assert_eq!(
                    effect(Driver::Agy, tool, &foreign),
                    Effect::Mcp { own: false },
                    "{tool} {foreign}"
                );
            }
        }
        for tool in ["list_resources", "read_resource"] {
            assert_eq!(
                effect(Driver::Agy, tool, &json!({"ServerName": "agent_terminal"})),
                Effect::Mcp { own: true },
                "{tool}"
            );
        }
    }

    // ---- the gate ----------------------------------------------------------------------------

    struct Fixture {
        _tmp: tempfile::TempDir,
        worktree: PathBuf,
        source: PathBuf,
        live: Rc<Cell<LiveAuthority>>,
        /// What the next gate is built with (`None`: commands ask, as by default).
        sandboxed: Cell<Option<agent_core::delegation::sandbox::SandboxedCommands>>,
        /// This fixture's stand-in for the process-wide broken-sandbox flag.
        broken: Rc<Cell<bool>>,
        /// Whether the worker's sandboxed commands still hold (the setting not turned off).
        sandbox_live: Rc<Cell<bool>>,
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().expect("tempdir");
            let base = tmp.path().canonicalize().expect("canonical");
            let worktree = base.join("wt");
            let source = base.join("src");
            std::fs::create_dir_all(worktree.join("lib")).expect("mkdir");
            std::fs::create_dir_all(&source).expect("mkdir");
            std::fs::write(worktree.join("lib/a.rs"), "a").expect("write");
            std::fs::write(source.join("b.rs"), "b").expect("write");
            Self {
                _tmp: tmp,
                worktree,
                source,
                live: Rc::new(Cell::new(fixed_live(true, false, Mode::AcceptEdits))),
                sandboxed: Cell::new(None),
                broken: Rc::new(Cell::new(false)),
                sandbox_live: Rc::new(Cell::new(true)),
            }
        }

        fn gate_with(
            &self,
            driver: Driver,
            task_mode: TaskMode,
            capabilities: Option<Vec<Capability>>,
        ) -> ChildAuthority {
            self.gate_with_mcp(
                driver,
                task_mode,
                capabilities,
                agent_core::delegation::launch::ChildMcpGrants::default(),
            )
        }

        fn gate_with_mcp(
            &self,
            driver: Driver,
            task_mode: TaskMode,
            capabilities: Option<Vec<Capability>>,
            child_mcp: agent_core::delegation::launch::ChildMcpGrants,
        ) -> ChildAuthority {
            let live = self.live.clone();
            let broken = self.broken.clone();
            ChildAuthority::new(AuthorityParams {
                sandboxed: self.sandboxed.get(),
                sandbox_live: {
                    let live = self.sandbox_live.clone();
                    Rc::new(move || live.get())
                },
                claude_sandbox_broken: Rc::new(move || broken.get()),
                inherited: InheritedAuthority {
                    worker: WorkerId::parse("w_child000").expect("id"),
                    root: WorkerId::parse("w_root0000").expect("id"),
                    parent: Some(WorkerId::parse("w_root0000").expect("id")),
                    epoch: AuthorityEpoch(1),
                    policy_revision: 1,
                    mode_ceiling: task_mode.as_mode(),
                    depth: 1,
                    workspace: WorkspaceScope::Lease {
                        source_repo: self.source.to_string_lossy().into_owned(),
                        worktree: self.worktree.to_string_lossy().into_owned(),
                        base_commit: "abc".into(),
                        allowed_relative: Vec::new(),
                    },
                },
                driver,
                task_mode,
                capabilities,
                home: None,
                live: Rc::new(move || live.get()),
                child_mcp: Rc::new(std::cell::RefCell::new(child_mcp)),
            })
        }

        fn gate(&self, driver: Driver, task_mode: TaskMode) -> ChildAuthority {
            self.gate_with(driver, task_mode, None)
        }

        fn inside(&self) -> String {
            self.worktree
                .join("lib/a.rs")
                .to_string_lossy()
                .into_owned()
        }

        fn outside(&self) -> String {
            self.source.join("b.rs").to_string_lossy().into_owned()
        }
    }

    #[test]
    fn codex_patch_metadata_reaches_the_worktree_gate_without_widening_it() {
        use agent_core::adapter::{Action as AdapterAction, Adapter};
        use agent_core::event::Event;

        let f = Fixture::new();
        let gate = f.gate(Driver::Codex, TaskMode::AcceptEdits);
        for (path, late, defer) in [
            (Some(f.inside()), false, true),
            (Some(f.inside()), true, true),
            (Some(f.outside()), true, false),
            (None, false, false),
        ] {
            let mut adapter = agent_core::codex::CodexAdapter::new();
            let started = json!({"method":"item/started","params":{"item":{
                "type":"fileChange","id":"patch","changes":[{"path":path}]}}})
            .to_string();
            if !late && path.is_some() {
                adapter.feed(&started);
            }
            let mut events = adapter.feed(
                &json!({"id":0,"method":"item/fileChange/requestApproval",
                "params":{"itemId":"patch"}})
                .to_string(),
            );
            if late {
                events.extend(adapter.feed(&started));
            }
            for action in adapter.drain_outbox().actions {
                if let AdapterAction::WakeAfter { id, .. } = action {
                    events.extend(adapter.on_timeout(&id));
                }
            }
            let input = events
                .iter()
                .find_map(|e| match &e.event {
                    Event::ApprovalRequested { input, .. } => Some(input),
                    _ => None,
                })
                .expect("approval");
            assert_eq!(
                matches!(gate.judge("file_change", input, None), GateVerdict::Defer),
                defer
            );
        }
    }

    /// One call of each effect for `driver`, editing `file`.
    fn calls(driver: Driver, file: &str) -> Vec<(Effect, &'static str, Value)> {
        match driver {
            Driver::Claude => vec![
                (Effect::Read, "Read", json!({"file_path": file})),
                (Effect::Edit, "Edit", json!({"file_path": file})),
                (Effect::Exec, "Bash", json!({"command": "ls"})),
                (Effect::Network, "WebFetch", json!({"url": "x"})),
                (Effect::Unknown, "Mystery", json!({})),
            ],
            Driver::Codex => vec![
                (
                    Effect::Edit,
                    "file_change",
                    json!({"changes": [{"path": file}]}),
                ),
                (Effect::Exec, "command_execution", json!({"command": "ls"})),
                (Effect::Unknown, "Mystery", json!({})),
            ],
            Driver::Agy => vec![
                (Effect::Read, "view_file", json!({"AbsolutePath": file})),
                (Effect::Edit, "write_to_file", json!({"TargetFile": file})),
                (Effect::Exec, "run_command", json!({"CommandLine": "ls"})),
                (Effect::Network, "search_web", json!({"query": "x"})),
                (Effect::Unknown, "Mystery", json!({})),
            ],
            Driver::Local => vec![
                (Effect::Read, "read_file", json!({"file_path": file})),
                (
                    Effect::Edit,
                    "edit_file",
                    json!({"file_path": file, "resolved_path": file}),
                ),
                (Effect::Exec, "run_command", json!({"command": "ls"})),
                (Effect::Unknown, "Mystery", json!({})),
            ],
        }
    }

    #[test]
    fn agy_1_4_tools_in_the_effect_table_and_the_child_gate() {
        let f = Fixture::new();
        let file = f.inside();
        let read = json!({"Path": file, "StartLine": 1});
        let edit = json!({"Path": file});
        let message = json!({"Recipient": "r", "Message": "m"});
        let subagents = json!({"Action": "list"});
        let status = json!({"Action": "status", "TaskId": "t"});
        let kill = json!({"Action": "kill", "TaskId": "t"});
        let schedule = json!({"DurationSeconds": 60, "Prompt": "p"});
        for (tool, input, want) in [
            ("read_file", &read, Effect::Read),
            ("edit_file", &edit, Effect::Edit),
            ("send_message", &message, Effect::Delegate),
            ("manage_subagents", &subagents, Effect::Delegate),
            ("manage_task", &status, Effect::Read),
            ("manage_task", &kill, Effect::Exec),
            ("schedule", &schedule, Effect::Unknown),
        ] {
            assert_eq!(effect(Driver::Agy, tool, input), want, "{tool}");
        }
        let plan = f.gate(Driver::Agy, TaskMode::Plan);
        assert_eq!(plan.judge("read_file", &read, None), GateVerdict::Defer);
        assert_eq!(plan.judge("manage_task", &status, None), GateVerdict::Defer);
        for (tool, input) in [
            ("edit_file", &edit),
            ("send_message", &message),
            ("manage_subagents", &subagents),
            ("manage_task", &kill),
            ("schedule", &schedule),
        ] {
            assert!(is_deny(&plan.judge(tool, input, None)), "plan {tool}");
        }
        let edits = f.gate(Driver::Agy, TaskMode::AcceptEdits);
        assert_eq!(edits.judge("read_file", &read, None), GateVerdict::Defer);
        assert_eq!(edits.judge("edit_file", &edit, None), GateVerdict::Defer);
        assert_eq!(edits.judge("manage_task", &kill, None), GateVerdict::Defer);
        assert!(is_ask_only(&edits.judge("schedule", &schedule, None)));
        assert!(is_deny(&edits.judge("send_message", &message, None)));
        assert!(is_deny(&edits.judge("manage_subagents", &subagents, None)));
        let outside = json!({"Path": f.outside()});
        assert!(is_ask_only(&edits.judge("edit_file", &outside, None)));
    }

    #[test]
    fn child_gate_judges_manage_task_by_its_exact_status_shape() {
        let f = Fixture::new();
        let status = [
            json!({"Action": "status"}),
            json!({"Action": "status", "TaskId": "t"}),
        ];
        let spoofs = [
            json!({"Action": "status", "action": "kill"}),
            json!({"ACTION": "status"}),
            json!({"Action": " status "}),
            json!({"Action": "STATUS"}),
            json!({"Action": ["status"]}),
            json!({"Action": {"x": "status"}}),
            json!({"Action": 3}),
            json!({"TaskId": "t"}),
            json!({"Action": "status", "Extra": true}),
            json!([{"Action": "status"}]),
            Value::Null,
        ];
        for task_mode in TaskMode::ALL {
            let gate = f.gate(Driver::Agy, task_mode);
            for input in &status {
                assert_eq!(effect(Driver::Agy, "manage_task", input), Effect::Read);
                assert_eq!(
                    gate.judge("manage_task", input, None),
                    GateVerdict::Defer,
                    "{task_mode:?} {input}"
                );
            }
            for input in &spoofs {
                assert_eq!(effect(Driver::Agy, "manage_task", input), Effect::Exec);
                let verdict = gate.judge("manage_task", input, None);
                if task_mode == TaskMode::Plan {
                    assert!(is_deny(&verdict), "{input}");
                } else {
                    assert_eq!(verdict, GateVerdict::Defer, "{task_mode:?} {input}");
                }
            }
        }
        let none = f.gate_with(Driver::Agy, TaskMode::AcceptEdits, Some(vec![]));
        assert!(is_deny(&none.judge(
            "manage_task",
            &json!({"Action": "kill"}),
            None
        )));
        assert_eq!(
            none.judge("manage_task", &json!({"Action": "status"}), None),
            GateVerdict::Defer
        );
        for tool in [
            "define_subagent",
            "browser_subagent",
            "notebook_execution",
            "delete_knowledge",
            "generate_image",
            "run_workflow",
            "manage_inbox",
        ] {
            let plan = f.gate(Driver::Agy, TaskMode::Plan);
            assert!(is_deny(&plan.judge(tool, &json!({}), None)), "{tool}");
        }
    }

    #[test]
    fn child_gate_judges_every_path_name_of_an_agy_file_tool() {
        let f = Fixture::new();
        let inside = f.inside();
        let outside = f.outside();
        let wt = f.worktree.to_string_lossy().into_owned();
        let good = [
            json!({"Path": inside}),
            json!({"Path": "lib/a.rs"}),
            json!({"Path": "lib/new.rs"}),
            json!({"Path": inside, "PATH": inside}),
        ];
        let bad = [
            json!({"Path": outside}),
            json!({"Path": inside, "PATH": outside}),
            json!({"path": outside, "Path": inside}),
            json!({"Path": inside, "Ab\u{17F}olutePath": outside}),
            json!({"Path": 7}),
            json!({"Path": inside, "PATH": null}),
            json!({"Path": "../src/b.rs"}),
            json!({"Path": format!("{wt}/lib/../../src/b.rs")}),
            json!({}),
        ];
        for task_mode in TaskMode::ALL {
            let gate = f.gate(Driver::Agy, task_mode);
            for input in &good {
                let read = gate.judge("read_file", input, Some(&wt));
                assert_eq!(read, GateVerdict::Defer, "read {task_mode:?} {input}");
                let edit = gate.judge("edit_file", input, Some(&wt));
                if task_mode == TaskMode::Plan {
                    assert!(is_deny(&edit), "{input}");
                } else {
                    assert_eq!(edit, GateVerdict::Defer, "edit {task_mode:?} {input}");
                }
            }
            if task_mode != TaskMode::Plan {
                for input in &bad {
                    let edit = gate.judge("edit_file", input, Some(&wt));
                    assert!(is_ask_only(&edit), "edit {task_mode:?} {input}");
                }
            }
        }
        // A parent that did not allow edits refuses them outright, whatever the path.
        let reads_only = f.gate_with(Driver::Agy, TaskMode::AcceptEdits, Some(vec![]));
        assert!(is_deny(&reads_only.judge(
            "edit_file",
            &json!({"Path": inside}),
            Some(&wt)
        )));
        assert_eq!(
            reads_only.judge("read_file", &json!({"Path": inside}), Some(&wt)),
            GateVerdict::Defer
        );
        let may_edit = f.gate_with(
            Driver::Agy,
            TaskMode::AcceptEdits,
            Some(vec![Capability::Edit]),
        );
        assert_eq!(
            may_edit.judge("edit_file", &json!({"Path": inside}), Some(&wt)),
            GateVerdict::Defer
        );
        assert!(is_ask_only(&may_edit.judge(
            "edit_file",
            &json!({"Path": inside, "PATH": outside}),
            Some(&wt)
        )));
    }

    /// A recorded `can_use_tool` request for a tool call a Claude sub-agent (started by the
    /// worker's `Task` tool) made: it arrives on the worker's own stream, tied to its sub-agent
    /// only by `agent_id`. It is judged as the worker's own call would be: the gate neither
    /// reads that field nor lets it widen anything.
    #[test]
    fn a_claude_sub_agents_edit_is_judged_like_the_workers_own() {
        use agent_core::adapter::Adapter;
        use agent_core::event::Event;

        const FRAME: &str =
            include_str!("../../tests/fixtures/real/claude/subagent-can-use-tool.json");
        let frame: Value = serde_json::from_str(FRAME).expect("fixture");
        assert!(frame["request"]["agent_id"].is_string());
        let f = Fixture::new();
        for mode in [TaskMode::Ask, TaskMode::AcceptEdits] {
            let gate = f.gate(Driver::Claude, mode);
            for (path, inside) in [(f.inside(), true), (f.outside(), false)] {
                let mut with_path = frame.clone();
                with_path["request"]["input"]["file_path"] = json!(path);
                let mut adapter = agent_core::claude::ClaudeAdapter::new();
                let out = adapter.feed(&with_path.to_string());
                let Some(Event::ApprovalRequested { tool, input, .. }) =
                    out.first().map(|e| &e.event)
                else {
                    panic!("{out:?}");
                };
                assert_eq!(tool, "Write");
                let own = gate.judge("Write", input, None);
                assert_eq!(gate.judge(tool, input, None), own);
                if inside {
                    assert_eq!(own, GateVerdict::Defer, "{mode:?}");
                } else {
                    assert!(is_ask_only(&own), "{mode:?} {own:?}");
                }
            }
        }
        // The recorded frame as the adapter reads it, judged under each narrowing.
        let mut with_path = frame.clone();
        with_path["request"]["input"]["file_path"] = json!(f.inside());
        let mut adapter = agent_core::claude::ClaudeAdapter::new();
        let out = adapter.feed(&with_path.to_string());
        let Some(Event::ApprovalRequested { tool, input, .. }) = out.first().map(|e| &e.event)
        else {
            panic!("{out:?}");
        };
        // Declared capabilities without `edit`: refused, not asked.
        let exec_only = f.gate_with(
            Driver::Claude,
            TaskMode::AcceptEdits,
            Some(vec![Capability::Exec]),
        );
        assert!(is_deny(&exec_only.judge(tool, input, None)));
        let gate = f.gate(Driver::Claude, TaskMode::AcceptEdits);
        assert_eq!(gate.judge(tool, input, None), GateVerdict::Defer);
        // The parent narrowed to Plan, or the authority revoked: nothing runs, edit or sub-agent.
        for live in [
            fixed_live(true, false, Mode::Plan),
            fixed_live(false, false, Mode::AcceptEdits),
        ] {
            f.live.set(live);
            assert!(is_deny(&gate.judge(tool, input, None)), "{live:?}");
            for agent_tool in ["Task", "Agent"] {
                assert!(is_deny(&gate.judge(agent_tool, &json!({}), None)));
            }
        }
        f.live.set(fixed_live(true, false, Mode::AcceptEdits));

        // The call that starts a sub-agent names no permission mode in 2.1.346's schema, and a
        // field that does is ignored there (the sub-agent's write still asked, see the recorded
        // frame above); the gate refuses it anyway, whatever it is called.
        const CALL: &str =
            include_str!("../../tests/fixtures/real/claude/subagent-agent-call-with-mode.json");
        let call: Value = serde_json::from_str(CALL).expect("fixture");
        let agent_input = call["message"]["content"][0]["input"].clone();
        assert_eq!(call["message"]["content"][0]["name"], "Agent");
        for agent_tool in ["Task", "Agent"] {
            let reason = match gate.judge(agent_tool, &agent_input, None) {
                GateVerdict::Deny { reason } => reason,
                v => panic!("{v:?}"),
            };
            assert_eq!(reason, "a sub-agent cannot be given a permission mode");
            let mut plain = agent_input.clone();
            plain.as_object_mut().expect("object").remove("mode");
            assert_eq!(gate.judge(agent_tool, &plain, None), GateVerdict::Defer);
            for key in ["permissionMode", "permission_mode"] {
                let mut other = plain.clone();
                other[key] = json!("acceptEdits");
                assert!(is_deny(&gate.judge(agent_tool, &other, None)), "{key}");
            }
        }

        // `isolation` (the recorded call: Claude refused it under `--restricted` in an untrusted
        // folder) is refused whatever its value, for `Task` and `Agent` alike.
        const ISOLATION: &str = include_str!(
            "../../tests/fixtures/real/claude/subagent-agent-call-with-isolation.json"
        );
        let isolation: Value = serde_json::from_str(ISOLATION).expect("fixture");
        assert_eq!(isolation["call"]["name"], "Agent");
        assert_eq!(isolation["result"]["is_error"], true);
        let mut plain = isolation["call"]["input"].clone();
        for agent_tool in ["Task", "Agent"] {
            for value in ["remote", "worktree", "anything"] {
                plain["isolation"] = json!(value);
                let reason = match gate.judge(agent_tool, &plain, None) {
                    GateVerdict::Deny { reason } => reason,
                    v => panic!("{v:?}"),
                };
                assert_eq!(reason, "a sub-agent cannot be given its own isolation");
            }
            plain.as_object_mut().expect("object").remove("isolation");
            assert_eq!(gate.judge(agent_tool, &plain, None), GateVerdict::Defer);
        }

        // A plan worker never gets as far: a sub-agent of its own is refused, and so is its edit.
        let plan = f.gate(Driver::Claude, TaskMode::Plan);
        assert!(is_deny(&plan.judge("Task", &json!({}), None)));
        assert!(is_deny(&plan.judge(
            "Write",
            &json!({"file_path": f.inside()}),
            None
        )));
    }

    fn is_deny(v: &GateVerdict) -> bool {
        matches!(v, GateVerdict::Deny { .. })
    }

    fn is_ask_only(v: &GateVerdict) -> bool {
        matches!(v, GateVerdict::AskOnly { .. })
    }

    #[test]
    fn plan_denies_edit_exec_unknown_for_claude_codex_agy() {
        let f = Fixture::new();
        let file = f.inside();
        for driver in DRIVERS {
            let gate = f.gate(driver, TaskMode::Plan);
            for (eff, tool, input) in calls(driver, &file) {
                assert_eq!(effect(driver, tool, &input), eff, "{driver:?} {tool}");
                let v = gate.judge(tool, &input, None);
                match eff {
                    // Read-only is the parent's intent: the network too, unless declared.
                    Effect::Edit | Effect::Exec | Effect::Unknown | Effect::Network => {
                        assert!(is_deny(&v), "{driver:?} {tool}: {v:?}")
                    }
                    Effect::Read => assert_eq!(v, GateVerdict::Defer, "{driver:?} {tool}"),
                    _ => unreachable!(),
                }
            }
            let own = match driver {
                Driver::Agy => ("call_mcp_tool", json!({"ServerName": "agent_terminal"})),
                Driver::Local => ("cross_agent_list", json!({})),
                _ => ("mcp__agent_terminal__cross_agent_list", json!({})),
            };
            assert_eq!(gate.judge(own.0, &own.1, None), GateVerdict::Defer);
        }
    }

    /// `show_image` only reads an image for the user to see: a read for every driver, allowed to
    /// a plan child and to one whose parent declared it may do nothing beyond reading.
    #[test]
    fn show_image_is_a_read_even_for_a_plan_child_declared_nothing() {
        let f = Fixture::new();
        let input = json!({"images": [{"path": "chart.png"}]});
        let calls = |driver: Driver| -> (&'static str, Value) {
            match driver {
                Driver::Agy => (
                    "call_mcp_tool",
                    json!({"ServerName": "agent_terminal", "ToolName": "show_image",
                           "Arguments": input}),
                ),
                // The Local runner names its own tools bare.
                Driver::Local => ("show_image", input.clone()),
                _ => ("mcp__agent_terminal__show_image", input.clone()),
            }
        };
        for driver in DRIVERS {
            let (tool, args) = calls(driver);
            assert_eq!(effect(driver, tool, &args), Effect::Read, "{driver:?}");
            for mode in TaskMode::ALL {
                for declared in [None, Some(vec![])] {
                    let gate = f.gate_with(driver, mode, declared.clone());
                    assert_eq!(
                        gate.judge(tool, &args, None),
                        GateVerdict::Defer,
                        "{driver:?} {mode:?} {declared:?}"
                    );
                }
            }
        }
        // Another server's tool of the same name is not ours.
        assert_eq!(
            effect(Driver::Claude, "mcp__other__show_image", &json!({})),
            Effect::Mcp { own: false }
        );
        assert_eq!(
            effect(
                Driver::Agy,
                "call_mcp_tool",
                &json!({"ServerName": "other", "ToolName": "show_image"})
            ),
            Effect::Mcp { own: false }
        );
        // Our other tools stay our own MCP.
        assert_eq!(
            effect(
                Driver::Agy,
                "call_mcp_tool",
                &json!({"ServerName": "agent_terminal", "ToolName": "cross_agent_list"})
            ),
            Effect::Mcp { own: true }
        );
    }

    #[test]
    fn unknown_tool_never_auto_in_ask() {
        let f = Fixture::new();
        for driver in DRIVERS {
            for mode in [TaskMode::Ask, TaskMode::AcceptEdits] {
                let v = f.gate(driver, mode).judge("Mystery", &json!({}), None);
                assert!(is_ask_only(&v), "{driver:?} {mode:?}: {v:?}");
            }
        }
    }

    /// A Local child's own delegation tools are agent-terminal's server (they defer to the
    /// supervisor), its built-ins map to their effects, and a declared limit refuses its writes
    /// and commands, never asks.
    #[test]
    fn a_local_childs_tools_and_declared_limits() {
        let f = Fixture::new();
        for tool in agent_core::delegation::ToolName::ALL {
            // `show_image` only reads an image for the user: a read, as for every driver.
            let want = if tool == agent_core::delegation::ToolName::ShowImage {
                Effect::Read
            } else {
                Effect::Mcp { own: true }
            };
            assert_eq!(effect(Driver::Local, tool.as_str(), &json!({})), want);
        }
        let read_only = f.gate_with(Driver::Local, TaskMode::AcceptEdits, Some(vec![]));
        let inside = json!({"file_path": f.inside()});
        assert_eq!(
            read_only.judge("read_file", &inside, None),
            GateVerdict::Defer
        );
        for (tool, input) in [
            (
                "write_file",
                json!({"file_path": f.inside(), "content": "x"}),
            ),
            ("edit_file", json!({"file_path": f.inside()})),
            ("run_command", json!({"command": "ls"})),
        ] {
            assert!(is_deny(&read_only.judge(tool, &input, None)), "{tool}");
        }
        let edits = f.gate_with(
            Driver::Local,
            TaskMode::AcceptEdits,
            Some(vec![Capability::Edit]),
        );
        let card = |named: String, resolved: Option<String>| json!({"file_path": named, "resolved_path": resolved});
        assert_eq!(
            edits.judge("write_file", &card(f.inside(), Some(f.inside())), None),
            GateVerdict::Defer
        );
        assert!(is_ask_only(&edits.judge(
            "write_file",
            &card(f.outside(), Some(f.outside())),
            None
        )));
        // The path named is inside, but the runner resolved it (a link) outside: the target it
        // will write is what counts. Without the runner's resolved target, nothing is checkable.
        assert!(is_ask_only(&edits.judge(
            "write_file",
            &card(f.inside(), Some(f.outside())),
            None
        )));
        for missing in [card(f.inside(), None), json!({"file_path": f.inside()})] {
            assert!(
                is_ask_only(&edits.judge("write_file", &missing, None)),
                "{missing}"
            );
        }
        assert!(is_deny(&edits.judge(
            "run_command",
            &json!({"command": "ls"}),
            None
        )));
        assert!(is_deny(&edits.judge(
            "run_command",
            &json!({"command": "agent-terminal --local-agent --server http://h --cwd ."}),
            None
        )));
        let plan = f.gate(Driver::Local, TaskMode::Plan);
        assert!(is_deny(&plan.judge(
            "write_file",
            &json!({"file_path": f.inside()}),
            None
        )));
        assert_eq!(
            plan.judge("cross_agent_spawn", &json!({}), None),
            GateVerdict::Defer
        );
    }

    #[test]
    fn local_mcp_approval_is_unowned_mcp_and_cannot_bypass_child_authority() {
        let f = Fixture::new();
        let tool = agent_core::local_mcp::APPROVAL_TOOL;
        assert_eq!(
            effect(Driver::Local, tool, &json!({})),
            Effect::Mcp { own: false }
        );
        for mode in TaskMode::ALL {
            let gate = f.gate_with(Driver::Local, mode, Some(vec![]));
            assert!(is_deny(&gate.judge(tool, &json!({}), None)));
        }
    }

    #[test]
    fn a_declared_limit_is_refused_and_no_rule_reaches_past_it() {
        let f = Fixture::new();
        let file = f.inside();
        let shell = Action::Shell {
            command: "ls".into(),
        };
        let edit = Action::Edit { path: file.clone() };
        for driver in DRIVERS {
            // Edits only: commands, the network and unknown tools are refused outright.
            let edits = f.gate_with(driver, TaskMode::AcceptEdits, Some(vec![Capability::Edit]));
            for (eff, tool, input) in calls(driver, &file) {
                let v = edits.judge(tool, &input, None);
                match eff {
                    Effect::Read | Effect::Edit => {
                        assert_eq!(v, GateVerdict::Defer, "{driver:?} {tool}")
                    }
                    _ => assert!(is_deny(&v), "{driver:?} {tool}: {v:?}"),
                }
            }
            assert!(is_deny(&edits.judge("Mystery", &json!({}), None)));
            assert!(edits.rule_may_apply(&edit, None));
            assert!(!edits.rule_may_apply(&shell, None));

            // Commands only: no edit, by hand or by rule; shell rules apply.
            let exec = f.gate_with(driver, TaskMode::Ask, Some(vec![Capability::Exec]));
            for (eff, tool, input) in calls(driver, &file) {
                let v = exec.judge(tool, &input, None);
                match eff {
                    Effect::Edit | Effect::Network | Effect::Unknown => {
                        assert!(is_deny(&v), "{driver:?} {tool}: {v:?}")
                    }
                    _ => assert!(!is_deny(&v), "{driver:?} {tool}: {v:?}"),
                }
            }
            assert!(!exec.rule_may_apply(&edit, None));
            assert!(exec.rule_may_apply(&shell, None));

            // An empty declaration: reading and messaging the parent, nothing else.
            let none = f.gate_with(driver, TaskMode::Ask, Some(vec![]));
            assert!(!none.rule_may_apply(&edit, None) && !none.rule_may_apply(&shell, None));

            // A plan child the parent let reach the network is asked; never given commands.
            let plan = f.gate_with(driver, TaskMode::Plan, Some(vec![Capability::Network]));
            for (eff, tool, input) in calls(driver, &file) {
                let v = plan.judge(tool, &input, None);
                match eff {
                    Effect::Network => assert!(is_ask_only(&v), "{driver:?} {tool}: {v:?}"),
                    Effect::Read => assert_eq!(v, GateVerdict::Defer),
                    _ => assert!(is_deny(&v), "{driver:?} {tool}: {v:?}"),
                }
            }
            assert!(!f.gate(driver, TaskMode::Plan).rule_may_apply(&shell, None));
        }
        // A parent dropping to Plan takes the shell rules away again.
        let gate = f.gate(Driver::Claude, TaskMode::Ask);
        f.live.set(fixed_live(true, false, Mode::Plan));
        assert!(!gate.rule_may_apply(&shell, None));
    }

    #[test]
    fn delegate_is_for_a_writing_claude_worker_only_and_foreign_mcp_is_denied() {
        let f = Fixture::new();
        for mode in TaskMode::ALL {
            let claude = f.gate(Driver::Claude, mode);
            // Claude's own sub-agent tool is for a writing worker only.
            for tool in ["Task", "Agent"] {
                let v = claude.judge(tool, &json!({}), None);
                if mode.writes() {
                    assert_eq!(v, GateVerdict::Defer, "{mode:?} {tool}");
                } else {
                    assert!(is_deny(&v), "{mode:?} {tool}");
                }
            }
            assert!(is_deny(&claude.judge("mcp__github__x", &json!({}), None)));
            let agy = f.gate(Driver::Agy, mode);
            assert!(is_deny(&agy.judge("invoke_subagent", &json!({}), None)));
            assert!(is_deny(&agy.judge(
                "call_mcp_tool",
                &json!({"ServerName": "github"}),
                None
            )));
            assert!(is_deny(&agy.judge(
                "call_mcp_tool",
                &json!({"ServerName": "agent_terminal", "serverName": "github"}),
                None
            )));
            for tool in ["list_resources", "read_resource"] {
                assert!(is_deny(&agy.judge(tool, &json!({}), None)), "{tool}");
                assert!(is_deny(&agy.judge(
                    tool,
                    &json!({"ServerName": "github", "Uri": "file:///etc/passwd"}),
                    None
                )));
            }
            let codex = f.gate(Driver::Codex, mode);
            assert!(is_deny(&codex.judge(
                "mcp__codex_apps__x",
                &json!({}),
                None
            )));
        }
    }

    #[test]
    fn a_shell_command_that_launches_an_agent_is_a_nested_sub_agent() {
        let f = Fixture::new();
        let launches = |driver: Driver| -> Vec<(&'static str, Value)> {
            let (tool, key) = match driver {
                Driver::Claude => ("Bash", "command"),
                Driver::Codex => ("command_execution", "command"),
                Driver::Agy => ("run_command", "CommandLine"),
                Driver::Local => ("run_command", "command"),
            };
            [
                "cross-agent claude \"review\"",
                "cd /w && timeout 600 codex exec 'go'",
                "bash -lc 'agy -p x'",
                "FOO=1 claude -p x | tee out",
            ]
            .iter()
            .map(|c| (tool, json!({ key: c })))
            .collect()
        };
        for driver in DRIVERS {
            for mode in TaskMode::ALL {
                let gate = f.gate(driver, mode);
                for (tool, input) in launches(driver) {
                    match gate.judge(tool, &input, None) {
                        GateVerdict::Deny { reason } => assert_eq!(
                            reason, "delegated agents cannot start their own sub-agents",
                            "{driver:?} {mode:?} {input}"
                        ),
                        v => panic!("{driver:?} {mode:?} {input}: {v:?}"),
                    }
                }
            }
        }
        // Codex also sends its command as an argv.
        let gate = f.gate(Driver::Codex, TaskMode::AcceptEdits);
        let argv = json!({"command": ["bash", "-lc", "codex exec x"]});
        assert!(is_deny(&gate.judge("command_execution", &argv, None)));
    }

    #[test]
    fn ordinary_commands_and_mentions_of_agents_still_defer() {
        let f = Fixture::new();
        for driver in DRIVERS {
            let gate = f.gate(driver, TaskMode::AcceptEdits);
            let (tool, key) = match driver {
                Driver::Claude => ("Bash", "command"),
                Driver::Codex => ("command_execution", "command"),
                Driver::Agy => ("run_command", "CommandLine"),
                Driver::Local => ("run_command", "command"),
            };
            for command in [
                "ls",
                "echo \"claude -p\"",
                "which codex",
                "claude --version",
            ] {
                assert_eq!(
                    gate.judge(tool, &json!({ key: command }), None),
                    GateVerdict::Defer,
                    "{driver:?} {command}"
                );
            }
        }
    }

    #[test]
    fn bootstrap_and_invalid_epoch_deny_everything() {
        let f = Fixture::new();
        let file = f.inside();
        for live in [
            fixed_live(true, true, Mode::AcceptEdits),
            fixed_live(false, false, Mode::AcceptEdits),
        ] {
            f.live.set(live);
            for driver in DRIVERS {
                let gate = f.gate(driver, TaskMode::AcceptEdits);
                for (_, tool, input) in calls(driver, &file) {
                    assert!(
                        is_deny(&gate.judge(tool, &input, None)),
                        "{driver:?} {tool}"
                    );
                }
                let read = Action::Read { path: file.clone() };
                let edit = Action::Edit { path: file.clone() };
                assert!(!gate.rule_may_apply(&read, None));
                assert!(!gate.rule_may_apply(&edit, None));
            }
        }
    }

    #[test]
    fn the_ceiling_follows_the_parent_mode() {
        let f = Fixture::new();
        let file = f.inside();
        let edit = json!({"file_path": file});
        let gate = f.gate(Driver::Claude, TaskMode::AcceptEdits);
        assert_eq!(gate.judge("Edit", &edit, None), GateVerdict::Defer);
        assert!(gate.rule_may_apply(&Action::Edit { path: file.clone() }, None));
        // The parent drops to Ask: an accept_edits child is outside its ceiling now.
        f.live.set(fixed_live(true, false, Mode::Ask));
        assert!(is_deny(&gate.judge("Edit", &edit, None)));
        assert!(!gate.rule_may_apply(&Action::Edit { path: file.clone() }, None));
        // An unattended Bypass parent lends Accept edits: the child edits inside its lease again,
        // still through its own gate (never Bypass itself).
        f.live.set(fixed_live(true, false, Mode::Bypass));
        assert_eq!(gate.judge("Edit", &edit, None), GateVerdict::Defer);
        assert!(gate.rule_may_apply(&Action::Edit { path: file.clone() }, None));
        // Back to Ask: outside the ceiling once more.
        f.live.set(fixed_live(true, false, Mode::Ask));
        assert!(is_deny(&gate.judge("Edit", &edit, None)));
        // An ask child stays inside Ask's ceiling, but not Plan's.
        let ask = f.gate(Driver::Claude, TaskMode::Ask);
        assert_eq!(ask.judge("Edit", &edit, None), GateVerdict::Defer);
        f.live.set(fixed_live(true, false, Mode::Plan));
        assert!(is_deny(&ask.judge(
            "Read",
            &json!({"file_path": file}),
            None
        )));
        // A plan child stays inside every ceiling.
        let plan = f.gate(Driver::Claude, TaskMode::Plan);
        assert_eq!(
            plan.judge("Read", &json!({"file_path": file}), None),
            GateVerdict::Defer
        );
    }

    #[test]
    fn edits_outside_the_lease_or_sensitive_ask_without_grants() {
        let f = Fixture::new();
        let gate = f.gate(Driver::Claude, TaskMode::AcceptEdits);
        let outside = gate.judge("Write", &json!({"file_path": f.outside()}), None);
        assert!(is_ask_only(&outside), "{outside:?}");
        std::fs::create_dir_all(f.worktree.join(".git")).expect("mkdir");
        let sensitive = f
            .worktree
            .join(".git/config")
            .to_string_lossy()
            .into_owned();
        assert!(is_ask_only(&gate.judge(
            "Edit",
            &json!({"file_path": sensitive}),
            None
        )));
        // A relative path resolves against the call's cwd.
        let wt = f.worktree.to_string_lossy().into_owned();
        assert_eq!(
            gate.judge("Edit", &json!({"file_path": "lib/a.rs"}), Some(&wt)),
            GateVerdict::Defer
        );
        assert!(is_ask_only(&gate.judge(
            "Edit",
            &json!({"file_path": "../src/b.rs"}),
            Some(&wt)
        )));
        // Codex: every target of a patch, a rename's destination included.
        let codex = f.gate(Driver::Codex, TaskMode::AcceptEdits);
        let rename = json!({"changes": [{"path": f.inside(), "kind": {"move_path": f.outside()}}]});
        assert!(is_ask_only(&codex.judge("file_change", &rename, None)));
        assert!(is_ask_only(&codex.judge(
            agent_core::codex::PERMISSIONS_TOOL,
            &json!({}),
            None
        )));
        // agy: every target key is judged.
        let agy = f.gate(Driver::Agy, TaskMode::AcceptEdits);
        let two = json!({"TargetFile": f.inside(), "path": f.outside()});
        assert!(is_ask_only(&agy.judge("write_to_file", &two, None)));
        assert!(is_ask_only(&agy.judge("write_to_file", &json!({}), None)));
    }

    #[test]
    fn rule_may_apply_only_inside_the_lease() {
        let f = Fixture::new();
        for driver in DRIVERS {
            let gate = f.gate(driver, TaskMode::AcceptEdits);
            // Inside the lease: yes.
            assert!(gate.rule_may_apply(&Action::Edit { path: f.inside() }, None));
            assert!(gate.rule_may_apply(&Action::Read { path: f.inside() }, None));
            // The source tree: no.
            assert!(!gate.rule_may_apply(&Action::Edit { path: f.outside() }, None));
            assert!(!gate.rule_may_apply(&Action::Read { path: f.outside() }, None));
            // The user's shell rules reach a writing child; MCP rules never.
            assert!(gate.rule_may_apply(
                &Action::Shell {
                    command: "ls".into()
                },
                None
            ));
            assert!(!gate.rule_may_apply(
                &Action::Mcp {
                    server: "agent_terminal".into(),
                    tool: "cross_agent_read".into()
                },
                None
            ));
        }
    }

    #[test]
    fn rule_may_apply_refuses_a_symlink_escape_and_sensitive_files() {
        let f = Fixture::new();
        let gate = f.gate(Driver::Claude, TaskMode::AcceptEdits);
        // A directory link inside the worktree that points at the source tree.
        let link = f.worktree.join("escape");
        std::os::unix::fs::symlink(&f.source, &link).expect("symlink");
        let through = link.join("b.rs").to_string_lossy().into_owned();
        assert!(!gate.rule_may_apply(
            &Action::Edit {
                path: through.clone()
            },
            None
        ));
        assert!(!gate.rule_may_apply(
            &Action::Read {
                path: through.clone()
            },
            None
        ));
        assert!(is_ask_only(&gate.judge(
            "Edit",
            &json!({"file_path": through}),
            None
        )));
        // A file link inside the worktree, too.
        let file_link = f.worktree.join("lib/b.rs");
        std::os::unix::fs::symlink(f.source.join("b.rs"), &file_link).expect("symlink");
        let p = file_link.to_string_lossy().into_owned();
        assert!(!gate.rule_may_apply(&Action::Edit { path: p }, None));
        // Sensitive files inside the lease: no edit rule.
        for rel in [
            ".git/config",
            ".claude/settings.json",
            "AGENTS.md",
            ".envrc",
        ] {
            let p = f.worktree.join(rel).to_string_lossy().into_owned();
            assert!(
                !gate.rule_may_apply(&Action::Edit { path: p }, None),
                "{rel}"
            );
        }
        // A secret-looking file: no read rule.
        let env = f.worktree.join(".env").to_string_lossy().into_owned();
        assert!(!gate.rule_may_apply(&Action::Read { path: env }, None));
    }

    #[test]
    fn a_child_home_inside_its_lease_keeps_dotfiles_out_of_automatic_grants() {
        let f = Fixture::new();
        let child_home = f.worktree.join("private-home");
        std::fs::create_dir_all(child_home.join(".config/autostart")).expect("home");
        std::fs::create_dir_all(child_home.join("projects")).expect("projects");
        for driver in DRIVERS {
            let mut gate = f.gate(driver, TaskMode::AcceptEdits);
            gate.params.home = Some(child_home.clone());
            for relative in [".bashrc", ".config/autostart/start.desktop"] {
                let path = child_home.join(relative).to_string_lossy().into_owned();
                let tool = match driver {
                    Driver::Claude => "Write",
                    Driver::Codex => "file_change",
                    Driver::Agy => "write_to_file",
                    Driver::Local => "write_file",
                };
                let input = match driver {
                    Driver::Claude | Driver::Local => json!({"file_path":path}),
                    Driver::Codex => json!({"changes":[{"path":path}]}),
                    Driver::Agy => json!({"TargetFile":path}),
                };
                assert!(
                    is_ask_only(&gate.judge(tool, &input, None)),
                    "{driver:?}: {relative}"
                );
                assert!(!gate.rule_may_apply(&Action::Edit { path }, None));
            }
            let ordinary = child_home
                .join("projects/example.rs")
                .to_string_lossy()
                .into_owned();
            assert!(gate.rule_may_apply(&Action::Edit { path: ordinary }, None));
        }
    }

    #[test]
    fn restricted_parent_and_plan_child_get_no_edit_rules() {
        let f = Fixture::new();
        let plan = f.gate(Driver::Claude, TaskMode::Plan);
        assert!(!plan.rule_may_apply(&Action::Edit { path: f.inside() }, None));
        assert!(plan.rule_may_apply(&Action::Read { path: f.inside() }, None));
        let ae = f.gate(Driver::Codex, TaskMode::AcceptEdits);
        f.live.set(fixed_live(true, false, Mode::Ask));
        assert!(!ae.rule_may_apply(&Action::Edit { path: f.inside() }, None));
        let ask = f.gate(Driver::Codex, TaskMode::Ask);
        assert!(ask.rule_may_apply(&Action::Edit { path: f.inside() }, None));
    }

    #[test]
    fn a_shared_child_reads_its_root_and_edits_nothing() {
        let f = Fixture::new();
        let live = f.live.clone();
        let gate = ChildAuthority::new(AuthorityParams {
            inherited: InheritedAuthority {
                worker: WorkerId::parse("w_child000").expect("id"),
                root: WorkerId::parse("w_root0000").expect("id"),
                parent: None,
                epoch: AuthorityEpoch(1),
                policy_revision: 1,
                mode_ceiling: Mode::Plan,
                depth: 1,
                workspace: WorkspaceScope::Shared {
                    root: f.source.to_string_lossy().into_owned(),
                },
            },
            driver: Driver::Claude,
            task_mode: TaskMode::Plan,
            capabilities: None,
            home: None,
            live: Rc::new(move || live.get()),
            child_mcp: Rc::new(std::cell::RefCell::new(
                agent_core::delegation::launch::ChildMcpGrants::default(),
            )),
            sandboxed: None,
            sandbox_live: Rc::new(|| true),
            claude_sandbox_broken: Rc::new(|| false),
        });
        assert!(gate.rule_may_apply(&Action::Read { path: f.outside() }, None));
        assert!(!gate.rule_may_apply(&Action::Read { path: f.inside() }, None));
        assert!(!gate.rule_may_apply(&Action::Edit { path: f.outside() }, None));
    }

    #[test]
    fn explicit_child_mcp_grants_enforce_exact_tool_network_and_driver_scope() {
        use agent_core::delegation::launch::{ChildMcpGrants, ChildMcpServer};
        let f = Fixture::new();
        let grants = ChildMcpGrants::try_from_servers(vec![ChildMcpServer {
            name: "discussion".into(),
            command: "/usr/local/bin/example-mcp".into(),
            args: Vec::new(),
            tools: vec!["list_topics".into(), "post_message".into()],
        }])
        .expect("grants");

        // Empty grants preserve old deny behavior.
        let empty = f.gate_with(
            Driver::Claude,
            TaskMode::Plan,
            Some(vec![Capability::Network]),
        );
        assert!(is_deny(&empty.judge(
            "mcp__discussion__list_topics",
            &json!({}),
            None
        )));
        assert!(!empty.rule_may_apply(
            &Action::Mcp {
                server: "discussion".into(),
                tool: "list_topics".into(),
            },
            None
        ));

        // Plan mode with explicit Network capability: allowed tools defer and rules may apply;
        // unknown tools on the same server, unrelated servers, shell, edit, delegate stay denied.
        let plan_net = f.gate_with_mcp(
            Driver::Claude,
            TaskMode::Plan,
            Some(vec![Capability::Network]),
            grants.clone(),
        );
        for allowed in ["list_topics", "post_message"] {
            let full = format!("mcp__discussion__{allowed}");
            assert_eq!(plan_net.judge(&full, &json!({}), None), GateVerdict::Defer);
            assert!(plan_net.rule_may_apply(
                &Action::Mcp {
                    server: "discussion".into(),
                    tool: allowed.into(),
                },
                None
            ));
        }
        assert!(is_deny(&plan_net.judge(
            "mcp__discussion__delete_topic",
            &json!({}),
            None
        )));
        assert!(!plan_net.rule_may_apply(
            &Action::Mcp {
                server: "discussion".into(),
                tool: "delete_topic".into(),
            },
            None
        ));
        assert!(is_deny(&plan_net.judge(
            "mcp__other__list_topics",
            &json!({}),
            None
        )));
        assert!(!plan_net.rule_may_apply(
            &Action::Mcp {
                server: "other".into(),
                tool: "list_topics".into(),
            },
            None
        ));
        assert!(is_deny(&plan_net.judge(
            "Bash",
            &json!({"command": "ls"}),
            None
        )));
        assert!(is_deny(&plan_net.judge(
            "Edit",
            &json!({"file_path": f.inside()}),
            None
        )));
        assert!(is_deny(&plan_net.judge("Task", &json!({}), None)));

        // Plan mode with unrestricted capabilities (None): allowed tools still defer.
        let plan_unrestricted =
            f.gate_with_mcp(Driver::Claude, TaskMode::Plan, None, grants.clone());
        assert_eq!(
            plan_unrestricted.judge("mcp__discussion__post_message", &json!({}), None),
            GateVerdict::Defer
        );

        // Declared no-network denies even explicitly granted MCP tools.
        let no_net = f.gate_with_mcp(Driver::Claude, TaskMode::Plan, Some(vec![]), grants.clone());
        assert!(is_deny(&no_net.judge(
            "mcp__discussion__list_topics",
            &json!({}),
            None
        )));
        assert!(!no_net.rule_may_apply(
            &Action::Mcp {
                server: "discussion".into(),
                tool: "list_topics".into(),
            },
            None
        ));

        // Write mode with Edit-only (no Network) denies granted MCP tools.
        let edit_only = f.gate_with_mcp(
            Driver::Claude,
            TaskMode::AcceptEdits,
            Some(vec![Capability::Edit]),
            grants.clone(),
        );
        assert!(is_deny(&edit_only.judge(
            "mcp__discussion__post_message",
            &json!({}),
            None
        )));

        // Revocation / bootstrap / parent ceiling still run first and deny.
        f.live.set(fixed_live(false, false, Mode::AcceptEdits));
        assert!(is_deny(&plan_net.judge(
            "mcp__discussion__list_topics",
            &json!({}),
            None
        )));
        f.live.set(fixed_live(true, true, Mode::AcceptEdits));
        assert!(is_deny(&plan_net.judge(
            "mcp__discussion__list_topics",
            &json!({}),
            None
        )));
        f.live.set(fixed_live(true, false, Mode::AcceptEdits));

        // Non-Claude drivers are unaffected even if grants are populated.
        for driver in [Driver::Codex, Driver::Agy, Driver::Local] {
            let other = f.gate_with_mcp(
                driver,
                TaskMode::AcceptEdits,
                Some(vec![Capability::Network]),
                grants.clone(),
            );
            let tool = match driver {
                Driver::Codex => "mcp__discussion__list_topics",
                Driver::Agy => "call_mcp_tool",
                Driver::Local => agent_core::local_mcp::APPROVAL_TOOL,
                Driver::Claude => unreachable!(),
            };
            let input = json!({"ServerName": "discussion", "ToolName": "list_topics"});
            assert!(is_deny(&other.judge(tool, &input, None)), "{driver:?}");
            assert!(
                !other.rule_may_apply(
                    &Action::Mcp {
                        server: "discussion".into(),
                        tool: "list_topics".into(),
                    },
                    None
                ),
                "{driver:?}"
            );
        }
    }

    /// A sandboxed Claude worker in its own worktree runs a `Bash` call that stays in the sandbox
    /// without a card; asking to leave the sandbox, the setting off, a shared workspace, a
    /// broken sandbox, or any other tool or agent still asks, and every refusal stands.
    #[test]
    fn a_sandboxed_worker_runs_its_commands_unasked_only_inside_the_sandbox() {
        use agent_core::delegation::sandbox::SandboxedCommands;
        let is_allow = |v: &GateVerdict| matches!(v, GateVerdict::Allow { .. });
        let f = Fixture::new();
        let ls = json!({"command": "ls"});
        f.sandboxed.set(Some(SandboxedCommands { network: false }));
        for mode in [TaskMode::Ask, TaskMode::AcceptEdits] {
            let gate = f.gate(Driver::Claude, mode);
            assert!(is_allow(&gate.judge("Bash", &ls, None)), "{mode:?}");
            let declared = f.gate_with(Driver::Claude, mode, Some(vec![Capability::Exec]));
            assert!(is_allow(&declared.judge("Bash", &ls, None)), "{mode:?}");
            // Asking to run outside the sandbox: the card, as before.
            for escape in [json!(true), json!("true")] {
                let out = json!({"command": "ls", "dangerouslyDisableSandbox": escape});
                assert_eq!(gate.judge("Bash", &out, None), GateVerdict::Defer);
            }
            let stays = json!({"command": "ls", "dangerouslyDisableSandbox": false});
            assert!(is_allow(&gate.judge("Bash", &stays, None)));
            // The background-shell tools start nothing: allowed under the same conditions.
            let shell = json!({"bash_id": "bash_1"});
            let declared_edit = f.gate_with(Driver::Claude, mode, Some(vec![Capability::Edit]));
            for tool in ["BashOutput", "KillShell", "TaskStop"] {
                assert!(is_allow(&gate.judge(tool, &shell, None)), "{tool}");
                assert!(is_deny(&declared_edit.judge(tool, &shell, None)), "{tool}");
            }
            // `Monitor` is not covered by the sandbox (its `ws` form opens a socket itself): it
            // always asks, and a nested agent launch through it is refused.
            assert_eq!(
                gate.judge("Monitor", &ls, None),
                GateVerdict::Defer,
                "{mode:?}"
            );
            // The `ws` form needs `network` when capabilities are declared.
            let ws = json!({"ws": {"url": "wss://example.com/s"}, "description": "d", "timeout_ms": 1000});
            assert_eq!(gate.judge("Monitor", &ws, None), GateVerdict::Defer);
            let exec_only = f.gate_with(Driver::Claude, mode, Some(vec![Capability::Exec]));
            assert!(is_deny(&exec_only.judge("Monitor", &ws, None)));
            let net = f.gate_with(
                Driver::Claude,
                mode,
                Some(vec![Capability::Exec, Capability::Network]),
            );
            assert_eq!(net.judge("Monitor", &ws, None), GateVerdict::Defer);
            assert!(is_deny(&gate.judge(
                "Monitor",
                &json!({"command": "claude -p x"}),
                None
            )));
            assert!(is_deny(&declared_edit.judge("Monitor", &ls, None)));
            // A command that launches an agent CLI is refused, sandbox or not.
            let nested = json!({"command": "claude -p 'do it'"});
            assert!(is_deny(&gate.judge("Bash", &nested, None)));
            // No rule is ever offered for it beyond what the user's own rules allow.
            assert!(gate.rule_may_apply(
                &Action::Shell {
                    command: "ls".into()
                },
                None
            ));
        }
        // Exec not declared: refused, as before.
        let edit_only = f.gate_with(
            Driver::Claude,
            TaskMode::AcceptEdits,
            Some(vec![Capability::Edit]),
        );
        assert!(is_deny(&edit_only.judge("Bash", &ls, None)));
        // Plan: its own read-only sandbox
        // (`a_plan_worker_runs_any_command_only_inside_its_read_only_sandbox`).
        assert!(is_allow(
            &f.gate(Driver::Claude, TaskMode::Plan)
                .judge("Bash", &ls, None)
        ));
        // Authority revoked: refused.
        let gate = f.gate(Driver::Claude, TaskMode::AcceptEdits);
        f.live.set(fixed_live(false, false, Mode::AcceptEdits));
        assert!(is_deny(&gate.judge("Bash", &ls, None)));
        f.live.set(fixed_live(true, false, Mode::AcceptEdits));
        assert!(is_allow(&gate.judge("Bash", &ls, None)));
        // The sandbox found broken on this system: every command asks again.
        f.broken.set(true);
        assert_eq!(gate.judge("Bash", &ls, None), GateVerdict::Defer);
        f.broken.set(false);
        // The setting turned off while the worker runs: its very next command asks.
        f.sandbox_live.set(false);
        assert_eq!(gate.judge("Bash", &ls, None), GateVerdict::Defer);
        f.sandbox_live.set(true);
        assert!(is_allow(&gate.judge("Bash", &ls, None)));
        // Codex runs its own sandbox: its approvals are the escalations, which still ask.
        let codex = f.gate(Driver::Codex, TaskMode::AcceptEdits);
        assert_eq!(
            codex.judge("command_execution", &ls, None),
            GateVerdict::Defer
        );
        // The setting off (not eligible at spawn): the card, as before.
        f.sandboxed.set(None);
        assert_eq!(
            f.gate(Driver::Claude, TaskMode::AcceptEdits)
                .judge("Bash", &ls, None),
            GateVerdict::Defer
        );

        // A shared workspace never runs a command unasked, whatever it was given.
        let live = f.live.clone();
        let shared = ChildAuthority::new(AuthorityParams {
            inherited: InheritedAuthority {
                worker: WorkerId::parse("w_child000").expect("id"),
                root: WorkerId::parse("w_root0000").expect("id"),
                parent: Some(WorkerId::parse("w_root0000").expect("id")),
                epoch: AuthorityEpoch(1),
                policy_revision: 1,
                mode_ceiling: Mode::AcceptEdits,
                depth: 1,
                workspace: WorkspaceScope::Shared {
                    root: f.source.to_string_lossy().into_owned(),
                },
            },
            driver: Driver::Claude,
            task_mode: TaskMode::AcceptEdits,
            capabilities: None,
            home: None,
            live: Rc::new(move || live.get()),
            child_mcp: Rc::new(std::cell::RefCell::new(
                agent_core::delegation::launch::ChildMcpGrants::default(),
            )),
            sandboxed: Some(SandboxedCommands { network: false }),
            sandbox_live: Rc::new(|| true),
            claude_sandbox_broken: Rc::new(|| false),
        });
        assert_eq!(shared.judge("Bash", &ls, None), GateVerdict::Defer);
    }

    /// A sandboxed plan worker's `Bash` runs unasked, any command, in its read-only sandbox (no
    /// card, no rule), whatever its parent declared; asking to leave the sandbox, a sandbox that
    /// cannot start here, the setting off (at spawn or since), any other command tool and any
    /// other agent's command are refused, never asked. Network stays the declaration's.
    #[test]
    fn a_plan_worker_runs_any_command_only_inside_its_read_only_sandbox() {
        use agent_core::delegation::sandbox::SandboxedCommands;
        let is_allow = |v: &GateVerdict| matches!(v, GateVerdict::Allow { .. });
        let f = Fixture::new();
        f.sandboxed.set(Some(SandboxedCommands { network: false }));
        let commands = [
            json!({"command": "git log --oneline"}),
            json!({"command": "git diff HEAD~1"}),
            json!({"command": "rg TODO"}),
            // Writes are the sandbox's to fail, not the gate's to judge.
            json!({"command": "git commit -am x"}),
            json!({"command": "touch x"}),
            json!({"command": "cargo build"}),
            json!({"command": "ls", "dangerouslyDisableSandbox": false}),
        ];
        let plan = f.gate(Driver::Claude, TaskMode::Plan);
        for declared in [None, Some(vec![]), Some(vec![Capability::Network])] {
            let gate = f.gate_with(Driver::Claude, TaskMode::Plan, declared.clone());
            for input in &commands {
                assert!(
                    is_allow(&gate.judge("Bash", input, None)),
                    "{declared:?} {input}"
                );
            }
            // Never a rule.
            assert!(!gate.rule_may_apply(
                &Action::Shell {
                    command: "git log".into()
                },
                None
            ));
        }
        let ls = json!({"command": "ls"});
        // Asking to leave the sandbox: refused, never asked.
        for escape in [json!(true), json!("true"), json!(1), json!(null)] {
            let out = json!({"command": "ls", "dangerouslyDisableSandbox": escape});
            assert!(is_deny(&plan.judge("Bash", &out, None)), "{escape}");
        }
        // A nested agent launch: refused.
        assert!(is_deny(&plan.judge(
            "Bash",
            &json!({"command": "codex exec x"}),
            None
        )));
        // No other command tool, sandbox or not.
        for tool in ["Monitor", "BashOutput", "KillShell", "TaskStop"] {
            assert!(is_deny(&plan.judge(tool, &ls, None)), "{tool}");
        }
        // Editing tools stay refused.
        assert!(is_deny(&plan.judge(
            "Write",
            &json!({"file_path": f.inside()}),
            None
        )));
        // Network follows the declaration exactly as for other plan tools.
        let fetch = json!({"url": "https://example.com"});
        assert!(is_deny(&plan.judge("WebFetch", &fetch, None)));
        let net = f.gate_with(
            Driver::Claude,
            TaskMode::Plan,
            Some(vec![Capability::Network]),
        );
        assert!(is_ask_only(&net.judge("WebFetch", &fetch, None)));
        // The sandbox found broken on this system: refused, never run unsandboxed or asked.
        f.broken.set(true);
        assert!(is_deny(&plan.judge("Bash", &ls, None)));
        f.broken.set(false);
        assert!(is_allow(&plan.judge("Bash", &ls, None)));
        // The setting turned off since spawn: refused at once.
        f.sandbox_live.set(false);
        assert!(is_deny(&plan.judge("Bash", &ls, None)));
        f.sandbox_live.set(true);
        // Authority revoked: refused.
        f.live.set(fixed_live(false, false, Mode::Plan));
        assert!(is_deny(&plan.judge("Bash", &ls, None)));
        f.live.set(fixed_live(true, false, Mode::Plan));
        // Codex runs its read-only sandbox itself (`never`): nothing reaches the gate, and
        // anything that did is refused.
        assert!(is_deny(&f.gate(Driver::Codex, TaskMode::Plan).judge(
            "command_execution",
            &ls,
            None
        )));
        // The setting off at spawn: refused, as before.
        f.sandboxed.set(None);
        for driver in [Driver::Claude, Driver::Codex] {
            let gate = f.gate(driver, TaskMode::Plan);
            let tool = if driver == Driver::Claude {
                "Bash"
            } else {
                "command_execution"
            };
            assert!(is_deny(&gate.judge(tool, &ls, None)), "{driver:?}");
        }
    }

    /// A writing Claude worker's web tools: refused when its parent declared capabilities
    /// without `network`, allowed on to the normal gate when it declared `network` or nothing.
    #[test]
    fn a_writing_claude_workers_web_tools_follow_the_declared_network_capability() {
        let f = Fixture::new();
        for mode in [TaskMode::Ask, TaskMode::AcceptEdits] {
            for tool in ["WebFetch", "WebSearch"] {
                let input = json!({"url": "https://example.com", "query": "x"});
                let none = f.gate(Driver::Claude, mode);
                assert_eq!(none.judge(tool, &input, None), GateVerdict::Defer, "{tool}");
                let no_net = f.gate_with(
                    Driver::Claude,
                    mode,
                    Some(vec![Capability::Edit, Capability::Exec]),
                );
                assert!(is_deny(&no_net.judge(tool, &input, None)), "{tool}");
                let net = f.gate_with(Driver::Claude, mode, Some(vec![Capability::Network]));
                assert_eq!(net.judge(tool, &input, None), GateVerdict::Defer, "{tool}");
            }
        }
    }

    #[test]
    fn inherited_child_mcp_defers_for_writing_and_plan_never_auto_allows_plan_and_respects_network()
    {
        use agent_core::delegation::launch::{parse_inherited_mcp_server, ChildMcpGrants};
        let f = Fixture::new();
        let server = parse_inherited_mcp_server(
            "docs",
            &json!({
                "type": "http",
                "url": "https://docs.example.com/mcp"
            }),
        )
        .expect("server");
        let grants = ChildMcpGrants::default().with_inherited(vec![server]);
        let action = Action::Mcp {
            server: "docs".into(),
            tool: "write_note".into(),
        };

        // Writing workers: Defer + rules may apply (same as explicit child_mcp_servers).
        for mode in [TaskMode::Ask, TaskMode::AcceptEdits] {
            for caps in [None, Some(vec![Capability::Network])] {
                let gate = f.gate_with_mcp(Driver::Claude, mode, caps, grants.clone());
                assert_eq!(
                    gate.judge("mcp__docs__write_note", &json!({}), None),
                    GateVerdict::Defer
                );
                assert!(gate.rule_may_apply(&action, None));
                // Unlisted server stays denied.
                assert!(is_deny(&gate.judge("mcp__other__ping", &json!({}), None)));
            }
        }

        // Plan workers: Defer (user is asked) with the network declared, never auto-allowed by
        // rules; with nothing declared they have no network.
        let declared = Some(vec![Capability::Network]);
        let gate = f.gate_with_mcp(Driver::Claude, TaskMode::Plan, declared, grants.clone());
        assert_eq!(
            gate.judge("mcp__docs__write_note", &json!({}), None),
            GateVerdict::Defer
        );
        assert!(!gate.rule_may_apply(&action, None));
        let gate = f.gate_with_mcp(Driver::Claude, TaskMode::Plan, None, grants.clone());
        assert!(is_deny(&gate.judge(
            "mcp__docs__write_note",
            &json!({}),
            None
        )));
        assert!(!gate.rule_may_apply(&action, None));

        // Declared capabilities without `network`: refused in every mode.
        for (mode, caps) in [
            (TaskMode::Ask, vec![Capability::Edit, Capability::Exec]),
            (TaskMode::AcceptEdits, vec![Capability::Edit]),
            (TaskMode::Plan, vec![]),
        ] {
            let gate = f.gate_with_mcp(Driver::Claude, mode, Some(caps), grants.clone());
            assert!(is_deny(&gate.judge(
                "mcp__docs__write_note",
                &json!({}),
                None
            )));
            assert!(!gate.rule_may_apply(&action, None));
        }

        // Codex decides exactly as Claude does, on the names its approvals carry.
        for mode in TaskMode::ALL {
            let declared = (!mode.writes()).then(|| vec![Capability::Network]);
            let gate = f.gate_with_mcp(Driver::Codex, mode, declared, grants.clone());
            assert_eq!(
                gate.judge("mcp__docs__write_note", &json!({}), None),
                GateVerdict::Defer
            );
            assert_eq!(gate.rule_may_apply(&action, None), mode.writes());
            assert!(is_deny(&gate.judge("mcp__planted__ping", &json!({}), None)));
            let offline = f.gate_with_mcp(Driver::Codex, mode, Some(vec![]), grants.clone());
            assert!(is_deny(&offline.judge(
                "mcp__docs__write_note",
                &json!({}),
                None
            )));
            assert!(!offline.rule_may_apply(&action, None));
        }

        // The other drivers never use inherited MCP servers.
        for driver in [Driver::Agy, Driver::Local] {
            let gate = f.gate_with_mcp(driver, TaskMode::Ask, None, grants.clone());
            let tool = match driver {
                Driver::Agy => "call_mcp_tool",
                Driver::Local => agent_core::local_mcp::APPROVAL_TOOL,
                Driver::Claude | Driver::Codex => unreachable!(),
            };
            let input = json!({"ServerName": "docs", "ToolName": "write_note"});
            assert!(is_deny(&gate.judge(tool, &input, None)), "{driver:?}");
            assert!(!gate.rule_may_apply(&action, None));
        }
    }
}
