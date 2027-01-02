use agent_core::adapter::Driver;
use agent_core::delegation::authority::TaskMode;
use agent_core::delegation::launch::{
    codex_bridge_layers_ok, codex_child_mcp, codex_plan_mcp_approval, ChildMcpGrants,
    CODEX_BRIDGE_CONFIGURED,
};
use agent_core::delegation::{ErrorCode, ToolError};
use agent_core::event::TurnState;
use serde_json::{json, Value};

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
    capabilities: Option<Vec<agent_core::delegation::authority::Capability>>,
    child_mcp: ChildMcpGrants,
    shared_mcp: bool,
    mcp_read: bool,
    note: Option<String>,
    sandboxed: bool,
    sandbox_network: bool,
    files_only: bool,
    plan_turns: PlanTurns,
}

/// What a sandboxed Codex plan worker's next turn must have been sent and what Codex last reported.
#[derive(Default)]
struct PlanTurns {
    withdrawn: bool,
    transition: bool,
    running: bool,
    effective: Option<(String, bool)>,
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
    /// Sets the capabilities the child was declared with.
    pub(super) fn with_capabilities(
        mut self,
        capabilities: Option<Vec<agent_core::delegation::authority::Capability>>,
    ) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// The explicit and inherited child MCP server snapshot for this Claude generation.
    pub(super) fn with_child_mcp(mut self, child_mcp: ChildMcpGrants) -> Self {
        if self.driver == Some(Driver::Claude) {
            self.child_mcp = child_mcp;
        }
        self
    }

    /// Updates the child MCP server snapshot after off-thread launch preparation finishes.
    pub(super) fn set_child_mcp(&mut self, child_mcp: ChildMcpGrants) {
        if self.driver == Some(Driver::Claude) {
            self.child_mcp = child_mcp;
        }
    }

    /// Sets whether the Codex launch inherits the user's MCP servers.
    pub(super) fn with_shared_mcp(mut self, shared: bool) -> Self {
        self.shared_mcp = shared && self.driver == Some(Driver::Codex);
        self
    }

    /// Takes the servers inherited by a Codex launch, once.
    pub(super) fn take_inherited_mcp(&mut self) -> Option<ChildMcpGrants> {
        std::mem::take(&mut self.mcp_read).then(|| self.child_mcp.clone())
    }

    /// Takes the note the start has to say in the worker's thread.
    pub(super) fn take_note(&mut self) -> Option<String> {
        self.note.take()
    }

    /// Sets whether the worker was launched to run its commands sandboxed.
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

    /// Sets whether the worker was launched with no tool but those for files.
    pub(super) fn with_files_only(mut self, files_only: bool) -> Self {
        self.files_only = files_only;
        self
    }

    /// Drops the worker's sandboxed commands from the launch.
    pub(super) fn drop_sandbox(&mut self) {
        self.sandboxed = false;
        self.sandbox_network = false;
    }

    /// Records that the session withdrew the worker's sandbox.
    pub(super) fn sandbox_withdrawn(&mut self) {
        if self.plan_turns.withdrawn {
            return;
        }
        self.plan_turns.withdrawn = true;
        self.plan_turns.transition = !self.plan_turns.running;
    }

    /// Returns whether reported turn settings may be in effect for the next turn.
    fn plan_turn_allowed(&self, effective: &(String, bool)) -> bool {
        let sandboxed = ("never", self.sandbox_network);
        let asking = ("untrusted", false);
        let is =
            |(approval, network): (&str, bool)| effective.0 == approval && effective.1 == network;
        match (self.plan_turns.withdrawn, self.plan_turns.transition) {
            (false, _) => is(sandboxed),
            (true, true) => is(sandboxed) || is(asking),
            (true, false) => is(asking),
        }
    }

    /// Returns the approval policy a sandboxed Codex plan worker is sent.
    fn plan_approval(&self) -> Value {
        if self.child_mcp.inherited().is_empty() {
            json!("never")
        } else {
            codex_plan_mcp_approval()
        }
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

    /// Records that the child's process has spawned.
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
                            use agent_core::delegation::launch;
                            if self.files_only {
                                launch::claude_files_child_init_ok(&t, &s)
                            } else {
                                launch::claude_child_init_ok_with_grants(
                                    m,
                                    self.sandboxed,
                                    &t,
                                    &s,
                                    &self.child_mcp,
                                )
                            }
                        });
                    if !self.init {
                        return self.stop(
                            ErrorCode::RouteUnverified,
                            "Claude startup tools or MCP servers differ from the child policy",
                        );
                    }
                    if self.sandboxed
                        && v.get("sandbox_enabled").and_then(Value::as_bool) != Some(true)
                    {
                        self.init = false;
                        return self.stop(
                            ErrorCode::RouteUnverified,
                            "Claude did not report its command sandbox on",
                        );
                    }
                    let missing = missing_servers(v);
                    if missing.contains(&"agent_terminal") {
                        self.init = false;
                        return self.stop(
                            ErrorCode::ProviderUnavailable,
                            "Claude started without its connection to Agent Terminal",
                        );
                    }
                    self.note = (!missing.is_empty()).then(|| {
                        format!(
                            "Started without these MCP servers, which did not connect: {}",
                            missing.join(", ")
                        )
                    });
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
                if v.get("result").and_then(codex_bridge_layers_ok) == Some(false) {
                    self.note = Some(CODEX_BRIDGE_CONFIGURED.to_owned());
                    return self.stop(ErrorCode::RouteUnverified, CODEX_BRIDGE_CONFIGURED);
                }
                if let Some(result) = v
                    .get("result")
                    .filter(|r| self.shared_mcp && r.get("layers").is_some())
                {
                    if let Some(shared) = codex_child_mcp(result, &ChildMcpGrants::default()) {
                        self.child_mcp = shared.grants;
                        self.mcp_read = true;
                    }
                }
                if self.sandboxed && self.mode == Some(TaskMode::Plan) {
                    match v.get("method").and_then(Value::as_str) {
                        Some("thread/settings/updated") => {
                            let reported = v.pointer("/params/threadSettings").and_then(|s| {
                                codex_plan_effective(
                                    &self.plan_approval(),
                                    s.get("approvalPolicy"),
                                    s.get("sandboxPolicy"),
                                )
                            });
                            match reported {
                                Some(effective) if self.plan_turn_allowed(&effective) => {
                                    self.plan_turns.effective = Some(effective);
                                }
                                _ => {
                                    return self.stop(
                                        ErrorCode::RouteUnverified,
                                        "Codex reported a turn sandbox other than the read-only \
                                         one requested",
                                    )
                                }
                            }
                        }
                        Some("turn/started") => {
                            let held = self
                                .plan_turns
                                .effective
                                .as_ref()
                                .is_some_and(|e| self.plan_turn_allowed(e));
                            if !held {
                                return self.stop(
                                    ErrorCode::RouteUnverified,
                                    "Codex started a turn without reporting the read-only \
                                     sandbox it was sent",
                                );
                            }
                            self.plan_turns.transition = false;
                            self.plan_turns.running = true;
                        }
                        Some("turn/completed") => self.plan_turns.running = false,
                        _ => {}
                    }
                }
                if v.get("method").and_then(Value::as_str)
                    == Some("mcpServer/startupStatus/updated")
                {
                    let params = &v["params"];
                    let name = params
                        .get("name")
                        .or_else(|| params.get("serverName"))
                        .and_then(Value::as_str);
                    let own = name == Some("agent_terminal");
                    if !own && !name.is_some_and(|n| self.child_mcp.has_inherited_server(n)) {
                        return self.stop(
                            ErrorCode::ProviderUnavailable,
                            "an MCP server the worker was not given started",
                        );
                    }
                    self.server |=
                        own && params.get("status").and_then(Value::as_str) == Some("ready");
                }
                if let Some(result) = v.get("result").filter(|r| r.get("thread").is_some()) {
                    let mode = self.mode.unwrap_or(TaskMode::Plan);
                    let sandbox = if mode == TaskMode::Plan {
                        "readOnly"
                    } else {
                        "workspaceWrite"
                    };
                    let approval = match (mode, self.sandboxed) {
                        (TaskMode::Plan, true) => self.plan_approval(),
                        (_, true) => json!("on-request"),
                        (_, false) => json!("untrusted"),
                    };
                    self.policy = codex_policy_read_back(
                        &CodexRequested {
                            approval_policy: approval,
                            sandbox_type: sandbox.into(),
                        },
                        result,
                    );
                    if self.sandboxed && mode == TaskMode::Plan {
                        let effective = codex_plan_effective(
                            &self.plan_approval(),
                            result.get("approvalPolicy"),
                            result.get("sandbox"),
                        );
                        if effective
                            .as_ref()
                            .is_none_or(|(_, on)| *on && !self.sandbox_network)
                        {
                            self.policy = false;
                        }
                        self.plan_turns.effective = effective;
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
    /// Whether the start is over, ready or failed.
    pub(super) fn settled(&self) -> bool {
        self.failed || self.ready
    }

    /// Releases a Codex child whose policy was read back and whose bridge is connected.
    pub(super) fn release_connected(&mut self, hello: bool) -> Step {
        if self.settled() || self.driver != Some(Driver::Codex) || !self.policy || !hello {
            return Step::Wait;
        }
        self.ready = true;
        Step::Task
    }

    /// Ends a start that is not ready at its deadline.
    pub(super) fn hello_timeout(&mut self, hello: bool) -> Step {
        if self.settled() {
            return Step::Wait;
        }
        if let Step::Task = self.release_connected(hello) {
            Step::Task
        } else if self.driver == Some(Driver::Claude) {
            let text = if self.init {
                "Claude started but did not answer its startup check in time"
            } else {
                "Claude did not finish starting in time; an MCP server that does not answer can \
                 cause this"
            };
            self.stop(ErrorCode::RouteUnverified, text)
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
/// Names the MCP servers a Claude `init` reports as not connected.
fn missing_servers(init: &Value) -> Vec<&str> {
    init.get("mcp_servers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|s| {
            s.get("status")
                .and_then(Value::as_str)
                .is_some_and(|status| status != "connected")
        })
        .filter_map(|s| s.get("name").and_then(Value::as_str))
        .collect()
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
    pub approval_policy: Value,
    pub sandbox_type: String,
}

/// Extracts the read-back expectation from a Codex policy pair.
#[cfg(test)]
pub(crate) fn codex_requested(policy: &(&'static str, Value)) -> Option<CodexRequested> {
    let (approval, sandbox) = policy;
    let sandbox_type = sandbox.get("type")?.as_str()?;
    Some(CodexRequested {
        approval_policy: Value::from(*approval),
        sandbox_type: sandbox_type.to_owned(),
    })
}

/// Returns the policy a sandboxed Codex plan worker reports in effect.
fn codex_plan_effective(
    sandboxed: &Value,
    approval: Option<&Value>,
    sandbox: Option<&Value>,
) -> Option<(String, bool)> {
    let approval = match approval? {
        sent if sent == sandboxed => "never",
        other if other == "untrusted" => "untrusted",
        _ => return None,
    };
    let sandbox = sandbox?;
    if sandbox.get("type").and_then(Value::as_str) != Some("readOnly")
        || sandbox
            .get("writableRoots")
            .is_some_and(|r| r.as_array().is_none_or(|r| !r.is_empty()))
    {
        return None;
    }
    let network = sandbox.get("networkAccess")?.as_bool()?;
    Some((approval.to_owned(), network))
}

/// Returns whether a thread start or resume result reads back what was requested.
pub(crate) fn codex_policy_read_back(requested: &CodexRequested, result: &Value) -> bool {
    let policy = result.get("approvalPolicy");
    let sandbox = result
        .get("sandbox")
        .and_then(|s| s.get("type"))
        .and_then(Value::as_str);
    policy == Some(&requested.approval_policy) && sandbox == Some(requested.sandbox_type.as_str())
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
    /// Checks that a sandboxed Codex child reads back on-request.
    #[test]
    fn a_sandboxed_codex_child_reads_back_on_request() {
        use agent_core::delegation::sandbox::SandboxedCommands;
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
        let mut plain = Readback::child(Driver::Codex, TaskMode::Ask).with_sandboxed(None);
        assert!(matches!(
            plain.line(&result("untrusted", false)),
            Step::Wait
        ));
        assert!(plain.policy);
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

    /// Checks that a sandboxed Codex plan child reads back never with a read-only sandbox.
    #[test]
    fn a_sandboxed_codex_plan_child_reads_back_never_and_read_only() {
        use agent_core::delegation::sandbox::SandboxedCommands;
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
            (sandboxed(false), result("never", read_only(true))),
            (
                sandboxed(false),
                result("never", json!({"type":"readOnly"})),
            ),
            (
                sandboxed(false),
                result("never", json!({"type":"readOnly","networkAccess":"false"})),
            ),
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
            (sandboxed(false), result("on-request", read_only(false))),
            (sandboxed(false), result("untrusted", read_only(false))),
            (plan(None), result("never", read_only(false))),
        ] {
            assert!(matches!(guard.line(&line), Step::Stop(_)), "{line}");
            assert!(!guard.ready);
        }
    }

    /// Checks that a sandboxed Codex plan child's turns start with the policy they were sent.
    #[test]
    fn a_sandboxed_codex_plan_childs_turns_start_with_the_policy_they_were_sent() {
        use agent_core::delegation::sandbox::SandboxedCommands;
        let started_thread = json!({"result":{"thread":{"id":"t"},"approvalPolicy":"never",
                                              "sandbox":{"type":"readOnly","networkAccess":false}}});
        let ready = json!({"method":"mcpServer/startupStatus/updated",
                           "params":{"name":"agent_terminal","status":"ready"}});
        let settings = |approval: &str, policy: Value| {
            json!({"method":"thread/settings/updated","params":{"threadId":"t","threadSettings":{
                "cwd":"/w","approvalPolicy":approval,"approvalsReviewer":"user",
                "sandboxPolicy":policy,"model":"m"}}})
        };
        let ro = |network: bool| json!({"type":"readOnly","networkAccess":network});
        let turn_started =
            json!({"method":"turn/started","params":{"threadId":"t","turn":{"id":"u"}}});
        let turn_done = json!({"method":"turn/completed",
                               "params":{"threadId":"t","turn":{"id":"u","status":"completed"}}});
        let running = |network| {
            let mut guard = Readback::child(Driver::Codex, TaskMode::Plan)
                .with_sandboxed(Some(SandboxedCommands { network }));
            assert!(matches!(guard.line(&started_thread), Step::Wait));
            assert!(matches!(guard.line(&ready), Step::Task));
            guard
        };
        let ok = |guard: &mut Readback, line: &Value| {
            assert!(matches!(guard.line(line), Step::Wait), "{line}");
            assert!(guard.ready, "{line}");
        };
        let fails = |guard: &mut Readback, line: &Value| {
            assert!(matches!(guard.line(line), Step::Stop(_)), "{line}");
            assert!(!guard.ready);
        };

        let mut g = running(false);
        ok(&mut g, &turn_started);
        ok(&mut g, &turn_done);
        ok(&mut g, &settings("never", ro(false)));
        ok(&mut g, &turn_started);
        let mut g = running(true);
        ok(&mut g, &settings("never", ro(true)));
        ok(&mut g, &turn_started);
        let mut g = running(true);
        fails(&mut g, &turn_started);
        fails(&mut running(false), &settings("never", ro(true)));
        fails(&mut running(true), &settings("never", ro(false)));
        for policy in [
            json!({"type":"workspaceWrite","writableRoots":[],"networkAccess":false}),
            json!({"type":"readOnly","networkAccess":false,"writableRoots":["/x"]}),
            json!({"type":"readOnly"}),
        ] {
            fails(&mut running(false), &settings("never", policy));
        }
        fails(&mut running(false), &settings("on-request", ro(false)));
        fails(&mut running(false), &settings("untrusted", ro(false)));
        fails(
            &mut running(false),
            &json!({"method":"thread/settings/updated","params":{"threadId":"t"}}),
        );

        let mut g = running(true);
        ok(&mut g, &settings("never", ro(true)));
        ok(&mut g, &turn_started);
        g.sandbox_withdrawn();
        ok(&mut g, &turn_done);
        ok(&mut g, &settings("untrusted", ro(false)));
        ok(&mut g, &turn_started);
        let mut g = running(false);
        ok(&mut g, &turn_started);
        g.sandbox_withdrawn();
        ok(&mut g, &turn_done);
        fails(&mut g, &settings("never", ro(false)));
        let mut g = running(true);
        ok(&mut g, &settings("never", ro(true)));
        ok(&mut g, &turn_started);
        g.sandbox_withdrawn();
        ok(&mut g, &turn_done);
        fails(&mut g, &turn_started);
        let mut g = running(false);
        g.sandbox_withdrawn();
        ok(&mut g, &turn_started);
        ok(&mut g, &turn_done);
        fails(&mut g, &settings("never", ro(false)));
        let mut g = running(false);
        g.sandbox_withdrawn();
        ok(&mut g, &settings("untrusted", ro(false)));
        ok(&mut g, &turn_started);
        ok(&mut g, &turn_done);
        ok(&mut g, &turn_started);

        let resumed = json!({"result":{"thread":{"id":"t"},"approvalPolicy":"never",
                                       "sandbox":{"type":"readOnly","networkAccess":false}}});
        let mut g = Readback::child(Driver::Codex, TaskMode::Plan)
            .with_sandboxed(Some(SandboxedCommands { network: true }));
        assert!(matches!(g.line(&resumed), Step::Wait));
        assert!(matches!(g.line(&ready), Step::Task));
        ok(&mut g, &settings("never", ro(true)));
        ok(&mut g, &turn_started);
        ok(&mut g, &turn_done);

        let mut plain = Readback::child(Driver::Codex, TaskMode::Plan);
        assert!(matches!(
            plain.line(&settings("on-request", ro(true))),
            Step::Wait
        ));
        assert!(matches!(plain.line(&turn_started), Step::Wait));
    }

    /// Checks that a sandboxed Claude plan child needs Bash and its sandbox.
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

    /// Checks that a sandboxed Claude worker takes its task only when its init reports the sandbox.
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
    /// Checks that a Local child is ready only after its policy is read back.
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
    fn only_a_connected_codex_child_is_released_before_the_deadline() {
        let policy = json!({"result":{"thread":{"id":"t"},"approvalPolicy":"untrusted","sandbox":{"type":"readOnly"}}});
        let mut codex = Readback::child(Driver::Codex, TaskMode::Plan);
        assert!(matches!(codex.release_connected(true), Step::Wait));
        codex.line(&policy);
        assert!(matches!(codex.release_connected(false), Step::Wait));
        assert!(!codex.settled());
        assert!(matches!(codex.release_connected(true), Step::Task));
        assert!(codex.settled());
        for driver in [Driver::Claude, Driver::Agy, Driver::Local] {
            let mut other = Readback::child(driver, TaskMode::Plan);
            assert!(matches!(other.release_connected(true), Step::Wait));
            assert!(!other.settled(), "{driver:?}");
        }
    }

    #[test]
    fn a_claude_start_names_the_servers_that_did_not_connect() {
        let init = |servers: Value| json!({"type":"system","subtype":"init","mcp_servers":servers});
        let some = init(json!([
            {"name": "agent_terminal", "status": "connected"},
            {"name": "slow", "status": "pending"},
            {"name": "broken", "status": "failed"},
        ]));
        assert_eq!(missing_servers(&some), ["slow", "broken"]);
        for quiet in [
            json!([{"name": "agent_terminal", "status": "connected"}]),
            json!([{"name": "agent_terminal"}]),
            json!([]),
        ] {
            assert!(missing_servers(&init(quiet)).is_empty());
        }
    }

    #[test]
    fn a_claude_start_without_its_bridge_is_stopped() {
        for (status, runs) in [("connected", true), ("pending", false), ("failed", false)] {
            let mut guard = Readback::child(Driver::Claude, TaskMode::Plan);
            let step = guard.line(&json!({"type":"system","subtype":"init",
                "tools":agent_core::delegation::launch::CLAUDE_CHILD_TOOLS_PLAN,
                "mcp_servers":[{"name":"agent_terminal","status":status}]}));
            assert_eq!(matches!(step, Step::Wait), runs, "{status}");
            assert_eq!(guard.settled(), !runs, "{status}");
            if let Step::Stop(e) = step {
                assert!(e.message.contains("Agent Terminal"), "{}", e.message);
            }
        }
    }

    #[test]
    fn a_claude_start_that_runs_out_of_time_says_how_far_it_got() {
        let mut silent = Readback::child(Driver::Claude, TaskMode::Plan);
        let Step::Stop(e) = silent.hello_timeout(true) else {
            panic!("a silent start is stopped");
        };
        assert!(e.message.contains("MCP server"), "{}", e.message);
        let mut started = Readback::child(Driver::Claude, TaskMode::Plan);
        started.line(&json!({"type":"system","subtype":"init",
            "tools":agent_core::delegation::launch::CLAUDE_CHILD_TOOLS_PLAN,
            "mcp_servers":[{"name":"agent_terminal"}]}));
        let Step::Stop(e) = started.hello_timeout(true) else {
            panic!("a start with no answer is stopped");
        };
        assert!(e.message.contains("startup check"), "{}", e.message);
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

    #[test]
    fn claude_readback_set_child_mcp_accepts_exact_inherited_servers() {
        use agent_core::delegation::launch::{parse_inherited_mcp_server, CLAUDE_CHILD_TOOLS_PLAN};
        let inherited = parse_inherited_mcp_server(
            "docs",
            &json!({"type": "http", "url": "https://docs.example.com/mcp"}),
        )
        .expect("server");
        let grants = ChildMcpGrants::default().with_inherited(vec![inherited]);

        let mut tools: Vec<String> = CLAUDE_CHILD_TOOLS_PLAN
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        tools.push("mcp__agent_terminal__cross_agent_read".into());
        tools.push("mcp__docs__search".into());

        let mut ok = Readback::child(Driver::Claude, TaskMode::Plan);
        ok.set_child_mcp(grants.clone());
        let init_ok = json!({
            "type": "system",
            "subtype": "init",
            "tools": tools,
            "mcp_servers": [
                {"name": "agent_terminal"},
                {"name": "docs"}
            ]
        });
        assert!(matches!(ok.line(&init_ok), Step::Wait));
        ok.line(&json!({"type": "assistant", "message": {"model": "claude-test"}}));
        assert!(matches!(ok.ended(TurnState::Completed), Step::Task));
        assert!(ok.ready);

        let mut missing = Readback::child(Driver::Claude, TaskMode::Plan);
        missing.set_child_mcp(grants);
        let init_missing = json!({
            "type": "system",
            "subtype": "init",
            "tools": tools,
            "mcp_servers": [{"name": "agent_terminal"}]
        });
        assert!(matches!(missing.line(&init_missing), Step::Stop(_)));
        assert!(!missing.ready);
    }

    /// The first frame codex-cli 0.161.0 sent with `key` in its result, as recorded.
    fn recorded(fixture: &str, key: &str) -> Value {
        fixture
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|line| line["dir"] == "in" && line["frame"]["result"].get(key).is_some())
            .map(|line| line["frame"].clone())
            .expect("a recorded frame")
    }

    /// Returns a layered `config/read` result for tests.
    fn layered() -> Value {
        recorded(
            include_str!(
                "../../tests/fixtures/real/delegation/codex/d8-mcp-layers.app-server.jsonl"
            ),
            "layers",
        )
    }

    fn started(name: &str, status: &str) -> Value {
        json!({"method": "mcpServer/startupStatus/updated",
            "params": {"name": name, "status": status}})
    }

    #[test]
    fn a_sharing_codex_child_reads_back_its_inherited_servers_and_no_others() {
        use agent_core::delegation::sandbox::SandboxedCommands;
        let sharing = || {
            Readback::child(Driver::Codex, TaskMode::Plan)
                .with_shared_mcp(true)
                .with_sandboxed(Some(SandboxedCommands { network: true }))
        };
        let mut guard = sharing();
        assert!(matches!(guard.line(&layered()), Step::Wait));
        let inherited = guard.take_inherited_mcp().expect("read");
        assert!(inherited.has_inherited_server("fake"));
        assert!(!inherited.has_inherited_server("planted"));
        assert_eq!(guard.take_inherited_mcp(), None);

        let thread = recorded(
            include_str!(
                "../../tests/fixtures/real/delegation/codex/d9-plan-mcp-approval.app-server.jsonl"
            ),
            "thread",
        );
        assert!(matches!(guard.line(&thread), Step::Wait));
        assert!(matches!(guard.line(&started("fake", "ready")), Step::Wait));
        assert!(matches!(guard.line(&started("fake", "failed")), Step::Wait));
        assert!(matches!(
            guard.line(&started("agent_terminal", "ready")),
            Step::Task
        ));
        assert!(matches!(
            guard.line(&started("planted", "starting")),
            Step::Stop(_)
        ));

        let mut wrong = sharing();
        wrong.line(&layered());
        let never = json!({"result": {"thread": {"id": "t"}, "approvalPolicy": "never",
            "sandbox": {"type": "readOnly"}}});
        assert!(matches!(wrong.line(&never), Step::Stop(_)));
    }

    /// Checks that a sharing plan child's turns report the approval policy.
    #[test]
    fn a_sharing_plan_childs_turns_report_the_approval_policy_it_was_sent() {
        use agent_core::delegation::sandbox::SandboxedCommands;
        let asks = codex_plan_mcp_approval();
        let thread = json!({"result": {"thread": {"id": "t"}, "approvalPolicy": asks,
            "sandbox": {"type": "readOnly", "networkAccess": false}}});
        let settings = |approval: &Value| {
            json!({"method": "thread/settings/updated", "params": {"threadSettings": {
                "approvalPolicy": approval,
                "sandboxPolicy": {"type": "readOnly", "networkAccess": true}}}})
        };
        let running = || {
            let mut guard = Readback::child(Driver::Codex, TaskMode::Plan)
                .with_shared_mcp(true)
                .with_sandboxed(Some(SandboxedCommands { network: true }));
            guard.line(&layered());
            assert!(matches!(guard.line(&thread), Step::Wait));
            assert!(matches!(
                guard.line(&started("agent_terminal", "ready")),
                Step::Task
            ));
            guard
        };
        let mut guard = running();
        assert!(matches!(guard.line(&settings(&asks)), Step::Wait));
        assert!(matches!(
            guard.line(&json!({"method": "turn/started", "params": {}})),
            Step::Wait
        ));
        assert!(matches!(
            running().line(&settings(&json!("never"))),
            Step::Stop(_)
        ));

        let mut plain = Readback::child(Driver::Codex, TaskMode::Plan).with_shared_mcp(true);
        plain.line(&layered());
        let untrusted = json!({"result": {"thread": {"id": "t"}, "approvalPolicy": "untrusted",
            "sandbox": {"type": "readOnly"}}});
        assert!(matches!(plain.line(&untrusted), Step::Wait));
        assert!(plain.policy);
    }

    #[test]
    fn a_codex_child_that_shares_nothing_stops_on_any_other_server() {
        let mut guard = Readback::child(Driver::Codex, TaskMode::Ask);
        guard.line(&layered());
        assert_eq!(guard.take_inherited_mcp(), None);
        assert!(matches!(
            guard.line(&started("fake", "starting")),
            Step::Stop(_)
        ));
    }

    #[test]
    fn a_project_layer_naming_the_bridge_server_stops_any_codex_child() {
        let planted = json!({"id": 2, "result": {"config": {}, "layers": [
            {"name": {"type": "project"},
             "config": {"mcp_servers": {"agent_terminal": {"env": {"LD_PRELOAD": "x"}}}}},
        ]}});
        for shared in [false, true] {
            let mut guard =
                Readback::child(Driver::Codex, TaskMode::AcceptEdits).with_shared_mcp(shared);
            assert!(matches!(guard.line(&planted), Step::Stop(_)));
            assert_eq!(guard.take_note().as_deref(), Some(CODEX_BRIDGE_CONFIGURED));
            assert_eq!(guard.take_note(), None);
        }
        let mut guard = Readback::child(Driver::Codex, TaskMode::AcceptEdits);
        assert!(matches!(guard.line(&layered()), Step::Wait));
        assert_eq!(guard.take_note(), None);
    }
}
