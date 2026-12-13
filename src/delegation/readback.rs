//! Child read-back. The launch mapping and checker share the Codex policy extraction
//! and comparison helpers.

use agent_core::adapter::Driver;
use agent_core::delegation::authority::TaskMode;
use agent_core::delegation::launch::ChildMcpGrants;
use agent_core::delegation::{ErrorCode, ToolError};
use agent_core::event::TurnState;
use serde_json::Value;

#[derive(Default)]
pub(super) struct Readback {
    driver: Option<Driver>,
    mode: Option<TaskMode>,
    pub ready: bool,
    pub bootstrap: bool,
    init: bool,
    model: bool,
    violated: bool,
    pub(super) failed: bool,
    policy: bool,
    server: bool,
    /// What a Local child's parent declared beyond reading (its read-back compares the policy
    /// the runner reports applying).
    capabilities: Option<Vec<agent_core::delegation::authority::Capability>>,
    /// Snapshot of explicit child MCP server grants for this Claude generation.
    child_mcp: ChildMcpGrants,
    /// The worker runs its commands in its agent's sandbox without asking: Codex must read
    /// back `on-request` (a plan worker `never` with `readOnly`), Claude must report its sandbox
    /// on (a plan worker's tools then hold `Bash`).
    sandboxed: bool,
    /// Its parent declared `network` (a Codex read-back reporting network otherwise fails).
    sandbox_network: bool,
}
pub(super) enum Step {
    Wait,
    Task,
    Stop(ToolError),
}
impl Readback {
    pub(super) fn child(driver: Driver, mode: TaskMode) -> Self {
        Self {
            driver: Some(driver),
            mode: Some(mode),
            bootstrap: driver == Driver::Claude,
            ..Self::default()
        }
    }
    /// The capabilities the child was declared with (its Local read-back checks them).
    pub(super) fn with_capabilities(
        mut self,
        capabilities: Option<Vec<agent_core::delegation::authority::Capability>>,
    ) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// The explicit child MCP server snapshot for this Claude generation.
    pub(super) fn with_child_mcp(mut self, child_mcp: ChildMcpGrants) -> Self {
        if self.driver == Some(Driver::Claude) {
            self.child_mcp = child_mcp;
        }
        self
    }

    /// Whether the worker was launched to run its commands sandboxed (`ChildSpec::sandboxed`).
    pub(super) fn with_sandboxed(
        mut self,
        sandboxed: Option<agent_core::delegation::sandbox::SandboxedCommands>,
    ) -> Self {
        self.sandboxed = sandboxed.is_some()
            && matches!(self.driver, Some(Driver::Claude | Driver::Codex))
            && self.mode.is_some();
        self.sandbox_network = self.sandboxed && sandboxed.is_some_and(|s| s.network);
        self
    }

    /// The launch's final snapshot found the worker's sandboxed commands gone: its process is
    /// started, and read back, asking for every command.
    pub(super) fn drop_sandbox(&mut self) {
        self.sandboxed = false;
        self.sandbox_network = false;
    }

    /// The launch being read back was prepared to run its commands sandboxed.
    pub(super) fn sandboxed(&self) -> bool {
        self.sandboxed
    }

    /// The policy a Local child's runner must report it applied.
    fn local_policy(&self) -> agent_core::local_agent::LocalChildPolicy {
        agent_core::local_agent::LocalChildPolicy {
            task_mode: self.mode.unwrap_or(TaskMode::Plan),
            capabilities: self.capabilities.clone(),
        }
    }

    /// The child's process has spawned. agy has no read-back of its own (its launch was proven
    /// before the spawn), but its session takes input only once that spawn is done: before it,
    /// a task is refused as `runtime_unavailable`. So agy becomes ready here, and only here.
    pub(super) fn started(&mut self) -> Step {
        if self.driver != Some(Driver::Agy) || self.failed || self.ready {
            return Step::Wait;
        }
        self.ready = true;
        Step::Task
    }
    pub(super) fn line(&mut self, v: &Value) -> Step {
        if self.failed {
            return Step::Wait;
        }
        match self.driver {
            Some(Driver::Claude) if self.bootstrap => {
                if contains_tool(v) {
                    self.violated = true;
                    return self.stop(
                        ErrorCode::RouteUnverified,
                        "tool use during Claude startup check",
                    );
                }
                if v.get("type").and_then(Value::as_str) == Some("system")
                    && v.get("subtype").and_then(Value::as_str) == Some("init")
                {
                    let tools = strings(v.get("tools"));
                    let servers = v.get("mcp_servers").and_then(Value::as_array).map(|a| {
                        a.iter()
                            .filter_map(|x| {
                                x.as_str().or_else(|| x.get("name").and_then(Value::as_str))
                            })
                            .map(str::to_owned)
                            .collect::<Vec<_>>()
                    });
                    self.init = self
                        .mode
                        .zip(tools)
                        .zip(servers)
                        .is_some_and(|((m, t), s)| {
                            agent_core::delegation::launch::claude_child_init_ok_with_grants(
                                m,
                                self.sandboxed,
                                &t,
                                &s,
                                &self.child_mcp,
                            )
                        });
                    if !self.init {
                        return self.stop(
                            ErrorCode::RouteUnverified,
                            "Claude startup tools or MCP servers differ from the child policy",
                        );
                    }
                    // Its commands are allowed unasked only because they run in the sandbox: a
                    // Claude that does not report it on never takes the task.
                    if self.sandboxed
                        && v.get("sandbox_enabled").and_then(Value::as_bool) != Some(true)
                    {
                        self.init = false;
                        return self.stop(
                            ErrorCode::RouteUnverified,
                            "Claude did not report its command sandbox on",
                        );
                    }
                }
                if v.pointer("/message/model")
                    .and_then(Value::as_str)
                    .is_some_and(|m| !m.is_empty() && m != "unrecognized_model")
                {
                    self.model = true;
                }
                if v.pointer("/message/model").and_then(Value::as_str) == Some("unrecognized_model")
                {
                    return self.stop(
                        ErrorCode::ProviderUnavailable,
                        "Claude did not recognise the model",
                    );
                }
            }
            Some(Driver::Codex) => {
                // A sandboxed plan worker's turns carry its network, which its thread cannot:
                // the effective policy Codex reports for a turn must be the one it was sent.
                if self.sandboxed
                    && self.mode == Some(TaskMode::Plan)
                    && v.get("method").and_then(Value::as_str) == Some("thread/settings/updated")
                    && !codex_plan_turn_policy_ok(
                        v.pointer("/params/threadSettings"),
                        self.sandbox_network,
                    )
                {
                    return self.stop(
                        ErrorCode::RouteUnverified,
                        "Codex reported a turn sandbox other than the read-only one requested",
                    );
                }
                if v.get("method").and_then(Value::as_str)
                    == Some("mcpServer/startupStatus/updated")
                {
                    let params = &v["params"];
                    let name = params
                        .get("name")
                        .or_else(|| params.get("serverName"))
                        .and_then(Value::as_str);
                    if name != Some("agent_terminal") {
                        return self.stop(
                            ErrorCode::ProviderUnavailable,
                            "an MCP server other than agent_terminal started",
                        );
                    }
                    self.server |= params.get("status").and_then(Value::as_str) == Some("ready");
                }
                if let Some(result) = v.get("result").filter(|r| r.get("thread").is_some()) {
                    let mode = self.mode.unwrap_or(TaskMode::Plan);
                    let sandbox = if mode == TaskMode::Plan {
                        "readOnly"
                    } else {
                        "workspaceWrite"
                    };
                    let approval = match (mode, self.sandboxed) {
                        (TaskMode::Plan, true) => "never",
                        (_, true) => "on-request",
                        (_, false) => "untrusted",
                    };
                    self.policy = codex_policy_read_back(
                        &CodexRequested {
                            approval_policy: approval.into(),
                            sandbox_type: sandbox.into(),
                        },
                        result,
                    );
                    // A sandboxed worker's commands run unasked only inside its sandbox, so the
                    // sandbox read back must be exactly the one asked for: its network what the
                    // parent declared (a boolean, never missing), and no folder writable beside
                    // the worktree. Codex reports both on a `workspaceWrite` sandbox (recorded in
                    // tests/fixtures/real/delegation/codex). A plan worker's `readOnly` thread
                    // reports its network, never on unless declared (its turns carry the
                    // declared network: a thread has no setting for a read-only one), and no
                    // writable folder at all.
                    if self.sandboxed && mode == TaskMode::Plan {
                        let sandbox = result.get("sandbox");
                        let network = sandbox
                            .and_then(|s| s.get("networkAccess"))
                            .and_then(Value::as_bool);
                        let roots = sandbox.and_then(|s| s.get("writableRoots"));
                        if network.is_none_or(|on| on && !self.sandbox_network)
                            || roots.is_some_and(|r| r.as_array().is_none_or(|r| !r.is_empty()))
                        {
                            self.policy = false;
                        }
                    } else if self.sandboxed {
                        let sandbox = result.get("sandbox");
                        let network = sandbox
                            .and_then(|s| s.get("networkAccess"))
                            .and_then(Value::as_bool);
                        let roots = sandbox
                            .and_then(|s| s.get("writableRoots"))
                            .and_then(Value::as_array);
                        if network != Some(self.sandbox_network)
                            || roots.is_none_or(|r| !r.is_empty())
                        {
                            self.policy = false;
                        }
                    }
                    if !self.policy {
                        return self.stop(
                            ErrorCode::RouteUnverified,
                            "Codex sandbox or approval policy failed read-back",
                        );
                    }
                }
                if self.policy && self.server && !self.ready {
                    self.ready = true;
                    return Step::Task;
                }
            }
            // The runner reports the policy it applied (its built-ins for the mode, no user MCP
            // server, its own delegation client connected) before its session starts.
            Some(Driver::Local) if !self.ready => {
                use agent_core::event::{Envelope, Event};
                use agent_core::local_agent::{
                    child_echo_ok, ChildPolicyEcho, CHILD_POLICY_REQUEST,
                };
                let Ok(envelope) = serde_json::from_value::<Envelope>(v.clone()) else {
                    return Step::Wait;
                };
                match &envelope.event {
                    Event::ControlResult { ok, .. }
                        if envelope.request.as_deref() == Some(CHILD_POLICY_REQUEST) =>
                    {
                        let echo = ok
                            .clone()
                            .and_then(|ok| serde_json::from_value::<ChildPolicyEcho>(ok).ok());
                        self.policy =
                            echo.is_some_and(|echo| child_echo_ok(&self.local_policy(), &echo));
                        if !self.policy {
                            return self.stop(
                                ErrorCode::RouteUnverified,
                                "the Local runner's policy differs from the child policy",
                            );
                        }
                    }
                    Event::SessionStarted { .. } => {
                        if !self.policy {
                            return self.stop(
                                ErrorCode::RouteUnverified,
                                "the Local runner started without reporting its child policy",
                            );
                        }
                        self.init = true;
                        self.ready = true;
                        return Step::Task;
                    }
                    Event::Error { .. } => {
                        return self.stop(
                            ErrorCode::ProviderUnavailable,
                            "the Local runner refused its startup",
                        );
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Step::Wait
    }
    pub(super) fn ended(&mut self, state: TurnState) -> Step {
        if self.failed || !self.bootstrap {
            return Step::Wait;
        }
        if state == TurnState::Completed && self.init && self.model && !self.violated {
            self.bootstrap = false;
            self.ready = true;
            Step::Task
        } else {
            self.stop(
                ErrorCode::RouteUnverified,
                "Claude startup check did not complete successfully",
            )
        }
    }
    pub(super) fn hello_timeout(&mut self, hello: bool) -> Step {
        if self.failed || self.ready {
            return Step::Wait;
        }
        if self.driver == Some(Driver::Codex) && self.policy && hello {
            self.ready = true;
            Step::Task
        } else if self.driver == Some(Driver::Agy) {
            self.stop(
                ErrorCode::ProviderUnavailable,
                "the agy process did not start within the startup deadline",
            )
        } else {
            self.stop(
                ErrorCode::RouteUnverified,
                "child startup read-back deadline elapsed",
            )
        }
    }
    fn stop(&mut self, code: ErrorCode, text: &str) -> Step {
        self.failed = true;
        self.ready = false;
        Step::Stop(ToolError::new(code, text))
    }
}
fn strings(v: Option<&Value>) -> Option<Vec<String>> {
    v?.as_array()?
        .iter()
        .map(|x| x.as_str().map(str::to_owned))
        .collect()
}
fn contains_tool(v: &Value) -> bool {
    match v {
        Value::Object(o) => {
            o.get("type").and_then(Value::as_str) == Some("tool_use")
                || o.values().any(contains_tool)
        }
        Value::Array(a) => a.iter().any(contains_tool),
        _ => false,
    }
}

/// What a Codex child's `thread/start` or `thread/resume` result must read back as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CodexRequested {
    /// `approvalPolicy`, as sent.
    pub approval_policy: String,
    /// The sandbox policy's `type` (`readOnly`, `workspaceWrite`), as sent.
    pub sandbox_type: String,
}

/// Extracts the read-back expectation from a Codex `(approvalPolicy, sandboxPolicy)` pair, as
/// `agent_core::codex::mode_policy` (roots) or the child mapping returns it. `None` when
/// the sandbox policy has no string `type`: nothing could be checked, so the child must not start.
#[cfg(test)]
pub(crate) fn codex_requested(policy: &(&'static str, Value)) -> Option<CodexRequested> {
    let (approval, sandbox) = policy;
    let sandbox_type = sandbox.get("type")?.as_str()?;
    Some(CodexRequested {
        approval_policy: (*approval).to_owned(),
        sandbox_type: sandbox_type.to_owned(),
    })
}

/// Whether a `thread/start` or `thread/resume` `result` reads back exactly what was requested:
/// `approvalPolicy` equal, and `sandbox.type` equal. A missing field fails.
/// Whether the effective turn settings Codex reports (`thread/settings/updated`'s
/// `threadSettings`) for a plan worker launched sandboxed are one of the two policies it can
/// have been sent ([`agent_core::codex::child_mode_policy`]): `never` with the declared network
/// (`network`), or, once its sandbox was withdrawn, `untrusted` with none. Either way a
/// `readOnly` sandbox with no writable folder and a boolean `networkAccess`.
fn codex_plan_turn_policy_ok(settings: Option<&Value>, network: bool) -> bool {
    let Some(settings) = settings else {
        return false;
    };
    let policy = settings.get("sandboxPolicy");
    let read_only = policy.and_then(|p| p.get("type")).and_then(Value::as_str) == Some("readOnly");
    let no_roots = policy
        .and_then(|p| p.get("writableRoots"))
        .is_none_or(|r| r.as_array().is_some_and(Vec::is_empty));
    let sent_network = match settings.get("approvalPolicy").and_then(Value::as_str) {
        Some("never") => network,
        Some("untrusted") => false,
        _ => return false,
    };
    let reported = policy
        .and_then(|p| p.get("networkAccess"))
        .and_then(Value::as_bool);
    read_only && no_roots && reported == Some(sent_network)
}

pub(crate) fn codex_policy_read_back(requested: &CodexRequested, result: &Value) -> bool {
    let policy = result.get("approvalPolicy").and_then(Value::as_str);
    let sandbox = result
        .get("sandbox")
        .and_then(|s| s.get("type"))
        .and_then(Value::as_str);
    policy == Some(requested.approval_policy.as_str())
        && sandbox == Some(requested.sandbox_type.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::adapter::Mode;
    use serde_json::json;

    #[test]
    fn plan_mapping_reads_back_from_the_recorded_result_shape() {
        let requested = codex_requested(&agent_core::codex::mode_policy(Mode::Plan)).unwrap();
        assert_eq!(requested.approval_policy, "never");
        assert_eq!(requested.sandbox_type, "readOnly");
        // The shape recorded in tests/fixtures/real/delegation/codex/d6-sandbox-policy.
        let result = json!({"approvalPolicy": "never",
                            "sandbox": {"type": "readOnly", "networkAccess": false}});
        assert!(codex_policy_read_back(&requested, &result));
    }

    #[test]
    fn a_mismatch_or_a_missing_field_fails() {
        let requested = CodexRequested {
            approval_policy: "untrusted".into(),
            sandbox_type: "workspaceWrite".into(),
        };
        let wrong_sandbox = json!({"approvalPolicy": "untrusted", "sandbox": {"type": "readOnly"}});
        let wrong_policy =
            json!({"approvalPolicy": "never", "sandbox": {"type": "workspaceWrite"}});
        let flat_sandbox = json!({"approvalPolicy": "untrusted", "sandbox": "workspace-write"});
        let missing = json!({"sandbox": {"type": "workspaceWrite"}});
        for result in [wrong_sandbox, wrong_policy, flat_sandbox, missing] {
            assert!(!codex_policy_read_back(&requested, &result), "{result}");
        }
    }

    #[test]
    fn a_sandbox_without_a_type_gives_no_expectation() {
        assert_eq!(codex_requested(&("never", json!({}))), None);
        assert_eq!(codex_requested(&("never", json!({"type": 1}))), None);
    }
    #[test]
    fn bootstrap_failure_and_interruption_never_unlock_the_real_task() {
        for state in [TurnState::Failed, TurnState::Interrupted] {
            let mut guard = Readback::child(Driver::Claude, TaskMode::Plan);
            let tools = agent_core::delegation::launch::CLAUDE_CHILD_TOOLS_PLAN;
            let init = json!({"type":"system","subtype":"init","tools":tools,"mcp_servers":[{"name":"agent_terminal"}]});
            assert!(matches!(guard.line(&init), Step::Wait));
            guard.line(&json!({"type":"assistant","message":{"model":"reported-model"}}));
            assert!(matches!(guard.ended(state), Step::Stop(_)));
            assert!(!guard.ready);
            assert!(matches!(guard.ended(TurnState::Completed), Step::Wait));
        }
    }
    #[test]
    fn a_tool_use_after_valid_init_is_latched() {
        let mut guard = Readback::child(Driver::Claude, TaskMode::Plan);
        guard.line(&json!({"type":"system","subtype":"init","tools":agent_core::delegation::launch::CLAUDE_CHILD_TOOLS_PLAN,"mcp_servers":[{"name":"agent_terminal"}]}));
        guard.line(&json!({"type":"assistant","message":{"model":"model","content":[{"type":"tool_use","name":"Read"}]}}));
        assert!(!guard.ready);
        assert!(matches!(guard.ended(TurnState::Completed), Step::Wait));
    }
    #[test]
    fn codex_reads_back_writer_sandbox_and_keeps_monitoring_servers() {
        let mut guard = Readback::child(Driver::Codex, TaskMode::Ask);
        assert!(matches!(guard.line(&json!({"result":{"thread":{"id":"t"},"approvalPolicy":"untrusted","sandbox":{"type":"workspaceWrite"}}})),Step::Wait));
        assert!(matches!(guard.line(&json!({"method":"mcpServer/startupStatus/updated","params":{"name":"agent_terminal","status":"ready"}})),Step::Task));
        assert!(guard.ready);
        assert!(matches!(guard.line(&json!({"method":"mcpServer/startupStatus/updated","params":{"name":"foreign","status":"ready"}})),Step::Stop(_)));
        assert!(!guard.ready);
    }
    /// A sandboxed Codex worker must read back `on-request`, its declared network exactly and
    /// no writable folder beside its worktree; one that asks for every command still
    /// `untrusted`. Either the other way round, network it was not given or that is missing or
    /// malformed, or an extra writable root, stops it.
    #[test]
    fn a_sandboxed_codex_child_reads_back_on_request() {
        use agent_core::delegation::sandbox::SandboxedCommands;
        // The shape Codex reports (tests/fixtures/real/delegation/codex).
        let result = |policy: &str, network: bool| {
            json!({"result":{"thread":{"id":"t"},"approvalPolicy":policy,
                   "sandbox":{"type":"workspaceWrite","writableRoots":[],"networkAccess":network,
                              "excludeTmpdirEnvVar":false,"excludeSlashTmp":false}}})
        };
        let with_sandbox = |sandbox: Value| {
            json!({"result":{"thread":{"id":"t"},"approvalPolicy":"on-request",
                   "sandbox":sandbox}})
        };
        let ready = json!({"method":"mcpServer/startupStatus/updated",
                           "params":{"name":"agent_terminal","status":"ready"}});
        let sandboxed = |network| {
            Readback::child(Driver::Codex, TaskMode::AcceptEdits)
                .with_sandboxed(Some(SandboxedCommands { network }))
        };
        let mut ok = sandboxed(false);
        assert!(matches!(ok.line(&result("on-request", false)), Step::Wait));
        assert!(matches!(ok.line(&ready), Step::Task));
        let mut net = sandboxed(true);
        assert!(matches!(net.line(&result("on-request", true)), Step::Wait));
        assert!(net.policy);
        // Not eligible: untrusted, as before.
        let mut plain = Readback::child(Driver::Codex, TaskMode::Ask).with_sandboxed(None);
        assert!(matches!(
            plain.line(&result("untrusted", false)),
            Step::Wait
        ));
        assert!(plain.policy);
        // Mismatches stop it.
        for (mut guard, line) in [
            (sandboxed(false), result("untrusted", false)),
            (sandboxed(false), result("on-request", true)),
            (sandboxed(true), result("on-request", false)),
            (
                sandboxed(false),
                with_sandbox(json!({"type":"workspaceWrite","writableRoots":[]})),
            ),
            (
                sandboxed(false),
                with_sandbox(
                    json!({"type":"workspaceWrite","writableRoots":[],"networkAccess":"false"}),
                ),
            ),
            (
                sandboxed(false),
                with_sandbox(json!({"type":"workspaceWrite","networkAccess":false})),
            ),
            (
                sandboxed(true),
                with_sandbox(
                    json!({"type":"workspaceWrite","writableRoots":["/elsewhere"],"networkAccess":true}),
                ),
            ),
            (
                Readback::child(Driver::Codex, TaskMode::Ask),
                result("on-request", false),
            ),
        ] {
            assert!(matches!(guard.line(&line), Step::Stop(_)), "{line}");
            assert!(!guard.ready);
        }
    }

    /// A sandboxed Codex plan worker reads back `never` with a `readOnly` sandbox whose network
    /// is reported and never on unless declared (its turns carry the declared network); one that
    /// is not sandboxed reads back `untrusted`, so its commands ask (and are refused).
    #[test]
    fn a_sandboxed_codex_plan_child_reads_back_never_and_read_only() {
        use agent_core::delegation::sandbox::SandboxedCommands;
        // The shape Codex reports (tests/fixtures/real/delegation/codex/d6-sandbox-policy).
        let result = |policy: &str, sandbox: Value| json!({"result":{"thread":{"id":"t"},"approvalPolicy":policy,"sandbox":sandbox}});
        let read_only = |network: bool| json!({"type":"readOnly","networkAccess":network});
        let plan = |sandbox: Option<SandboxedCommands>| {
            Readback::child(Driver::Codex, TaskMode::Plan).with_sandboxed(sandbox)
        };
        let sandboxed = |network| plan(Some(SandboxedCommands { network }));
        for (mut guard, line) in [
            (sandboxed(false), result("never", read_only(false))),
            (sandboxed(true), result("never", read_only(false))),
            (sandboxed(true), result("never", read_only(true))),
            (plan(None), result("untrusted", json!({"type":"readOnly"}))),
        ] {
            assert!(matches!(guard.line(&line), Step::Wait), "{line}");
            assert!(guard.policy, "{line}");
        }
        for (mut guard, line) in [
            // Network it was not given, or not reported.
            (sandboxed(false), result("never", read_only(true))),
            (
                sandboxed(false),
                result("never", json!({"type":"readOnly"})),
            ),
            (
                sandboxed(false),
                result("never", json!({"type":"readOnly","networkAccess":"false"})),
            ),
            // A writable folder, or a writable sandbox.
            (
                sandboxed(false),
                result(
                    "never",
                    json!({"type":"readOnly","networkAccess":false,"writableRoots":["/x"]}),
                ),
            ),
            (
                sandboxed(false),
                result(
                    "never",
                    json!({"type":"workspaceWrite","networkAccess":false}),
                ),
            ),
            // The wrong approval either way.
            (sandboxed(false), result("on-request", read_only(false))),
            (sandboxed(false), result("untrusted", read_only(false))),
            (plan(None), result("never", read_only(false))),
        ] {
            assert!(matches!(guard.line(&line), Step::Stop(_)), "{line}");
            assert!(!guard.ready);
        }
    }

    /// A sandboxed Codex plan worker's effective turn policy (`thread/settings/updated`, the
    /// shape recorded in tests/fixtures/real/delegation/codex/d6-sandbox-policy) must be the one
    /// its turn was sent: `never` with the declared network, or `untrusted` with none once
    /// withdrawn; read-only, no writable folder. A mismatch either way fails the worker, even
    /// after it took its task.
    #[test]
    fn a_sandboxed_codex_plan_childs_turn_policy_is_checked() {
        use agent_core::delegation::sandbox::SandboxedCommands;
        let started = json!({"result":{"thread":{"id":"t"},"approvalPolicy":"never",
                                       "sandbox":{"type":"readOnly","networkAccess":false}}});
        let ready = json!({"method":"mcpServer/startupStatus/updated",
                           "params":{"name":"agent_terminal","status":"ready"}});
        let settings = |approval: &str, policy: Value| {
            json!({"method":"thread/settings/updated","params":{"threadId":"t","threadSettings":{
                "cwd":"/w","approvalPolicy":approval,"approvalsReviewer":"user",
                "sandboxPolicy":policy,"model":"m"}}})
        };
        let ro = |network: bool| json!({"type":"readOnly","networkAccess":network});
        let running = |network| {
            let mut guard = Readback::child(Driver::Codex, TaskMode::Plan)
                .with_sandboxed(Some(SandboxedCommands { network }));
            assert!(matches!(guard.line(&started), Step::Wait));
            assert!(matches!(guard.line(&ready), Step::Task));
            guard
        };
        for (network, line) in [
            (false, settings("never", ro(false))),
            (true, settings("never", ro(true))),
            (false, settings("untrusted", ro(false))),
            (true, settings("untrusted", ro(false))),
            (
                false,
                settings(
                    "never",
                    json!({"type":"readOnly","networkAccess":false,"writableRoots":[]}),
                ),
            ),
        ] {
            let mut guard = running(network);
            assert!(matches!(guard.line(&line), Step::Wait), "{network} {line}");
            assert!(guard.ready);
        }
        for (network, line) in [
            // Network it was not sent, or not given what it was sent.
            (false, settings("never", ro(true))),
            (true, settings("never", ro(false))),
            (true, settings("untrusted", ro(true))),
            // Not read-only, a writable folder, a policy it was never sent, or nothing.
            (
                false,
                settings(
                    "never",
                    json!({"type":"workspaceWrite","writableRoots":[],"networkAccess":false}),
                ),
            ),
            (
                false,
                settings(
                    "never",
                    json!({"type":"readOnly","networkAccess":false,"writableRoots":["/x"]}),
                ),
            ),
            (false, settings("never", json!({"type":"readOnly"}))),
            (false, settings("on-request", ro(false))),
            (
                false,
                json!({"method":"thread/settings/updated","params":{"threadId":"t"}}),
            ),
        ] {
            let mut guard = running(network);
            assert!(
                matches!(guard.line(&line), Step::Stop(_)),
                "{network} {line}"
            );
            assert!(!guard.ready);
        }
        // Not sandboxed, or not a plan worker: not this check's to judge.
        let mut plain = Readback::child(Driver::Codex, TaskMode::Plan);
        assert!(matches!(
            plain.line(&settings("on-request", ro(true))),
            Step::Wait
        ));
    }

    /// A sandboxed Claude plan worker takes its task only when its `init` lists `Bash` and
    /// reports the sandbox on; one that is not sandboxed fails with `Bash` listed.
    #[test]
    fn a_sandboxed_claude_plan_child_needs_bash_and_its_sandbox_reported_on() {
        use agent_core::delegation::launch::{
            CLAUDE_CHILD_TOOLS_PLAN, CLAUDE_CHILD_TOOLS_PLAN_SANDBOXED,
        };
        use agent_core::delegation::sandbox::SandboxedCommands;
        let init = |tools: &[&str], enabled: Option<bool>| {
            let mut v = json!({"type":"system","subtype":"init","tools":tools,
                               "mcp_servers":[{"name":"agent_terminal"}]});
            if let Some(enabled) = enabled {
                v["sandbox_enabled"] = json!(enabled);
            }
            v
        };
        let sandboxed = || {
            Readback::child(Driver::Claude, TaskMode::Plan)
                .with_sandboxed(Some(SandboxedCommands { network: false }))
        };
        let mut ok = sandboxed();
        assert!(matches!(
            ok.line(&init(CLAUDE_CHILD_TOOLS_PLAN_SANDBOXED, Some(true))),
            Step::Wait
        ));
        ok.line(&json!({"type":"assistant","message":{"model":"m"}}));
        assert!(matches!(ok.ended(TurnState::Completed), Step::Task));
        for line in [
            init(CLAUDE_CHILD_TOOLS_PLAN_SANDBOXED, Some(false)),
            init(CLAUDE_CHILD_TOOLS_PLAN_SANDBOXED, None),
            init(CLAUDE_CHILD_TOOLS_PLAN, Some(true)),
        ] {
            let mut bad = sandboxed();
            assert!(matches!(bad.line(&line), Step::Stop(_)), "{line}");
        }
        // Withdrawn before it started: read back as asking, so `Bash` fails.
        let mut dropped = sandboxed();
        dropped.drop_sandbox();
        assert!(matches!(
            dropped.line(&init(CLAUDE_CHILD_TOOLS_PLAN_SANDBOXED, Some(true))),
            Step::Stop(_)
        ));
        let mut plain = Readback::child(Driver::Claude, TaskMode::Plan);
        assert!(matches!(
            plain.line(&init(CLAUDE_CHILD_TOOLS_PLAN, None)),
            Step::Wait
        ));
    }

    /// A sandboxed Claude worker takes its task only when its `init` reports the sandbox on.
    #[test]
    fn a_sandboxed_claude_child_needs_its_sandbox_reported_on() {
        use agent_core::delegation::sandbox::SandboxedCommands;
        let tools = agent_core::delegation::launch::CLAUDE_CHILD_TOOLS_WRITE;
        let init = |enabled: Option<bool>| {
            let mut v = json!({"type":"system","subtype":"init","tools":tools,
                               "mcp_servers":[{"name":"agent_terminal"}]});
            if let Some(enabled) = enabled {
                v["sandbox_enabled"] = json!(enabled);
            }
            v
        };
        let sandboxed = || {
            Readback::child(Driver::Claude, TaskMode::AcceptEdits)
                .with_sandboxed(Some(SandboxedCommands { network: false }))
        };
        let mut ok = sandboxed();
        assert!(matches!(ok.line(&init(Some(true))), Step::Wait));
        ok.line(&json!({"type":"assistant","message":{"model":"m"}}));
        assert!(matches!(ok.ended(TurnState::Completed), Step::Task));
        for enabled in [Some(false), None] {
            let mut off = sandboxed();
            assert!(
                matches!(off.line(&init(enabled)), Step::Stop(_)),
                "{enabled:?}"
            );
            assert!(!off.ready);
        }
        // One that asks for every command does not care.
        let mut plain = Readback::child(Driver::Claude, TaskMode::AcceptEdits);
        assert!(matches!(plain.line(&init(None)), Step::Wait));
    }

    #[test]
    fn agy_is_ready_only_once_its_process_started_and_the_deadline_bites_before() {
        let mut guard = Readback::child(Driver::Agy, TaskMode::Plan);
        assert!(
            !guard.ready,
            "agy must not take its task before its process exists"
        );
        assert!(matches!(guard.started(), Step::Task));
        assert!(guard.ready);
        assert!(
            matches!(guard.started(), Step::Wait),
            "the task is released once"
        );
        assert!(matches!(guard.hello_timeout(false), Step::Wait));
        let mut never = Readback::child(Driver::Agy, TaskMode::Plan);
        assert!(matches!(never.hello_timeout(true), Step::Stop(_)));
        assert!(
            matches!(never.started(), Step::Wait),
            "a stopped start stays stopped"
        );
        let mut claude = Readback::child(Driver::Claude, TaskMode::Plan);
        assert!(matches!(claude.started(), Step::Wait));
    }
    /// A Local child takes its task only after its runner reported the exact policy (with its
    /// client connected and no user MCP server) and then started; anything else stops it.
    #[test]
    fn a_local_child_is_ready_only_after_its_policy_is_read_back() {
        use agent_core::delegation::authority::Capability;
        use agent_core::local_agent::{
            BridgeState, ChildPolicyEcho, LocalChildPolicy, CHILD_POLICY_REQUEST,
        };
        let policy = LocalChildPolicy {
            task_mode: TaskMode::AcceptEdits,
            capabilities: Some(vec![Capability::Edit]),
        };
        let echo = |p: &LocalChildPolicy, servers, bridge| {
            json!({"event":{"type":"control_result","ok":ChildPolicyEcho::of(p, servers, bridge)},
                   "request":CHILD_POLICY_REQUEST})
        };
        let started = json!({"event":{"type":"session_started","native_id":"s1"}});
        let guard = || {
            Readback::child(Driver::Local, TaskMode::AcceptEdits)
                .with_capabilities(policy.capabilities.clone())
        };
        let mut ok = guard();
        assert!(matches!(
            ok.line(&echo(&policy, 0, BridgeState::Ready)),
            Step::Wait
        ));
        assert!(!ok.ready);
        assert!(matches!(ok.line(&started), Step::Task));
        assert!(ok.ready);
        let wider = LocalChildPolicy {
            capabilities: None,
            ..policy.clone()
        };
        for bad in [
            echo(&policy, 1, BridgeState::Ready),
            echo(&policy, 0, BridgeState::Degraded),
            echo(&wider, 0, BridgeState::Ready),
        ] {
            let mut g = guard();
            assert!(matches!(g.line(&bad), Step::Stop(_)), "{bad}");
            assert!(matches!(g.line(&started), Step::Wait), "stays stopped");
            assert!(!g.ready);
        }
        // Started with no report, or refused: stopped.
        let mut silent = guard();
        assert!(matches!(silent.line(&started), Step::Stop(_)));
        let mut refused = guard();
        assert!(matches!(
            refused.line(&json!({"event":{"type":"error","message":"no"}})),
            Step::Stop(_)
        ));
        let mut late = guard();
        assert!(matches!(late.hello_timeout(true), Step::Stop(_)));
    }

    #[test]
    fn codex_startup_deadline_requires_policy_and_hello() {
        for policy in [false, true] {
            for hello in [false, true] {
                let mut guard = Readback::child(Driver::Codex, TaskMode::Plan);
                if policy {
                    guard.line(&json!({"result":{"thread":{"id":"t"},"approvalPolicy":"untrusted","sandbox":{"type":"readOnly"}}}));
                }
                assert_eq!(
                    matches!(guard.hello_timeout(hello), Step::Task),
                    policy && hello
                );
            }
        }
    }

    #[test]
    fn claude_readback_enforces_exact_granted_server_set() {
        use agent_core::delegation::launch::{ChildMcpServer, CLAUDE_CHILD_TOOLS_PLAN};
        let grants = ChildMcpGrants::try_from_servers(vec![ChildMcpServer {
            name: "discussion".into(),
            command: "/usr/local/bin/example-mcp".into(),
            args: Vec::new(),
            tools: vec!["list_topics".into()],
        }])
        .expect("grants");

        let mut tools: Vec<String> = CLAUDE_CHILD_TOOLS_PLAN
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        tools.push("mcp__agent_terminal__cross_agent_read".into());
        tools.push("mcp__discussion__list_topics".into());
        tools.push("mcp__discussion__unapproved_tool".into());

        // Exact expected server set passes.
        let mut ok = Readback::child(Driver::Claude, TaskMode::Plan).with_child_mcp(grants.clone());
        let init_ok = json!({
            "type": "system",
            "subtype": "init",
            "tools": tools,
            "mcp_servers": [{"name": "agent_terminal"}, {"name": "discussion"}]
        });
        assert!(matches!(ok.line(&init_ok), Step::Wait));
        ok.line(&json!({"type": "assistant", "message": {"model": "claude-test"}}));
        assert!(matches!(ok.ended(TurnState::Completed), Step::Task));
        assert!(ok.ready);

        // Missing configured server is rejected.
        let mut missing =
            Readback::child(Driver::Claude, TaskMode::Plan).with_child_mcp(grants.clone());
        let init_missing = json!({
            "type": "system",
            "subtype": "init",
            "tools": tools,
            "mcp_servers": [{"name": "agent_terminal"}]
        });
        assert!(matches!(missing.line(&init_missing), Step::Stop(_)));
        assert!(!missing.ready);

        // Extra unconfigured server is rejected.
        let mut extra = Readback::child(Driver::Claude, TaskMode::Plan).with_child_mcp(grants);
        let init_extra = json!({
            "type": "system",
            "subtype": "init",
            "tools": tools,
            "mcp_servers": [
                {"name": "agent_terminal"},
                {"name": "discussion"},
                {"name": "rogue"}
            ]
        });
        assert!(matches!(extra.line(&init_extra), Step::Stop(_)));
        assert!(!extra.ready);
    }
}
