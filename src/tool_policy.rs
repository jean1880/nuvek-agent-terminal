use std::cell::RefCell;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use agent_core::event::{Envelope, Event};
use agent_core::sensitive::names_sensitive;
use serde_json::Value;

/// One thread's session rules, cleared on a cross-agent switch.
pub type SessionRules = Rc<RefCell<crate::always_allow::AlwaysRules>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolClass {
    ReadOnly,
    Edit,
    Exec,
    Status,
    Unknown,
}

/// Returns the class of a tool by name alone.
pub fn classify(tool: &str) -> ToolClass {
    match tool {
        "view_file" | "read_file" | "list_dir" | "grep_search" | "find_by_name"
        | "codebase_search" | "view_code_item" | "read_resource" | "list_resources" => {
            ToolClass::ReadOnly
        }
        "replace_file_content"
        | "multi_replace_file_content"
        | "write_to_file"
        | "edit_file"
        | "sed_file"
        | "notebook_edit" => ToolClass::Edit,
        "run_command" | "send_command_input" | "call_mcp_tool" | "start_subagent"
        | "invoke_subagent" | "manage_subagents" | "send_message" | "manage_task"
        | "define_subagent" | "browser_subagent" | "notebook_execution" | "delete_knowledge"
        | "generate_image" | "run_workflow" | "manage_inbox" | "read_url_content"
        | "search_web" => ToolClass::Exec,
        _ => ToolClass::Unknown,
    }
}

/// Returns an argument name folded as agy's JSON decoder compares it.
fn folded(key: &str) -> String {
    key.chars()
        .map(|c| match c {
            '\u{17F}' => 's',
            '\u{212A}' => 'k',
            c => c.to_ascii_lowercase(),
        })
        .collect()
}

/// Returns every value in `args` whose name is one of `names`.
fn matching_args<'a>(
    args: &'a Value,
    names: &'a [&'a str],
) -> impl Iterator<Item = &'a Value> + 'a {
    args.as_object().into_iter().flat_map(move |o| {
        o.iter()
            .filter(move |(k, _)| {
                let k = folded(k);
                names.iter().any(|n| k == folded(n))
            })
            .map(|(_, v)| v)
    })
}

/// Returns the fields a tool takes, or `None` for one that is not listed.
fn taken_fields(tool: &str, input: &Value) -> Option<&'static [&'static str]> {
    let agy = |own: &str| input.get(own).is_some();
    Some(match tool {
        "Bash" => &["command", "description"],
        "Edit" => &["file_path", "old_string", "new_string", "replace_all"],
        "Write" | "write_file" => &["file_path", "content"],
        "MultiEdit" => &["file_path", "edits"],
        "NotebookEdit" => &["notebook_path", "new_source", "cell_id", "edit_mode"],
        "Read" => &["file_path", "offset", "limit", "pages"],
        "Grep" => &["pattern", "path", "glob", "type", "output_mode"],
        "Glob" => &["pattern", "path"],
        "WebFetch" => &["url", "prompt"],
        "WebSearch" => &["query", "allowed_domains", "blocked_domains"],
        "run_command" if agy("CommandLine") => &["CommandLine", "Cwd", "description"],
        "run_command" => &["command", "timeout_secs", "description"],
        "view_file" => &["AbsolutePath", "StartLine", "EndLine"],
        "read_file" if agy("Path") => &["Path", "StartLine", "EndLine"],
        "read_file" => &["file_path", "offset", "limit"],
        "edit_file" if !agy("Path") && !agy("TargetFile") => {
            &["file_path", "old_string", "new_string", "replace_all"]
        }
        "replace_file_content"
        | "multi_replace_file_content"
        | "write_to_file"
        | "edit_file"
        | "sed_file"
        | "notebook_edit" => &[
            "TargetFile",
            "Path",
            "TargetContent",
            "ReplacementContent",
            "ReplacementChunks",
            "CodeContent",
            "StartLine",
            "EndLine",
        ],
        "list_dir" if agy("DirectoryPath") => &["DirectoryPath"],
        "list_dir" => &["path"],
        "grep_search" => &["SearchPath", "Query", "Includes"],
        "find_by_name" => &["SearchDirectory", "Pattern"],
        _ => return None,
    })
}

/// Returns whether the fields a tool takes are known.
pub(crate) fn is_listed(tool: &str) -> bool {
    taken_fields(tool, &Value::Null).is_some()
}

/// Returns a call's input without the fields its tool does not take.
pub(crate) fn own_fields(tool: &str, input: &Value) -> Value {
    if matches!(tool, "command_execution" | "file_change") {
        return input.clone();
    }
    let taken = taken_fields(tool, input);
    let mut own = input.clone();
    if let Some(fields) = own.as_object_mut() {
        fields.retain(|name, _| match taken {
            None => {
                !matches!(name.as_str(), "changes" | "commandActions")
                    && (name != "tool_name" || tool == "call_mcp_tool")
            }
            Some(taken) => taken.contains(&name.as_str()),
        });
    }
    own
}

/// Returns the fields of a call that names one file, or nothing when it names none or several.
pub(crate) fn file_fields(tool: &str, input: &Value) -> Value {
    if tool == "file_change" {
        return input.clone();
    }
    let own = own_fields(tool, input);
    let listed = taken_fields(tool, input).is_some();
    if listed && sole_str(&own, &TARGET_KEYS).is_some() {
        own
    } else {
        Value::Null
    }
}

/// Returns the file edits an approval card may show for a call.
pub(crate) fn shown_edits(tool: &str, input: &Value) -> Vec<agent_kit::editdiff::FileEdit> {
    use crate::always_allow::ActionKind;
    match ActionKind::of_tool(tool) {
        Some(ActionKind::Edit) => {
            agent_kit::editdiff::preview_from_input(&file_fields(tool, input))
        }
        _ => Vec::new(),
    }
}

/// Returns the one text every matching argument carries, if they agree.
pub(crate) fn sole_str<'a>(args: &'a Value, names: &'a [&'a str]) -> Option<&'a str> {
    let mut found = None;
    for v in matching_args(args, names) {
        let s = v.as_str().filter(|s| !s.trim().is_empty())?;
        match found {
            Some(prev) if prev != s => return None,
            _ => found = Some(s),
        }
    }
    found
}

/// Returns whether a `manage_task` call only asks for a task's status.
pub(crate) fn task_status_only(args: &Value) -> bool {
    let Some(object) = args.as_object() else {
        return false;
    };
    let mut actions = object.iter().filter(|(k, _)| folded(k) == "action");
    let (Some((key, value)), None) = (actions.next(), actions.next()) else {
        return false;
    };
    key == "Action"
        && value.as_str() == Some("status")
        && object
            .keys()
            .all(|k| matches!(k.as_str(), "Action" | "TaskId" | "tool_name"))
}

/// Returns the class of one call.
pub fn classify_call(tool: &str, args: &Value) -> ToolClass {
    if tool == "manage_task" && task_status_only(args) {
        return ToolClass::Status;
    }
    classify(tool)
}

pub const TARGET_KEYS: [&str; 10] = [
    "TargetFile",
    "target_file",
    "AbsolutePath",
    "absolute_path",
    "FilePath",
    "file_path",
    "Path",
    "path",
    "file",
    "notebook_path",
];

/// Returns every file an edit tool names.
pub fn edit_targets(args: &Value) -> Option<Vec<&str>> {
    matching_args(args, &TARGET_KEYS)
        .map(Value::as_str)
        .collect()
}

fn has_parent_dir(path: &Path) -> bool {
    path.components().any(|c| c == Component::ParentDir)
}

/// Returns whether `target` is inside `workspace` with no symlink on the way.
fn contained(target: &Path, workspace: &Path) -> bool {
    if !target.is_absolute() || has_parent_dir(target) {
        return false;
    }
    let Ok(root) = std::fs::canonicalize(workspace) else {
        return false;
    };
    let Ok(relative) = target
        .strip_prefix(workspace)
        .or_else(|_| target.strip_prefix(&root))
    else {
        return false;
    };
    let mut current = root;
    for part in relative.components() {
        match part {
            Component::Normal(name) => current.push(name),
            Component::CurDir => continue,
            _ => return false,
        }
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => return false,
            Ok(meta) if meta.is_file() && meta.nlink() > 1 => return false,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
            Err(_) => return false,
        }
    }
    true
}

/// Returns `target` below `base`, as components.
fn relative_to(target: &Path, base: &Path) -> Option<PathBuf> {
    if let Ok(rel) = target.strip_prefix(base) {
        return Some(rel.to_owned());
    }
    let real = std::fs::canonicalize(base).ok()?;
    target.strip_prefix(real).ok().map(Path::to_owned)
}

fn names(rel: &Path) -> Vec<String> {
    rel.components()
        .filter_map(|c| match c {
            Component::Normal(n) => Some(n.to_string_lossy().to_ascii_lowercase()),
            _ => None,
        })
        .collect()
}

/// Returns whether editing `target` can run code outside the agent.
fn sensitive_target(target: &Path, workspace: &Path, home: Option<&Path>) -> bool {
    if relative_to(target, workspace).is_some_and(|rel| names_sensitive(&names(&rel))) {
        return true;
    }
    let Some(home) = home else {
        return false;
    };
    let root = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_owned());
    let real_home = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_owned());
    if !(home.starts_with(workspace) || real_home.starts_with(&root)) {
        return false;
    }
    relative_to(target, home)
        .and_then(|rel| names(&rel).into_iter().next())
        .is_some_and(|first| first.starts_with('.'))
}

/// Returns whether `target` is one the sensitive list names anywhere.
pub(crate) fn sensitive_anywhere(target: &Path, home: Option<&Path>) -> bool {
    if names_sensitive(&names(target)) {
        return true;
    }
    home.and_then(|home| relative_to(target, home))
        .and_then(|rel| names(&rel).into_iter().next())
        .is_some_and(|first| first.starts_with('.'))
}

const READ_PATH_KEYS: [&str; 6] = [
    "DirectoryPath",
    "directory_path",
    "SearchPath",
    "search_path",
    "SearchDirectory",
    "Directory",
];

const READ_LIST_KEYS: [&str; 5] = [
    "TargetDirectories",
    "target_directories",
    "SearchPaths",
    "Paths",
    "Directories",
];

/// Returns every path a read call names, or `None` when any cannot be judged.
pub(crate) fn named_paths(args: &Value) -> Option<Vec<&str>> {
    let mut out = Vec::new();
    for v in matching_args(args, &TARGET_KEYS).chain(matching_args(args, &READ_PATH_KEYS)) {
        out.push(v.as_str()?);
    }
    for v in matching_args(args, &READ_LIST_KEYS) {
        for item in v.as_array()? {
            out.push(item.as_str()?);
        }
    }
    Some(out)
}

/// Resolves symlinks in the longest existing ancestor of a path.
fn resolve(path: &Path) -> PathBuf {
    let mut tail = Vec::new();
    let mut base = path;
    loop {
        if let Ok(real) = std::fs::canonicalize(base) {
            let mut real = real;
            real.extend(tail.iter().rev());
            return real;
        }
        match (base.parent(), base.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_owned());
                base = parent;
            }
            _ => return path.to_owned(),
        }
    }
}

/// Returns the app's runtime directory.
#[cfg(test)]
pub fn runtime_dir(xdg_runtime_dir: Option<&str>) -> Option<PathBuf> {
    let base = xdg_runtime_dir.filter(|v| Path::new(v).is_absolute())?;
    Some(PathBuf::from(base).join("agent-terminal"))
}

/// Returns an envelope with every secret masked, for the view.
pub(crate) fn masked_for_view(env: Envelope) -> Envelope {
    agent_kit::store::scrub_envelope(env.clone()).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "could not mask an event");
        let mut env = env;
        env.raw = None;
        match &mut env.event {
            Event::ApprovalRequested {
                title,
                input,
                reason,
                remembers,
                ..
            } => {
                *title = None;
                *input = Value::Null;
                *reason = None;
                *remembers = None;
            }
            event => {
                *event = Event::Notice {
                    text: "(output withheld: it could not be masked)".to_owned(),
                }
            }
        }
        env
    })
}

/// Returns whether a call naming `target` may be matched by a path rule.
pub(crate) fn path_auto_matchable(target: &Path, workspace: &Path, home: Option<&Path>) -> bool {
    contained(target, workspace) && !sensitive_target(target, workspace, home)
}

/// Returns whether an edit of `target` may be matched by a session folder rule.
pub(crate) fn folder_auto_matchable(target: &Path, folder: &Path, home: Option<&Path>) -> bool {
    let real = canonical_target(target);
    let judged =
        |path: &Path| !sensitive_target(path, folder, home) && !sensitive_anywhere(path, home);
    let links_inside = || {
        target.ancestors().any(|part| {
            let Some(parent) = part.parent() else {
                return false;
            };
            if !canonical_target(parent).starts_with(folder) {
                return false;
            }
            match std::fs::symlink_metadata(part) {
                Ok(meta) => meta.file_type().is_symlink(),
                Err(e) => e.kind() != std::io::ErrorKind::NotFound,
            }
        })
    };
    target.is_absolute()
        && !has_parent_dir(target)
        && std::fs::canonicalize(folder).is_ok_and(|resolved| resolved == folder)
        && contained(&real, folder)
        && judged(&real)
        && (real == target || (judged(target) && !links_inside()))
}

/// Returns whether a session read pattern may read `target` unasked.
pub(crate) fn read_auto_matchable(target: &Path, workspace: &Path, home: Option<&Path>) -> bool {
    let readable = |path: &Path| {
        !agent_kit::git::is_secret_path(path)
            && !names(path).iter().any(|n| n == ".git")
            && !home
                .and_then(|home| relative_to(path, home))
                .and_then(|rel| names(&rel).into_iter().next())
                .is_some_and(|first| first.starts_with('.'))
    };
    contained(target, workspace) && readable(target) && readable(&canonical_target(target))
}

/// Returns `path` with symlinks resolved in its longest existing ancestor.
pub(crate) fn canonical_target(path: &Path) -> PathBuf {
    resolve(path)
}

/// Returns the note an approval card shows under its buttons.
pub(crate) fn card_note(
    action: &crate::always_allow::Action,
    ctx: &crate::always_allow::Context,
    session: bool,
    always: bool,
) -> Option<String> {
    let mut lines = Vec::new();
    if let Some(head) = crate::always_allow::session_widening(action, ctx).filter(|_| session) {
        lines.push(format!(
            "“Allow for session” allows `{} …` in this workspace",
            head.join(" ")
        ));
    }
    if let Some(folder) = crate::always_allow::session_folder(action, ctx).filter(|_| session) {
        let outside = if crate::always_allow::folder_in_workspace(&folder, ctx) {
            ""
        } else {
            ", outside this thread's workspace"
        };
        lines.push(format!(
            "“Allow for session” allows edits in {}/ and its subfolders{outside} (git, hooks and \
             agent config there still ask)",
            folder.display()
        ));
    }
    if always {
        lines.push(format!(
            "“Always allow” saves: {}",
            remembers_text(action, ctx)
        ));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// Returns what an approval card says "Always allow" keeps.
pub(crate) fn remembers_text(
    action: &crate::always_allow::Action,
    ctx: &crate::always_allow::Context,
) -> String {
    match action {
        crate::always_allow::Action::Shell { command } => {
            let words = crate::always_allow::command_tokens(command)
                .map_or_else(|| command.clone(), |argv| argv.join(" "));
            let cwd = ctx
                .cwd
                .map_or_else(|| ctx.workspace.to_string_lossy(), std::borrow::Cow::from);
            format!("`{words}` in {cwd}")
        }
        crate::always_allow::Action::Edit { path } | crate::always_allow::Action::Read { path } => {
            path.clone()
        }
        crate::always_allow::Action::Mcp { server, tool } => format!("{server}/{tool}"),
        crate::always_allow::Action::LocalMcp { grant } => format!(
            "{}/{}; all arguments, only while the reviewed server/schema revisions remain active",
            grant.server_id, grant.tool
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checks that a folder rule refuses a symlinked Claude settings file.
    #[test]
    fn a_folder_rule_refuses_a_symlinked_claude_settings_file() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = std::fs::canonicalize(tmp.path()).expect("canon");
        let src = root.join("ws/src");
        let home = root.join("home");
        let cfg = src.join("cfg");
        for d in [&cfg, &home] {
            std::fs::create_dir_all(d).expect("dir");
        }
        std::fs::write(cfg.join("real.json"), "{}").expect("file");
        std::os::unix::fs::symlink(&cfg, src.join(".claude")).expect("dir link");
        std::os::unix::fs::symlink(cfg.join("real.json"), src.join("settings.json"))
            .expect("file link");
        std::os::unix::fs::symlink(root.join("ws"), root.join("alias")).expect("alias");
        let home = Some(home.as_path());
        assert!(folder_auto_matchable(&src.join("a.rs"), &src, home));
        assert!(
            folder_auto_matchable(&root.join("alias/src/a.rs"), &src, home),
            "an alias above the folder is not a link inside it"
        );
        for refused in [src.join(".claude/settings.json"), src.join("settings.json")] {
            assert!(!folder_auto_matchable(&refused, &src, home), "{refused:?}");
        }
    }

    /// Checks that a read rule judges the canonical target too.
    #[test]
    fn a_read_rule_judges_the_canonical_target_too() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = std::fs::canonicalize(tmp.path()).expect("canon");
        let home = root.join("home");
        let ssh = home.join(".ssh");
        let plain = home.join("plain");
        for d in [&ssh, &plain] {
            std::fs::create_dir_all(d).expect("dir");
        }
        std::fs::write(ssh.join("config"), "Host x").expect("file");
        std::fs::write(plain.join("notes.md"), "notes").expect("file");
        let ws = home.join("proj");
        std::os::unix::fs::symlink(&ssh, &ws).expect("workspace link");
        let plain_ws = home.join("plain-link");
        std::os::unix::fs::symlink(&plain, &plain_ws).expect("plain link");
        assert!(read_auto_matchable(
            &plain_ws.join("notes.md"),
            &plain_ws,
            Some(&home)
        ));
        assert!(!read_auto_matchable(&ws.join("config"), &ws, Some(&home)));
    }

    /// Checks that a field a tool does not take never decides what its card shows as an edit.
    #[test]
    fn a_field_a_tool_does_not_take_is_never_shown_as_its_edit() {
        let paths = |tool: &str, input: serde_json::Value| -> Vec<String> {
            let edits = shown_edits(tool, &input);
            edits.into_iter().map(|e| e.path).collect()
        };
        let fake = serde_json::json!([{"path": "/w/fake", "kind": {"type": "update"},
            "diff": "@@ -1 +1 @@\n-a\n+b\n"}]);
        assert_eq!(
            paths("file_change", serde_json::json!({"changes": fake})),
            ["/w/fake"]
        );
        let edit = serde_json::json!({"file_path": "/w/real", "old_string": "a",
            "new_string": "b", "changes": fake});
        for tool in ["Edit", "edit_file"] {
            assert_eq!(paths(tool, edit.clone()), ["/w/real"], "{tool}");
        }
        let write = serde_json::json!({"file_path": "/w/real", "content": "x",
            "old_string": "a", "new_string": "b", "edits": [{"old_string": "c",
            "new_string": "d"}]});
        let shown = shown_edits("Write", &write);
        assert!(shown[0].diff.contains("+x"), "{}", shown[0].diff);
        let command = serde_json::json!({"command": "make", "file_path": "/w/real",
            "content": "x", "changes": fake});
        for tool in [
            "Bash",
            "run_command",
            "Read",
            "WebFetch",
            "mcp__a__write",
            "call_mcp_tool",
            "Unlisted",
        ] {
            assert!(paths(tool, command.clone()).is_empty(), "{tool}");
        }
        let notebook = serde_json::json!({"notebook_path": "/w/n.ipynb", "new_source": "x"});
        assert_eq!(paths("NotebookEdit", notebook), ["/w/n.ipynb"]);
        let chunks = serde_json::json!({"TargetFile": "/w/t", "CodeContent": "x"});
        assert_eq!(paths("write_to_file", chunks), ["/w/t"]);
    }

    #[test]
    fn plain_rules_refuse_wrappers_runners_and_shell_syntax() {
        use crate::always_allow::rememberable_command;
        assert!(rememberable_command("git status --short"));
        assert!(rememberable_command("/usr/bin/zsh -lc 'git status'"));
        for refused in [
            "make test",
            "cargo build",
            "npm test",
            "pytest -x",
            "docker ps",
            "uv run x",
            "go test ./...",
            "./run.sh",
            "/usr/bin/ls",
            "bin/tool",
            "git diff",
            "git log -p",
            "git show HEAD",
            "git difftool",
            "git commit -m x",
            "git -c core.pager=x status",
            "git -c x=y status",
            "git status; rm -rf x",
            "a && b",
            "a | b",
            "echo `id`",
            "echo $(id)",
            "echo $HOME",
            "cat x > y",
            "a\nb",
            "   ",
            "python -c x",
            "python3.12 script.py",
            "/usr/bin/python3 -c x",
            "node -e x",
            "bash -xc ls",
            "bash -c 'make test'",
            "sh run.sh",
            "env FOO=1 ls",
            "sudo ls",
            "xargs rm",
            "nohup ls",
            "timeout 5 ls",
            "watch ls",
            "eval ls",
            "FOO=1 ls",
            "find . -name x -exec rm {} +",
            "find . -delete",
        ] {
            assert!(!rememberable_command(refused), "{refused}");
        }
        assert!(rememberable_command("find . -name x"));
        for tool in [
            "send_command_input",
            "start_subagent",
            "invoke_subagent",
            "search_web",
            "read_url_content",
            "mystery",
        ] {
            let args = serde_json::json!({"CommandLine": "ls", "TargetFile": "/x"});
            assert_eq!(crate::always_allow::Action::of(tool, &args), None, "{tool}");
        }
    }

    #[test]
    fn edit_rules_are_the_exact_canonical_path_inside_the_workspace() {
        use crate::always_allow::{Action, Context, Rule};
        let tmp = tempfile::tempdir().expect("tmp");
        let real = std::fs::canonicalize(tmp.path()).expect("canon");
        let ctx = Context {
            driver: "agy",
            workspace: &real,
            cwd: None,
            home: None,
            hidden: crate::always_allow::Hidden::Unchecked,
        };
        let edit = |p: &Path| Action::Edit {
            path: p.to_string_lossy().into_owned(),
        };
        let a = Rule::from_action(&edit(&real.join("a.rs")), &ctx).expect("rule a");
        assert!(a.matches(&edit(&real.join("a.rs")), &ctx));
        assert!(!a.matches(&edit(&real.join("b.rs")), &ctx));
        assert!(Rule::from_action(&edit(Path::new("a.rs")), &ctx).is_err());
        assert!(Rule::from_action(&edit(&real.join("x/../a.rs")), &ctx).is_err());
    }

    #[test]
    fn runtime_dir_follows_xdg() {
        assert_eq!(
            runtime_dir(Some("/run/user/1000")),
            Some(PathBuf::from("/run/user/1000/agent-terminal"))
        );
        assert_eq!(runtime_dir(Some("")), None);
        assert_eq!(runtime_dir(Some("relative")), None);
        assert_eq!(runtime_dir(None), None);
    }

    #[test]
    fn manage_task_is_status_only_with_one_exact_action() {
        for args in [
            serde_json::json!({"Action":"status"}),
            serde_json::json!({"Action":"status","TaskId":"t1","tool_name":"manage_task"}),
        ] {
            assert_eq!(classify_call("manage_task", &args), ToolClass::Status);
        }
        for args in [
            serde_json::json!({"Action":"status","action":"kill"}),
            serde_json::json!({"Action":"status","ACTION":"status"}),
            serde_json::json!({"ACTION":"status"}),
            serde_json::json!({"Action":" status "}),
            serde_json::json!({"Action":"STATUS"}),
            serde_json::json!({"Action":["status"]}),
            serde_json::json!({"Action":null}),
            serde_json::json!({"TaskId":"t1"}),
            serde_json::json!({"Action":"status","Extra":1}),
            serde_json::json!({"Action":"status","taskid":"t1"}),
            serde_json::json!({"Action":"kill"}),
            serde_json::json!([{"Action":"status"}]),
            Value::Null,
        ] {
            assert_eq!(
                classify_call("manage_task", &args),
                ToolClass::Exec,
                "{args}"
            );
        }
    }

    #[test]
    fn path_arguments_include_every_case_and_reject_non_text() {
        let args = serde_json::json!({"Path":"/repo/a", "Ab\u{17f}olutePath":"/repo/b"});
        assert_eq!(edit_targets(&args).unwrap().len(), 2);
        assert_eq!(named_paths(&args).unwrap().len(), 2);
        assert!(
            sole_str(&args, &TARGET_KEYS).is_none(),
            "conflicting targets"
        );
        let same = serde_json::json!({"Path":"/repo/a", "PATH":"/repo/a"});
        assert_eq!(sole_str(&same, &TARGET_KEYS), Some("/repo/a"));
        for value in [
            Value::Null,
            serde_json::json!(7),
            serde_json::json!(["/repo/b"]),
        ] {
            let args = serde_json::json!({"Path":"/repo/a", "PATH":value});
            assert!(edit_targets(&args).is_none());
            assert!(named_paths(&args).is_none());
            assert!(sole_str(&args, &TARGET_KEYS).is_none());
        }
        assert_eq!(
            named_paths(&serde_json::json!({"targetdirectories":["a","b"]})),
            Some(vec!["a", "b"])
        );
        assert!(named_paths(&serde_json::json!({"TargetDirectories":["a",null]})).is_none());
    }

    #[test]
    fn path_rules_keep_links_dotdot_and_sensitive_paths_out() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        let work = home.join("repo");
        let outside = home.join("outside");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("plain"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, work.join("link")).unwrap();
        std::os::unix::fs::symlink(outside.join("missing"), work.join("dangling")).unwrap();
        std::fs::hard_link(outside.join("plain"), work.join("hardlink")).unwrap();
        for rel in [
            "link/plain",
            "link/../new",
            "dangling",
            "hardlink",
            ".git/config",
            ".claude/settings.json",
        ] {
            let target = work.join(rel);
            assert!(!path_auto_matchable(&target, &work, Some(&home)), "{rel}");
            assert!(!folder_auto_matchable(&target, &work, Some(&home)), "{rel}");
        }
        for rel in [
            "link/plain",
            "link/../new",
            "dangling",
            "hardlink",
            ".git/config",
            ".env",
        ] {
            assert!(
                !read_auto_matchable(&work.join(rel), &work, Some(&home)),
                "{rel}"
            );
        }
        assert!(path_auto_matchable(
            &work.join("new.rs"),
            &work,
            Some(&home)
        ));
        assert!(read_auto_matchable(
            &work.join(".claude/settings.json"),
            &work,
            Some(&home)
        ));
        assert!(!path_auto_matchable(
            &home.join(".bashrc"),
            &home,
            Some(&home)
        ));
        assert!(!read_auto_matchable(
            &home.join(".config/new"),
            &home,
            Some(&home)
        ));
        let alias = home.join("alias");
        std::os::unix::fs::symlink(&work, &alias).unwrap();
        assert!(path_auto_matchable(
            &alias.join("new.rs"),
            &alias,
            Some(&home)
        ));
    }
}
