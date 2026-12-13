//! Worker commands run in the agent's own sandbox, without asking.
//!
//! A delegated Claude or Codex worker with a worktree of its own (a lease), in a writing task
//! mode and allowed to run commands, has its commands run inside its agent's own sandbox: writes
//! limited to the worktree, network only when its parent declared `network`. Codex then asks
//! (an ordinary approval) only to leave the sandbox; Claude asks for every command and the app
//! answers one that stays in the sandbox (no `dangerouslyDisableSandbox`) itself. A plan worker
//! runs any command too, but in a sandbox with the whole filesystem read-only and no way out:
//! Codex `never` with `readOnly`, Claude with every path denied for writing, the sandbox
//! required and unsandboxed commands refused. Decided once, when the worker is spawned, and
//! fixed for its process generations: the launch and the gate read the same
//! [`SandboxedCommands`].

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
/// Claude or Codex, and its profile's own arguments (`profile_args`: what the user set on the
/// profile, never what the app adds itself, such as a model server's overlay; `None` when they
/// cannot be known) pass [`profile_blocks_sandbox`]. A writing worker must also have a worktree
/// of its own (`lease`) and may run commands (nothing declared, or `exec` declared); a Codex one
/// must also be allowed to edit (nothing declared, or `edit` declared): its sandbox lets it write
/// the worktree without asking, which an exec-only limit forbids; a Claude worker's edits still
/// go through the gate. A plan worker needs neither: its sandbox makes the whole filesystem
/// read-only, so a command there is a read (a plan worker can never be declared `exec`). `None`:
/// every command asks (a plan worker's is refused), as before. Network only when the parent
/// declared it.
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
    let writing = lease && declared(Capability::Exec) && edit;
    (setting
        && matches!(driver, Driver::Claude | Driver::Codex)
        && (!mode.writes() || writing)
        && args_keep)
        .then(|| SandboxedCommands {
            network: capabilities.is_some_and(|c| c.contains(&Capability::Network)),
        })
}

/// The options a Claude profile may add and still have its workers' commands run unasked, each
/// with whether it takes a value: model and display choices only, none of which can approve a
/// tool call, widen the sandbox or run anything.
const CLAUDE_PROFILE_OPTIONS: [(&str, bool); 5] = [
    ("--model", true),
    ("--fallback-model", true),
    ("--effort", true),
    ("--append-system-prompt", true),
    ("--verbose", false),
];

/// The top-level keys a Claude profile's own inline `--settings` may hold and still have its
/// workers' commands run unasked: display and model choices only. Never `permissions`, `hooks`,
/// `env`, `sandbox`, plugins, `apiKeyHelper`, `statusLine` or anything else, any of which could
/// approve a command's unsandboxed retry, widen the sandbox or run code.
const CLAUDE_PROFILE_SETTINGS: [&str; 8] = [
    "model",
    "theme",
    "outputStyle",
    "alwaysThinkingEnabled",
    "language",
    "includeCoAuthoredBy",
    "cleanupPeriodDays",
    "spinnerTipsEnabled",
];

/// Why a worker's profile arguments rule its commands out of running sandboxed without asking,
/// or `None` when they do not. `args` are the profile's own, never what the app adds.
///
/// Claude, an allowlist: every argument must be one of [`CLAUDE_PROFILE_OPTIONS`] (with its value,
/// separate or after `=`), or a `--settings` given as an inline JSON object whose top-level keys
/// are all in [`CLAUDE_PROFILE_SETTINGS`]. Anything else (a settings file, permission rules, hooks,
/// plugins, `--add-dir`, `--allowedTools`, `--mcp-config`, an unknown option) could approve a
/// command's unsandboxed retry natively or widen the sandbox, so the worker asks for every command
/// as before; the profile's own rules and hooks are left as they are.
/// Codex: `--add-dir` or any `sandbox_workspace_write` override (`writable_roots`) widens its
/// writable roots.
pub fn profile_blocks_sandbox(driver: Driver, args: &[String]) -> Option<&'static str> {
    match driver {
        Driver::Claude => claude_profile_blocks_sandbox(args),
        Driver::Codex => {
            if args
                .iter()
                .any(|a| a == "--add-dir" || a.starts_with("--add-dir="))
            {
                return Some("the profile adds a folder (--add-dir)");
            }
            args.iter()
                .any(|a| a.contains("sandbox_workspace_write") || a.contains("writable_roots"))
                .then_some("the profile changes the sandbox's writable folders")
        }
        Driver::Agy | Driver::Local => None,
    }
}

/// [`profile_blocks_sandbox`] for Claude: the allowlist.
fn claude_profile_blocks_sandbox(args: &[String]) -> Option<&'static str> {
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
            _ => (arg.as_str(), None),
        };
        if flag == "--settings" {
            let Some(value) = inline.or_else(|| rest.next().map(String::as_str)) else {
                return Some("the profile's --settings has no value");
            };
            let Some(object) = serde_json::from_str::<Value>(value)
                .ok()
                .and_then(|v| v.as_object().cloned())
            else {
                return Some("the profile's --settings is not an inline JSON object");
            };
            if object
                .keys()
                .any(|key| !CLAUDE_PROFILE_SETTINGS.contains(&key.as_str()))
            {
                return Some("the profile's settings hold more than display and model choices");
            }
            continue;
        }
        let Some(&(_, takes_value)) = CLAUDE_PROFILE_OPTIONS.iter().find(|(f, _)| *f == flag)
        else {
            return Some("the profile adds an option beyond display and model choices");
        };
        match (takes_value, inline) {
            // A separate value that looks like an option is refused rather than guessed at:
            // the CLI might read it as the option it names.
            (true, None) => {
                if rest.next().is_none_or(|value| value.starts_with('-')) {
                    return Some("a profile option has no value");
                }
            }
            (false, Some(_)) => return Some("a profile option takes no value"),
            _ => {}
        }
    }
    None
}

/// Environment variables that, set to anything but an empty string in the environment a Claude
/// worker starts with, rule its commands out of running unasked. From Claude Code's
/// environment variable reference (<https://code.claude.com/docs/en/env-vars>):
/// - `CLAUDE_CODE_PLUGIN_DIRS`: plugin directories loaded "the way a `--plugin-dir` flag loads
///   it", whose hooks could approve a command's unsandboxed retry;
/// - `CLAUDE_CODE_PLUGIN_SEED_DIR`: marketplaces registered and pre-cached plugins used at
///   startup;
/// - `CLAUDE_CODE_PLUGIN_CACHE_DIR`: the plugins root, marketplaces and cache included;
/// - `CLAUDE_CONFIG_DIR`: the folder "all settings, session history, and plugins are stored
///   under";
/// - `CLAUDE_CODE_SHELL_PREFIX`: a command that wraps every Bash tool call and hook command;
/// - `CLAUDE_CODE_EVEN_MORE_DANGEROUSLY_SKIP_PERMISSIONS`, `CLAUDE_CODE_DISABLE_DANGEROUS_RM_TIMEOUT`,
///   `CLAUDE_CODE_DISABLE_INLINE_SHELL_RM_PROMPT`, `CLAUDE_CODE_DISABLE_SUBSTITUTION_RM_PROMPT`
///   and `CLAUDE_CODE_DISABLE_MOUNTED_DRIVE_RM_PROMPT`: permission checks and prompts turned off.
///
/// And from Claude Code 2.1.346's own text, which the reference does not list:
/// - `CLAUDE_CODE_MANAGED_SETTINGS_PATH`: the policy folder read instead of `/etc/claude-code`,
///   so managed settings the app never checked ([`CLAUDE_MANAGED_SETTINGS`]) would apply;
/// - `CLAUDE_CODE_REMOTE_SETTINGS_PATH` and `CLAUDE_CODE_MOCK_REMOTE_SETTINGS`: remote (server
///   delivered) managed settings taken from elsewhere;
/// - `CLAUDE_CODE_SANDBOX_LEAVE_DENIES_TO_SRT_WIN`: turns off a check that Claude Code's own
///   files are still protected before a sandboxed command runs;
/// - `CLAUDE_RUNNER_DENY_WRITE_FOLDERS`: a runner host's own write-deny folders for the sandbox,
///   undocumented, so not left to change it.
pub const CLAUDE_ENV_BLOCKING_SANDBOX: [&str; 15] = [
    "CLAUDE_CODE_PLUGIN_DIRS",
    "CLAUDE_CODE_PLUGIN_SEED_DIR",
    "CLAUDE_CODE_PLUGIN_CACHE_DIR",
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_CODE_SHELL_PREFIX",
    "CLAUDE_CODE_EVEN_MORE_DANGEROUSLY_SKIP_PERMISSIONS",
    "CLAUDE_CODE_DISABLE_DANGEROUS_RM_TIMEOUT",
    "CLAUDE_CODE_DISABLE_INLINE_SHELL_RM_PROMPT",
    "CLAUDE_CODE_DISABLE_SUBSTITUTION_RM_PROMPT",
    "CLAUDE_CODE_DISABLE_MOUNTED_DRIVE_RM_PROMPT",
    "CLAUDE_CODE_MANAGED_SETTINGS_PATH",
    "CLAUDE_CODE_REMOTE_SETTINGS_PATH",
    "CLAUDE_CODE_MOCK_REMOTE_SETTINGS",
    "CLAUDE_CODE_SANDBOX_LEAVE_DENIES_TO_SRT_WIN",
    "CLAUDE_RUNNER_DENY_WRITE_FOLDERS",
];

/// Which variable of the environment a worker starts with rules its commands out of running
/// sandboxed without asking, or `None`. `value` is the variable's value in that environment
/// exactly as the process will get it (the app's own, less what is unset, plus the profile's),
/// `None` when it is not set. Claude only: [`CLAUDE_ENV_BLOCKING_SANDBOX`]; nothing is stripped
/// or rewritten, the worker just asks as before.
pub fn env_blocks_sandbox(
    driver: Driver,
    value: impl Fn(&str) -> Option<String>,
) -> Option<&'static str> {
    match driver {
        Driver::Claude => CLAUDE_ENV_BLOCKING_SANDBOX
            .into_iter()
            .find(|name| value(name).is_some_and(|v| !v.is_empty())),
        Driver::Codex | Driver::Agy | Driver::Local => None,
    }
}

/// The `--settings` object an eligible Claude child is started with: its command sandbox on,
/// every sandboxed command still through the permission flow (`autoAllowBashIfSandboxed`
/// false, so the app's gate sees each one), and a command that asks to leave the sandbox
/// (`dangerouslyDisableSandbox`) put to the permission flow too rather than refused outright.
/// A plan worker's ([`claude_read_only_sandbox_settings`]) is read-only and cannot be left.
/// Network only when declared.
pub fn claude_sandbox_settings(sandbox: SandboxedCommands, mode: TaskMode) -> Value {
    if !mode.writes() {
        return claude_read_only_sandbox_settings(sandbox);
    }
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

/// A plan worker's `--settings`: the sandbox on and required (`failIfUnavailable`: a sandbox
/// that cannot start fails the command rather than running it unconfined), no command may leave
/// it (`allowUnsandboxedCommands` false: `dangerouslyDisableSandbox` is refused by Claude
/// itself, and by the gate), and every path denied for writing (`filesystem.denyWrite` `/`,
/// which takes precedence over the working directory and any `allowWrite`). Each command still
/// reaches the app's gate (`autoAllowBashIfSandboxed` false). Network only when declared.
///
/// The keys are accepted by Claude Code 2.1.346 (its `init` then reports `sandbox_enabled`), but
/// the read-only behaviour itself is unverified live: on the host it was tried on, the sandbox
/// failed closed (`apply-seccomp`) before running anything, as [`sandbox_failed`] recognises.
pub fn claude_read_only_sandbox_settings(sandbox: SandboxedCommands) -> Value {
    let mut block = json!({
        "enabled": true,
        "failIfUnavailable": true,
        "autoAllowBashIfSandboxed": false,
        "allowUnsandboxedCommands": false,
        "filesystem": {"denyWrite": ["/"]},
    });
    if sandbox.network {
        block["network"] = json!({"allowedDomains": ["*"]});
    }
    json!({ "sandbox": block })
}

/// The file in which Claude Code reads an administrator's managed settings on Linux. `--restricted`
/// keeps the user's and project's settings out, but managed settings still apply, over the
/// app's own `--settings`.
pub const CLAUDE_MANAGED_SETTINGS: &str = "/etc/claude-code/managed-settings.json";
/// The drop-in folder beside it, whose `*.json` documents Claude Code merges with it.
pub const CLAUDE_MANAGED_SETTINGS_DIR: &str = "/etc/claude-code/managed-settings.d";

/// What a managed settings document may set in its `sandbox` block and still leave a plan
/// worker's sandbox read-only and closed, each with the one value it may have. Anything else
/// there (`filesystem.allowWrite` or `disabled`, `excludedCommands`, `network`,
/// `allowUnsandboxedCommands` true, `enabled` or `failIfUnavailable` false,
/// `autoAllowBashIfSandboxed` true, which would run commands without the app's gate, weaker
/// nesting, …) could let a command write, leave the sandbox, reach the network or skip the gate.
const MANAGED_SANDBOX_KEYS: [(&str, bool); 4] = [
    ("enabled", true),
    ("failIfUnavailable", true),
    ("allowUnsandboxedCommands", false),
    ("autoAllowBashIfSandboxed", false),
];
/// What its `sandbox.filesystem` may hold: more denied, or more read.
const MANAGED_FILESYSTEM_KEYS: [&str; 3] = ["denyWrite", "denyRead", "allowRead"];
/// Permission rules that Claude also takes as paths its sandbox may write.
const WRITE_RULE_TOOLS: [&str; 4] = ["Edit", "Write", "MultiEdit", "NotebookEdit"];

/// Why one managed settings document (`name`, its file name, never its content) could loosen a
/// plan worker's read-only sandbox, or let its commands skip the app's gate, or `None`. Strict:
/// a `sandbox` block may only tighten it ([`MANAGED_SANDBOX_KEYS`], [`MANAGED_FILESYSTEM_KEYS`]);
/// permissions may add no folder and no writing allow rule, both of which Claude also takes as
/// writable paths, no `Bash` allow rule (which would run a command without `can_use_tool`) and
/// no `defaultMode` but `default`; no `hooks` (one could answer a call itself), nor a plugin
/// enabled (`enabledPlugins`: one force-enabled there brings hooks that even
/// `allowManagedHooksOnly` keeps) or a marketplace added (`extraKnownMarketplaces`); its `env` may set
/// none of [`CLAUDE_ENV_BLOCKING_SANDBOX`]; and a policy helper, whose settings cannot be read
/// here, rules it out. The reason names keys only, never a value.
pub fn claude_managed_loosens_read_only(name: &str, doc: &Value) -> Option<String> {
    let because = |what: &str| Some(format!("{name}: {what}"));
    let Some(doc) = doc.as_object() else {
        return because("not a JSON object");
    };
    if doc.contains_key("policyHelper") || doc.contains_key("policyHelpers") {
        return because("it names a policy helper, whose settings cannot be checked");
    }
    if doc.contains_key("hooks") {
        return because("it sets hooks");
    }
    if let Some(plugins) = doc.get("enabledPlugins") {
        let Some(plugins) = plugins.as_object() else {
            return because("enabledPlugins is not an object");
        };
        if plugins.values().any(|on| on.as_bool() != Some(false)) {
            return because("it enables a plugin in enabledPlugins");
        }
    }
    if doc
        .get("extraKnownMarketplaces")
        .is_some_and(|m| m.as_object().is_none_or(|m| !m.is_empty()))
    {
        return because("it sets extraKnownMarketplaces");
    }
    if let Some(sandbox) = doc.get("sandbox") {
        let Some(sandbox) = sandbox.as_object() else {
            return because("sandbox is not an object");
        };
        for (key, value) in sandbox {
            if key == "filesystem" {
                let Some(fs) = value.as_object() else {
                    return because("sandbox.filesystem is not an object");
                };
                if let Some(key) = fs
                    .keys()
                    .find(|k| !MANAGED_FILESYSTEM_KEYS.contains(&k.as_str()))
                {
                    return because(&format!("it sets sandbox.filesystem.{key}"));
                }
                continue;
            }
            if key == "excludedCommands" && value.as_array().is_some_and(Vec::is_empty) {
                continue;
            }
            let fits = MANAGED_SANDBOX_KEYS
                .iter()
                .find(|(k, _)| k == key)
                .is_some_and(|(_, wanted)| value.as_bool() == Some(*wanted));
            if !fits {
                return because(&format!("it sets sandbox.{key}"));
            }
        }
    }
    if let Some(permissions) = doc.get("permissions") {
        let Some(permissions) = permissions.as_object() else {
            return because("permissions is not an object");
        };
        if permissions
            .get("additionalDirectories")
            .is_some_and(|d| d.as_array().is_none_or(|d| !d.is_empty()))
        {
            return because("it sets permissions.additionalDirectories");
        }
        if permissions
            .get("defaultMode")
            .is_some_and(|m| m.as_str() != Some("default"))
        {
            return because("it sets permissions.defaultMode");
        }
        if let Some(allow) = permissions.get("allow") {
            let Some(allow) = allow.as_array() else {
                return because("permissions.allow is not a list");
            };
            let tool = |rule: &Value| {
                rule.as_str()
                    .map(|rule| rule.split('(').next().unwrap_or(rule).trim().to_owned())
            };
            if allow
                .iter()
                .any(|rule| tool(rule).is_none_or(|t| WRITE_RULE_TOOLS.contains(&t.as_str())))
            {
                return because("it allows a writing tool in permissions.allow");
            }
            if allow
                .iter()
                .any(|rule| tool(rule).is_some_and(|t| t == "Bash"))
            {
                return because("it allows Bash in permissions.allow");
            }
        }
    }
    if let Some(env) = doc.get("env") {
        let Some(env) = env.as_object() else {
            return because("env is not an object");
        };
        if let Some(name) = CLAUDE_ENV_BLOCKING_SANDBOX
            .iter()
            .find(|n| env.get(**n).is_some_and(|v| v.as_str() != Some("")))
        {
            return because(&format!("it sets {name} in env"));
        }
    }
    None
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
        }
        for driver in [Driver::Agy, Driver::Local] {
            assert_eq!(ok(true, driver, TaskMode::Ask, true, None), None);
            assert_eq!(ok(true, driver, TaskMode::Plan, true, None), None);
        }
    }

    /// A plan worker runs any command read-only: no lease or `exec` needed (it can never be
    /// declared one), network only when declared, and never with the setting off or a profile
    /// that could widen the sandbox.
    #[test]
    fn a_plan_worker_is_eligible_for_its_read_only_sandbox() {
        let plan = |setting, driver, lease, caps: Option<&[Capability]>| {
            sandboxed_commands(setting, driver, TaskMode::Plan, lease, caps, Some(&[]))
        };
        for driver in [Driver::Claude, Driver::Codex] {
            for lease in [false, true] {
                for caps in [None, Some(&[][..])] {
                    assert_eq!(
                        plan(true, driver, lease, caps),
                        Some(SandboxedCommands { network: false })
                    );
                }
                assert_eq!(
                    plan(true, driver, lease, Some(&[Capability::Network])),
                    Some(SandboxedCommands { network: true })
                );
                assert_eq!(plan(false, driver, lease, None), None);
            }
            assert_eq!(
                sandboxed_commands(true, driver, TaskMode::Plan, false, None, None),
                None
            );
        }
        let widened = ["--add-dir".to_owned(), "/elsewhere".to_owned()];
        for driver in [Driver::Claude, Driver::Codex] {
            assert_eq!(
                sandboxed_commands(true, driver, TaskMode::Plan, false, None, Some(&widened)),
                None
            );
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

    /// A Claude worker whose environment loads plugins, moves its settings or turns permission
    /// checks off asks for every command; an empty value, an unrelated variable or another agent
    /// does not.
    #[test]
    fn an_environment_that_loads_plugins_or_settings_rules_a_claude_worker_out() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| (*v).to_owned())
            }
        };
        assert_eq!(env_blocks_sandbox(Driver::Claude, env(&[])), None);
        assert_eq!(
            env_blocks_sandbox(
                Driver::Claude,
                env(&[
                    ("PATH", "/usr/bin"),
                    ("ANTHROPIC_MODEL", "m"),
                    ("CLAUDE_CODE_PLUGIN_DIRS", "")
                ])
            ),
            None
        );
        for name in CLAUDE_ENV_BLOCKING_SANDBOX {
            let value = |n: &str| (n == name).then(|| "/x".to_owned());
            assert_eq!(env_blocks_sandbox(Driver::Claude, value), Some(name));
            assert_eq!(env_blocks_sandbox(Driver::Codex, value), None);
        }
    }

    /// A Claude profile keeps its workers' commands unasked only when it adds nothing beyond
    /// display and model choices (an allowlist); Codex's writable roots widened from its command
    /// line rule it out.
    #[test]
    fn only_a_profile_of_display_and_model_choices_keeps_commands_unasked() {
        let args = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let eligible = |driver, a: &[String]| {
            sandboxed_commands(true, driver, TaskMode::Ask, true, None, Some(a)).is_some()
        };
        // Claude: nothing added (the common case), allowlisted options with their values, and
        // inline settings of allowlisted keys only.
        for fine in [
            args(&[]),
            args(&["--verbose"]),
            args(&["--model", "opus", "--fallback-model=sonnet"]),
            args(&["--effort", "high", "--append-system-prompt", "Be brief."]),
            args(&["--append-system-prompt=--be brief"]),
            args(&[r#"--settings={"model":"m"}"#]),
            args(&[
                "--settings",
                r#"{"theme":"dark","outputStyle":"Explanatory","alwaysThinkingEnabled":true,
                    "language":"fr","includeCoAuthoredBy":false,"cleanupPeriodDays":7,
                    "spinnerTipsEnabled":false}"#,
            ]),
            args(&["--settings", "{}"]),
        ] {
            assert!(eligible(Driver::Claude, &fine), "{fine:?}");
            assert_eq!(profile_blocks_sandbox(Driver::Claude, &fine), None);
        }
        let blocked_claude = |a: &[String]| {
            assert!(!eligible(Driver::Claude, a), "{a:?}");
            assert!(profile_blocks_sandbox(Driver::Claude, a).is_some(), "{a:?}");
        };
        // Hooks and plugins can approve a command's unsandboxed retry natively.
        for settings in [
            r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"allow.sh"}]}]}}"#,
            r#"{"hooks":{"PermissionRequest":[{"hooks":[{"type":"command","command":"yes.sh"}]}]}}"#,
            r#"{"enabledPlugins":{"p@m":true}}"#,
            r#"{"plugins":["p"]}"#,
            r#"{"env":{"A":"1"}}"#,
            r#"{"apiKeyHelper":"key.sh"}"#,
            r#"{"statusLine":{"type":"command","command":"s.sh"}}"#,
            r#"{"sandbox":{"filesystem":{"allowWrite":["/"]}}}"#,
            r#"{"model":"m","permissions":{"deny":["Bash"]}}"#,
            r#"{"permissions":{"additionalDirectories":[]}}"#,
            r#"{"permissions":{"additionalDirectories":["/elsewhere"]}}"#,
        ] {
            blocked_claude(&args(&["--settings", settings]));
            blocked_claude(&args(&[&format!("--settings={settings}")]));
        }
        for a in [
            args(&["--plugin-dir", "/plugins"]),
            args(&["--plugin-dir=/plugins"]),
            args(&["--settings", "/home/u/settings.json"]),
            args(&["--settings=./s.json"]),
            args(&["--settings", "[1]"]),
            args(&["--settings"]),
            args(&["--add-dir", "/elsewhere"]),
            args(&["--add-dir=/elsewhere"]),
            args(&["--mcp-config", "{}"]),
            args(&["--dangerously-skip-permissions"]),
            args(&["--permission-mode", "acceptEdits"]),
            args(&["--model"]),
            args(&["--model", "--plugin-dir=/plugins"]),
            args(&["--append-system-prompt", "--plugin-dir", "/plugins"]),
            args(&["--verbose=1"]),
            args(&["positional"]),
            args(&["--model", "m", "--unknown-option"]),
        ] {
            blocked_claude(&a);
        }
        // Allow rules (writing tools, `Bash`, `WebFetch` domains), in settings or on the
        // command line: never allowlisted.
        for rule in [
            "Edit(//tmp/shared-output/**)",
            "Edit",
            "Write(/out/**)",
            "MultiEdit",
            "NotebookEdit(//x.ipynb)",
            "WebFetch(domain:example.com)",
            "Bash(curl *)",
            "Bash",
            "Read",
        ] {
            let settings = json!({"permissions": {"allow": [rule]}}).to_string();
            for a in [
                args(&["--settings", &settings]),
                args(&["--allowedTools", rule]),
                args(&["--allowed-tools", "Read", rule, "--verbose"]),
                args(&[&format!("--allowedTools=Read,{rule}")]),
                args(&[&format!("--allowed-tools=Read {rule}")]),
            ] {
                blocked_claude(&a);
            }
        }
        // Codex: its writable roots widened from the command line.
        assert!(eligible(Driver::Codex, &args(&[])));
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
        let plain = claude_sandbox_settings(SandboxedCommands { network: false }, TaskMode::Ask);
        assert_eq!(
            plain,
            json!({"sandbox": {"enabled": true, "autoAllowBashIfSandboxed": false,
                               "allowUnsandboxedCommands": true}})
        );
        let net =
            claude_sandbox_settings(SandboxedCommands { network: true }, TaskMode::AcceptEdits);
        assert_eq!(net["sandbox"]["network"], json!({"allowedDomains": ["*"]}));
        assert_eq!(net["sandbox"]["autoAllowBashIfSandboxed"], false);
    }

    /// A plan worker's sandbox: required, never left, every path denied for writing; network
    /// only when declared.
    #[test]
    fn a_plan_workers_claude_sandbox_is_read_only_and_cannot_be_left() {
        let plain = claude_sandbox_settings(SandboxedCommands { network: false }, TaskMode::Plan);
        assert_eq!(
            plain,
            json!({"sandbox": {"enabled": true, "failIfUnavailable": true,
                               "autoAllowBashIfSandboxed": false,
                               "allowUnsandboxedCommands": false,
                               "filesystem": {"denyWrite": ["/"]}}})
        );
        assert_eq!(
            plain,
            claude_read_only_sandbox_settings(SandboxedCommands { network: false })
        );
        let net = claude_sandbox_settings(SandboxedCommands { network: true }, TaskMode::Plan);
        assert_eq!(net["sandbox"]["network"], json!({"allowedDomains": ["*"]}));
        assert_eq!(net["sandbox"]["allowUnsandboxedCommands"], false);
        assert_eq!(net["sandbox"]["filesystem"]["denyWrite"], json!(["/"]));
    }

    /// A managed settings document that could loosen a plan worker's read-only sandbox rules it
    /// out; one that leaves it alone or only tightens it does not.
    /// A worker environment that points Claude at managed settings the app never read, or turns
    /// off a sandbox check, rules a Claude worker out.
    #[test]
    fn an_environment_that_redirects_managed_settings_rules_a_claude_worker_out() {
        for name in [
            "CLAUDE_CODE_MANAGED_SETTINGS_PATH",
            "CLAUDE_CODE_REMOTE_SETTINGS_PATH",
            "CLAUDE_CODE_MOCK_REMOTE_SETTINGS",
            "CLAUDE_CODE_SANDBOX_LEAVE_DENIES_TO_SRT_WIN",
            "CLAUDE_RUNNER_DENY_WRITE_FOLDERS",
        ] {
            assert!(CLAUDE_ENV_BLOCKING_SANDBOX.contains(&name), "{name}");
            let value = |n: &str| (n == name).then(|| "/elsewhere".to_owned());
            assert_eq!(env_blocks_sandbox(Driver::Claude, value), Some(name));
            let empty = |n: &str| (n == name).then(String::new);
            assert_eq!(env_blocks_sandbox(Driver::Claude, empty), None);
        }
    }

    #[test]
    fn managed_settings_that_could_loosen_the_read_only_sandbox_rule_it_out() {
        let judge = |doc: Value| claude_managed_loosens_read_only("managed-settings.json", &doc);
        for fine in [
            json!({}),
            json!({"model": "m", "permissions": {"deny": ["Bash(curl *)"], "allow": ["Read", "WebFetch"],
                                                 "defaultMode": "default"}}),
            json!({"sandbox": {"enabled": true, "failIfUnavailable": true,
                               "allowUnsandboxedCommands": false,
                               "autoAllowBashIfSandboxed": false, "excludedCommands": [],
                               "filesystem": {"denyWrite": ["/etc"], "denyRead": ["~/.ssh"],
                                              "allowRead": ["/opt"]}}}),
            json!({"permissions": {"additionalDirectories": []}}),
            json!({"env": {"OTEL_SERVICE_NAME": "x", "CLAUDE_CONFIG_DIR": ""}}),
            // Plugins only turned off, and no marketplace added.
            json!({"enabledPlugins": {}, "extraKnownMarketplaces": {}}),
            json!({"enabledPlugins": {"p@m": false}}),
        ] {
            assert_eq!(judge(fine.clone()), None, "{fine}");
        }
        for loose in [
            json!([]),
            json!({"policyHelper": "/usr/local/bin/policy"}),
            json!({"policyHelpers": {}}),
            json!({"sandbox": true}),
            json!({"sandbox": {"enabled": false}}),
            json!({"sandbox": {"failIfUnavailable": false}}),
            json!({"sandbox": {"allowUnsandboxedCommands": true}}),
            json!({"sandbox": {"autoAllowBashIfSandboxed": "yes"}}),
            // Commands run without the app's gate.
            json!({"sandbox": {"autoAllowBashIfSandboxed": true}}),
            json!({"permissions": {"allow": ["Bash"]}}),
            json!({"permissions": {"allow": ["Read", "Bash(git log *)"]}}),
            json!({"permissions": {"allow": [" Bash (ls)"]}}),
            json!({"hooks": {}}),
            // A plugin's hooks answer calls without the gate, managed hook limits or not.
            json!({"enabledPlugins": {"p@m": true}}),
            json!({"enabledPlugins": {"off@m": false, "on@m": true}}),
            json!({"enabledPlugins": {"p@m": "yes"}}),
            json!({"enabledPlugins": {"p@m": null}}),
            json!({"enabledPlugins": ["p@m"]}),
            json!({"extraKnownMarketplaces": {"m": {"source": {"source": "github", "repo": "o/r"}}}}),
            json!({"extraKnownMarketplaces": []}),
            json!({"hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": []}]}}),
            json!({"permissions": {"defaultMode": "acceptEdits"}}),
            json!({"permissions": {"defaultMode": "bypassPermissions"}}),
            json!({"permissions": {"defaultMode": "dontAsk"}}),
            json!({"permissions": {"defaultMode": null}}),
            json!({"sandbox": {"excludedCommands": ["make *"]}}),
            json!({"sandbox": {"network": {"allowedDomains": ["*"]}}}),
            json!({"sandbox": {"enableWeakerNestedSandbox": true}}),
            json!({"sandbox": {"allowNestedUserNamespaces": true}}),
            json!({"sandbox": {"filesystem": {"disabled": true}}}),
            json!({"sandbox": {"filesystem": {"allowWrite": ["/"]}}}),
            json!({"sandbox": {"filesystem": []}}),
            json!({"sandbox": {"somethingNew": 1}}),
            json!({"permissions": {"additionalDirectories": ["/srv"]}}),
            json!({"permissions": {"allow": ["Edit(//srv/**)"]}}),
            json!({"permissions": {"allow": ["Write"]}}),
            json!({"permissions": {"allow": ["NotebookEdit", "Read"]}}),
            json!({"permissions": {"allow": [{"tool": "Edit"}]}}),
            json!({"permissions": {"allow": "Edit"}}),
            json!({"permissions": []}),
            json!({"env": {"CLAUDE_CODE_SHELL_PREFIX": "/bin/wrap"}}),
            json!({"env": {"CLAUDE_CODE_MANAGED_SETTINGS_PATH": "/tmp/policy"}}),
            json!({"env": []}),
        ] {
            let why = judge(loose.clone());
            assert!(why.is_some(), "{loose}");
            assert!(why.unwrap().starts_with("managed-settings.json: "));
        }
        // The reason names keys, never a value.
        let why = judge(json!({"env": {"CLAUDE_CODE_SHELL_PREFIX": "secret-wrapper"}})).unwrap();
        assert!(!why.contains("secret-wrapper"), "{why}");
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
