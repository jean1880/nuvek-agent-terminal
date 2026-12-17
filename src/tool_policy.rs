//! Shared tool classification, path checks, approval-card wording and event masking.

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
    /// Commands, network, MCP, subagents: always ask (or deny in plan mode).
    Exec,
    /// Reads the state of agy's own background work and names no path: allowed in every mode.
    Status,
    /// Not in the table: always ask.
    Unknown,
}

/// The class of a tool by name alone. A tool whose class depends on its arguments
/// (`manage_task`) takes its most restrictive class here; [`classify_call`] reads the arguments.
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

/// An argument name as agy's JSON decoder compares it: without regard to case, where the two
/// non-ASCII letters that fold onto ASCII ones (long s, Kelvin sign) count too.
fn folded(key: &str) -> String {
    key.chars()
        .map(|c| match c {
            '\u{17F}' => 's',
            '\u{212A}' => 'k',
            c => c.to_ascii_lowercase(),
        })
        .collect()
}

/// Every value in `args` whose name is one of `names` in that sense. agy decodes arguments
/// without regard to case and lets the last matching name win, so a call may carry several, and
/// each of them must be judged.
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

/// The one text every argument in `args` named one of `names` (in [`matching_args`]' sense)
/// carries: `None` when there is none, when one is not text or is blank, or when two disagree,
/// since agy would act on whichever came last.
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

/// Whether a `manage_task` call only asks for the state of a task: the arguments are an object
/// with exactly one name that reads as `action`, spelt `Action`, whose value is exactly
/// `status`, and no name but `TaskId` and `tool_name` besides. Anything else is a command.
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

/// The class of one call: [`classify`], except that `manage_task` reading a task's status names
/// no path and changes nothing.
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

/// Every file an edit tool names, from the argument names agy uses (in any case). A payload with
/// several of them is judged on all of them; `None` when any is not text (fails closed).
pub fn edit_targets(args: &Value) -> Option<Vec<&str>> {
    matching_args(args, &TARGET_KEYS)
        .map(Value::as_str)
        .collect()
}

fn has_parent_dir(path: &Path) -> bool {
    path.components().any(|c| c == Component::ParentDir)
}

/// Whether `target` is inside `workspace` with no symlink on the way.
///
/// The target must be absolute and contain no `..` (a link followed by `..` escapes in ways a
/// lexical check cannot see). Starting from the workspace root (itself resolved: the user may
/// open a symlinked project path), every component below it that exists is looked at with
/// `symlink_metadata`, and any symlink, including a dangling leaf, means "not inside". Components
/// that do not exist yet are fine: that is a file about to be created.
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
            // A second hard link may name a file outside the workspace.
            Ok(meta) if meta.is_file() && meta.nlink() > 1 => return false,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
            Err(_) => return false,
        }
    }
    true
}

/// `target` below `base`, as components, trying `base` as given and then resolved (the target
/// may be named by either the user's path or the real one).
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

/// Whether editing `target` (inside `workspace`) can run code outside the agent, so that
/// `AcceptEdits` must still ask. Lexical, on top of [`contained`].
///
/// Sensitive: any path `agent_core::sensitive::names_sensitive` names; and,
/// when the workspace is `home` or an ancestor of it, a top-level dotfile or anything under a
/// top-level dot-directory of `home` (shell rc files, `~/.config` autostart and systemd user
/// units, `~/.ssh`, `~/.gemini/config/hooks.json`, which is this gate's own wiring, `~/.claude`).
/// Paths under `home` that do not start with a dot (`~/projects/x`) are ordinary.
fn sensitive_target(target: &Path, workspace: &Path, home: Option<&Path>) -> bool {
    if relative_to(target, workspace).is_some_and(|rel| names_sensitive(&names(&rel))) {
        return true;
    }
    let Some(home) = home else {
        return false;
    };
    // The workspace is `home` or above it; a project below `home` is not exposed to the dotfiles.
    let root = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_owned());
    let real_home = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_owned());
    if !(home.starts_with(workspace) || real_home.starts_with(&root)) {
        return false;
    }
    relative_to(target, home)
        .and_then(|rel| names(&rel).into_iter().next())
        .is_some_and(|first| first.starts_with('.'))
}

/// Whether `target` (absolute) is one the sensitive list names wherever it is, not only inside a
/// workspace: one `agent_core::sensitive::names_sensitive` names, or a top-level dotfile or
/// dot-directory of `home`. For grants that reach outside the workspace (Codex permission
/// requests), where [`sensitive_target`]'s workspace-relative view would miss them.
pub(crate) fn sensitive_anywhere(target: &Path, home: Option<&Path>) -> bool {
    if names_sensitive(&names(target)) {
        return true;
    }
    home.and_then(|home| relative_to(target, home))
        .and_then(|rel| names(&rel).into_iter().next())
        .is_some_and(|first| first.starts_with('.'))
}

/// Extra argument names the read tools use for the directory or file they look at.
const READ_PATH_KEYS: [&str; 6] = [
    "DirectoryPath",
    "directory_path",
    "SearchPath",
    "search_path",
    "SearchDirectory",
    "Directory",
];

/// Argument names whose value is a list of paths (`codebase_search` takes `TargetDirectories`).
const READ_LIST_KEYS: [&str; 5] = [
    "TargetDirectories",
    "target_directories",
    "SearchPaths",
    "Paths",
    "Directories",
];

/// Every path a read call names, or `None` when any of them is not text we can judge: a present
/// key whose value is not a string (or a list of strings) fails closed.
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

/// Resolves symlinks in the longest existing ancestor of an absolute, `..`-free path.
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

/// `$XDG_RUNTIME_DIR/agent-terminal`; takes the value so tests never read the real environment.
/// Empty and relative values are ignored, as the XDG spec requires.
#[cfg(test)]
pub fn runtime_dir(xdg_runtime_dir: Option<&str>) -> Option<PathBuf> {
    let base = xdg_runtime_dir.filter(|v| Path::new(v).is_absolute())?;
    Some(PathBuf::from(base).join("agent-terminal"))
}

/// An envelope with every secret masked, for the view: the same scrub the store applies before
/// it persists (`scrub_envelope`: every string, `raw` included). The answer path keeps the
/// unmasked call; only what is shown is scrubbed. Masking is idempotent.
///
/// It works on one envelope: streamed text passes [`agent_kit::store::LiveGate`] first, which
/// catches a secret split across chunks.
pub(crate) fn masked_for_view(env: Envelope) -> Envelope {
    agent_kit::store::scrub_envelope(env.clone()).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "could not mask an event");
        // Fail closed: keep the shape and the buttons, drop everything free-form.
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

/// Whether a call naming `target` may be matched by a path rule: [`contained`] in `workspace`
/// (absolute, no `..`, no symlink or extra hard link on the way) and not a [`sensitive_target`].
/// The rule engine's path check; the same one agy's Accept-edits policy uses.
pub(crate) fn path_auto_matchable(target: &Path, workspace: &Path, home: Option<&Path>) -> bool {
    contained(target, workspace) && !sensitive_target(target, workspace, home)
}

/// Whether an edit of `target` (the path as the agent named it) may be matched by a session
/// folder rule for `folder` (canonical). Both the path as named and the file it reaches
/// ([`canonical_target`]) are judged, since the agent acts on the name (a symlinked `.claude`
/// is still agent config) and the write lands on the target:
/// - the named path is absolute with no `..`, and the target is [`contained`] in the folder (absolute, no `..`, no symlink or extra hard
///   link below it), and neither is a [`sensitive_target`] relative to it or
///   [`sensitive_anywhere`] (the folder may sit outside the workspace, so the workspace-relative
///   view alone would miss a `.git` or `~/.config` above it);
/// - no component of the named path that sits inside the folder is a symlink. A link above the
///   folder (an alias of the workspace) is not one.
///
/// The folder grants ordinary files; git, hooks, agent config and instructions still ask.
pub(crate) fn folder_auto_matchable(target: &Path, folder: &Path, home: Option<&Path>) -> bool {
    let real = canonical_target(target);
    let judged =
        |path: &Path| !sensitive_target(path, folder, home) && !sensitive_anywhere(path, home);
    // A component of the named path that sits inside the folder (its parent resolves there) and
    // is a symlink; one that cannot be inspected counts as a link.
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
    // The folder itself must still be where it was: a granted folder replaced by a link would
    // otherwise lend `contained` the link's target as its root.
    target.is_absolute()
        && !has_parent_dir(target)
        && std::fs::canonicalize(folder).is_ok_and(|resolved| resolved == folder)
        && contained(&real, folder)
        && judged(&real)
        && (real == target || (judged(target) && !links_inside()))
}

/// Whether a session read pattern may read `target` unasked: inside `workspace` ([`contained`]:
/// no `..`, no symlink), and neither the path as named nor the file it reaches
/// ([`canonical_target`]: a workspace may itself be a link) is named like a secret
/// ([`agent_kit::git::is_secret_path`]), in a `.git` directory (its config can carry
/// credentials in remote URLs), or a top-level dotfile or dot-directory of `home`. Unlike an
/// edit, reading an agent instruction file or a tool config runs nothing, so
/// [`sensitive_target`]'s list does not apply.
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

/// `path` with symlinks resolved in its longest existing ancestor: how path rules are compared.
pub(crate) fn canonical_target(path: &Path) -> PathBuf {
    resolve(path)
}

/// What an approval card says under its buttons (its `remembers`, shown as is): what "Allow for
/// session" keeps when that is wider than this call (a read's session pattern, only when this
/// call itself is one it covers, as [`crate::always_allow::decide`] judges), and what "Always
/// allow" saves. `None` when there is nothing to say.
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

/// What an approval card says "Always allow" keeps for `action`.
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

    /// A folder rule judges the path as the agent named it and the file it reaches: a symlinked
    /// `.claude` (or a link to a file) inside the folder still asks, while an alias of the
    /// workspace above the folder does not.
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

    /// A read rule judges the file a path reaches too: a workspace that is a link into a home
    /// dot-directory does not make that directory's files readable unasked.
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
        // Plain find is fine.
        assert!(rememberable_command("find . -name x"));
        // send_command_input, subagents, network and unknown tools are no action a rule names.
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
        };
        let edit = |p: &Path| Action::Edit {
            path: p.to_string_lossy().into_owned(),
        };
        let a = Rule::from_action(&edit(&real.join("a.rs")), &ctx).expect("rule a");
        assert!(a.matches(&edit(&real.join("a.rs")), &ctx));
        assert!(!a.matches(&edit(&real.join("b.rs")), &ctx));
        // Relative (no cwd) and `..` paths are never remembered.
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
