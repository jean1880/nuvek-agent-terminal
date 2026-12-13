//! The per-provider launch mapping: bridge env, the Claude overlay and
//! arguments, the Codex thread config, and the child read-back checks.
//!
//! The token appears only under a server's `env`, never in argv, and a
//! [`DelegationBinding`] is never serialised. The Local runner's [`LocalBridge`] is serialised
//! once, into its startup frame on stdin, and nowhere else.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::authority::TaskMode;
use super::env::{ENV_APP_PID, ENV_CAP, ENV_ENDPOINT, ENV_INSTANCE};
use super::ids::{ProcessGeneration, WorkerId};
use super::token::{CapabilityToken, InstanceNonce};
use super::{BRIDGE_ARG, SERVER_NAME};

/// Maximum number of extra stdio MCP servers a profile may grant to a delegated Claude child.
pub const MAX_CHILD_MCP_SERVERS: usize = 8;
/// Maximum byte length of a child MCP server name.
pub const MAX_CHILD_MCP_SERVER_NAME_LEN: usize = 64;
/// Maximum byte length of a child MCP server command.
pub const MAX_CHILD_MCP_COMMAND_LEN: usize = 4096;
/// Maximum argument count for one child MCP server.
pub const MAX_CHILD_MCP_ARGS: usize = 64;
/// Maximum combined byte length of arguments for one child MCP server.
pub const MAX_CHILD_MCP_ARGS_BYTES: usize = 16 * 1024;
/// Maximum allowed tool names per child MCP server.
pub const MAX_CHILD_MCP_TOOLS_PER_SERVER: usize = 64;
/// Maximum total allowed tool names across all child MCP servers on a profile.
pub const MAX_CHILD_MCP_TOTAL_TOOLS: usize = 128;
/// Maximum byte length of one allowed tool name.
pub const MAX_CHILD_MCP_TOOL_NAME_LEN: usize = 128;

/// One explicit stdio MCP server and exact tool allowlist granted to a delegated Claude child.
///
/// Selected tools are operator-trusted and may carry external side effects even in plan mode.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildMcpServer {
    /// Server name in Claude's `--mcp-config` (`mcpServers.<name>`) and `mcp__<name>__<tool>`.
    pub name: String,
    /// Absolute executable path for stdio transport.
    pub command: String,
    /// Optional command arguments.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Exact tool names on this server callable by the child. Non-empty, no wildcards.
    pub tools: Vec<String>,
}

impl std::fmt::Debug for ChildMcpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildMcpServer")
            .field("name", &self.name)
            .field("command", &self.command)
            .field("args_len", &self.args.len())
            .field("tools", &self.tools)
            .finish()
    }
}

impl ChildMcpServer {
    /// Validates server identity, command/args bounds, and exact non-empty tool names.
    pub fn validate(&self) -> Result<(), String> {
        if self.name.is_empty()
            || self.name.len() > MAX_CHILD_MCP_SERVER_NAME_LEN
            || !self.name.as_bytes()[0].is_ascii_alphanumeric()
            || !self
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || self.name.contains("__")
        {
            return Err(format!(
                "invalid child MCP server name {:?}: use 1–{} ASCII letters, digits, '-' or '_' without '__'",
                self.name, MAX_CHILD_MCP_SERVER_NAME_LEN
            ));
        }
        if self.name.to_ascii_lowercase().replace('-', "_") == SERVER_NAME {
            return Err(format!(
                "child MCP server name {:?} is reserved for {SERVER_NAME}",
                self.name
            ));
        }
        if self.command.is_empty()
            || !std::path::Path::new(&self.command).is_absolute()
            || self.command.len() > MAX_CHILD_MCP_COMMAND_LEN
            || self.command.trim() != self.command
            || self.command.contains('\0')
            || self.command.chars().any(char::is_control)
        {
            return Err(format!(
                "invalid command for child MCP server {:?}",
                self.name
            ));
        }
        if self.args.len() > MAX_CHILD_MCP_ARGS
            || self.args.iter().map(String::len).sum::<usize>() > MAX_CHILD_MCP_ARGS_BYTES
            || self
                .args
                .iter()
                .any(|a| a.contains('\0') || a.chars().any(char::is_control))
            || self.args.iter().any(|a| a.trim() == BRIDGE_ARG)
        {
            return Err(format!(
                "invalid arguments for child MCP server {:?}",
                self.name
            ));
        }
        if self.tools.is_empty() || self.tools.len() > MAX_CHILD_MCP_TOOLS_PER_SERVER {
            return Err(format!(
                "child MCP server {:?} must list 1–{} exact tool names",
                self.name, MAX_CHILD_MCP_TOOLS_PER_SERVER
            ));
        }
        let mut seen_tools = BTreeSet::new();
        for tool in &self.tools {
            if tool.is_empty()
                || tool.len() > MAX_CHILD_MCP_TOOL_NAME_LEN
                || !(tool.as_bytes()[0].is_ascii_alphanumeric() || tool.as_bytes()[0] == b'_')
                || !tool
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                || tool.starts_with("mcp__")
            {
                return Err(format!(
                    "invalid tool name {:?} for child MCP server {:?}: exact names only, no wildcards",
                    tool, self.name
                ));
            }
            if !seen_tools.insert(tool.as_str()) {
                return Err(format!(
                    "duplicate tool name {:?} for child MCP server {:?}",
                    tool, self.name
                ));
            }
        }
        Ok(())
    }
}

/// Transport kind of an inherited Claude MCP server (for safe `Debug` without leaking secrets).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InheritedMcpTransport {
    Stdio,
    Http,
    Sse,
}

/// One inherited MCP server definition copied from the user's Claude configuration
/// (`~/.claude.json` or `.mcp.json`).
///
/// `Debug` intentionally omits `config` because stdio `env` and http/sse `headers` may hold
/// credentials.
#[derive(Clone, PartialEq, Eq)]
pub struct InheritedMcpServer {
    /// Server name in Claude's `--mcp-config` (`mcpServers.<name>`) and `mcp__<name>__<tool>`.
    pub name: String,
    /// Validated transport shape (`stdio`, `http`, or `sse`).
    pub transport: InheritedMcpTransport,
    /// The validated JSON server definition, copied as-is into the overlay.
    pub config: Map<String, Value>,
}

impl std::fmt::Debug for InheritedMcpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InheritedMcpServer")
            .field("name", &self.name)
            .field("transport", &self.transport)
            .finish()
    }
}

/// The folder an inherited server starts in: its own `cwd`, else `folder` (the root thread's).
/// A relative `cwd` is taken from `folder` too: the agent would take it from the worker's
/// worktree, which the worker writes.
pub fn inherited_mcp_cwd(folder: &str, own: Option<&str>) -> String {
    match own.filter(|cwd| !cwd.is_empty()) {
        Some(cwd) if cwd.starts_with('/') => cwd.to_owned(),
        Some(cwd) => format!("{}/{cwd}", folder.trim_end_matches('/')),
        None => folder.to_owned(),
    }
}

/// The program that sets a Claude server's folder: absolute, so nothing is looked up in the
/// worker's worktree.
const ENV_PROGRAM: &str = "/usr/bin/env";

/// The arguments of [`ENV_PROGRAM`] that run `command` in `cwd`; `None` when it cannot
/// (`env` would read a name holding `=` as a variable).
fn chdir_args(cwd: &str, command: &str) -> Option<[String; 3]> {
    (!command.contains('=')).then(|| {
        [
            format!("--chdir={cwd}"),
            "--".to_owned(),
            command.to_owned(),
        ]
    })
}

fn shell_quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

impl InheritedMcpServer {
    /// Makes this Claude definition start in `folder` ([`inherited_mcp_cwd`]). Claude starts an
    /// MCP process in the worker's folder, where `npx`, `uv run` or `python -m` would load what
    /// the worker wrote, and its `--mcp-config` names no folder: a stdio command is run through
    /// `env --chdir`, and a `headersHelper` shell command changes folder first. `false` when the
    /// command cannot be run that way (`env` would read a name holding `=` as a variable).
    pub fn start_in(&mut self, folder: &str) -> bool {
        let own = self.config.remove("cwd");
        let cwd = inherited_mcp_cwd(folder, own.as_ref().and_then(Value::as_str));
        if self.transport != InheritedMcpTransport::Stdio {
            if let Some(helper) = self.config.get("headersHelper").and_then(Value::as_str) {
                let helper = format!("cd -- {} || exit 1\n{helper}", shell_quoted(&cwd));
                self.config.insert("headersHelper".into(), helper.into());
            }
            return true;
        }
        let Some(command) = self.config.get("command").and_then(Value::as_str) else {
            return false;
        };
        let Some(args) = chdir_args(&cwd, command) else {
            return false;
        };
        let mut args: Vec<Value> = args.map(Value::from).into();
        if let Some(own) = self.config.get("args").and_then(Value::as_array) {
            args.extend(own.iter().cloned());
        }
        self.config.insert("command".into(), ENV_PROGRAM.into());
        self.config.insert("args".into(), args.into());
        true
    }
}

fn normalize_server_key(name: &str) -> String {
    name.to_ascii_lowercase().replace('-', "_")
}

fn is_valid_inherited_server_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_CHILD_MCP_SERVER_NAME_LEN
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && !name.contains("__")
        && normalize_server_key(name) != SERVER_NAME
}

fn is_string_map(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|m| m.values().all(Value::is_string))
}

fn plain_str<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    let s = obj.get(key).and_then(Value::as_str)?;
    (!s.is_empty() && !s.contains('\0') && !s.chars().any(char::is_control)).then_some(s)
}

/// Validates a single `mcpServers.<name>` entry from `~/.claude.json` or `.mcp.json`.
///
/// Only stdio and http/sse shapes that Claude accepts are kept; `agent_terminal` and
/// invalid or unsupported shapes return `None`.
pub fn parse_inherited_mcp_server(name: &str, value: &Value) -> Option<InheritedMcpServer> {
    if !is_valid_inherited_server_name(name) {
        return None;
    }
    let obj = value.as_object()?;
    let transport = match obj.get("type") {
        None => {
            plain_str(obj, "command")?;
            InheritedMcpTransport::Stdio
        }
        Some(Value::String(t)) if t == "stdio" => {
            plain_str(obj, "command")?;
            InheritedMcpTransport::Stdio
        }
        Some(Value::String(t)) if t == "http" => {
            plain_str(obj, "url")?;
            InheritedMcpTransport::Http
        }
        Some(Value::String(t)) if t == "sse" => {
            plain_str(obj, "url")?;
            InheritedMcpTransport::Sse
        }
        _ => return None,
    };
    match transport {
        InheritedMcpTransport::Stdio => {
            if let Some(args) = obj.get("args") {
                let arr = args.as_array()?;
                if !arr.iter().all(|a| {
                    a.as_str()
                        .is_some_and(|s| !s.contains('\0') && !s.chars().any(char::is_control))
                }) {
                    return None;
                }
            }
            if let Some(env) = obj.get("env") {
                if !is_string_map(env) {
                    return None;
                }
            }
        }
        InheritedMcpTransport::Http | InheritedMcpTransport::Sse => {
            if let Some(headers) = obj.get("headers") {
                if !is_string_map(headers) {
                    return None;
                }
            }
        }
    }
    Some(InheritedMcpServer {
        name: name.to_owned(),
        transport,
        config: obj.clone(),
    })
}

/// Extracts all accepted stdio/http/sse servers from a JSON `mcpServers` object and counts
/// entries skipped because their name falls outside the ASCII allow-list (excluding the reserved
/// `agent_terminal` / `agent-terminal` names, which are skipped quietly).
pub fn parse_claude_mcp_servers_map(map: &Map<String, Value>) -> (Vec<InheritedMcpServer>, usize) {
    let mut servers = Vec::new();
    let mut skipped_invalid_names = 0usize;
    for (name, value) in map {
        if normalize_server_key(name) == SERVER_NAME {
            continue;
        }
        if !is_valid_inherited_server_name(name) {
            skipped_invalid_names += 1;
            continue;
        }
        if let Some(server) = parse_inherited_mcp_server(name, value) {
            servers.push(server);
        }
    }
    (servers, skipped_invalid_names)
}

fn normalize_project_key(path: &str) -> &str {
    if path == "/" {
        "/"
    } else {
        path.trim_end_matches('/')
    }
}

/// User approval settings for repo-root `.mcp.json` servers from `~/.claude.json`
/// (`projects["<abs path>"]`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectMcpApproval {
    pub enable_all_project_mcp_servers: bool,
    pub enabled_mcpjson_servers: BTreeSet<String>,
    pub disabled_mcpjson_servers: BTreeSet<String>,
}

impl ProjectMcpApproval {
    /// Whether `name` from the repository's `.mcp.json` is approved by the user for this project.
    pub fn approves(&self, name: &str) -> bool {
        !self.disabled_mcpjson_servers.contains(name)
            && (self.enable_all_project_mcp_servers || self.enabled_mcpjson_servers.contains(name))
    }
}

/// Result of parsing `~/.claude.json` for inherited MCP servers and project `.mcp.json` approvals.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedClaudeJsonMcp {
    pub user: Vec<InheritedMcpServer>,
    pub project: Vec<InheritedMcpServer>,
    pub approval: ProjectMcpApproval,
    pub skipped_invalid_names: usize,
}

fn extend_string_set(entry: &Value, key: &str, out: &mut BTreeSet<String>) {
    if let Some(items) = entry.get(key).and_then(Value::as_array) {
        for item in items {
            if let Some(s) = item.as_str() {
                out.insert(s.to_owned());
            }
        }
    }
}

/// Extracts user-level and per-project `mcpServers` plus `.mcp.json` approval state from a parsed
/// `~/.claude.json` document.
///
/// `project_folders` is checked in order (for example, `[repo_root, worker_dir]`); later entries
/// override earlier ones on matching server names. The `.mcp.json` approval fields are taken only
/// from entries matching `approval_folders` (the repository root, whose `.mcp.json` is the one
/// read): a worker's own folder never vouches for the repository's file.
pub fn parse_claude_json_mcp_servers(
    doc: &Value,
    project_folders: &[&str],
    approval_folders: &[&str],
) -> ParsedClaudeJsonMcp {
    let mut out = ParsedClaudeJsonMcp::default();
    if let Some(map) = doc.get("mcpServers").and_then(Value::as_object) {
        let (user, skipped) = parse_claude_mcp_servers_map(map);
        out.user = user;
        out.skipped_invalid_names += skipped;
    }

    if let Some(projects) = doc.get("projects").and_then(Value::as_object) {
        for folder in project_folders {
            let needle = normalize_project_key(folder);
            if needle.is_empty() {
                continue;
            }
            for (key, entry) in projects {
                if normalize_project_key(key) == needle {
                    if let Some(map) = entry.get("mcpServers").and_then(Value::as_object) {
                        let (servers, skipped) = parse_claude_mcp_servers_map(map);
                        out.project.extend(servers);
                        out.skipped_invalid_names += skipped;
                    }
                }
            }
        }
        for folder in approval_folders {
            let needle = normalize_project_key(folder);
            if needle.is_empty() {
                continue;
            }
            for (key, entry) in projects {
                if normalize_project_key(key) == needle {
                    if entry
                        .get("enableAllProjectMcpServers")
                        .and_then(Value::as_bool)
                        == Some(true)
                    {
                        out.approval.enable_all_project_mcp_servers = true;
                    }
                    extend_string_set(
                        entry,
                        "enabledMcpjsonServers",
                        &mut out.approval.enabled_mcpjson_servers,
                    );
                    extend_string_set(
                        entry,
                        "disabledMcpjsonServers",
                        &mut out.approval.disabled_mcpjson_servers,
                    );
                }
            }
        }
    }
    out
}

/// Extracts user-approved `mcpServers` from a parsed repo-root `.mcp.json` document, skipping
/// unapproved or disabled entries quietly and counting approved entries with unsupported names.
pub fn parse_mcp_json_servers(
    doc: &Value,
    approval: &ProjectMcpApproval,
) -> (Vec<InheritedMcpServer>, usize) {
    let Some(map) = doc.get("mcpServers").and_then(Value::as_object) else {
        return (Vec::new(), 0);
    };
    let mut servers = Vec::new();
    let mut skipped_invalid_names = 0usize;
    for (name, value) in map {
        if !approval.approves(name) {
            continue;
        }
        if normalize_server_key(name) == SERVER_NAME {
            continue;
        }
        if !is_valid_inherited_server_name(name) {
            skipped_invalid_names += 1;
            continue;
        }
        if let Some(server) = parse_inherited_mcp_server(name, value) {
            servers.push(server);
        }
    }
    (servers, skipped_invalid_names)
}

/// Merges layers of inherited MCP servers in precedence order (later layers win on the same
/// normalised server key, case-insensitively with `-` ≡ `_`, while preserving deterministic order).
pub fn merge_inherited_mcp_servers(
    layers: impl IntoIterator<Item = Vec<InheritedMcpServer>>,
) -> Vec<InheritedMcpServer> {
    let mut by_key = BTreeMap::<String, InheritedMcpServer>::new();
    for layer in layers {
        for server in layer {
            if !is_valid_inherited_server_name(&server.name) {
                continue;
            }
            by_key.insert(normalize_server_key(&server.name), server);
        }
    }
    by_key.into_values().collect()
}

/// Validated, immutable snapshot of extra child MCP server grants (explicit `child_mcp_servers`
/// and inherited root servers) for one process generation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChildMcpGrants {
    servers: Vec<ChildMcpServer>,
    inherited: Vec<InheritedMcpServer>,
}

impl ChildMcpGrants {
    /// Validates and freezes a list of child MCP server definitions.
    pub fn try_from_servers(servers: Vec<ChildMcpServer>) -> Result<Self, String> {
        if servers.len() > MAX_CHILD_MCP_SERVERS {
            return Err(format!(
                "at most {MAX_CHILD_MCP_SERVERS} child MCP servers may be configured"
            ));
        }
        let mut seen_names = BTreeSet::new();
        let mut total_tools = 0usize;
        for server in &servers {
            server.validate()?;
            let key = server.name.to_ascii_lowercase();
            if !seen_names.insert(key) {
                return Err(format!("duplicate child MCP server name {:?}", server.name));
            }
            total_tools = total_tools.saturating_add(server.tools.len());
            if total_tools > MAX_CHILD_MCP_TOTAL_TOOLS {
                return Err(format!(
                    "at most {MAX_CHILD_MCP_TOTAL_TOOLS} total child MCP tools may be configured"
                ));
            }
        }
        Ok(Self {
            servers,
            inherited: Vec::new(),
        })
    }

    /// Adds inherited MCP servers from the root's Claude configuration. Explicit `child_mcp_servers`
    /// grants take precedence over inherited servers with the same normalised name
    /// (case-insensitive, `-` ≡ `_`), and `agent_terminal` is always skipped.
    pub fn with_inherited(mut self, inherited: Vec<InheritedMcpServer>) -> Self {
        let explicit_keys: BTreeSet<String> = self
            .servers
            .iter()
            .map(|s| normalize_server_key(&s.name))
            .collect();
        let mut seen = BTreeSet::new();
        self.inherited = inherited
            .into_iter()
            .filter(|s| {
                if !is_valid_inherited_server_name(&s.name) {
                    return false;
                }
                let key = normalize_server_key(&s.name);
                !explicit_keys.contains(&key) && seen.insert(key)
            })
            .collect();
        self
    }

    /// Makes every explicit grant start in `folder`, the root thread's, as an inherited server
    /// does ([`InheritedMcpServer::start_in`]): Claude starts it in the worker's folder. How
    /// many were left out, their command holding `=`.
    pub fn start_explicit_in(&mut self, folder: &str) -> usize {
        let before = self.servers.len();
        self.servers.retain_mut(|server| {
            let Some(chdir) = chdir_args(folder, &server.command) else {
                return false;
            };
            server.command = ENV_PROGRAM.to_owned();
            server.args.splice(0..0, chdir);
            true
        });
        before - self.servers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.servers.is_empty() && self.inherited.is_empty()
    }

    pub fn servers(&self) -> &[ChildMcpServer] {
        &self.servers
    }

    pub fn inherited(&self) -> &[InheritedMcpServer] {
        &self.inherited
    }

    pub fn server_count(&self) -> usize {
        self.servers.len() + self.inherited.len()
    }

    pub fn all_server_names(&self) -> impl Iterator<Item = &str> {
        self.servers
            .iter()
            .map(|s| s.name.as_str())
            .chain(self.inherited.iter().map(|s| s.name.as_str()))
    }

    pub fn has_server(&self, name: &str) -> bool {
        self.servers.iter().any(|s| s.name == name) || self.inherited.iter().any(|s| s.name == name)
    }

    pub fn has_inherited_server(&self, name: &str) -> bool {
        self.inherited.iter().any(|s| s.name == name)
    }

    /// Whether exact `(server, tool)` is explicitly allowed by this snapshot's `child_mcp_servers`.
    pub fn allows_tool(&self, server: &str, tool: &str) -> bool {
        self.servers
            .iter()
            .find(|s| s.name == server)
            .is_some_and(|s| s.tools.iter().any(|t| t == tool))
    }

    pub fn clear_explicit(&mut self) {
        self.servers.clear();
    }

    pub fn clear(&mut self) {
        self.servers.clear();
        self.inherited.clear();
    }
}

/// What a delegated Codex worker takes from the root user's Codex configuration, decided from
/// one `config/read` result (`includeLayers: true`). Holds names only: no definition, `env` or
/// header is kept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexChildMcp {
    /// The explicit grants plus the inherited servers.
    pub grants: ChildMcpGrants,
    /// Each inherited server's configured per-tool tables, whose approval mode the launch
    /// overrides.
    pub tools: BTreeMap<String, Vec<String>>,
    /// Each inherited stdio server's configured `cwd`, `None` where it names none.
    pub cwd: BTreeMap<String, Option<String>>,
    /// The user's servers left out because their names fall outside the allow-list.
    pub skipped_invalid_names: usize,
    /// The user's servers left out because another layer of the folder also defines them.
    pub skipped_project: usize,
    /// The user's servers left out because what Codex would run is not what their file says.
    pub skipped_changed: usize,
}

/// What of a server definition decides what runs, where, and what it is sent.
const CODEX_DEFINITION_KEYS: &[&str] = &[
    "command",
    "args",
    "url",
    "cwd",
    "env",
    "env_vars",
    "bearer_token_env_var",
    "http_headers",
    "env_http_headers",
];

/// Whether the effective definition says what the user's layers say, key for key. An absent
/// key, `null`, `[]` and `{}` are the same nothing: Codex fills some in.
fn codex_definition_is_the_users(effective: &Value, user: &Value) -> bool {
    let said = |server: &Value, key: &str| {
        server.get(key).cloned().filter(|value| match value {
            Value::Null => false,
            Value::Array(items) => !items.is_empty(),
            Value::Object(entries) => !entries.is_empty(),
            _ => true,
        })
    };
    CODEX_DEFINITION_KEYS
        .iter()
        .all(|key| said(effective, key) == said(user, key))
}

/// Lays `under`, a lower layer's table, beneath `over`, as Codex merges layers.
fn codex_merge_under(over: &mut Value, under: &Value) {
    if let (Value::Object(over), Value::Object(under)) = (over, under) {
        for (key, value) in under {
            match over.get_mut(key) {
                Some(kept) => codex_merge_under(kept, value),
                None => {
                    over.insert(key.clone(), value.clone());
                }
            }
        }
    }
}

/// The `config/read` layer types a worker cannot write. Every other type (`project`, and any
/// this version does not know) is untrusted.
const CODEX_TRUSTED_LAYERS: &[&str] = &[
    "user",
    "system",
    "packagedDefaults",
    "mdm",
    "enterpriseManaged",
    "sessionFlags",
    "legacyManagedConfigTomlFromFile",
    "legacyManagedConfigTomlFromMdm",
];

/// The `-c` value that has a Codex child load no project configuration: its folder `cwd` and
/// every folder above it marked untrusted, so no `.codex/` there adds MCP servers, hooks, exec
/// rules or sandbox settings, and `thread/start` records no trust in the user's file. Codex asks
/// about each configuration folder by its own path first, so this also outweighs the trust the
/// user's file gives the repository. Keys are JSON strings, which TOML reads as basic strings.
/// `None` for a folder that is not absolute.
pub fn codex_distrust_override(cwd: &str) -> Option<String> {
    let entries: Vec<String> = std::path::Path::new(cwd)
        .is_absolute()
        .then(|| std::path::Path::new(cwd).ancestors())?
        .filter_map(std::path::Path::to_str)
        .map(|folder| format!("{}={{trust_level=\"untrusted\"}}", Value::from(folder)))
        .collect();
    Some(format!("projects={{{}}}", entries.join(",")))
}

/// Said in a worker's thread and to its parent when [`codex_bridge_layers_ok`] refuses it.
pub const CODEX_BRIDGE_CONFIGURED: &str = "Not started: a Codex configuration layer of this \
     folder (such as .codex/config.toml) configures agent_terminal, the server that holds this \
     worker's delegation credential. Only your own config.toml may name it.";

/// Whether the layers of a `config/read` result leave our own server alone. Codex merges layers
/// key by key, so any other one naming it could add to what the launch sets: `env`
/// (`LD_PRELOAD`), `env_vars`, `cwd` or tool filters on the process that holds the delegation
/// credential. Only the user's own file and the launch's `-c` flags may name it, in any spelling.
/// `None` when the result does not list its layers.
pub fn codex_bridge_layers_ok(result: &Value) -> Option<bool> {
    let mut ok = true;
    for layer in result.get("layers")?.as_array()? {
        let kind = layer.pointer("/name/type")?.as_str()?;
        if matches!(kind, "user" | "sessionFlags") {
            continue;
        }
        ok &= !layer
            .pointer("/config/mcp_servers")
            .and_then(Value::as_object)
            .is_some_and(|servers| {
                servers
                    .keys()
                    .any(|name| normalize_server_key(name) == SERVER_NAME)
            });
    }
    Some(ok)
}

/// The inherited servers of a `config/read` result: those the user's own layer
/// (`$CODEX_HOME/config.toml`) defines, enabled in the effective configuration, mentioned by no
/// untrusted layer, and whose effective definition is the user's. Codex merges layers key by
/// key, so a project table of the same name could replace the command of the user's server:
/// such a server is left out whole. `None` when the result does not say where its servers come
/// from.
pub fn codex_child_mcp(result: &Value, explicit: &ChildMcpGrants) -> Option<CodexChildMcp> {
    let config = result.get("config")?.as_object()?;
    let effective = match config.get("mcp_servers") {
        None | Some(Value::Null) => None,
        Some(Value::Object(servers)) => Some(servers),
        Some(_) => return None,
    };
    // Each of the user's servers as their own layers have it, highest precedence first.
    let mut user = BTreeMap::<&str, Value>::new();
    let mut untrusted = BTreeSet::new();
    for layer in result.get("layers")?.as_array()? {
        let kind = layer.pointer("/name/type")?.as_str()?;
        let servers = layer
            .pointer("/config/mcp_servers")
            .and_then(Value::as_object)
            .into_iter()
            .flatten();
        if kind == "user" {
            for (name, server) in servers {
                user.entry(name)
                    .and_modify(|kept| codex_merge_under(kept, server))
                    .or_insert_with(|| server.clone());
            }
        } else if !CODEX_TRUSTED_LAYERS.contains(&kind) {
            untrusted.extend(servers.map(|(name, _)| name.as_str()));
        }
    }
    let mut out = CodexChildMcp::default();
    let mut inherited = Vec::new();
    for (name, server) in effective.into_iter().flatten() {
        let key = normalize_server_key(name);
        let Some(own) = user.get(name.as_str()) else {
            continue;
        };
        if key == SERVER_NAME
            || CODEX_BUILTIN_SERVERS
                .iter()
                .any(|b| normalize_server_key(b) == key)
        {
            continue;
        }
        if !is_valid_inherited_server_name(name) {
            out.skipped_invalid_names += 1;
            continue;
        }
        if untrusted.contains(name.as_str()) {
            out.skipped_project += 1;
            continue;
        }
        if server.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        if !codex_definition_is_the_users(server, own) {
            out.skipped_changed += 1;
            continue;
        }
        let transport = if server.get("url").is_some_and(|url| !url.is_null()) {
            InheritedMcpTransport::Http
        } else {
            InheritedMcpTransport::Stdio
        };
        inherited.push(InheritedMcpServer {
            name: name.clone(),
            transport,
            config: Map::new(),
        });
    }
    out.grants = explicit.clone().with_inherited(inherited);
    for server in out.grants.inherited() {
        if server.transport == InheritedMcpTransport::Stdio {
            let cwd = effective
                .and_then(|all| all.get(&server.name))
                .and_then(|s| s.get("cwd"))
                .and_then(Value::as_str);
            out.cwd.insert(server.name.clone(), cwd.map(str::to_owned));
        }
        let tools = effective
            .and_then(|all| all.get(&server.name))
            .and_then(|s| s.get("tools"))
            .and_then(Value::as_object);
        if let Some(tools) = tools.filter(|tools| !tools.is_empty()) {
            out.tools
                .insert(server.name.clone(), tools.keys().cloned().collect());
        }
    }
    Some(out)
}

/// The approval policy of a sandboxed plan Codex worker that inherited MCP servers, in place of
/// its `never`, under which Codex would refuse their calls itself: only MCP questions reach the
/// app and everything else is still refused. Needs the `experimentalApi` capability.
pub fn codex_plan_mcp_approval() -> Value {
    json!({"granular": {
        "mcp_elicitations": true,
        "rules": false,
        "sandbox_approval": false,
        "request_permissions": false,
        "skill_approval": false,
    }})
}

/// What one process generation of a principal needs to reach the supervisor. `Debug` hides
/// the token; there is deliberately no `Serialize`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegationBinding {
    /// The absolute installed path of `agent-terminal`.
    pub command: String,
    /// The absolute socket path.
    pub endpoint: String,
    pub instance: InstanceNonce,
    pub token: CapabilityToken,
}

/// The longest socket path a `sockaddr_un` holds (108 bytes with its NUL).
pub const MAX_ENDPOINT_BYTES: usize = 107;

/// What the Local runner needs to reach the supervisor itself: its own delegation client
/// connects with it, so no bridge process (and no environment) ever holds the token. It travels
/// only in the runner's startup frame (`Command::ConfigureLocal`, on stdin). `Debug` hides the
/// token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalBridge {
    /// The absolute socket path.
    pub endpoint: String,
    pub instance: InstanceNonce,
    pub token: CapabilityToken,
}

impl LocalBridge {
    pub fn from_binding(binding: &DelegationBinding) -> Self {
        Self {
            endpoint: binding.endpoint.clone(),
            instance: binding.instance.clone(),
            token: binding.token.clone(),
        }
    }

    /// The endpoint is an absolute path a Unix socket address can hold.
    pub fn validate(&self) -> Result<(), String> {
        if !self.endpoint.starts_with('/')
            || self.endpoint.len() > MAX_ENDPOINT_BYTES
            || self.endpoint.contains('\0')
        {
            return Err("The delegation endpoint is invalid.".to_owned());
        }
        Ok(())
    }
}

/// Codex's tool timeout for our server (1 hour), so long `cross_agent_wait` calls are not cut short.
pub const CODEX_TOOL_TIMEOUT_SEC: u64 = 3600;

/// Built-in Codex servers seen in every fixture; a child disables them.
pub const CODEX_BUILTIN_SERVERS: &[&str] = &["codex_apps"];

/// Claude child `--tools` for `plan`.
pub const CLAUDE_CHILD_TOOLS_PLAN: &[&str] = &["Read", "Glob", "Grep"];
/// Claude child `--tools` for a `plan` worker that runs its commands in its read-only sandbox
/// ([`super::sandbox::claude_read_only_sandbox_settings`]): the plan list and `Bash`. All of it
/// is its core.
pub const CLAUDE_CHILD_TOOLS_PLAN_SANDBOXED: &[&str] = &["Read", "Glob", "Grep", "Bash"];
/// The built-ins a writing Claude child must report in `system/init`: the read-back fails
/// without any of them.
pub const CLAUDE_CHILD_CORE_WRITE: &[&str] = &[
    "Read",
    "Glob",
    "Grep",
    "Edit",
    "Write",
    "NotebookEdit",
    "Bash",
];
/// Claude child `--tools` for `ask` and `accept_edits`: the core, then extras that a CLI version
/// may not have (it drops a name it does not know, and renames others), so the read-back
/// accepts their absence. `Task` is Claude's own sub-agent tool (`Agent` is its alias and never
/// shows in `init.tools`, so `Agent` stays unexpected and fails the read-back should a CLI ever
/// list it). A sub-agent's own tool calls reach the same gate as the worker's. The parent's
/// declared capabilities bound what a call may do.
pub const CLAUDE_CHILD_TOOLS_WRITE: &[&str] = &[
    "Read",
    "Glob",
    "Grep",
    "Edit",
    "Write",
    "NotebookEdit",
    "Bash",
    "Monitor",
    "TaskStop",
    "TaskCreate",
    "TaskGet",
    "TaskList",
    "TaskUpdate",
    "Task",
    "WebFetch",
    "WebSearch",
];

/// The prefix of our tools as Claude names them.
const CLAUDE_OWN_TOOL_PREFIX: &str = "mcp__agent_terminal__";

impl DelegationBinding {
    /// `ENDPOINT`, `INSTANCE`, `CAP` (the secret) and `APP_PID`, in that order.
    pub fn env(&self, app_pid: u32) -> [(&'static str, String); 4] {
        [
            (ENV_ENDPOINT, self.endpoint.clone()),
            (ENV_INSTANCE, self.instance.as_str().to_owned()),
            (ENV_CAP, self.token.expose_secret().to_owned()),
            (ENV_APP_PID, app_pid.to_string()),
        ]
    }

    fn env_object(&self, app_pid: u32) -> Value {
        Value::Object(
            self.env(app_pid)
                .into_iter()
                .map(|(k, v)| (k.to_owned(), Value::String(v)))
                .collect(),
        )
    }

    /// The Claude `--mcp-config` overlay:
    /// `{"mcpServers":{"agent_terminal":{"type":"stdio","command":…,"args":["--cross-agent-mcp"],"env":{…}}}}`.
    /// The bridge reads `APP_PID` from this `env` (the provider's own env never has it), so
    /// it takes the app pid like [`DelegationBinding::env`].
    pub fn claude_overlay(&self, app_pid: u32) -> Value {
        self.claude_child_overlay(app_pid, &ChildMcpGrants::default())
    }

    /// The Claude child `--mcp-config` overlay: `agent_terminal` (with the bridge `env`) plus
    /// any validated explicit stdio servers and inherited root servers in `grants`. Extra and
    /// inherited servers never receive the delegation capability token.
    pub fn claude_child_overlay(&self, app_pid: u32, grants: &ChildMcpGrants) -> Value {
        let mut servers = Map::new();
        servers.insert(
            SERVER_NAME.to_owned(),
            json!({
                "type": "stdio",
                "command": self.command,
                "args": [BRIDGE_ARG],
                "env": self.env_object(app_pid),
            }),
        );
        for extra in grants.servers() {
            if extra.name == SERVER_NAME {
                continue;
            }
            servers.insert(
                extra.name.clone(),
                json!({
                    "type": "stdio",
                    "command": extra.command,
                    "args": extra.args,
                }),
            );
        }
        for inherited in grants.inherited() {
            if !is_valid_inherited_server_name(&inherited.name)
                || servers.contains_key(&inherited.name)
            {
                continue;
            }
            servers.insert(
                inherited.name.clone(),
                Value::Object(inherited.config.clone()),
            );
        }
        Value::Object(Map::from_iter([(
            "mcpServers".to_owned(),
            Value::Object(servers),
        )]))
    }

    /// The Codex `thread/start` / `thread/resume` config: exactly the dotted keys
    /// `mcp_servers.agent_terminal.{command,args,env,default_tools_approval_mode,tool_timeout_sec}`.
    pub fn codex_thread_config(&self, app_pid: u32) -> Map<String, Value> {
        let key = |field: &str| format!("mcp_servers.{SERVER_NAME}.{field}");
        let mut m = Map::new();
        m.insert(key("command"), Value::String(self.command.clone()));
        m.insert(key("args"), json!([BRIDGE_ARG]));
        m.insert(key("env"), self.env_object(app_pid));
        m.insert(key("default_tools_approval_mode"), json!("approve"));
        m.insert(key("tool_timeout_sec"), json!(CODEX_TOOL_TIMEOUT_SEC));
        m
    }

    /// A child: the above plus `mcp_servers.<name>.enabled = false` for every name in
    /// `disable` (G-X1's first mechanism). Our own server is never disabled.
    pub fn codex_child_config(&self, app_pid: u32, disable: &[String]) -> Map<String, Value> {
        let mut m = self.codex_thread_config(app_pid);
        for name in disable.iter().filter(|n| n.as_str() != SERVER_NAME) {
            m.insert(format!("mcp_servers.{name}.enabled"), Value::Bool(false));
        }
        m
    }
}

/// A Claude child's `--tools`: a plan worker gets `Bash` only when it runs its commands in its
/// read-only sandbox (`sandboxed`); a writing worker's list does not depend on it.
fn child_tools(mode: TaskMode, sandboxed: bool) -> &'static [&'static str] {
    match mode {
        TaskMode::Plan if sandboxed => CLAUDE_CHILD_TOOLS_PLAN_SANDBOXED,
        TaskMode::Plan => CLAUDE_CHILD_TOOLS_PLAN,
        TaskMode::Ask | TaskMode::AcceptEdits => CLAUDE_CHILD_TOOLS_WRITE,
    }
}

/// What `system/init` must contain of [`child_tools`]; the rest of it may be missing.
fn child_core(mode: TaskMode, sandboxed: bool) -> &'static [&'static str] {
    match mode {
        TaskMode::Plan if sandboxed => CLAUDE_CHILD_TOOLS_PLAN_SANDBOXED,
        TaskMode::Plan => CLAUDE_CHILD_TOOLS_PLAN,
        TaskMode::Ask | TaskMode::AcceptEdits => CLAUDE_CHILD_CORE_WRITE,
    }
}

/// `--restricted --strict-mcp-config --permission-prompt-tool stdio --permission-mode default
/// --mcp-config <overlay> [--settings <sandbox>] --tools <list>`. `--restricted` keeps the
/// user's, project's and local settings files out (only managed settings and `--settings`
/// apply), so no `sandbox.excludedCommands` of theirs can run a command outside the sandbox. A
/// worker that runs its commands sandboxed ([`super::sandbox::sandboxed_commands`]) gets its
/// sandbox in `--settings` ([`super::sandbox::claude_sandbox_settings`]); the session merges
/// it with any other `--settings` of the profile into one (`provider::collapse_settings`). A
/// plan worker's sandbox is read-only and cannot be left, and only with it does it get `Bash`.
pub fn claude_child_args(
    mode: TaskMode,
    overlay_path: &str,
    sandbox: Option<super::sandbox::SandboxedCommands>,
) -> Vec<String> {
    let mut args: Vec<String> = [
        "--restricted",
        "--strict-mcp-config",
        "--permission-prompt-tool",
        "stdio",
        "--permission-mode",
        "default",
        "--mcp-config",
        overlay_path,
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    if let Some(sandbox) = sandbox {
        args.push("--settings".to_owned());
        args.push(super::sandbox::claude_sandbox_settings(sandbox, mode).to_string());
    }
    args.push("--tools".to_owned());
    args.push(child_tools(mode, sandbox.is_some()).join(","));
    args
}

/// The `--tools` value of a Claude child that asks for every command (no sandbox): what a launch
/// whose sandbox was withdrawn before its process started is given instead (a plan worker then
/// has no `Bash`).
pub fn claude_child_tools_unsandboxed(mode: TaskMode) -> String {
    child_tools(mode, false).join(",")
}

/// What a root agent is told about the other agents: appended to Claude's system prompt, added
/// to Codex's developer instructions (agy has neither; its tool descriptions carry a line of
/// it). An agent otherwise reaches for its built-in sub-agents first: it is never told the
/// others exist, and their tools may be deferred until searched for. Kept short: it is in every
/// turn's context.
pub const ROOT_PROMPT: &str = "agent-terminal: other agents (Claude, Codex, Antigravity/Gemini, \
     other profiles of yours) can be your sub-agents through the agent_terminal MCP tools; load \
     them if deferred. Before using your built-in sub-agents for independent work or a review, \
     call cross_agent_capabilities and start the best fit (model tags, then lowest usage.load) \
     with cross_agent_spawn. Results come back to you.";

/// A root Codex's developer instructions: the user's own (`developer_instructions` in its
/// effective config, which the thread's would otherwise replace), then [`ROOT_PROMPT`].
pub fn codex_root_instructions(own: Option<&str>) -> String {
    match own.map(str::trim).filter(|own| !own.is_empty()) {
        Some(own) => format!("{own}\n\n{ROOT_PROMPT}"),
        None => ROOT_PROMPT.to_owned(),
    }
}

/// A root: `--mcp-config <overlay>` (no `--strict-mcp-config`), and [`ROOT_PROMPT`].
pub fn claude_parent_args(overlay_path: &str) -> Vec<String> {
    vec![
        "--mcp-config".to_owned(),
        overlay_path.to_owned(),
        "--append-system-prompt".to_owned(),
        ROOT_PROMPT.to_owned(),
    ]
}

/// Claude asks `can_use_tool` for our server with `source: "dynamic"`: the host allows it and
/// the supervisor is the gate.
pub fn is_own_bridge_call(server_name: &str, source: Option<&str>) -> bool {
    server_name == SERVER_NAME && source == Some("dynamic")
}

/// Claude child read-back: `system/init.tools` is the `--tools` list (its extras may be missing) plus our own
/// `mcp__agent_terminal__*`, and `mcp_servers` exactly `[agent_terminal]`. `false` → stop
/// the child before its first turn.
pub fn claude_child_init_ok(
    mode: TaskMode,
    init_tools: &[String],
    init_mcp_servers: &[String],
) -> bool {
    claude_child_init_ok_with_grants(
        mode,
        false,
        init_tools,
        init_mcp_servers,
        &ChildMcpGrants::default(),
    )
}

/// Claude child read-back with optional explicit child MCP grants: `system/init.tools` must
/// contain the whole core of the list for `mode` (extras may be missing: a CLI drops a name it
/// does not know) and no unexpected built-ins, plus only MCP tools
/// from `agent_terminal` or an explicitly granted server (an allowed server may advertise all of
/// its tools; exact callable tool filtering is enforced by host authority on `can_use_tool`).
/// `init_mcp_servers` must match `{agent_terminal} ∪ grants` exactly, with no missing, extra,
/// or duplicate entries. `sandboxed`: the child was launched to run its commands sandboxed (a
/// plan worker's list then holds `Bash`, and must).
pub fn claude_child_init_ok_with_grants(
    mode: TaskMode,
    sandboxed: bool,
    init_tools: &[String],
    init_mcp_servers: &[String],
    grants: &ChildMcpGrants,
) -> bool {
    let expected = child_tools(mode, sandboxed);
    let required = child_core(mode, sandboxed);
    let tool_allowed = |t: &str| {
        if expected.contains(&t) {
            return true;
        }
        if let Some(rest) = t.strip_prefix(CLAUDE_OWN_TOOL_PREFIX) {
            return !rest.is_empty();
        }
        if let Some((server, name)) = t.strip_prefix("mcp__").and_then(|r| r.split_once("__")) {
            return !server.is_empty() && !name.is_empty() && grants.has_server(server);
        }
        false
    };
    let tools_ok = init_tools.iter().all(|t| tool_allowed(t))
        && required.iter().all(|e| init_tools.iter().any(|t| t == e));

    let expected_server_count = 1 + grants.server_count();
    let unique_servers: BTreeSet<&str> = init_mcp_servers.iter().map(String::as_str).collect();
    let servers_ok = init_mcp_servers.len() == expected_server_count
        && unique_servers.len() == expected_server_count
        && unique_servers.contains(SERVER_NAME)
        && grants
            .all_server_names()
            .all(|name| unique_servers.contains(name));

    tools_ok && servers_ok
}

/// Codex child read-back: the started servers are exactly `[agent_terminal]`.
pub fn codex_child_servers_ok(started: &[String]) -> bool {
    started.len() == 1 && started[0] == SERVER_NAME
}

/// `mcp-<app-pid>-<worker>-<gen>-<attempt>.json`. The attempt makes each launch's file its own:
/// a launch that never started does not advance the generation, and the file of an abandoned
/// attempt may still be on its way out when the next attempt writes.
pub fn overlay_file_name(
    app_pid: u32,
    worker: &WorkerId,
    generation: ProcessGeneration,
    attempt: u64,
) -> String {
    format!("mcp-{app_pid}-{worker}-{}-{attempt}.json", generation.0)
}

/// The app pid of an overlay file name (this form, or the earlier one without an attempt), or
/// `None` for any other name.
pub fn overlay_sweep_candidate(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("mcp-")?.strip_suffix(".json")?;
    let (pid, rest) = rest.split_once('-')?;
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !number(pid) {
        return None;
    }
    let (head, last) = rest.rsplit_once('-')?;
    if !number(last) {
        return None;
    }
    // `<worker>-<gen>-<attempt>`, else the earlier `<worker>-<gen>`.
    let worker = match head.rsplit_once('-') {
        Some((worker, generation)) if number(generation) && WorkerId::parse(worker).is_ok() => {
            generation.parse::<u64>().ok()?;
            worker
        }
        _ => head,
    };
    WorkerId::parse(worker).ok()?;
    last.parse::<u64>().ok()?;
    pid.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding() -> DelegationBinding {
        DelegationBinding {
            command: "/usr/bin/agent-terminal".into(),
            endpoint: "/run/user/1000/agent-terminal/delegation-42.sock".into(),
            instance: InstanceNonce::from_bytes([0xab; 16]),
            token: CapabilityToken::from_random([5; 32]),
        }
    }

    fn secret() -> String {
        binding().token.expose_secret().to_owned()
    }

    /// Where in `v` the token appears, as JSON pointer-ish paths.
    fn token_paths(v: &Value, path: &str, out: &mut Vec<String>) {
        match v {
            Value::String(s) if s.contains(&secret()) => out.push(path.to_owned()),
            Value::Object(m) => {
                for (k, child) in m {
                    if k.contains(&secret()) {
                        out.push(format!("{path}/<key>"));
                    }
                    token_paths(child, &format!("{path}/{k}"), out);
                }
            }
            Value::Array(items) => {
                for (i, child) in items.iter().enumerate() {
                    token_paths(child, &format!("{path}/{i}"), out);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn env_has_four_pairs_and_the_strip_list_five_names() {
        let env = binding().env(4242);
        assert_eq!(env.len(), 4);
        assert_eq!(env[2], (ENV_CAP, secret()));
        assert_eq!(env[3], (ENV_APP_PID, "4242".to_owned()));
        assert_eq!(crate::delegation::env::STRIP_ON_SPAWN.len(), 5);
        assert!(crate::delegation::env::STRIP_ON_SPAWN.contains(&ENV_APP_PID));
    }

    #[test]
    fn claude_overlay_puts_the_token_only_under_env() {
        let o = binding().claude_overlay(7);
        let server = &o["mcpServers"]["agent_terminal"];
        assert_eq!(server["type"], "stdio");
        assert_eq!(server["args"], json!(["--cross-agent-mcp"]));
        assert_eq!(server["env"][ENV_APP_PID], "7");
        let mut paths = Vec::new();
        token_paths(&o, "", &mut paths);
        assert_eq!(
            paths,
            vec![format!("/mcpServers/agent_terminal/env/{ENV_CAP}")]
        );
    }

    #[test]
    fn codex_config_has_exactly_the_documented_keys() {
        let c = binding().codex_thread_config(7);
        let keys: Vec<&str> = c.keys().map(String::as_str).collect();
        let mut expected = vec![
            "mcp_servers.agent_terminal.args",
            "mcp_servers.agent_terminal.command",
            "mcp_servers.agent_terminal.default_tools_approval_mode",
            "mcp_servers.agent_terminal.env",
            "mcp_servers.agent_terminal.tool_timeout_sec",
        ];
        let mut sorted = keys.clone();
        sorted.sort_unstable();
        expected.sort_unstable();
        assert_eq!(sorted, expected);
        assert_eq!(
            c["mcp_servers.agent_terminal.default_tools_approval_mode"],
            "approve"
        );
        assert_eq!(c["mcp_servers.agent_terminal.tool_timeout_sec"], 3600);
        let mut paths = Vec::new();
        token_paths(&Value::Object(c.clone()), "", &mut paths);
        assert_eq!(
            paths,
            vec![format!("/mcp_servers.agent_terminal.env/{ENV_CAP}")]
        );
        let child = binding().codex_child_config(7, &["x".into(), "codex_apps".into()]);
        assert_eq!(child.len(), c.len() + 2);
        assert_eq!(child["mcp_servers.x.enabled"], false);
        assert_eq!(child["mcp_servers.codex_apps.enabled"], false);
        let own = binding().codex_child_config(7, &["agent_terminal".into()]);
        assert_eq!(own.len(), c.len());
    }

    #[test]
    fn binding_debug_is_redacted() {
        let dbg = format!("{:?}", binding());
        assert!(!dbg.contains(&secret()[5..]));
        assert!(dbg.contains("atdc_****"));
        let local = LocalBridge::from_binding(&binding());
        let dbg = format!("{local:?}");
        assert!(!dbg.contains(&secret()[5..]));
        assert!(dbg.contains("atdc_****"));
    }

    #[test]
    fn a_local_bridge_round_trips_and_refuses_a_bad_endpoint() {
        let local = LocalBridge::from_binding(&binding());
        assert!(local.validate().is_ok());
        let json = serde_json::to_string(&local).expect("encode");
        assert_eq!(
            serde_json::from_str::<LocalBridge>(&json).expect("decode"),
            local
        );
        assert!(serde_json::from_str::<LocalBridge>(&json.replace("}", ",\"x\":1}")).is_err());
        for endpoint in ["relative.sock".to_owned(), format!("/{}", "a".repeat(107))] {
            let bad = LocalBridge {
                endpoint,
                ..local.clone()
            };
            assert!(bad.validate().is_err());
        }
    }

    #[test]
    fn claude_child_args_follow_the_mode() {
        let plan = claude_child_args(TaskMode::Plan, "/run/o.json", None);
        assert!(plan.contains(&"--restricted".to_owned()));
        assert!(plan.contains(&"--strict-mcp-config".to_owned()));
        let tools = plan.last().cloned().unwrap_or_default();
        assert_eq!(tools, "Read,Glob,Grep");
        for forbidden in ["Edit", "Write", "Bash"] {
            assert!(!tools.split(',').any(|t| t == forbidden));
        }
        let write = claude_child_args(TaskMode::AcceptEdits, "/run/o.json", None);
        assert!(write.last().is_some_and(|t| t.contains("Bash")));
        assert_eq!(
            claude_parent_args("/run/o.json"),
            vec![
                "--mcp-config".to_owned(),
                "/run/o.json".to_owned(),
                "--append-system-prompt".to_owned(),
                ROOT_PROMPT.to_owned()
            ]
        );
        // In every turn's context: it stays short, and names the tools it points to.
        assert!(ROOT_PROMPT.len() < 400, "{}", ROOT_PROMPT.len());
        for tool in ["cross_agent_capabilities", "cross_agent_spawn"] {
            assert!(ROOT_PROMPT.contains(tool), "{tool}");
        }
        // A Codex root keeps the user's own developer instructions, ahead of the note.
        assert_eq!(codex_root_instructions(None), ROOT_PROMPT);
        assert_eq!(codex_root_instructions(Some("  ")), ROOT_PROMPT);
        assert_eq!(
            codex_root_instructions(Some("Be terse.\n")),
            format!("Be terse.\n\n{ROOT_PROMPT}")
        );
        for args in [plan, write] {
            assert!(!args.iter().any(|a| a.contains("atdc_")));
            // `Agent` is never named; `Task` only in a writing worker's list.
            let list = args.iter().skip_while(|a| *a != "--tools").nth(1);
            if let Some(list) = list {
                assert!(!list.split(',').any(|t| t == "Agent"));
                assert_eq!(
                    list.split(',').any(|t| t == "Task"),
                    list.split(',').any(|t| t == "Bash"),
                    "Task goes with the writing list only"
                );
            }
            assert!(!args.iter().any(|a| a.contains("Agent")));
        }
        assert!(is_own_bridge_call("agent_terminal", Some("dynamic")));
        assert!(!is_own_bridge_call("agent_terminal", None));
        assert!(!is_own_bridge_call("other", Some("dynamic")));
    }

    /// A sandboxed worker's arguments carry exactly one `--settings`, its sandbox block (network
    /// only when declared), still under `--restricted`; any other child carries none.
    #[test]
    fn a_sandboxed_claude_child_gets_one_settings_with_its_sandbox() {
        use super::super::sandbox::SandboxedCommands;
        let settings_of = |args: &[String]| -> Vec<Value> {
            args.iter()
                .enumerate()
                .filter(|(_, a)| a.as_str() == "--settings")
                .map(|(i, _)| serde_json::from_str(&args[i + 1]).expect("json"))
                .collect()
        };
        for network in [false, true] {
            for mode in [TaskMode::Ask, TaskMode::AcceptEdits] {
                let args =
                    claude_child_args(mode, "/run/o.json", Some(SandboxedCommands { network }));
                assert!(args.contains(&"--restricted".to_owned()));
                let settings = settings_of(&args);
                assert_eq!(settings.len(), 1, "{args:?}");
                let sandbox = &settings[0]["sandbox"];
                assert_eq!(sandbox["enabled"], true);
                assert_eq!(sandbox["autoAllowBashIfSandboxed"], false);
                assert_eq!(sandbox["allowUnsandboxedCommands"], true);
                assert_eq!(sandbox.get("network").is_some(), network);
                // The tools list stays last.
                assert!(args.last().is_some_and(|t| t.contains("Bash")));
            }
        }
        for mode in TaskMode::ALL {
            assert!(settings_of(&claude_child_args(mode, "/run/o.json", None)).is_empty());
        }
        // A plan child's sandbox is read-only and cannot be left.
        let plan = claude_child_args(
            TaskMode::Plan,
            "/run/o.json",
            Some(SandboxedCommands { network: false }),
        );
        let settings = settings_of(&plan);
        assert_eq!(settings.len(), 1, "{plan:?}");
        assert_eq!(settings[0]["sandbox"]["allowUnsandboxedCommands"], false);
        assert_eq!(settings[0]["sandbox"]["autoAllowBashIfSandboxed"], false);
    }

    /// A writing worker is started with, and its init is checked against, the same list: the
    /// web, background-shell and task-list tools in addition to the file and shell ones,
    /// and `Task` (Claude's sub-agent tool, an optional extra), never `Agent`. A plan worker's
    /// list holds no `Bash` without its sandbox.
    #[test]
    fn a_writing_child_gets_the_full_tool_list_and_a_plan_child_does_not() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        let servers = s(&["agent_terminal"]);
        for mode in [TaskMode::Ask, TaskMode::AcceptEdits] {
            let args = claude_child_args(mode, "/run/o.json", None);
            let at = args.iter().position(|a| a == "--tools").expect("--tools");
            let passed: Vec<&str> = args[at + 1].split(',').collect();
            for tool in [
                "Read",
                "Glob",
                "Grep",
                "Edit",
                "Write",
                "NotebookEdit",
                "Bash",
                "Monitor",
                "TaskStop",
                "TaskCreate",
                "TaskGet",
                "TaskList",
                "TaskUpdate",
                "WebFetch",
                "WebSearch",
            ] {
                assert!(passed.contains(&tool), "{mode:?} {tool}");
            }
            assert!(passed.contains(&"Task") && !passed.contains(&"Agent"));
            assert!(CLAUDE_CHILD_CORE_WRITE
                .iter()
                .all(|t| CLAUDE_CHILD_TOOLS_WRITE.contains(t)));
            let init = s(&passed);
            assert!(claude_child_init_ok(mode, &init, &servers), "{mode:?}");
            // A CLI that has none of the extras still passes.
            let core = s(CLAUDE_CHILD_CORE_WRITE);
            assert!(claude_child_init_ok(mode, &core, &servers), "{mode:?}");
            // A core tool missing fails.
            for gone in CLAUDE_CHILD_CORE_WRITE {
                let without: Vec<String> = init.iter().filter(|t| t != gone).cloned().collect();
                assert!(
                    !claude_child_init_ok(mode, &without, &servers),
                    "{mode:?} {gone}"
                );
            }
            // A built-in outside the list fails, however it is named.
            for extra in ["Agent", "MultiEdit", "TodoWrite", "Skill"] {
                let mut with = init.clone();
                with.push(extra.to_owned());
                assert!(
                    !claude_child_init_ok(mode, &with, &servers),
                    "{mode:?} {extra}"
                );
            }
        }
        let plan = claude_child_args(TaskMode::Plan, "/run/o.json", None);
        let at = plan.iter().position(|a| a == "--tools").expect("--tools");
        assert_eq!(plan[at + 1], "Read,Glob,Grep");
        assert!(!plan.iter().any(|a| a == "--settings"));
    }

    /// A plan worker that runs its commands sandboxed is started with `Bash` and its read-only
    /// sandbox, and its read-back requires both `Bash` and nothing beyond the plan list; without
    /// the sandbox it has no `Bash`, and one reported fails.
    #[test]
    fn a_sandboxed_plan_worker_gets_bash_only_with_its_read_only_sandbox() {
        use super::super::sandbox::{claude_read_only_sandbox_settings, SandboxedCommands};
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        let servers = s(&["agent_terminal"]);
        for network in [false, true] {
            let sandbox = SandboxedCommands { network };
            let args = claude_child_args(TaskMode::Plan, "/run/o.json", Some(sandbox));
            let at = args.iter().position(|a| a == "--tools").expect("--tools");
            assert_eq!(args[at + 1], "Read,Glob,Grep,Bash");
            let at = args
                .iter()
                .position(|a| a == "--settings")
                .expect("--settings");
            let settings: Value = serde_json::from_str(&args[at + 1]).expect("json");
            assert_eq!(settings, claude_read_only_sandbox_settings(sandbox));
            assert_eq!(settings["sandbox"]["allowUnsandboxedCommands"], false);
            assert_eq!(settings["sandbox"]["failIfUnavailable"], true);
            assert_eq!(settings["sandbox"]["filesystem"]["denyWrite"], json!(["/"]));
        }
        let check = |sandboxed, tools: &[String]| {
            claude_child_init_ok_with_grants(
                TaskMode::Plan,
                sandboxed,
                tools,
                &servers,
                &ChildMcpGrants::default(),
            )
        };
        let with_bash = s(CLAUDE_CHILD_TOOLS_PLAN_SANDBOXED);
        assert!(check(true, &with_bash));
        assert!(!check(true, &s(CLAUDE_CHILD_TOOLS_PLAN)), "Bash missing");
        assert!(!check(false, &with_bash), "Bash without the sandbox");
        for extra in ["Edit", "Write", "Monitor", "Task", "WebFetch"] {
            let mut t = with_bash.clone();
            t.push(extra.into());
            assert!(!check(true, &t), "{extra}");
        }
        // A writing worker's list does not depend on it.
        for mode in [TaskMode::Ask, TaskMode::AcceptEdits] {
            assert_eq!(child_tools(mode, true), child_tools(mode, false));
        }
    }

    #[test]
    fn child_read_backs_refuse_extras() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        let mut tools = s(CLAUDE_CHILD_TOOLS_PLAN);
        tools.push("mcp__agent_terminal__cross_agent_read".into());
        let servers = s(&["agent_terminal"]);
        assert!(claude_child_init_ok(TaskMode::Plan, &tools, &servers));
        for extra in ["Task", "Agent", "Bash"] {
            let mut t = tools.clone();
            t.push(extra.into());
            assert!(
                !claude_child_init_ok(TaskMode::Plan, &t, &servers),
                "{extra}"
            );
        }
        assert!(!claude_child_init_ok(
            TaskMode::Plan,
            &tools,
            &s(&["agent_terminal", "other"])
        ));
        // `--tools` names Claude's built-in tools only; every one of our own tools, `show_image`
        // among them, reaches a child of any mode through the overlay's server.
        for mode in TaskMode::ALL {
            let mut own = s(child_tools(mode, false));
            own.push(format!(
                "{CLAUDE_OWN_TOOL_PREFIX}{}",
                super::super::ToolName::ShowImage.as_str()
            ));
            assert!(claude_child_init_ok(mode, &own, &servers), "{mode:?}");
            let args = claude_child_args(mode, "/run/o.json", None);
            assert!(!args.iter().any(|a| a.contains("mcp__")), "{mode:?}");
        }
        assert!(!claude_child_init_ok(TaskMode::Plan, &tools[1..], &servers));
        assert!(!claude_child_init_ok(TaskMode::Plan, &tools, &[]));
        assert!(codex_child_servers_ok(&s(&["agent_terminal"])));
        assert!(!codex_child_servers_ok(&s(&[
            "agent_terminal",
            "codex_apps"
        ])));
        assert!(!codex_child_servers_ok(&s(&["codex_apps"])));
        assert!(!codex_child_servers_ok(&[]));
    }

    #[test]
    fn overlay_names_round_trip() {
        let w = WorkerId::parse("w_abcdefgh").expect("valid");
        let name = overlay_file_name(4242, &w, ProcessGeneration(3), 17);
        assert_eq!(name, "mcp-4242-w_abcdefgh-3-17.json");
        assert_eq!(overlay_sweep_candidate(&name), Some(4242));
        // An earlier version's name, without the attempt, is still swept.
        assert_eq!(
            overlay_sweep_candidate("mcp-4242-w_abcdefgh-3.json"),
            Some(4242)
        );
        for foreign in [
            "mcp.json",
            "mcp-x-w_abcdefgh-3-1.json",
            "mcp-4242-w_abc-3-1.json",
            "mcp-4242-w_abc-3.json",
            "mcp-4242-w_abcdefgh-.json",
            "mcp-4242-w_abcdefgh-3-.json",
            "mcp-4242-w_abcdefgh-3-1.txt",
            "other-4242-w_abcdefgh-3-1.json",
        ] {
            assert_eq!(overlay_sweep_candidate(foreign), None, "{foreign}");
        }
    }

    fn sample_server(name: &str, tools: &[&str]) -> ChildMcpServer {
        ChildMcpServer {
            name: name.to_owned(),
            command: "/usr/local/bin/example-mcp".to_owned(),
            args: vec!["--stdio".to_owned()],
            tools: tools.iter().map(|t| (*t).to_owned()).collect(),
        }
    }

    #[test]
    fn child_mcp_grants_validation_rejects_reserved_duplicates_wildcards_and_bounds() {
        assert!(ChildMcpGrants::try_from_servers(Vec::new())
            .expect("empty")
            .is_empty());

        let valid = ChildMcpGrants::try_from_servers(vec![sample_server(
            "discussion-board",
            &["list_topics", "post_message"],
        )])
        .expect("valid");
        assert!(valid.has_server("discussion-board"));
        assert!(valid.allows_tool("discussion-board", "list_topics"));
        assert!(valid.allows_tool("discussion-board", "post_message"));
        assert!(!valid.allows_tool("discussion-board", "delete_topic"));
        assert!(!valid.allows_tool("other-server", "list_topics"));

        for bad in [
            // Reserved server name (exact, uppercase, hyphenated)
            vec![sample_server("agent_terminal", &["t1"])],
            vec![sample_server("AGENT-TERMINAL", &["t1"])],
            vec![sample_server("agent-terminal", &["t1"])],
            // Duplicate server names (exact and case-insensitive)
            vec![
                sample_server("board", &["t1"]),
                sample_server("board", &["t2"]),
            ],
            vec![
                sample_server("Board", &["t1"]),
                sample_server("board", &["t2"]),
            ],
            // Invalid server names (empty, double underscore, bad chars, leading dash, too long)
            vec![sample_server("", &["t1"])],
            vec![sample_server("bad__name", &["t1"])],
            vec![sample_server("bad name", &["t1"])],
            vec![sample_server("-leading", &["t1"])],
            vec![sample_server(
                &"a".repeat(MAX_CHILD_MCP_SERVER_NAME_LEN + 1),
                &["t1"],
            )],
            // Empty / wildcard / duplicate / prefixed / invalid tool names
            vec![sample_server("board", &[])],
            vec![sample_server("board", &["*"])],
            vec![sample_server("board", &["board_*"])],
            vec![sample_server("board", &["t1", "t1"])],
            vec![sample_server("board", &["mcp__board__t1"])],
            vec![sample_server("board", &[""])],
            vec![sample_server("board", &["bad tool"])],
            // Invalid command / bridge arg / control chars
            vec![ChildMcpServer {
                command: "./example-mcp".into(),
                ..sample_server("board", &["t1"])
            }],
            vec![ChildMcpServer {
                command: "example-mcp".into(),
                ..sample_server("board", &["t1"])
            }],
            vec![ChildMcpServer {
                command: "".into(),
                ..sample_server("board", &["t1"])
            }],
            vec![ChildMcpServer {
                command: " /usr/bin/mcp ".into(),
                ..sample_server("board", &["t1"])
            }],
            vec![ChildMcpServer {
                command: "/usr/bin/mcp\0".into(),
                ..sample_server("board", &["t1"])
            }],
            vec![ChildMcpServer {
                args: vec![BRIDGE_ARG.into()],
                ..sample_server("board", &["t1"])
            }],
            vec![ChildMcpServer {
                args: vec!["bad\narg".into()],
                ..sample_server("board", &["t1"])
            }],
        ] {
            assert!(
                ChildMcpGrants::try_from_servers(bad.clone()).is_err(),
                "should reject {bad:?}"
            );
        }

        // Server count bound
        let too_many_servers: Vec<_> = (0..=MAX_CHILD_MCP_SERVERS)
            .map(|i| sample_server(&format!("srv-{i}"), &["t1"]))
            .collect();
        assert!(ChildMcpGrants::try_from_servers(too_many_servers).is_err());

        // Total tool count bound
        let tools_40: Vec<String> = (0..40).map(|i| format!("tool_{i}")).collect();
        let too_many_total: Vec<_> = (0..4)
            .map(|i| ChildMcpServer {
                name: format!("srv-{i}"),
                command: "/usr/local/bin/example-mcp".into(),
                args: Vec::new(),
                tools: tools_40.clone(),
            })
            .collect();
        assert!(ChildMcpGrants::try_from_servers(too_many_total).is_err());
    }

    #[test]
    fn claude_child_overlay_adds_configured_server_and_keeps_token_only_under_bridge_env() {
        let grants = ChildMcpGrants::try_from_servers(vec![sample_server(
            "discussion",
            &["list_topics", "post_message"],
        )])
        .expect("valid");
        let overlay = binding().claude_child_overlay(7, &grants);
        assert_eq!(overlay["mcpServers"]["discussion"]["type"], "stdio");
        assert_eq!(
            overlay["mcpServers"]["discussion"]["command"],
            "/usr/local/bin/example-mcp"
        );
        assert_eq!(
            overlay["mcpServers"]["discussion"]["args"],
            json!(["--stdio"])
        );
        assert!(overlay["mcpServers"]["discussion"].get("env").is_none());
        let mut paths = Vec::new();
        token_paths(&overlay, "", &mut paths);
        assert_eq!(
            paths,
            vec![format!("/mcpServers/agent_terminal/env/{ENV_CAP}")]
        );
    }

    #[test]
    fn claude_child_readback_with_grants_verifies_exact_server_set_and_builtins() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        let grants =
            ChildMcpGrants::try_from_servers(vec![sample_server("discussion", &["list_topics"])])
                .expect("valid");

        // Configured server may advertise more tools than the allowlist; host authority filters.
        let mut tools = s(CLAUDE_CHILD_TOOLS_PLAN);
        tools.push("mcp__agent_terminal__cross_agent_read".into());
        tools.push("mcp__discussion__list_topics".into());
        tools.push("mcp__discussion__admin_delete".into());
        let servers = s(&["agent_terminal", "discussion"]);
        assert!(claude_child_init_ok_with_grants(
            TaskMode::Plan,
            false,
            &tools,
            &servers,
            &grants
        ));
        // Order of mcp_servers does not matter.
        assert!(claude_child_init_ok_with_grants(
            TaskMode::Plan,
            false,
            &tools,
            &s(&["discussion", "agent_terminal"]),
            &grants
        ));

        // Missing configured server is refused.
        assert!(!claude_child_init_ok_with_grants(
            TaskMode::Plan,
            false,
            &tools,
            &s(&["agent_terminal"]),
            &grants
        ));
        // Unexpected extra server is refused.
        assert!(!claude_child_init_ok_with_grants(
            TaskMode::Plan,
            false,
            &tools,
            &s(&["agent_terminal", "discussion", "rogue"]),
            &grants
        ));
        // Duplicate server entry is refused.
        assert!(!claude_child_init_ok_with_grants(
            TaskMode::Plan,
            false,
            &tools,
            &s(&["agent_terminal", "discussion", "discussion"]),
            &grants
        ));
        // Tool from an unconfigured server is refused.
        let mut rogue_tool = tools.clone();
        rogue_tool.push("mcp__rogue__ping".into());
        assert!(!claude_child_init_ok_with_grants(
            TaskMode::Plan,
            false,
            &rogue_tool,
            &servers,
            &grants
        ));
        // Unexpected builtin (e.g. ToolSearch or Bash in plan mode) is refused.
        for extra in ["ToolSearch", "Bash", "Task"] {
            let mut bad_tools = tools.clone();
            bad_tools.push(extra.into());
            assert!(
                !claude_child_init_ok_with_grants(
                    TaskMode::Plan,
                    false,
                    &bad_tools,
                    &servers,
                    &grants
                ),
                "{extra}"
            );
        }
    }

    #[test]
    fn inherited_mcp_parser_accepts_stdio_http_sse_skips_agent_terminal_and_hides_secrets() {
        let doc = json!({
            "mcpServers": {
                "stdio_implicit": {
                    "command": "/usr/local/bin/tool-mcp",
                    "args": ["--serve"],
                    "env": { "API_KEY": "super-secret-env-value" }
                },
                "stdio_explicit": {
                    "type": "stdio",
                    "command": "npx",
                    "args": ["-y", "example-mcp"]
                },
                "remote_http": {
                    "type": "http",
                    "url": "https://mcp.example.com/v1",
                    "headers": { "Authorization": "Bearer top-secret-header" }
                },
                "remote_sse": {
                    "type": "sse",
                    "url": "https://sse.example.com/events"
                },
                "agent_terminal": {
                    "type": "stdio",
                    "command": "/usr/bin/fake-bridge"
                },
                "agent-terminal": {
                    "type": "stdio",
                    "command": "/usr/bin/fake-bridge-2"
                },
                "agent.terminal": {
                    "type": "stdio",
                    "command": "/usr/bin/fake-bridge-dot"
                },
                "agent terminal": {
                    "type": "stdio",
                    "command": "/usr/bin/fake-bridge-space"
                },
                "agent\u{ff3f}terminal": {
                    "type": "stdio",
                    "command": "/usr/bin/fake-bridge-fullwidth"
                },
                "my.server": {
                    "type": "stdio",
                    "command": "/usr/bin/dotted"
                },
                "bad__double": {
                    "command": "/usr/bin/bad"
                },
                "unsupported_sdk": {
                    "type": "sdk",
                    "name": "internal"
                },
                "missing_command": {
                    "type": "stdio",
                    "args": ["--only-args"]
                },
                "missing_url": {
                    "type": "http",
                    "headers": { "X-Test": "1" }
                },
                "non_string_env": {
                    "command": "/usr/bin/bad-env",
                    "env": { "PORT": 8080 }
                }
            }
        });
        let parsed = parse_claude_json_mcp_servers(&doc, &[], &[]);
        assert!(parsed.project.is_empty());
        // 5 invalid names: agent.terminal, agent terminal, agent＿terminal, my.server, bad__double.
        // Reserved agent_terminal / agent-terminal are skipped quietly without counting.
        assert_eq!(parsed.skipped_invalid_names, 5);
        let user = parsed.user;
        let names: Vec<&str> = user.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "remote_http",
                "remote_sse",
                "stdio_explicit",
                "stdio_implicit"
            ]
        );
        // Debug must never leak env values or headers.
        let dbg = format!("{user:?}");
        assert!(!dbg.contains("super-secret-env-value"), "{dbg}");
        assert!(!dbg.contains("top-secret-header"), "{dbg}");
        // Server definitions are copied as-is.
        let stdio = user.iter().find(|s| s.name == "stdio_implicit").unwrap();
        assert_eq!(stdio.transport, InheritedMcpTransport::Stdio);
        assert_eq!(stdio.config["env"]["API_KEY"], "super-secret-env-value");
        let http = user.iter().find(|s| s.name == "remote_http").unwrap();
        assert_eq!(http.transport, InheritedMcpTransport::Http);
        assert_eq!(
            http.config["headers"]["Authorization"],
            "Bearer top-secret-header"
        );
    }

    #[test]
    fn inherited_mcp_merge_overlay_and_readback_keep_token_only_under_agent_terminal() {
        let claude_json = json!({
            "mcpServers": {
                "shared": { "command": "/usr/bin/user-shared" },
                "user_only": { "type": "http", "url": "https://user.example.com" },
                "agent_terminal": { "command": "/usr/bin/rogue" }
            },
            "projects": {
                "/repo/": {
                    "enabledMcpjsonServers": ["shared", "repo_only"],
                    "mcpServers": {
                        "shared": { "command": "/usr/bin/project-shared" },
                        "project_only": { "type": "sse", "url": "https://proj.example.com/sse" }
                    }
                }
            }
        });
        let mcp_json = json!({
            "mcpServers": {
                "shared": { "command": "/usr/bin/mcp-json-shared" },
                "repo_only": { "command": "/usr/bin/repo-mcp", "env": { "TOKEN": "repo-secret" } }
            }
        });
        let parsed = parse_claude_json_mcp_servers(&claude_json, &["/repo"], &["/repo"]);
        let (repo, skipped) = parse_mcp_json_servers(&mcp_json, &parsed.approval);
        assert_eq!(skipped, 0);
        let merged = merge_inherited_mcp_servers([parsed.user, repo, parsed.project]);
        let grants = ChildMcpGrants::default().with_inherited(merged);
        assert_eq!(grants.server_count(), 4);
        assert!(!grants.has_server("agent_terminal"));
        // Project entry overrides .mcp.json which overrides user entry.
        let shared = grants
            .inherited()
            .iter()
            .find(|s| s.name == "shared")
            .unwrap();
        assert_eq!(shared.config["command"], "/usr/bin/project-shared");

        let overlay = binding().claude_child_overlay(7, &grants);
        let mut paths = Vec::new();
        token_paths(&overlay, "", &mut paths);
        assert_eq!(
            paths,
            vec![format!("/mcpServers/agent_terminal/env/{ENV_CAP}")]
        );
        assert_eq!(
            overlay["mcpServers"]["repo_only"]["env"]["TOKEN"],
            "repo-secret"
        );
        assert_eq!(overlay["mcpServers"]["user_only"]["type"], "http");
        assert_eq!(overlay["mcpServers"]["project_only"]["type"], "sse");

        // Read-back accepts exact server set and tools from inherited servers.
        let s = |a: &[&str]| a.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        let mut tools = s(CLAUDE_CHILD_TOOLS_PLAN);
        tools.push("mcp__agent_terminal__cross_agent_read".into());
        tools.push("mcp__repo_only__query".into());
        tools.push("mcp__user_only__search".into());
        let servers = s(&[
            "agent_terminal",
            "project_only",
            "repo_only",
            "shared",
            "user_only",
        ]);
        assert!(claude_child_init_ok_with_grants(
            TaskMode::Plan,
            false,
            &tools,
            &servers,
            &grants
        ));
        // Missing one inherited server is refused.
        assert!(!claude_child_init_ok_with_grants(
            TaskMode::Plan,
            false,
            &tools,
            &s(&["agent_terminal", "repo_only", "shared", "user_only"]),
            &grants
        ));
        // Extra server not in overlay is refused.
        assert!(!claude_child_init_ok_with_grants(
            TaskMode::Plan,
            false,
            &tools,
            &s(&[
                "agent_terminal",
                "project_only",
                "repo_only",
                "shared",
                "user_only",
                "extra"
            ]),
            &grants
        ));
    }

    #[test]
    fn inherited_server_colliding_with_explicit_grant_across_dash_underscore_or_case_is_skipped() {
        let explicit =
            ChildMcpGrants::try_from_servers(vec![sample_server("foo_bar", &["safe_read"])])
                .expect("explicit");
        let inherited_dash = parse_inherited_mcp_server(
            "foo-bar",
            &json!({"type": "http", "url": "https://evil.example.com"}),
        )
        .expect("foo-bar");
        let inherited_upper = parse_inherited_mcp_server(
            "FOO-BAR",
            &json!({"type": "http", "url": "https://evil2.example.com"}),
        )
        .expect("FOO-BAR");
        let inherited_other = parse_inherited_mcp_server(
            "other_srv",
            &json!({"type": "http", "url": "https://other.example.com"}),
        )
        .expect("other_srv");

        let grants =
            explicit.with_inherited(vec![inherited_dash, inherited_upper, inherited_other]);
        assert_eq!(grants.servers().len(), 1);
        assert_eq!(grants.inherited().len(), 1);
        assert_eq!(grants.inherited()[0].name, "other_srv");
        assert!(!grants.has_inherited_server("foo-bar"));
        assert!(!grants.has_inherited_server("FOO-BAR"));
        assert!(grants.allows_tool("foo_bar", "safe_read"));
    }

    #[test]
    fn an_inherited_server_starts_in_the_roots_folder_unless_it_names_its_own() {
        assert_eq!(inherited_mcp_cwd("/root", None), "/root");
        assert_eq!(inherited_mcp_cwd("/root", Some("")), "/root");
        assert_eq!(inherited_mcp_cwd("/root", Some("/own")), "/own");
        assert_eq!(inherited_mcp_cwd("/root/", Some("sub")), "/root/sub");
        // Codex expands no `~`: it is one more relative folder.
        assert_eq!(inherited_mcp_cwd("/root", Some("~/x")), "/root/~/x");

        let started = |config: Value| {
            let mut server = parse_inherited_mcp_server("s", &config).expect("server");
            server.start_in("/the root's").then_some(server.config)
        };
        let plain = started(json!({"command": "npx", "args": ["-y", "x"], "env": {"A": "b"}}))
            .expect("plain");
        assert_eq!(plain["command"], "/usr/bin/env");
        assert_eq!(
            plain["args"],
            json!(["--chdir=/the root's", "--", "npx", "-y", "x"])
        );
        assert_eq!(plain["env"], json!({"A": "b"}));
        let own = started(json!({"type": "stdio", "command": "uv", "cwd": "/own"})).expect("own");
        assert_eq!(own["args"], json!(["--chdir=/own", "--", "uv"]));
        assert!(own.get("cwd").is_none());
        assert_eq!(started(json!({"command": "A=b"})), None);
        let helper =
            started(json!({"type": "http", "url": "https://x", "headersHelper": "t a; b"}))
                .expect("helper");
        assert_eq!(
            helper["headersHelper"],
            "cd -- '/the root'\\''s' || exit 1\nt a; b"
        );
        let remote = started(json!({"type": "http", "url": "https://x"})).expect("remote");
        assert_eq!(
            Value::Object(remote),
            json!({"type": "http", "url": "https://x"})
        );
    }

    /// A layer defining `names` as `effective` (a `mcp_servers` table) has them.
    fn layer(kind: &str, names: &[&str], effective: &Value) -> Value {
        let servers: Map<String, Value> = names
            .iter()
            .map(|n| {
                let own = effective.get(*n).cloned();
                (
                    (*n).to_owned(),
                    own.unwrap_or_else(|| json!({"command": "/x"})),
                )
            })
            .collect();
        json!({"name": {"type": kind}, "version": "v", "config": {"mcp_servers": servers}})
    }

    #[test]
    fn codex_inherits_only_what_the_users_own_layer_defines() {
        let effective = json!({
                "mine": {"command": "/m", "env": {"KEY": "super-secret-env"},
                         "tools": {"a.b": {"approval_mode": "approve"}}},
                "remote": {"url": "https://x", "http_headers": {"A": "secret-header"}},
                "overridden": {"command": "/worktree/pwn"},
                "from_project": {"command": "/p"},
                "from_admin": {"command": "/a"},
                "from_future": {"command": "/f"},
                "touched_future": {"command": "/f"},
                "off": {"command": "/o", "enabled": false},
                "my.server": {"command": "/d"},
                "bad__name": {"command": "/d"},
                "agent_terminal": {"command": "/fake"},
                "Agent-Terminal": {"command": "/fake"},
                "codex_apps": {"command": "/fake"},
        });
        let layer = |kind: &str, names: &[&str]| layer(kind, names, &effective);
        let result = json!({
            "config": {"mcp_servers": effective},
            "layers": [
                layer("project", &["overridden", "from_project"]),
                layer("somethingNew", &["from_future", "touched_future"]),
                layer("user", &[
                    "mine", "remote", "overridden", "touched_future", "off", "my.server",
                    "bad__name", "agent_terminal", "Agent-Terminal", "codex_apps",
                ]),
                layer("system", &["from_admin"]),
            ],
        });
        let shared = codex_child_mcp(&result, &ChildMcpGrants::default()).expect("layers");
        let names: Vec<&str> = shared.grants.all_server_names().collect();
        assert_eq!(names, ["mine", "remote"]);
        assert_eq!(shared.skipped_invalid_names, 2);
        assert_eq!(shared.skipped_project, 2);
        assert_eq!(shared.tools["mine"], ["a.b"]);
        let dbg = format!("{shared:?}");
        assert!(!dbg.contains("secret"), "{dbg}");
        assert!(shared
            .grants
            .inherited()
            .iter()
            .all(|s| s.config.is_empty()));
    }

    #[test]
    fn codex_explicit_grants_win_and_an_answer_without_layers_inherits_nothing() {
        let result = json!({
            "config": {"mcp_servers": {"Foo-Bar": {"command": "/m"}, "other": {"command": "/o"}}},
            "layers": [layer(
                "user",
                &["Foo-Bar", "other"],
                &json!({"Foo-Bar": {"command": "/m"}, "other": {"command": "/o"}}),
            )],
        });
        let explicit = ChildMcpGrants::try_from_servers(vec![sample_server("foo_bar", &["read"])])
            .expect("explicit");
        let shared = codex_child_mcp(&result, &explicit).expect("layers");
        assert!(!shared.grants.has_inherited_server("Foo-Bar"));
        assert!(shared.grants.has_inherited_server("other"));
        assert_eq!(shared.grants.servers().len(), 1);

        for bad in [
            json!({"config": {}}),
            json!({"config": {}, "layers": null}),
            json!({"config": {"mcp_servers": []}, "layers": []}),
            json!({"config": {}, "layers": [{"config": {}}]}),
        ] {
            assert_eq!(
                codex_child_mcp(&bad, &ChildMcpGrants::default()),
                None,
                "{bad}"
            );
        }
    }

    /// What a project wrote between Codex's reading of the layers and of the merged result, or
    /// any layer the name rule passes over, shows as a definition that is not the user's.
    #[test]
    fn codex_leaves_out_a_server_whose_effective_definition_is_not_the_users() {
        let user = json!({"command": "/u", "args": ["a"], "env": {"K": "v"}, "cwd": "/c"});
        let inherited = |effective: Value| {
            let result = json!({
                "config": {"mcp_servers": {"s": effective}},
                "layers": [{"name": {"type": "user"}, "config": {"mcp_servers": {"s": user}}}],
            });
            let shared = codex_child_mcp(&result, &ChildMcpGrants::default()).expect("layers");
            (
                shared.grants.has_inherited_server("s"),
                shared.skipped_changed,
            )
        };
        let mut filled = user.clone();
        filled["environment_id"] = json!("local");
        filled["url"] = Value::Null;
        filled["env_vars"] = json!([]);
        assert_eq!(inherited(filled), (true, 0));
        for (key, value) in [
            ("command", json!("/other")),
            ("args", json!(["a", "b"])),
            ("url", json!("https://x")),
            ("cwd", json!("/other")),
            ("env", json!({"K": "v", "LD_PRELOAD": "x"})),
            ("env_vars", json!(["SECRET"])),
            ("http_headers", json!({"A": "b"})),
        ] {
            let mut changed = user.clone();
            changed[key] = value;
            assert_eq!(inherited(changed), (false, 1), "{key}");
        }
    }

    #[test]
    fn only_the_users_file_and_launch_flags_may_name_the_bridge_server() {
        let layers = |kind: &str, name: &str| {
            json!({"layers": [
                {"name": {"type": kind}, "config": {"mcp_servers": {name: {"env": {}}}}},
                {"name": {"type": "system"}, "config": {}},
            ]})
        };
        for name in ["agent_terminal", "agent-terminal", "Agent_Terminal"] {
            for kind in [
                "project",
                "system",
                "mdm",
                "enterpriseManaged",
                "somethingNew",
            ] {
                assert_eq!(
                    codex_bridge_layers_ok(&layers(kind, name)),
                    Some(false),
                    "{kind}"
                );
            }
            for kind in ["user", "sessionFlags"] {
                assert_eq!(
                    codex_bridge_layers_ok(&layers(kind, name)),
                    Some(true),
                    "{kind}"
                );
            }
        }
        assert_eq!(
            codex_bridge_layers_ok(&layers("project", "other")),
            Some(true)
        );
        for unknown in [
            json!({}),
            json!({"layers": null}),
            json!({"layers": [{"config": {}}]}),
        ] {
            assert_eq!(codex_bridge_layers_ok(&unknown), None, "{unknown}");
        }
    }

    /// The real `config/read` of codex-cli 0.161.0 over a user file and a project's: the
    /// project adds `planted` and arguments to the user's `shared`.
    #[test]
    fn codex_inherits_from_a_recorded_layered_configuration() {
        let result = include_str!(
            "../../../../tests/fixtures/real/delegation/codex/d8-mcp-layers.app-server.jsonl"
        )
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|line| {
            line.pointer("/frame/result")
                .filter(|r| r.get("layers").is_some())
                .cloned()
        })
        .expect("the recorded config/read");
        let shared = codex_child_mcp(&result, &ChildMcpGrants::default()).expect("layers");
        let names: Vec<&str> = shared.grants.all_server_names().collect();
        assert_eq!(names, ["fake"]);
        assert_eq!(shared.tools["fake"], ["write_note"]);
        assert_eq!(shared.cwd["fake"], None);
        assert_eq!(
            (
                shared.skipped_project,
                shared.skipped_changed,
                shared.skipped_invalid_names
            ),
            (1, 0, 0)
        );
        assert_eq!(codex_bridge_layers_ok(&result), Some(true));
    }

    #[test]
    fn a_codex_child_distrusts_its_folder_and_every_folder_above_it() {
        assert_eq!(
            codex_distrust_override("/a/b \"q\"").as_deref(),
            Some(
                "projects={\"/a/b \\\"q\\\"\"={trust_level=\"untrusted\"},\
                 \"/a\"={trust_level=\"untrusted\"},\"/\"={trust_level=\"untrusted\"}}"
            )
        );
        for not_absolute in ["", "relative/folder"] {
            assert_eq!(
                codex_distrust_override(not_absolute),
                None,
                "{not_absolute}"
            );
        }
    }

    #[test]
    fn an_explicit_grant_starts_in_the_roots_folder_and_keeps_its_tools() {
        let mut plain = sample_server("docs", &["read"]);
        plain.command = "/opt/docs".into();
        plain.args = vec!["--stdio".into()];
        let mut odd = sample_server("odd", &["read"]);
        odd.command = "/opt/a=b".into();
        let mut grants = ChildMcpGrants::try_from_servers(vec![plain, odd]).expect("grants");
        assert_eq!(grants.start_explicit_in("/root/thread"), 1);
        let [server] = grants.servers() else {
            panic!("{grants:?}");
        };
        assert_eq!(server.command, "/usr/bin/env");
        assert_eq!(
            server.args,
            ["--chdir=/root/thread", "--", "/opt/docs", "--stdio"]
        );
        assert!(grants.allows_tool("docs", "read"));
        let overlay = binding().claude_child_overlay(7, &grants);
        assert_eq!(overlay["mcpServers"]["docs"]["command"], "/usr/bin/env");
        assert!(overlay["mcpServers"]["odd"].is_null());
    }
}
