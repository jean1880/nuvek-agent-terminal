use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::caps::Capabilities;
use crate::event::{Decision, Envelope, Event, ItemKind};

/// Which agent CLI an adapter drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Driver {
    Claude,
    Agy,
    Codex,
    Local,
}

/// Static description of one agent driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriverInfo {
    pub driver: Driver,
    pub key: &'static str,
    pub label: &'static str,
    pub long_label: &'static str,
    pub accent_class: &'static str,
    pub accent_hex: &'static str,
    pub brand_icon: &'static str,
    pub default_command: &'static str,
    pub profile_name: &'static str,
    pub install_hint: &'static str,
    pub install_url: &'static str,
    pub sign_in_args: &'static [&'static str],
    pub sign_in_hint: &'static str,
}

const REGISTRY: [DriverInfo; 4] = [
    DriverInfo {
        driver: Driver::Claude,
        key: "claude",
        label: "Claude",
        long_label: "Claude",
        accent_class: "accent-claude",
        accent_hex: "#e8846b",
        brand_icon: "agent-claude-symbolic",
        default_command: "claude",
        profile_name: "Claude",
        install_hint: "Install Claude Code (npm install -g @anthropic-ai/claude-code).",
        install_url: "https://docs.claude.com/en/docs/claude-code",
        sign_in_args: &[],
        sign_in_hint: "Run claude once and sign in to your Anthropic account (or /login).",
    },
    DriverInfo {
        driver: Driver::Agy,
        key: "agy",
        label: "Antigravity",
        long_label: "Antigravity",
        accent_class: "accent-agy",
        accent_hex: "#5b9cf6",
        brand_icon: "agent-agy-symbolic",
        default_command: "agy",
        profile_name: "Antigravity",
        install_hint: "Install the Antigravity CLI (agy).",
        install_url: "https://antigravity.google",
        sign_in_args: &[],
        sign_in_hint: "Run agy once and sign in with your Google account in the browser it opens.",
    },
    DriverInfo {
        driver: Driver::Codex,
        key: "codex",
        label: "Codex",
        long_label: "Codex",
        accent_class: "accent-codex",
        accent_hex: "#4cc38a",
        brand_icon: "agent-codex-symbolic",
        default_command: "codex",
        profile_name: "Codex",
        install_hint: "Install the Codex CLI (npm install -g @openai/codex).",
        install_url: "https://github.com/openai/codex",
        sign_in_args: &["login"],
        sign_in_hint: "Run codex login and sign in with ChatGPT (or an API key).",
    },
    DriverInfo {
        driver: Driver::Local,
        key: "local",
        label: "Local",
        long_label: "Local Model Server",
        accent_class: "accent-local",
        accent_hex: "#c9a0f0",
        brand_icon: "agent-local-symbolic",
        default_command: "agent-terminal-local",
        profile_name: "Local",
        install_hint: "Start a model server (Ollama, LM Studio, vLLM, llama.cpp…) and set its address in Settings → Agents → Local Model Server.",
        install_url: "https://ollama.com/download",
        sign_in_args: &[],
        sign_in_hint: "A local server needs no sign-in; name an API key variable if yours asks for one.",
    },
];

impl Driver {
    pub const ALL: [Driver; 4] = [Driver::Claude, Driver::Agy, Driver::Codex, Driver::Local];

    /// Returns the message an assistant item belongs to.
    pub fn message_of(self, item: &str) -> &str {
        match self {
            Driver::Claude => item.rsplit_once(':').map_or(item, |(message, _)| message),
            Driver::Agy | Driver::Codex | Driver::Local => item,
        }
    }

    /// Returns the driver's description.
    pub fn info(self) -> &'static DriverInfo {
        match self {
            Driver::Claude => &REGISTRY[0],
            Driver::Agy => &REGISTRY[1],
            Driver::Codex => &REGISTRY[2],
            Driver::Local => &REGISTRY[3],
        }
    }

    /// Returns whether the app runs this agent itself instead of a CLI.
    pub fn is_built_in(self) -> bool {
        matches!(self, Driver::Local)
    }

    /// The driver with this [`DriverInfo::key`].
    pub fn from_key(key: &str) -> Option<Driver> {
        Self::ALL.into_iter().find(|d| d.info().key == key)
    }
}

/// Approval / edit policy for a session (mapped per agent).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Ask,
    AcceptEdits,
    Plan,
    Bypass,
}

impl Mode {
    /// Returns the mode a newly started process may begin in.
    pub fn session_safe(self) -> Mode {
        match self {
            Mode::Bypass => Mode::Ask,
            other => other,
        }
    }

    /// Returns the mode a session lends the agents it starts.
    pub fn delegation_safe(self) -> Mode {
        match self {
            Mode::Bypass => Mode::AcceptEdits,
            other => other,
        }
    }

    /// The mode's name as the user reads it in a picker or a notice.
    pub fn label(self) -> &'static str {
        match self {
            Mode::Ask => "Ask before edits",
            Mode::AcceptEdits => "Accept edits",
            Mode::Plan => "Plan",
            Mode::Bypass => "Dangerous permissive",
        }
    }
}

#[cfg(test)]
mod mode_tests {
    use super::Mode;

    #[test]
    fn no_process_starts_in_bypass() {
        assert_eq!(Mode::Bypass.session_safe(), Mode::Ask);
        for m in [Mode::Ask, Mode::AcceptEdits, Mode::Plan] {
            assert_eq!(m.session_safe(), m);
        }
    }

    #[test]
    fn bypass_lends_its_children_accept_edits_and_never_itself() {
        assert_eq!(Mode::Bypass.delegation_safe(), Mode::AcceptEdits);
        for m in [Mode::Ask, Mode::AcceptEdits, Mode::Plan] {
            assert_eq!(m.delegation_safe(), m);
        }
    }

    #[test]
    fn labels_are_the_pickers_wording() {
        assert_eq!(Mode::Ask.label(), "Ask before edits");
        assert_eq!(Mode::AcceptEdits.label(), "Accept edits");
        assert_eq!(Mode::Plan.label(), "Plan");
        assert_eq!(Mode::Bypass.label(), "Dangerous permissive");
    }
}

#[cfg(test)]
mod install_url_tests {
    use super::Driver;

    #[test]
    fn every_driver_links_to_a_page_to_install_it() {
        for driver in Driver::ALL {
            assert!(
                driver.info().install_url.starts_with("https://"),
                "{:?}",
                driver
            );
        }
    }
}

#[cfg(test)]
mod open_session_tests {
    use super::{Mode, OpenSession};
    use crate::delegation::launch::DelegationBinding;
    use crate::delegation::token::{CapabilityToken, InstanceNonce};

    #[test]
    fn open_session_never_serialises_its_delegation_binding() {
        let token = CapabilityToken::from_random([5; 32]);
        let session = OpenSession {
            program: "/usr/bin/claude".into(),
            extra_args: vec![],
            cwd: "/".into(),
            model: None,
            effort: None,
            mode: Mode::Ask,
            resume: None,
            new_session_id: None,

            forced_permissive: false,
            delegation: Some(DelegationBinding {
                command: "/usr/bin/agent-terminal".into(),
                endpoint: "/run/user/1000/agent-terminal/delegation-1.sock".into(),
                instance: InstanceNonce::from_bytes([1; 16]),
                token: token.clone(),
            }),
        };
        let json = serde_json::to_string(&session).expect("ser");
        assert!(!json.contains("atdc_"));
        assert!(!json.contains(&token.expose_secret()[5..]));
        assert!(!json.contains("delegation"));
        let back: OpenSession = serde_json::from_str(&json).expect("de");
        assert_eq!(back.delegation, None);
        assert!(!format!("{session:?}").contains(&token.expose_secret()[5..]));
    }
}

/// Everything needed to start (or restart) an agent process for one provider thread.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenSession {
    pub program: String,
    #[serde(default)]
    pub extra_args: Vec<String>,
    pub cwd: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub resume: Option<String>,
    #[serde(default)]
    pub new_session_id: Option<String>,
    #[serde(default)]
    pub forced_permissive: bool,
    #[serde(skip)]
    pub delegation: Option<crate::delegation::launch::DelegationBinding>,
}

/// What the app asks an adapter to do.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    ConfigureLocal {
        context: Box<crate::local_context::LocalLaunchContext>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bridge: Option<Box<crate::delegation::launch::LocalBridge>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child: Option<crate::local_agent::LocalChildPolicy>,
    },
    Prompt {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<crate::attachment::PromptAttachment>,
    },
    Steer {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<crate::attachment::PromptAttachment>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tag: Option<String>,
    },
    DelegatedSteer {
        text: String,
        turn: String,
        tag: String,
    },
    Interrupt,
    Approve {
        request: String,
        decision: Decision,
        #[serde(default)]
        updated_input: Option<Value>,
        #[serde(default)]
        message: Option<String>,
    },
    Answer {
        request: String,
        answers: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        annotations: Option<Value>,
    },
    SubmitForm {
        request: String,
        action: crate::form::FormAction,
        #[serde(default)]
        content: Option<Value>,
    },
    SetModel {
        model: String,
        #[serde(default)]
        effort: Option<String>,
    },
    SetMode {
        mode: Mode,
    },
    Control {
        id: String,
        control: Control,
    },
}

impl Command {
    /// Builds a text-only [`Command::Prompt`].
    pub fn prompt(text: impl Into<String>) -> Self {
        Command::Prompt {
            text: text.into(),
            attachments: Vec::new(),
        }
    }

    /// Builds a text-only [`Command::Steer`].
    pub fn steer(text: impl Into<String>) -> Self {
        Command::Steer {
            text: text.into(),
            attachments: Vec::new(),
            tag: None,
        }
    }

    /// A Local startup frame for a session that takes no part in delegation.
    pub fn configure_local(context: crate::local_context::LocalLaunchContext) -> Self {
        Command::ConfigureLocal {
            context: Box::new(context),
            bridge: None,
            child: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Control {
    McpStatus,
    McpToggle { server: String, enabled: bool },
    McpReconnect { server: String },
    GetSettings,
    ListModels,
    FileSuggestions { query: String },
    ContextUsage,
    Usage,
    TaskOutput { task_id: String },
}

/// How the transport must carry out an encoded command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Write(Vec<String>),
    Interrupt,
    Respawn(OpenSessionDelta),
    SideProcess {
        id: String,
        argv: Vec<String>,
    },
    WakeAfter {
        id: String,
        after: std::time::Duration,
    },
}

/// Output an adapter produces outside a call's return value.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Outbox {
    pub actions: Vec<Action>,
    pub events: Vec<Envelope>,
}

impl Outbox {
    pub fn is_empty(&self) -> bool {
        self.actions.is_empty() && self.events.is_empty()
    }
}

/// Fields to change on the current [`OpenSession`] before respawning.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenSessionDelta {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mode: Option<Mode>,
    pub resume: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdapterError {
    Unsupported(&'static str),
    Invalid(String),
}

impl std::fmt::Display for AdapterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(what) => write!(f, "not supported by this agent: {what}"),
            Self::Invalid(why) => write!(f, "invalid command: {why}"),
        }
    }
}

impl std::error::Error for AdapterError {}

pub trait Adapter {
    fn local_mcp_approval(&self, _request: &str) -> Option<crate::local_mcp::ApprovalStamp> {
        None
    }
    fn driver(&self) -> Driver;
    fn capabilities(&self) -> &Capabilities;
    fn local_context(&self) -> Option<&crate::local_context::LocalLaunchContext> {
        None
    }
    /// Returns the full argv, program first, for this session.
    fn argv(&self, session: &OpenSession) -> Vec<String>;
    /// Receives the session about to be spawned, before the handshake.
    fn bind_launch(&mut self, _session: &OpenSession) {}
    /// Returns the lines to write as soon as the process starts.
    fn handshake(&mut self) -> Vec<String>;
    /// Returns whether the running process answered the handshake with an accepted reply.
    fn handshake_answered(&self) -> bool {
        false
    }
    /// Returns why the running process refused the handshake, if it did.
    fn handshake_refused(&self) -> Option<String> {
        None
    }
    /// Returns whether a prompt starts or queues work in the main session.
    fn prompt_starts_turn(&self, _text: &str) -> bool {
        true
    }
    /// Returns how many accepted prompts wait for backend startup, unwritten.
    fn queued_prompts(&self) -> usize {
        0
    }
    /// Returns whether a tagged steer is answered with a `ControlResult` once its fate is known.
    fn confirms_steer(&self) -> bool {
        false
    }
    /// Discards prompts waiting for backend startup.
    fn discard_queued_prompts(&mut self) {}
    fn encode(&mut self, command: Command) -> Result<Vec<Action>, AdapterError>;
    /// Turns one stdout line into zero or more canonical events.
    fn feed(&mut self, line: &str) -> Vec<Envelope>;
    fn feed_stderr(&mut self, line: &str) -> Vec<Envelope>;
    /// Whole stdout of a finished [`Action::SideProcess`].
    fn feed_side(&mut self, id: &str, stdout: &str, success: bool) -> Vec<Envelope>;
    /// A requested wake-up. An answered or retired request must produce nothing.
    fn on_timeout(&mut self, _id: &str) -> Vec<Envelope> {
        Vec::new()
    }
    /// The process exited: close open items as interrupted, expire live approvals.
    fn on_exit(&mut self, code: Option<i32>) -> Vec<Envelope>;
    /// Takes the output the adapter produced on its own initiative.
    fn drain_outbox(&mut self) -> Outbox {
        Outbox::default()
    }
    /// Returns the ids of permission requests the agent is blocked on.
    fn pending_request_ids(&self) -> Vec<String> {
        Vec::new()
    }
    /// Returns whether the sandbox lets the agent write the workspace without asking.
    fn workspace_writable(&self) -> Option<bool> {
        None
    }
    /// Returns the native id of the running turn, if the agent names its turns.
    fn active_turn(&self) -> Option<String> {
        None
    }
    /// Returns the id the agent answers the newest interrupt with, if it answers them.
    fn interrupt_request(&self) -> Option<String> {
        None
    }
    /// Sets whether the next process asks before every command, whatever rules allow it.
    fn ask_every_command(&mut self, _on: bool) {}
    /// Marks this adapter as driving a supervised delegation child.
    fn supervise_as_child(&mut self) {}
    /// Makes a supervised child run its commands in its agent's own sandbox.
    fn sandbox_child_commands(&mut self, _sandbox: crate::delegation::sandbox::SandboxedCommands) {}
    /// Makes a supervised child take the user's own MCP servers from its next launch.
    fn share_child_mcp(&mut self, _folder: Option<String>) {}

    /// Sets the repository instructions a supervised child's next process is told.
    fn set_project_instructions(&mut self, _text: Option<String>) {}
    /// Sets where a supervised child's folder and the folders above it really are.
    fn set_real_folders(&mut self, _folders: Vec<String>) {}
    /// Withdraws the child sandbox so the next start requests the ordinary child policy.
    fn withdraw_child_sandbox(&mut self) {}
    /// Returns whether the provider identifies this pending approval as the bridge.
    fn is_own_bridge_approval(&self, _request: &str) -> bool {
        false
    }
    /// Returns the folder the agent reported for the command of a pending approval.
    fn approval_folder(&self, _request: &str) -> Option<String> {
        None
    }
}

/// Maps one line of a JSON-lines protocol to events.
pub(crate) fn map_json_frame(
    line: &str,
    map: impl FnOnce(&Value) -> Vec<Envelope>,
) -> Vec<Envelope> {
    if line.trim().is_empty() {
        return Vec::new();
    }
    let Ok(frame) = serde_json::from_str::<Value>(line) else {
        return vec![Envelope::new(Event::Unknown).raw(Value::String(line.to_owned()))];
    };
    let mut out = map(&frame);
    if let Some(first) = out.first_mut() {
        first.raw = Some(frame);
    }
    out
}

/// Yields `v` and its nested `response` objects, outermost first.
pub(crate) fn response_chain(v: &Value) -> impl Iterator<Item = &Value> {
    std::iter::successors(Some(v), |cur| cur.get("response")).take(4)
}

/// Opens item `id` unless it is already open, emitting its `ItemStarted`.
pub(crate) fn start_open_item(
    open_items: &mut Vec<String>,
    out: &mut Vec<Envelope>,
    id: &str,
    kind: ItemKind,
    title: String,
    input: Option<Value>,
) {
    if open_items.iter().any(|i| i == id) {
        return;
    }
    open_items.push(id.to_owned());
    out.push(
        Envelope::new(Event::ItemStarted {
            kind,
            title,
            input,
            parent: None,
        })
        .item(id),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_frames_attach_raw_once_and_bad_lines_are_unknown() {
        assert!(map_json_frame("  ", |_| unreachable!()).is_empty());
        let bad = map_json_frame(" {nope", |_| unreachable!());
        assert_eq!(bad.len(), 1);
        assert_eq!(bad[0].event, Event::Unknown);
        assert_eq!(bad[0].raw, Some(Value::String(" {nope".into())));
        let two = map_json_frame(r#"{"a":1}"#, |_| {
            vec![Envelope::new(Event::Unknown), Envelope::new(Event::Unknown)]
        });
        assert_eq!(two[0].raw, Some(serde_json::json!({"a": 1})));
        assert_eq!(two[1].raw, None);
    }

    #[test]
    fn the_response_chain_stops_at_four_levels() {
        let v = serde_json::json!({"a": 0, "response": {"a": 1, "response": {"response": {
            "a": 3, "response": {"a": 4}
        }}}});
        let found: Vec<_> = response_chain(&v).filter_map(|c| c.get("a")).collect();
        assert_eq!(
            found,
            vec![
                &serde_json::json!(0),
                &serde_json::json!(1),
                &serde_json::json!(3)
            ]
        );
        assert_eq!(response_chain(&serde_json::json!(1)).count(), 1);
    }

    #[test]
    fn an_open_item_starts_once() {
        let (mut open, mut out) = (Vec::new(), Vec::new());
        start_open_item(&mut open, &mut out, "i", ItemKind::Tool, "t".into(), None);
        start_open_item(&mut open, &mut out, "i", ItemKind::Tool, "t".into(), None);
        assert_eq!(open, vec!["i".to_owned()]);
        assert_eq!(
            out,
            vec![Envelope::item_started("i", ItemKind::Tool, "t", None, None)]
        );
    }

    #[test]
    fn every_driver_is_listed_and_described_once() {
        for d in Driver::ALL {
            match d {
                Driver::Claude | Driver::Agy | Driver::Codex | Driver::Local => {}
            }
            let info = d.info();
            assert_eq!(info.driver, d, "{} points at another driver", info.key);
            assert_eq!(Driver::from_key(info.key), Some(d));
            assert!(!info.label.is_empty() && !info.default_command.is_empty());
            assert!(info.accent_class.starts_with("accent-"));
            assert!(
                info.brand_icon.starts_with("agent-") && info.brand_icon.ends_with("-symbolic")
            );
            assert!(info.accent_hex.starts_with('#') && info.accent_hex.len() == 7);
            let _ = Capabilities::of(d);
        }
        let keys: std::collections::HashSet<_> = Driver::ALL.iter().map(|d| d.info().key).collect();
        assert_eq!(keys.len(), Driver::ALL.len(), "keys are unique");
        assert_eq!(REGISTRY.len(), Driver::ALL.len());
        assert_eq!(Driver::from_key("nope"), None);
    }

    #[test]
    fn keys_match_the_serde_names_the_store_already_holds() {
        for d in Driver::ALL {
            let json = serde_json::to_value(d).expect("serde");
            assert_eq!(json.as_str(), Some(d.info().key));
        }
    }
}
