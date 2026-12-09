//! Worker commands run in the agent's own sandbox, without asking.
//!
//! A delegated Claude or Codex worker with a worktree of its own (a lease), in a writing task
//! mode and allowed to run commands, has its commands run inside its agent's own sandbox: writes
//! limited to the worktree, network only when its parent declared `network`. Codex then asks
//! (an ordinary approval) only to leave the sandbox; Claude asks for every command and the app
//! answers one that stays in the sandbox (no `dangerouslyDisableSandbox`) itself. Decided once,
//! when the worker is spawned, and fixed for its process generations: the launch and the gate
//! read the same [`SandboxedCommands`].

use serde_json::{json, Value};

use super::authority::{Capability, TaskMode};
use crate::adapter::Driver;

/// An eligible worker's sandbox: whether it has network access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxedCommands {
    /// The parent declared `network` for this worker.
    pub network: bool,
}

/// Whether a worker runs its commands sandboxed without asking: the setting is on, the agent is
/// Claude or Codex, it has a worktree of its own (`lease`), its task mode writes, it may run
/// commands (nothing declared, or `exec` declared), and its profile's arguments (`profile_args`,
/// what its process is started with; `None` when they cannot be known) widen neither the sandbox
/// nor what it may write ([`profile_blocks_sandbox`]). A Codex worker must also be allowed to
/// edit (nothing declared, or `edit` declared): its sandbox lets it write the worktree without
/// asking, which an exec-only limit forbids; a Claude worker's edits still go through the gate.
/// `None`: every command asks, as before. Network only when the parent declared it.
pub fn sandboxed_commands(
    setting: bool,
    driver: Driver,
    mode: TaskMode,
    lease: bool,
    capabilities: Option<&[Capability]>,
    profile_args: Option<&[String]>,
) -> Option<SandboxedCommands> {
    let declared = |cap| capabilities.is_none_or(|c: &[Capability]| c.contains(&cap));
    let edit = driver != Driver::Codex || declared(Capability::Edit);
    let args_keep = profile_args.is_some_and(|args| profile_blocks_sandbox(driver, args).is_none());
    (setting
        && matches!(driver, Driver::Claude | Driver::Codex)
        && lease
        && mode.writes()
        && declared(Capability::Exec)
        && edit
        && args_keep)
        .then(|| SandboxedCommands {
            network: capabilities.is_some_and(|c| c.contains(&Capability::Network)),
        })
}

/// Why a worker's profile arguments rule its commands out of running sandboxed without asking,
/// or `None` when they do not.
///
/// Claude: a `--settings` that is not an inline JSON object (a file) cannot be merged with the
/// worker's own sandbox block, which would then be lost; `--add-dir`, or a settings object whose
/// `permissions.additionalDirectories` names a folder, widens where its sandbox may write past the
/// worktree. So does an allow rule for a writing tool (`Edit`, `Write`, `MultiEdit`,
/// `NotebookEdit`), in the settings' `permissions.allow` or in `--allowedTools`/`--allowed-tools`:
/// Claude adds the paths of `Edit` allow rules to what its sandbox may write, and a rule with no
/// path is not documented either way, so any such rule counts. So does any `Bash` allow rule:
/// one that matches approves the command's unsandboxed retry without asking. Such a profile's
/// rules are the user's own and are left as they are; its worker asks as before. A `WebFetch`
/// rule with a
/// specifier (`WebFetch(domain:…)`) is merged into the sandbox's network allowlist, so it counts
/// too. (A profile's own `sandbox` block is replaced whole by the worker's when merged, so none of
/// it survives.)
/// Codex: `--add-dir` or any `sandbox_workspace_write` override (`writable_roots`) widens its
/// writable roots the same way.
pub fn profile_blocks_sandbox(driver: Driver, args: &[String]) -> Option<&'static str> {
    let add_dir = args
        .iter()
        .any(|a| a == "--add-dir" || a.starts_with("--add-dir="));
    match driver {
        Driver::Claude => {
            if add_dir {
                return Some("the profile adds a folder (--add-dir)");
            }
            let Ok(settings) = crate::provider::settings_flags(args) else {
                return Some("the profile's --settings has no value");
            };
            for (_, _, value) in settings {
                let Some(object) = serde_json::from_str::<Value>(&value)
                    .ok()
                    .filter(Value::is_object)
                else {
                    return Some("the profile's --settings is not inline JSON");
                };
                let extra = object.pointer("/permissions/additionalDirectories");
                if extra.is_some_and(|d| d.as_array().is_none_or(|d| !d.is_empty())) {
                    return Some("the profile's settings add folders (additionalDirectories)");
                }
                match object.pointer("/permissions/allow") {
                    None => {}
                    Some(Value::Array(rules)) => {
                        if rules
                            .iter()
                            .any(|r| r.as_str().is_none_or(rule_widens_sandbox))
                        {
                            return Some(
                                "the profile's settings allow a rule that widens the sandbox",
                            );
                        }
                    }
                    Some(_) => return Some("the profile's permissions.allow is not a list"),
                }
            }
            if allowed_tools(args).iter().any(|r| rule_widens_sandbox(r)) {
                return Some("the profile's --allowedTools allows a rule that widens the sandbox");
            }
            None
        }
        Driver::Codex => {
            if add_dir {
                return Some("the profile adds a folder (--add-dir)");
            }
            args.iter()
                .any(|a| a.contains("sandbox_workspace_write") || a.contains("writable_roots"))
                .then_some("the profile changes the sandbox's writable folders")
        }
        Driver::Agy | Driver::Local => None,
    }
}

/// The tool names Claude reads as writing files: their allow rules may feed its sandbox's
/// writable paths.
const CLAUDE_WRITE_TOOLS: [&str; 4] = ["Edit", "Write", "MultiEdit", "NotebookEdit"];

/// Whether one Claude permission rule (`Tool` or `Tool(specifier)`) widens the command sandbox:
/// any rule for a writing tool, with or without a path; any `Bash` rule, bare or not, since a
/// matching native allow rule approves a command's unsandboxed retry
/// (`dangerouslyDisableSandbox`) without asking, so it would run unconfined with no card; or a
/// `WebFetch` rule with a specifier.
fn rule_widens_sandbox(rule: &str) -> bool {
    let rule = rule.trim();
    let (tool, specified) = match rule.find('(') {
        Some(at) => (rule[..at].trim(), true),
        None => (rule, false),
    };
    CLAUDE_WRITE_TOOLS.contains(&tool) || tool == "Bash" || (tool == "WebFetch" && specified)
}

/// Every rule a command line's `--allowedTools`/`--allowed-tools` names, in both the `=` and
/// separate forms: a separate flag takes every following argument up to the next option, and a
/// value is a comma- or space-separated list. (A specifier holding a space or comma is split
/// too; only a piece that starts with a tool name can count, so that errs toward asking.)
fn allowed_tools(args: &[String]) -> Vec<&str> {
    let mut values: Vec<&str> = Vec::new();
    let mut taking = false;
    for arg in args {
        if let Some(value) = ["--allowedTools=", "--allowed-tools="]
            .iter()
            .find_map(|flag| arg.strip_prefix(flag))
        {
            values.push(value);
            taking = false;
        } else if arg == "--allowedTools" || arg == "--allowed-tools" {
            taking = true;
        } else if taking && !arg.starts_with('-') {
            values.push(arg);
        } else {
            taking = false;
        }
    }
    values
        .into_iter()
        .flat_map(|v| v.split(|c: char| c == ',' || c.is_whitespace()))
        .filter(|r| !r.is_empty())
        .collect()
}

/// The `--settings` object an eligible Claude child is started with: its command sandbox on,
/// every sandboxed command still through the permission flow (`autoAllowBashIfSandboxed`
/// false, so the app's gate sees each one), and a command that asks to leave the sandbox
/// (`dangerouslyDisableSandbox`) put to the permission flow too rather than refused outright.
/// Network only when declared.
pub fn claude_sandbox_settings(sandbox: SandboxedCommands) -> Value {
    let mut block = json!({
        "enabled": true,
        "autoAllowBashIfSandboxed": false,
        "allowUnsandboxedCommands": true,
    });
    if sandbox.network {
        block["network"] = json!({"allowedDomains": ["*"]});
    }
    json!({ "sandbox": block })
}

/// The name of the Bash input field with which Claude asks to run a command outside its
/// sandbox.
pub const CLAUDE_UNSANDBOXED_FIELD: &str = "dangerouslyDisableSandbox";

/// Whether a Claude `Bash` input stays in the sandbox: the escape field absent or exactly
/// `false`. Any other value (`true`, a string, a number) counts as leaving it.
pub fn claude_bash_stays_sandboxed(input: &Value) -> bool {
    match input.get(CLAUDE_UNSANDBOXED_FIELD) {
        None | Some(Value::Bool(false)) => true,
        Some(_) => false,
    }
}

/// Whether a command's output says Claude's sandbox could not start on this system (seen on
/// a kernel that refuses nested user namespaces to unprivileged processes): such a command
/// failed closed, and every later one will too. Either the seccomp helper's own words, or a
/// line in which bubblewrap itself (`bwrap:` at its start) reports that it was refused while
/// setting up (`Permission denied`, `Operation not permitted`, `setting up uid map`).
pub fn sandbox_failed(output: &str) -> bool {
    output.contains("apply-seccomp")
        || output.contains("nested userns")
        || output.lines().any(|line| {
            line.trim_start().starts_with("bwrap:")
                && (line.contains("Permission denied")
                    || line.contains("Operation not permitted")
                    || line.contains("setting up uid map"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eligibility_needs_every_condition() {
        let ok = |setting, driver, mode, lease, caps: Option<&[Capability]>| {
            sandboxed_commands(setting, driver, mode, lease, caps, Some(&[]))
        };
        for driver in [Driver::Claude, Driver::Codex] {
            for mode in [TaskMode::Ask, TaskMode::AcceptEdits] {
                assert_eq!(
                    ok(true, driver, mode, true, None),
                    Some(SandboxedCommands { network: false })
                );
                assert_eq!(
                    ok(
                        true,
                        driver,
                        mode,
                        true,
                        Some(&[Capability::Exec, Capability::Edit])
                    ),
                    Some(SandboxedCommands { network: false })
                );
                assert_eq!(
                    ok(
                        true,
                        driver,
                        mode,
                        true,
                        Some(&[Capability::Exec, Capability::Edit, Capability::Network])
                    ),
                    Some(SandboxedCommands { network: true })
                );
                // Profile arguments that cannot be known.
                assert_eq!(
                    sandboxed_commands(true, driver, mode, true, None, None),
                    None
                );
                // The setting off, a shared workspace, exec not declared.
                assert_eq!(ok(false, driver, mode, true, None), None);
                assert_eq!(ok(true, driver, mode, false, None), None);
                assert_eq!(
                    ok(true, driver, mode, true, Some(&[Capability::Edit])),
                    None
                );
                assert_eq!(ok(true, driver, mode, true, Some(&[])), None);
            }
            assert_eq!(ok(true, driver, TaskMode::Plan, true, None), None);
        }
        for driver in [Driver::Agy, Driver::Local] {
            assert_eq!(ok(true, driver, TaskMode::Ask, true, None), None);
        }
    }

    /// An exec-only worker (no `edit` declared): Claude's edits still reach the gate, so its
    /// commands may run sandboxed; Codex's sandbox would let it write unasked, so it may not.
    #[test]
    fn an_exec_only_codex_worker_is_not_eligible_but_claude_is() {
        for mode in [TaskMode::Ask, TaskMode::AcceptEdits] {
            let exec_only = |driver, caps: &[Capability]| {
                sandboxed_commands(true, driver, mode, true, Some(caps), Some(&[]))
            };
            assert_eq!(
                exec_only(Driver::Claude, &[Capability::Exec]),
                Some(SandboxedCommands { network: false })
            );
            assert_eq!(
                exec_only(Driver::Claude, &[Capability::Exec, Capability::Network]),
                Some(SandboxedCommands { network: true })
            );
            assert_eq!(exec_only(Driver::Codex, &[Capability::Exec]), None);
            assert_eq!(
                exec_only(Driver::Codex, &[Capability::Exec, Capability::Network]),
                None
            );
        }
    }

    /// Profile arguments that would lose the worker's sandbox block, or widen where it may
    /// write, make it ask for every command, for Claude and Codex alike.
    #[test]
    fn profile_arguments_that_widen_or_hide_the_sandbox_rule_it_out() {
        let args = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let eligible = |driver, a: &[String]| {
            sandboxed_commands(true, driver, TaskMode::Ask, true, None, Some(a)).is_some()
        };
        // Claude: inline settings that widen nothing are kept (and merged at launch).
        for fine in [
            args(&[]),
            args(&["--verbose"]),
            args(&["--settings", r#"{"env":{"A":"1"}}"#]),
            args(&[r#"--settings={"model":"m"}"#]),
            args(&[
                "--settings",
                r#"{"permissions":{"additionalDirectories":[]}}"#,
            ]),
            args(&[
                "--settings",
                r#"{"sandbox":{"filesystem":{"allowWrite":["/"]}}}"#,
            ]),
        ] {
            assert!(eligible(Driver::Claude, &fine), "{fine:?}");
            assert_eq!(profile_blocks_sandbox(Driver::Claude, &fine), None);
        }
        for blocked in [
            args(&["--settings", "/home/u/settings.json"]),
            args(&["--settings=./s.json"]),
            args(&["--settings", "[1]"]),
            args(&["--settings"]),
            args(&["--add-dir", "/elsewhere"]),
            args(&["--add-dir=/elsewhere"]),
            args(&[
                "--settings",
                r#"{"permissions":{"additionalDirectories":["/elsewhere"]}}"#,
            ]),
            args(&[r#"--settings={"permissions":{"additionalDirectories":"/x"}}"#]),
        ] {
            assert!(!eligible(Driver::Claude, &blocked), "{blocked:?}");
            assert!(profile_blocks_sandbox(Driver::Claude, &blocked).is_some());
        }
        // Allow rules: one for a writing tool (Claude adds `Edit` rules' paths to what its
        // sandbox may write; a bare one is not documented, so it counts), or a `WebFetch`
        // domain (merged into its network allowlist), or any `Bash` rule (a matching one approves
        // a command's unsandboxed retry without asking), in settings or on the command line.
        for rule in [
            "Edit(//tmp/shared-output/**)",
            "Edit",
            "Write(/out/**)",
            "MultiEdit",
            "NotebookEdit(//x.ipynb)",
            " Edit (//tmp/**)",
            "WebFetch(domain:example.com)",
            "Bash(curl *)",
            "Bash(npm test)",
            "Bash(git status:*)",
            "Bash",
        ] {
            let settings = json!({"permissions": {"allow": ["Read", rule]}}).to_string();
            for blocked in [
                args(&["--settings", &settings]),
                args(&["--allowedTools", rule]),
                args(&["--allowed-tools", "Read", rule, "--verbose"]),
                args(&[&format!("--allowedTools=Read,{rule}")]),
                args(&[&format!("--allowed-tools=Read {rule}")]),
            ] {
                assert!(!eligible(Driver::Claude, &blocked), "{blocked:?}");
            }
        }
        for fine in [
            args(&[
                "--settings",
                r#"{"permissions":{"allow":["Read","Grep(*)","WebFetch"]}}"#,
            ]),
            args(&["--allowedTools", "Read,Grep", "Glob"]),
            args(&["--allowedTools=Read", "--model", "Edit"]),
            args(&["--settings", r#"{"permissions":{"deny":["Bash(curl *)"]}}"#]),
            args(&[
                "--settings",
                r#"{"permissions":{"deny":["Edit(//etc/**)"]}}"#,
            ]),
            args(&["--disallowedTools", "Edit"]),
        ] {
            assert!(eligible(Driver::Claude, &fine), "{fine:?}");
        }
        for malformed in [
            args(&["--settings", r#"{"permissions":{"allow":"Edit"}}"#]),
            args(&["--settings", r#"{"permissions":{"allow":[1]}}"#]),
        ] {
            assert!(!eligible(Driver::Claude, &malformed), "{malformed:?}");
        }
        // Codex: its writable roots widened from the command line.
        assert!(eligible(Driver::Codex, &args(&["-c", "model=\"m\""])));
        for blocked in [
            args(&["--add-dir", "/elsewhere"]),
            args(&["-c", "sandbox_workspace_write.writable_roots=[\"/x\"]"]),
            args(&["--config", "sandbox_workspace_write.network_access=true"]),
        ] {
            assert!(!eligible(Driver::Codex, &blocked), "{blocked:?}");
        }
    }

    #[test]
    fn claude_settings_carry_network_only_when_declared() {
        let plain = claude_sandbox_settings(SandboxedCommands { network: false });
        assert_eq!(
            plain,
            json!({"sandbox": {"enabled": true, "autoAllowBashIfSandboxed": false,
                               "allowUnsandboxedCommands": true}})
        );
        let net = claude_sandbox_settings(SandboxedCommands { network: true });
        assert_eq!(net["sandbox"]["network"], json!({"allowedDomains": ["*"]}));
        assert_eq!(net["sandbox"]["autoAllowBashIfSandboxed"], false);
    }

    #[test]
    fn only_an_absent_or_false_escape_stays_sandboxed() {
        assert!(claude_bash_stays_sandboxed(&json!({"command": "ls"})));
        assert!(claude_bash_stays_sandboxed(
            &json!({"command": "ls", "dangerouslyDisableSandbox": false})
        ));
        for escape in [json!(true), json!("true"), json!(1), json!(null), json!({})] {
            assert!(
                !claude_bash_stays_sandboxed(
                    &json!({"command": "ls", "dangerouslyDisableSandbox": escape})
                ),
                "{escape}"
            );
        }
    }

    #[test]
    fn the_failure_signature_is_recognised() {
        assert!(sandbox_failed(
            "bwrap: apply-seccomp: write /proc/self/setgroups (nested userns is \
             capability-restricted; caller must provide CAP_SYS_ADMIN)"
        ));
        assert!(sandbox_failed("error: nested userns denied"));
        assert!(sandbox_failed("apply-seccomp failed"));
        assert!(!sandbox_failed("total 0\ndrwxr-xr-x 2 u u 40 ."));
        assert!(!sandbox_failed(""));
        assert!(!sandbox_failed("seccomp filter applied"));
        // bubblewrap refused while setting itself up.
        assert!(sandbox_failed(
            "bwrap: setting up uid map: Permission denied"
        ));
        assert!(sandbox_failed(
            "bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted"
        ));
        assert!(sandbox_failed(
            "some output\n  bwrap: Creating new namespace failed: Operation not permitted\n"
        ));
        assert!(sandbox_failed(
            "bwrap: No permissions to creating new namespace, setting up uid map"
        ));
        // Kept narrow: only bubblewrap's own line, and only a refusal.
        assert!(!sandbox_failed("cat: /root/x: Permission denied"));
        assert!(!sandbox_failed(
            "rm: cannot remove 'x': Operation not permitted"
        ));
        assert!(!sandbox_failed(
            "bwrap: Can't find source path /nix: No such file"
        ));
        assert!(!sandbox_failed("echo 'bwrap: x' && ls: Permission denied"));
        assert!(!sandbox_failed(
            "grep found bwrap: Permission denied in a log"
        ));
    }
}
