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
/// Claude or Codex, it has a worktree of its own (`lease`), its task mode writes, and it may run
/// commands (nothing declared, or `exec` declared). `None`: every command asks, as before.
/// Network only when the parent declared it.
pub fn sandboxed_commands(
    setting: bool,
    driver: Driver,
    mode: TaskMode,
    lease: bool,
    capabilities: Option<&[Capability]>,
) -> Option<SandboxedCommands> {
    let exec = capabilities.is_none_or(|c| c.contains(&Capability::Exec));
    (setting && matches!(driver, Driver::Claude | Driver::Codex) && lease && mode.writes() && exec)
        .then(|| SandboxedCommands {
            network: capabilities.is_some_and(|c| c.contains(&Capability::Network)),
        })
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
/// failed closed, and every later one will too.
pub fn sandbox_failed(output: &str) -> bool {
    output.contains("apply-seccomp") || output.contains("nested userns")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eligibility_needs_every_condition() {
        let ok = |setting, driver, mode, lease, caps: Option<&[Capability]>| {
            sandboxed_commands(setting, driver, mode, lease, caps)
        };
        for driver in [Driver::Claude, Driver::Codex] {
            for mode in [TaskMode::Ask, TaskMode::AcceptEdits] {
                assert_eq!(
                    ok(true, driver, mode, true, None),
                    Some(SandboxedCommands { network: false })
                );
                assert_eq!(
                    ok(true, driver, mode, true, Some(&[Capability::Exec])),
                    Some(SandboxedCommands { network: false })
                );
                assert_eq!(
                    ok(
                        true,
                        driver,
                        mode,
                        true,
                        Some(&[Capability::Exec, Capability::Network])
                    ),
                    Some(SandboxedCommands { network: true })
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
    }
}
