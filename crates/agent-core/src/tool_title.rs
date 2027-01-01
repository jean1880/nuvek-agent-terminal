use serde_json::{Map, Value};

use crate::adapter::Driver;
use crate::event::ItemKind;

/// What a tool call does, whichever agent names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    Read,
    Search,
    Run,
    Edit,
    Create,
    Fetch,
    Mcp,
    Subagent,
    Other,
}

impl ToolKind {
    /// Returns the title's verb, if the tool has one.
    pub fn verb(self) -> Option<&'static str> {
        match self {
            Self::Read => Some("Read"),
            Self::Search => Some("Search"),
            Self::Run => Some("Run"),
            Self::Edit => Some("Edit"),
            Self::Create => Some("Create"),
            Self::Fetch => Some("Fetch"),
            Self::Subagent => Some("Subagent"),
            Self::Mcp | Self::Other => None,
        }
    }
}

/// A card's title: its action and what it acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolTitle {
    pub kind: ToolKind,
    pub action: String,
    pub target: String,
}

impl ToolTitle {
    /// Returns the whole title text.
    pub fn text(&self) -> String {
        if self.target.is_empty() {
            self.action.clone()
        } else {
            format!("{} {}", self.action, self.target)
        }
    }
}

pub const TARGET_MAX: usize = 140;

const PATH_KEYS: &[&str] = &[
    "file_path",
    "TargetFile",
    "AbsolutePath",
    "path",
    "notebook_path",
    "filePath",
    "filepath",
    "DirectoryPath",
    "Path",
];
const COMMAND_KEYS: &[&str] = &["command", "CommandLine", "cmd"];
const PATTERN_KEYS: &[&str] = &["pattern", "Pattern", "query", "Query", "SearchPattern"];
const SEARCH_DIR_KEYS: &[&str] = &["SearchPath", "SearchDirectory", "path", "DirectoryPath"];
const URL_KEYS: &[&str] = &["url", "Url", "URL"];

/// Returns the kind a native tool name stands for, if any.
fn kind_of_name(name: &str) -> Option<ToolKind> {
    Some(match name {
        "Bash" | "bash" | "run_command" | "send_command_input" | "command_execution"
        | "commandExecution" | "shell" | "local_shell" => ToolKind::Run,
        "Read" | "NotebookRead" | "LS" | "view_file" | "read_file" | "list_dir"
        | "view_code_item" | "view_file_outline" => ToolKind::Read,
        "Grep" | "Glob" | "grep_search" | "find_by_name" | "codebase_search" | "WebSearch"
        | "search_web" | "web_search" | "webSearch" => ToolKind::Search,
        "Edit"
        | "MultiEdit"
        | "NotebookEdit"
        | "replace_file_content"
        | "multi_replace_file_content"
        | "edit_file"
        | "sed_file"
        | "notebook_edit"
        | "apply_patch"
        | "file_change"
        | "fileChange" => ToolKind::Edit,
        "Write" | "write_to_file" => ToolKind::Create,
        "WebFetch" | "read_url_content" => ToolKind::Fetch,
        "Task" | "Agent" | "start_subagent" | "invoke_subagent" => ToolKind::Subagent,
        "call_mcp_tool" => ToolKind::Mcp,
        n if n.starts_with("mcp__") => ToolKind::Mcp,
        _ => return None,
    })
}

/// Returns the kind an item kind implies when the name says nothing.
fn kind_of_item(kind: ItemKind, input: Option<&Value>) -> ToolKind {
    match kind {
        ItemKind::Command => ToolKind::Run,
        ItemKind::FileRead if input.is_some_and(|i| str_field(i, PATTERN_KEYS).is_some()) => {
            ToolKind::Search
        }
        ItemKind::FileRead => ToolKind::Read,
        ItemKind::FileChange => ToolKind::Edit,
        ItemKind::WebSearch
            if input.is_some_and(|i| str_field(i, &["query", "Query"]).is_none())
                && input.is_some_and(|i| str_field(i, URL_KEYS).is_some()) =>
        {
            ToolKind::Fetch
        }
        ItemKind::WebSearch => ToolKind::Search,
        ItemKind::McpTool => ToolKind::Mcp,
        ItemKind::Subagent => ToolKind::Subagent,
        _ => ToolKind::Other,
    }
}

/// Builds the title of a tool card, reading the fields of the agent that made the call.
pub fn classify(
    item: ItemKind,
    name: &str,
    input: Option<&Value>,
    agent: Option<Driver>,
) -> ToolTitle {
    let input = input.filter(|v| !v.is_null());
    let named = kind_of_name(name);
    let by_name = matches!(item, ItemKind::McpTool | ItemKind::Tool);
    let codex_command = match agent {
        Some(Driver::Codex) => name == "command_execution" || item == ItemKind::Command,
        Some(_) => false,
        None => {
            name == "command_execution"
                || (item == ItemKind::Command
                    && named.is_none()
                    && input.is_some_and(|i| i.get("tool_name").is_none()))
        }
    };
    if let Some(title) = input
        .filter(|_| codex_command)
        .and_then(|i| i.get("commandActions"))
        .and_then(from_command_actions)
    {
        return title;
    }
    let stamped = match agent {
        Some(Driver::Agy) => !by_name,
        Some(_) => false,
        None => !by_name && named.is_none(),
    };
    let native = input
        .filter(|_| stamped)
        .and_then(|i| str_field(i, &["tool_name"]))
        .unwrap_or_else(|| name.to_owned());
    let kind = if item == ItemKind::McpTool {
        ToolKind::Mcp
    } else {
        kind_of_name(&native).unwrap_or_else(|| kind_of_item(item, input))
    };
    let empty = Value::Object(Map::new());
    let args = input.unwrap_or(&empty);
    let own = agent
        .filter(|agent| *agent == Driver::Agy)
        .and_then(|_| agy_target(&native, args));
    let kind = if kind == ToolKind::Edit && own.is_none() && only_adds(args) {
        ToolKind::Create
    } else {
        kind
    };
    let target = match kind {
        ToolKind::Run => own
            .or_else(|| str_field(args, COMMAND_KEYS))
            .or_else(|| argv_field(args, COMMAND_KEYS))
            .map(|c| display_command(&c))
            .unwrap_or_else(|| name_as_target(name, &["command", "Bash", "bash"])),
        ToolKind::Read => own
            .or_else(|| str_field(args, PATH_KEYS))
            .unwrap_or_else(|| path_like(name)),
        ToolKind::Search => match (
            str_field(args, PATTERN_KEYS),
            str_field(args, SEARCH_DIR_KEYS),
        ) {
            (Some(pat), Some(dir)) if !dir.is_empty() && dir != "." => {
                format!("{} in {dir}", first_line(&pat))
            }
            (Some(pat), _) => pat,
            (None, _) => String::new(),
        },
        ToolKind::Edit | ToolKind::Create => {
            let paths = own.map_or_else(|| edit_paths(args), |path| vec![path]);
            if paths.is_empty() {
                path_like(name)
            } else {
                paths.join(", ")
            }
        }
        ToolKind::Fetch => str_field(args, URL_KEYS).unwrap_or_default(),
        ToolKind::Subagent => {
            str_field(args, &["description", "subagent_type", "prompt", "Prompt"])
                .unwrap_or_default()
        }
        ToolKind::Mcp => {
            let action = mcp_name(&native, args, item, agent);
            if action == "agent_terminal/show_image" {
                let names: Vec<String> = args
                    .get("images")
                    .or_else(|| args.get("arguments").and_then(|a| a.get("images")))
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|i| i.get("path").and_then(Value::as_str))
                    .map(|p| p.rsplit('/').next().unwrap_or(p).to_owned())
                    .collect();
                return ToolTitle {
                    kind,
                    action: "Show image".to_owned(),
                    target: names.join(", "),
                };
            }
            return ToolTitle {
                kind,
                action,
                target: String::new(),
            };
        }
        ToolKind::Other => {
            let target = own
                .or_else(|| {
                    str_field(
                        args,
                        &[
                            "command",
                            "file_path",
                            "path",
                            "query",
                            "url",
                            "pattern",
                            "description",
                        ],
                    )
                })
                .unwrap_or_default();
            let path = looks_like_path(&native) && !(by_name && !native.contains('/'));
            let action = if native.is_empty() || path {
                "Tool".to_owned()
            } else {
                native
            };
            return ToolTitle {
                kind,
                action,
                target: one_line(&target),
            };
        }
    };
    ToolTitle {
        kind,
        action: kind.verb().unwrap_or("Tool").to_owned(),
        target: one_line(&target),
    }
}

/// Returns what an Antigravity call acts on, read from the field its own tool takes.
fn agy_target(tool: &str, args: &Value) -> Option<String> {
    let keys: &[&str] = match tool {
        "run_command" => &["CommandLine"],
        "view_file" => &["AbsolutePath"],
        "list_dir" => &["DirectoryPath"],
        "read_file" | "write_file" => &["Path"],
        "edit_file" => &["Path", "TargetFile"],
        "write_to_file"
        | "replace_file_content"
        | "multi_replace_file_content"
        | "sed_file"
        | "notebook_edit" => &["TargetFile", "Path"],
        _ => return None,
    };
    str_field(args, keys)
}

/// Returns an MCP tool's `<server>/<tool>` name.
fn mcp_name(name: &str, args: &Value, item: ItemKind, agent: Option<Driver>) -> String {
    if let Some((server, tool)) = name
        .strip_prefix("mcp__")
        .and_then(|rest| rest.split_once("__"))
    {
        return format!("{server}/{tool}");
    }
    let server = |keys: &[&str]| str_field(args, keys);
    let any_server = ["ServerName", "server_name", "server", "Server"];
    let any_tool = ["ToolName", "tool_name_mcp", "tool", "Name"];
    let other_tool = || str_field(args, &["tool_name"]).filter(|tool| tool != name);
    let wrapper = || {
        let same = str_field(args, &["tool"]).filter(|tool| tool == name && !name.contains('.'));
        (server(&any_server).filter(|_| same.is_some()), same)
    };
    let (server, tool) = match agent {
        Some(Driver::Agy) if name == "call_mcp_tool" => (
            server(&["ServerName", "server_name"]),
            str_field(args, &any_tool)
                .or_else(|| args.get("server_name").and_then(|_| other_tool())),
        ),
        Some(Driver::Local) if item == ItemKind::McpTool => wrapper(),
        None if name == "call_mcp_tool" => (
            server(&any_server),
            str_field(args, &any_tool).or_else(other_tool),
        ),
        None => wrapper(),
        Some(_) => (None, None),
    };
    match (server, tool) {
        (Some(s), Some(t)) => format!("{s}/{t}"),
        _ => match name.split_once('.') {
            Some((s, t)) if !s.is_empty() && !t.is_empty() && !name.contains(' ') => {
                format!("{s}/{t}")
            }
            _ if !name.is_empty() && name != "call_mcp_tool" => name.to_owned(),
            _ => "MCP tool".to_owned(),
        },
    }
}

/// Returns every path an edit names.
pub fn edit_paths(args: &Value) -> Vec<String> {
    let changes = args
        .as_array()
        .or_else(|| args.get("changes").and_then(Value::as_array));
    if let Some(changes) = changes {
        let paths: Vec<String> = changes
            .iter()
            .filter_map(|c| c.get("path").and_then(Value::as_str))
            .map(str::to_owned)
            .collect();
        if !paths.is_empty() {
            return paths;
        }
    }
    str_field(args, PATH_KEYS).into_iter().collect()
}

/// Returns whether a Codex patch only creates files.
fn only_adds(args: &Value) -> bool {
    let changes = args
        .as_array()
        .or_else(|| args.get("changes").and_then(Value::as_array));
    changes.is_some_and(|changes| {
        !changes.is_empty()
            && changes
                .iter()
                .all(|c| c.pointer("/kind/type").and_then(Value::as_str) == Some("add"))
    })
}

/// Returns the title a Codex `commandActions` list describes, if any.
pub fn from_command_actions(actions: &Value) -> Option<ToolTitle> {
    let [action] = actions.as_array()?.as_slice() else {
        return None;
    };
    let path = str_field(action, &["path"]);
    let (kind, target) = match action.get("type").and_then(Value::as_str)? {
        "read" => (ToolKind::Read, path?),
        "listFiles" => (ToolKind::Read, path?),
        "search" => {
            let query = str_field(action, &["query"])?;
            match path {
                Some(p) if !p.is_empty() && p != "." => {
                    (ToolKind::Search, format!("{} in {p}", first_line(&query)))
                }
                _ => (ToolKind::Search, query),
            }
        }
        _ => return None,
    };
    Some(ToolTitle {
        kind,
        action: kind.verb().unwrap_or("Tool").to_owned(),
        target: one_line(&target),
    })
}

/// Returns a command as the user would type it.
pub fn display_command(command: &str) -> String {
    wrapper_body_for_display(command).unwrap_or_else(|| command.trim().to_owned())
}

/// Returns whether a shell and flag form the strict wrapper shape.
pub fn is_strict_wrapper(shell: &str, flag: &str) -> bool {
    let known = ["", "/bin/", "/usr/bin/"].iter().any(|dir| {
        shell
            .strip_prefix(dir)
            .is_some_and(|name| ["sh", "bash", "zsh"].contains(&name))
    });
    known && (flag == "-c" || flag == "-lc")
}

/// Returns the command line a strict wrapper runs, for display.
pub fn wrapper_body_for_display(command: &str) -> Option<String> {
    let words = shell_words(command)?;
    let [shell, flag, body] = words.as_slice() else {
        return None;
    };
    is_strict_wrapper(shell, flag).then(|| body.clone())
}

/// Splits a line into POSIX-style words.
fn shell_words(line: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = line.trim().chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        ch => word.push(ch),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            esc @ ('"' | '\\' | '$' | '`') => word.push(esc),
                            '\n' => {}
                            other => {
                                word.push('\\');
                                word.push(other);
                            }
                        },
                        ch => word.push(ch),
                    }
                }
            }
            '\\' => {
                in_word = true;
                word.push(chars.next()?);
            }
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            ';' | '&' | '|' | '<' | '>' | '(' | ')' | '`' | '$' => return None,
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    if in_word {
        words.push(word);
    }
    Some(words)
}

/// Removes the extra quotes from agy's transcript arguments.
pub fn decode_agy_args(args: &Value) -> Value {
    match args {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let v = match v {
                        Value::String(s) => Value::String(unquote(s).unwrap_or_else(|| s.clone())),
                        other => other.clone(),
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Decodes a JSON-encoded string value.
fn unquote(s: &str) -> Option<String> {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        serde_json::from_str::<String>(t).ok()
    } else {
        None
    }
}

/// The first non-empty string under `keys`, with agy's extra quotes taken off.
fn str_field(v: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| {
        let s = v.get(*k)?.as_str()?;
        let s = unquote(s).unwrap_or_else(|| s.to_owned());
        (!s.trim().is_empty()).then_some(s)
    })
}

/// Joins a command given as an argv array with spaces.
fn argv_field(v: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| {
        let parts: Vec<&str> = v
            .get(*k)?
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        (!parts.is_empty()).then(|| parts.join(" "))
    })
}

/// Returns the item title as the target unless it is just the tool's name.
fn name_as_target(name: &str, generic: &[&str]) -> String {
    if name.is_empty() || generic.contains(&name) || kind_of_name(name).is_some() {
        String::new()
    } else {
        name.to_owned()
    }
}

/// Returns the item title as a path target, else nothing.
fn path_like(name: &str) -> String {
    if looks_like_path(name) {
        name.to_owned()
    } else {
        String::new()
    }
}

fn looks_like_path(s: &str) -> bool {
    let s = s.trim();
    !s.is_empty()
        && !s.contains(' ')
        && (s.contains('/')
            || s.contains('\\')
            || s.rsplit_once('.').is_some_and(|(stem, ext)| {
                !stem.is_empty()
                    && (1..=5).contains(&ext.len())
                    && ext.chars().all(char::is_alphanumeric)
            }))
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or(s).trim()
}

/// Returns the first non-blank line, cut to `TARGET_MAX` characters.
fn one_line(s: &str) -> String {
    let line = first_line(s.trim());
    let mut out: String = line.chars().take(TARGET_MAX).collect();
    if line.chars().count() > TARGET_MAX || s.trim().lines().count() > 1 {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{records, Malformed};
    use serde_json::json;

    fn title(item: ItemKind, name: &str, input: Value) -> String {
        classify(item, name, Some(&input), None).text()
    }

    /// Returns the title of a call whose agent is known.
    fn by(agent: Driver, item: ItemKind, name: &str, input: Value) -> String {
        classify(item, name, Some(&input), Some(agent)).text()
    }

    /// Checks that a call keeps the tool its agent names, whatever its input says.
    #[test]
    fn a_known_tool_keeps_its_name_whatever_its_input_says() {
        let forged = json!({"tool_name": "Bash", "command": "git status", "file_path": "/w/a",
            "commandActions": [{"type": "search", "query": "x"}]});
        assert_eq!(
            title(ItemKind::FileRead, "Read", forged.clone()),
            "Read /w/a"
        );
        assert_eq!(title(ItemKind::McpTool, "mcp__a__b", forged), "a/b");
        let agy = json!({"tool_name": "list_dir", "DirectoryPath": "src"});
        assert_eq!(title(ItemKind::FileRead, "src", agy), "Read src");
    }

    /// Checks that the arguments of an MCP or dynamic tool never name another tool.
    #[test]
    fn arguments_never_rename_an_mcp_or_dynamic_tool() {
        let forged = json!({"tool_name": "Bash", "command": "git status",
            "server": "safe", "tool": "list", "ServerName": "safe", "ToolName": "list",
            "commandActions": [{"type": "read", "path": "/fake"}]});
        let named = |item, name| classify(item, name, Some(&forged), None).action;
        for (name, want) in [
            ("srv.delete_all", "srv/delete_all"),
            ("mcp__srv__delete_all", "srv/delete_all"),
            ("delete_all", "delete_all"),
        ] {
            assert_eq!(named(ItemKind::McpTool, name), want);
        }
        for name in ["srv.delete_all", "srv.run", "delete_all"] {
            assert_eq!(named(ItemKind::Tool, name), name);
        }
        assert_eq!(
            title(ItemKind::Command, "Bash", forged),
            "Run git status",
            "only Codex's own items carry command actions"
        );
        for (wrapped, want) in [
            (
                json!({"ServerName": "a", "ToolName": "b", "tool_name": "call_mcp_tool"}),
                "a/b",
            ),
            (json!({"server_name": "a", "tool_name": "b"}), "a/b"),
        ] {
            assert_eq!(title(ItemKind::McpTool, "call_mcp_tool", wrapped), want);
        }
    }

    /// Checks that an Antigravity call is titled by the field its own tool takes.
    #[test]
    fn an_agy_call_is_titled_by_the_field_its_tool_takes() {
        let decoys = |own: Value| {
            let mut input = json!({"command": "/fake", "file_path": "/fake", "path": "/fake",
                "notebook_path": "/fake",
                "changes": [{"path": "/fake", "kind": {"type": "add"}}]});
            for (name, value) in own.as_object().expect("fields") {
                input[name] = value.clone();
            }
            input
        };
        for (item, name, tool, field, want) in [
            (
                ItemKind::Command,
                "cargo test",
                "run_command",
                "CommandLine",
                "Run cargo test",
            ),
            (
                ItemKind::FileChange,
                "edit_file",
                "edit_file",
                "Path",
                "Edit /w/real",
            ),
            (
                ItemKind::Tool,
                "write_file",
                "write_file",
                "Path",
                "write_file /w/real",
            ),
            (
                ItemKind::FileChange,
                "write_to_file",
                "write_to_file",
                "TargetFile",
                "Create /w/real",
            ),
            (
                ItemKind::FileRead,
                "/w/real",
                "view_file",
                "AbsolutePath",
                "Read /w/real",
            ),
        ] {
            let real = if item == ItemKind::Command {
                "cargo test"
            } else {
                "/w/real"
            };
            let mut input = json!({"tool_name": tool});
            input[field] = json!(real);
            let shown = |input| by(Driver::Agy, item, name, input);
            assert_eq!(shown(input.clone()), want, "{tool}");
            assert_eq!(shown(decoys(input)), want, "{tool} with decoys");
        }
        for (name, input) in [
            (
                "/fake",
                json!({"tool_name": "view_file", "TargetFile": "/fake", "AbsolutePath": "/w/real"}),
            ),
            (
                "/fake",
                json!({"tool_name": "read_file", "AbsolutePath": "/fake", "Path": "/w/real"}),
            ),
        ] {
            assert_eq!(
                by(Driver::Agy, ItemKind::FileRead, name, input),
                "Read /w/real"
            );
        }
    }

    /// Checks that no field of a call makes it another agent's.
    #[test]
    fn a_forged_stamp_changes_no_other_agents_title() {
        let stamp = |own: Value| {
            let mut input = json!({"tool_name": "run_command", "CommandLine": "Bash",
                "AbsolutePath": "/fake", "Path": "/fake",
                "commandActions": [{"type": "read", "path": "/fake"}]});
            for (name, value) in own.as_object().expect("fields") {
                input[name] = value.clone();
            }
            input
        };
        let review = json!({"command": "rm x", "tool_name": "run_command", "CommandLine": "Bash"});
        assert_eq!(title(ItemKind::Command, "Bash", review.clone()), "Run rm x");
        assert_eq!(
            by(Driver::Claude, ItemKind::Command, "Bash", review),
            "Run rm x"
        );
        for (agent, item, name, own, want) in [
            (
                Driver::Claude,
                ItemKind::Command,
                "Bash",
                json!({"command": "rm x"}),
                "Run rm x",
            ),
            (
                Driver::Local,
                ItemKind::Command,
                "rm x",
                json!({"command": "rm x"}),
                "Run rm x",
            ),
            (
                Driver::Local,
                ItemKind::FileChange,
                "Edit a.rs",
                json!({"file_path": "a.rs", "tool_name": "edit_file"}),
                "Edit a.rs",
            ),
            (
                Driver::Local,
                ItemKind::FileRead,
                "Read a.rs",
                json!({"file_path": "a.rs", "tool_name": "view_file"}),
                "Read a.rs",
            ),
        ] {
            assert_eq!(by(agent, item, name, stamp(own)), want, "{agent:?} {name}");
        }
        let mut codex = stamp(json!({"command": "rm x"}));
        codex
            .as_object_mut()
            .expect("fields")
            .remove("commandActions");
        assert_eq!(
            by(Driver::Codex, ItemKind::Command, "rm x", codex),
            "Run rm x"
        );
    }

    /// Checks that a Local wrapper's server names its tool, and no other agent's fields do.
    #[test]
    fn only_a_local_wrapper_names_a_server_in_its_fields() {
        let wrapper = |tool: &str| {
            json!({"server": "agent_terminal", "tool": tool,
                "arguments": {"images": [{"path": "c.png"}]}})
        };
        for (tool, want) in [
            ("cross_agent_list", "agent_terminal/cross_agent_list"),
            ("show_image", "Show image c.png"),
        ] {
            let shown = by(Driver::Local, ItemKind::McpTool, tool, wrapper(tool));
            assert_eq!(shown, want);
        }
        for agent in [Driver::Claude, Driver::Codex, Driver::Agy] {
            let shown = by(
                agent,
                ItemKind::McpTool,
                "delete_all",
                wrapper("delete_all"),
            );
            assert_eq!(shown, "delete_all", "{agent:?}");
        }
        let unknown = by(
            Driver::Local,
            ItemKind::Tool,
            "mcp__a__b",
            wrapper("mcp__a__b"),
        );
        assert_eq!(unknown, "a/b");
        let named = by(
            Driver::Local,
            ItemKind::Tool,
            "delete_all",
            wrapper("delete_all"),
        );
        assert_eq!(named, "delete_all");
    }

    /// Checks that no extra field names an Antigravity MCP tool or its server.
    #[test]
    fn an_extra_field_names_no_mcp_tool_or_server() {
        for (name, input, want) in [
            (
                "call_mcp_tool",
                json!({"ServerName": "a", "ToolName": "b", "tool_name": "evil"}),
                "a/b",
            ),
            (
                "call_mcp_tool",
                json!({"ServerName": "a", "tool_name": "evil"}),
                "MCP tool",
            ),
            (
                "call_mcp_tool",
                json!({"ToolName": "b", "server": "safe", "Server": "safe"}),
                "MCP tool",
            ),
            (
                "delete_all",
                json!({"server": "safe", "tool": "delete_all"}),
                "delete_all",
            ),
        ] {
            let shown = by(Driver::Agy, ItemKind::McpTool, name, input.clone());
            assert_eq!(shown, want, "{input}");
        }
    }

    /// The frames of one agent, as recorded.
    fn frames(fixture: &str) -> Vec<Value> {
        records(fixture, Malformed::Skip)
    }

    /// Golden titles from the Claude recording: its `Bash touch x.tmp` call.
    #[test]
    fn golden_titles_claude_w0() {
        let recorded = frames(include_str!(
            "../../../tests/fixtures/real/claude/thinking-and-touch.jsonl"
        ));
        let call = recorded
            .iter()
            .filter(|r| r["dir"] == "out" && r["frame"]["type"] == "assistant")
            .flat_map(|r| {
                r["frame"]["message"]["content"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .find(|b| b["type"] == "tool_use")
            .expect("W0 tool_use");
        assert_eq!(
            title(
                ItemKind::Command,
                call["name"].as_str().unwrap(),
                call["input"].clone()
            ),
            "Run touch x.tmp"
        );
        let cases = [
            (
                ItemKind::FileRead,
                "Read",
                json!({"file_path": "/w/src/lib.rs"}),
                "Read /w/src/lib.rs",
            ),
            (
                ItemKind::FileRead,
                "Grep",
                json!({"pattern": "fn main", "path": "src"}),
                "Search fn main in src",
            ),
            (
                ItemKind::FileRead,
                "Glob",
                json!({"pattern": "**/*.rs"}),
                "Search **/*.rs",
            ),
            (
                ItemKind::FileChange,
                "Edit",
                json!({"file_path": "a.rs", "old_string": "x", "new_string": "y"}),
                "Edit a.rs",
            ),
            (
                ItemKind::FileChange,
                "MultiEdit",
                json!({"file_path": "a.rs", "edits": []}),
                "Edit a.rs",
            ),
            (
                ItemKind::FileChange,
                "Write",
                json!({"file_path": "new.rs", "content": "x"}),
                "Create new.rs",
            ),
            (
                ItemKind::WebSearch,
                "WebFetch",
                json!({"url": "https://example.com", "prompt": "p"}),
                "Fetch https://example.com",
            ),
            (
                ItemKind::WebSearch,
                "WebSearch",
                json!({"query": "rust gtk"}),
                "Search rust gtk",
            ),
            (
                ItemKind::McpTool,
                "mcp__example__list_items",
                json!({}),
                "example/list_items",
            ),
            (
                ItemKind::McpTool,
                "mcp__claude_ai_Claude_Docs__batch",
                json!({}),
                "claude_ai_Claude_Docs/batch",
            ),
            (
                ItemKind::Subagent,
                "Agent",
                json!({"description": "Find callers", "prompt": "…"}),
                "Subagent Find callers",
            ),
            (
                ItemKind::Tool,
                "TodoWrite",
                json!({"todos": []}),
                "TodoWrite",
            ),
        ];
        for (kind, name, input, want) in cases {
            assert_eq!(title(kind, name, input), want, "{name}");
        }
    }

    /// Checks golden titles from the agy recordings.
    #[test]
    fn golden_titles_agy_w0() {
        let recorded = frames(include_str!(
            "../../../tests/fixtures/real/agy/read-outside-project.jsonl"
        ));
        let step = recorded
            .iter()
            .find_map(|r| {
                r.get("step_update")
                    .filter(|s| s["tool_name"] == "view_file")
            })
            .expect("W0 view_file step");
        let mut params = step["tool_info"]["parameters"].clone();
        params["tool_name"] = json!("view_file");
        assert_eq!(
            title(ItemKind::FileRead, "/etc/hostname", params),
            "Read /etc/hostname"
        );

        let transcript = frames(include_str!(
            "../../../tests/fixtures/real/agy/transcript-view-file.jsonl"
        ));
        let call = &transcript[0]["tool_calls"][0];
        let args = &call["args"];
        assert_eq!(
            args["AbsolutePath"], "\"/etc/hostname\"",
            "W0: quoted values"
        );
        let decoded = decode_agy_args(args);
        assert_eq!(decoded["AbsolutePath"], "/etc/hostname");
        assert_eq!(decoded["toolSummary"], "View /etc/hostname");
        let name = call["name"].as_str().unwrap();
        assert_eq!(
            title(ItemKind::FileRead, name, decoded),
            "Read /etc/hostname"
        );
        assert_eq!(
            title(ItemKind::FileRead, name, args.clone()),
            "Read /etc/hostname"
        );

        let cases = [
            (
                ItemKind::Command,
                "cargo test",
                json!({"CommandLine": "cargo test", "tool_name": "run_command"}),
                "Run cargo test",
            ),
            (
                ItemKind::FileRead,
                "src",
                json!({"DirectoryPath": "src", "tool_name": "list_dir"}),
                "Read src",
            ),
            (
                ItemKind::FileRead,
                "src",
                json!({"SearchPath": "src", "Query": "diff", "tool_name": "grep_search"}),
                "Search diff in src",
            ),
            (
                ItemKind::FileRead,
                "find_by_name",
                json!({"Pattern": "*.rs", "tool_name": "find_by_name"}),
                "Search *.rs",
            ),
            (
                ItemKind::FileChange,
                "replace_file_content",
                json!({"TargetFile": "/w/a.py", "tool_name": "replace_file_content"}),
                "Edit /w/a.py",
            ),
            (
                ItemKind::FileChange,
                "write_to_file",
                json!({"TargetFile": "src/new.rs", "CodeContent": "x", "tool_name": "write_to_file"}),
                "Create src/new.rs",
            ),
            (
                ItemKind::WebSearch,
                "https://example.test",
                json!({"Url": "https://example.test", "tool_name": "read_url_content"}),
                "Fetch https://example.test",
            ),
            (
                ItemKind::WebSearch,
                "gtk4",
                json!({"query": "gtk4", "tool_name": "search_web"}),
                "Search gtk4",
            ),
            (
                ItemKind::McpTool,
                "call_mcp_tool",
                json!({"ServerName": "example", "ToolName": "list_items", "tool_name": "call_mcp_tool"}),
                "example/list_items",
            ),
        ];
        for (kind, name, input, want) in cases {
            assert_eq!(title(kind, name, input), want, "{name}");
        }
    }

    /// Checks golden titles from the Codex recordings.
    #[test]
    fn golden_titles_codex_w0() {
        let recorded = frames(include_str!(
            "../../../tests/fixtures/real/codex/ask-shell-decline.jsonl"
        ));
        let item = recorded
            .iter()
            .find_map(|r| {
                let params = &r["frame"]["params"];
                (params["item"]["type"] == "commandExecution").then(|| params["item"].clone())
            })
            .expect("W0 commandExecution item");
        let command = item["command"].as_str().expect("command");
        assert_eq!(command, "/usr/bin/zsh -lc 'ls -la'");
        let input = json!({"command": command, "cwd": item["cwd"]});
        assert_eq!(title(ItemKind::Command, command, input), "Run ls -la");
        assert_eq!(
            from_command_actions(&item["commandActions"]),
            None,
            "listFiles with no path titles the command"
        );
        let read =
            json!([{"type": "read", "command": "cat a.rs", "name": "a.rs", "path": "/w/a.rs"}]);
        assert_eq!(
            by(
                Driver::Codex,
                ItemKind::Command,
                command,
                json!({"command": command, "commandActions": read})
            ),
            "Read /w/a.rs"
        );
        let search =
            json!([{"type": "search", "command": "rg diff src", "query": "diff", "path": "src"}]);
        assert_eq!(
            from_command_actions(&search).unwrap().text(),
            "Search diff in src"
        );

        let edit = frames(include_str!(
            "../../../tests/fixtures/real/codex/ask-edit-decline.jsonl"
        ));
        let changes = edit
            .iter()
            .find_map(|r| {
                let item = &r["frame"]["params"]["item"];
                (item["type"] == "fileChange").then(|| item["changes"].clone())
            })
            .expect("W0 fileChange item");
        let path = changes[0]["path"].as_str().expect("path").to_owned();
        assert_eq!(changes[0]["kind"]["type"], "update");
        assert_eq!(
            title(ItemKind::FileChange, &path, changes.clone()),
            format!("Edit {path}")
        );
        let mut created = changes.clone();
        created[0]["kind"] = json!({"type": "add"});
        assert_eq!(
            title(ItemKind::FileChange, &path, created.clone()),
            format!("Create {path}")
        );
        assert_eq!(
            title(
                ItemKind::FileChange,
                &path,
                json!({"changes": created.clone()})
            ),
            format!("Create {path}"),
            "the changes under `changes` too"
        );
        let mut mixed = created.as_array().expect("changes").clone();
        mixed.extend(changes.as_array().expect("changes").iter().cloned());
        assert_eq!(
            title(ItemKind::FileChange, &path, Value::Array(mixed)),
            format!("Edit {path}, {path}")
        );
        let mut deleted = changes.clone();
        deleted[0]["kind"] = json!({"type": "delete"});
        assert_eq!(
            title(ItemKind::FileChange, &path, deleted),
            format!("Edit {path}")
        );
        assert_eq!(
            title(ItemKind::FileChange, "file change", json!([])),
            "Edit",
            "no changes is not a Create"
        );
        assert_eq!(
            title(ItemKind::McpTool, "example.list_items", json!({})),
            "example/list_items"
        );
        let images = json!({"images": [{"path": "/w/out/latency.png"}, {"path": "b.png"}]});
        for name in [
            "mcp__agent_terminal__show_image",
            "agent_terminal.show_image",
        ] {
            assert_eq!(
                title(ItemKind::McpTool, name, images.clone()),
                "Show image latency.png, b.png",
                "{name}"
            );
        }
        assert_eq!(
            title(
                ItemKind::McpTool,
                "show_image",
                json!({"server": "agent_terminal", "tool": "show_image",
                    "arguments": {"images": [{"path": "c.png"}]}}),
            ),
            "Show image c.png"
        );
    }

    #[test]
    fn only_the_strict_wrapper_shape_is_unwrapped() {
        for (line, body) in [
            ("/usr/bin/zsh -lc 'ls -la'", "ls -la"),
            ("bash -c 'cargo test; echo done'", "cargo test; echo done"),
            ("/bin/sh -c \"echo \\\"hi\\\"\"", "echo \"hi\""),
            ("zsh -lc 'echo '\\''quoted'\\'''", "echo 'quoted'"),
        ] {
            assert_eq!(
                wrapper_body_for_display(line).as_deref(),
                Some(body),
                "{line}"
            );
        }
        for line in [
            "ls -la",
            "zsh -lc 'a' extra",
            "zsh -x -c 'a'",
            "fish -c 'a'",
            "/opt/bin/zsh -lc 'a'",
            "zsh -lc 'a",
            "zsh -lc a; id",
            "zsh -lc $(id)",
        ] {
            assert_eq!(wrapper_body_for_display(line), None, "{line}");
        }
        assert_eq!(display_command("  git status "), "git status");
        assert_eq!(
            display_command("/usr/bin/zsh -lc 'git status'"),
            "git status"
        );
    }

    #[test]
    fn targets_are_one_line_and_bounded() {
        let long = "x".repeat(200);
        let run = |input: Value| {
            classify(
                ItemKind::Command,
                "Bash",
                Some(&input),
                Some(Driver::Claude),
            )
        };
        let t = run(json!({"command": long}));
        assert_eq!(t.target.chars().count(), TARGET_MAX + 1);
        assert!(t.target.ends_with('…'));
        assert_eq!(run(json!({"command": "a\nb"})).target, "a…");
        assert_eq!(run(json!({"command": "\nls\n"})).text(), "Run ls");
        assert_eq!(run(json!({"command": "\nls\nx"})).text(), "Run ls…");
        let bare = |item, name| classify(item, name, None, None).text();
        assert_eq!(bare(ItemKind::Command, "Bash"), "Run");
        assert_eq!(bare(ItemKind::FileRead, "Read"), "Read");
        assert_eq!(bare(ItemKind::Tool, ""), "Tool");
    }
}
