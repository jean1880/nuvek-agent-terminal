//! Per-generation launch bindings and Claude overlay files.
//!
//! The token reaches only the places the contract's exposure matrix lists: the Claude overlay's
//! server `env`, agy's process env, and Codex's and the Local runner's `OpenSession.delegation`
//! (the Local runner's then goes only into its stdin startup frame). Never argv.

use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use agent_core::adapter::Driver;
use agent_core::delegation::launch::{
    claude_child_args, claude_parent_args, merge_inherited_mcp_servers, overlay_file_name,
    overlay_sweep_candidate, parse_claude_json_mcp_servers, parse_mcp_json_servers, ChildMcpGrants,
    InheritedMcpServer,
};
use agent_core::delegation::{CapabilityToken, DelegationBinding};

use super::rundir;
use super::seam::{
    BindingRequest, InheritMcpSource, LaunchBinding, PreparedBinding, Role, RuntimeDir,
};

/// Maximum size of a Claude MCP configuration file (`~/.claude.json` or `.mcp.json`) read for
/// child inheritance.
pub(crate) const MAX_MCP_CONFIG_BYTES: u64 = 4 * 1024 * 1024;

/// Reads and parses a JSON file up to [`MAX_MCP_CONFIG_BYTES`] via
/// [`agent_kit::fsutil::read_bounded`] (non-blocking, regular files only). Returns
/// `(Some(doc), None)` on success, `(None, None)` when missing, or `(None, Some(notice))` on
/// read/size/JSON failure — never failing the launch and never including raw file contents (which
/// may contain credentials) in any notice.
fn read_bounded_json(path: &Path, label: &str) -> (Option<serde_json::Value>, Option<String>) {
    use agent_kit::fsutil::{read_bounded, ReadError};
    let text = match read_bounded(path, MAX_MCP_CONFIG_BYTES) {
        Ok((_, text)) => text,
        Err(ReadError::NotFound) => return (None, None),
        Err(ReadError::TooLarge) => {
            return (
                None,
                Some(agent_core::redact::redact(&format!(
                    "Skipped MCP servers from {label} ({}): file exceeds 4 MiB.",
                    path.display()
                ))),
            );
        }
        Err(ReadError::NotRegular | ReadError::Io(_)) => {
            return (
                None,
                Some(agent_core::redact::redact(&format!(
                    "Could not inherit MCP servers from {label} ({}): file is unreadable.",
                    path.display()
                ))),
            );
        }
    };
    match serde_json::from_str(&text) {
        Ok(v) => (Some(v), None),
        Err(_) => (
            None,
            Some(agent_core::redact::redact(&format!(
                "Skipped MCP servers from {label} ({}): invalid JSON.",
                path.display()
            ))),
        ),
    }
}

fn find_git_repo_root(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_path_buf)
}

/// Loads inherited Claude MCP servers from `~/.claude.json` (or `$CLAUDE_CONFIG_DIR/.claude.json`)
/// and user-approved servers from `.mcp.json` at the repository root (never from the worker's
/// worktree). Blocking: run inside `gio::spawn_blocking`.
pub(crate) fn load_claude_inherited_mcp(
    src: &InheritMcpSource,
) -> (Vec<InheritedMcpServer>, Vec<String>) {
    let mut notices = Vec::new();
    let repo_root = src
        .repo_root
        .clone()
        .or_else(|| find_git_repo_root(&src.worker_dir));

    fn push_folder(keys: &mut Vec<String>, p: &Path) {
        if let Some(s) = p.to_str() {
            if !keys.iter().any(|k| k == s) {
                keys.push(s.to_owned());
            }
        }
        if let Ok(canon) = std::fs::canonicalize(p) {
            if let Some(s) = canon.to_str() {
                if !keys.iter().any(|k| k == s) {
                    keys.push(s.to_owned());
                }
            }
        }
    }
    let mut folder_keys: Vec<String> = Vec::new();
    let mut root_keys: Vec<String> = Vec::new();
    if let Some(root) = &repo_root {
        push_folder(&mut folder_keys, root);
        push_folder(&mut root_keys, root);
    }
    push_folder(&mut folder_keys, &src.worker_dir);
    let key_refs: Vec<&str> = folder_keys.iter().map(String::as_str).collect();
    // Only the repository root's own entry approves its `.mcp.json`.
    let root_refs: Vec<&str> = root_keys.iter().map(String::as_str).collect();

    let parsed = match &src.claude_json {
        Some(path) => {
            let (doc, notice) = read_bounded_json(path, "Claude config");
            if let Some(n) = notice {
                notices.push(n);
            }
            doc.map(|v| parse_claude_json_mcp_servers(&v, &key_refs, &root_refs))
                .unwrap_or_default()
        }
        None => Default::default(),
    };

    let mut skipped_invalid_names = parsed.skipped_invalid_names;
    let mut repo_mcp_servers = Vec::new();
    // Only the repository root's `.mcp.json` is consulted, never `worker_dir/.mcp.json` (a worker
    // could write one in its own worktree), and only servers approved in `~/.claude.json`.
    if let Some(root) = &repo_root {
        let mcp_json = root.join(".mcp.json");
        let (doc, notice) = read_bounded_json(&mcp_json, ".mcp.json");
        if let Some(n) = notice {
            notices.push(n);
        }
        if let Some(v) = doc {
            let (servers, skipped) = parse_mcp_json_servers(&v, &parsed.approval);
            repo_mcp_servers = servers;
            skipped_invalid_names += skipped;
        }
    }

    if skipped_invalid_names > 0 {
        notices.push(agent_core::redact::redact(&format!(
            "Skipped {skipped_invalid_names} inherited MCP server(s) with unsupported names \
             (use ASCII letters, digits, '-' or '_' without '__')."
        )));
    }

    let mut merged = merge_inherited_mcp_servers([parsed.user, repo_mcp_servers, parsed.project]);
    let found = merged.len();
    merged.retain_mut(|server| server.start_in(&src.root_dir));
    if merged.len() < found {
        notices.push(format!(
            "Skipped {} inherited MCP server(s) whose command cannot be started outside the \
             worker's folder (it holds '=').",
            found - merged.len()
        ));
    }
    (merged, notices)
}

/// 32 bytes from the kernel's CSPRNG (a std `File` read; no new crate).
fn random_bytes() -> Result<[u8; 32], String> {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("cannot read /dev/urandom: {e}"))?;
    Ok(bytes)
}

fn utf8(path: &Path, what: &str) -> Result<String, String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("the {what} path is not valid UTF-8"))
}

/// Mints the token and, for Claude, writes the overlay (`O_EXCL|O_NOFOLLOW`, `0600`). Blocking:
/// run in `gio::spawn_blocking`.
pub(crate) fn prepare_binding(req: &BindingRequest) -> Result<PreparedBinding, String> {
    // Each attempt names its own overlay (`overlay_file_name`); unique within this app process,
    // whose pid the name also carries.
    static ATTEMPT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let attempt = ATTEMPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    prepare_with(req, random_bytes()?, attempt)
}

/// [`prepare_binding`] with the random bytes and attempt given (tests pin them).
fn prepare_with(
    req: &BindingRequest,
    random: [u8; 32],
    attempt: u64,
) -> Result<PreparedBinding, String> {
    if !req.bridge_command.is_absolute() || !req.endpoint.is_absolute() {
        return Err("the bridge command and the endpoint must be absolute paths".to_owned());
    }
    let token = CapabilityToken::from_random(random);
    let binding = DelegationBinding {
        command: utf8(&req.bridge_command, "bridge command")?,
        endpoint: utf8(&req.endpoint, "endpoint")?,
        instance: req.instance.clone(),
        token: token.clone(),
    };
    let mut launch = LaunchBinding::default();
    let mut overlay = None;
    let mut notices = Vec::new();
    let applied_child_mcp = if req.driver == Driver::Claude && req.role == Role::Child {
        let mut grants = req.child_mcp.clone();
        if let Some(src) = &req.inherit_mcp {
            let (inherited, load_notices) = load_claude_inherited_mcp(src);
            grants = grants.with_inherited(inherited);
            notices = load_notices;
        }
        // An explicit grant starts outside the worktree too; with no folder known, not at all.
        if !grants.servers().is_empty() {
            match &req.mcp_folder {
                Some(folder) => {
                    let left = grants.start_explicit_in(folder);
                    if left > 0 {
                        notices.push(format!(
                            "Skipped {left} child MCP server(s) whose command cannot be started \
                             outside the worker's folder (it holds '=')."
                        ));
                    }
                }
                None => {
                    grants.clear_explicit();
                    notices.push(
                        "Skipped the child MCP servers: this conversation's folder is unknown."
                            .to_owned(),
                    );
                }
            }
        }
        grants
    } else {
        ChildMcpGrants::default()
    };
    match req.driver {
        Driver::Claude => {
            let argv_for = |path: &str| -> Result<Vec<String>, String> {
                match req.role {
                    Role::Root => Ok(claude_parent_args(path)),
                    Role::Child => req
                        .task_mode
                        .map(|mode| claude_child_args(mode, path, req.sandboxed))
                        .ok_or_else(|| "a Claude child binding needs its task mode".to_owned()),
                }
            };
            let name = overlay_file_name(req.app_pid, &req.worker, req.generation, attempt);
            let path = req.rundir.path().join(name);
            let path_str = utf8(&path, "overlay")?;
            // Built before the file exists, so a refusal leaves nothing behind.
            let argv = argv_for(&path_str)?;
            let overlay_value = match req.role {
                Role::Root => binding.claude_overlay(req.app_pid),
                Role::Child => binding.claude_child_overlay(req.app_pid, &applied_child_mcp),
            };
            let body = serde_json::to_vec(&overlay_value)
                .map_err(|e| format!("cannot encode the overlay: {e}"))?;
            write_overlay(&req.rundir, &path, &body, rundir::effective_uid())?;
            launch.argv_tail = argv;
            overlay = Some(path);
        }
        Driver::Agy => {
            launch.env = binding
                .env(req.app_pid)
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v))
                .collect();
        }
        // Codex takes it in its thread config; the Local adapter puts it in the runner's startup
        // frame, whose own client connects with it (no bridge process, no environment).
        Driver::Codex | Driver::Local => {
            launch.open = Some(binding);
        }
    }
    Ok(PreparedBinding {
        worker: req.worker.clone(),
        generation: req.generation,
        token,
        launch,
        overlay,
        child_mcp: applied_child_mcp,
        notices,
    })
}

/// Creates `path` (inside `dir`) with `O_WRONLY|O_CREAT|O_EXCL|O_NOFOLLOW|O_CLOEXEC`, mode `0600`,
/// proves its owner and mode by `fstat` before writing, then writes and syncs. The directory is
/// re-proven first. Any failure after the create unlinks the file.
fn write_overlay(dir: &RuntimeDir, path: &Path, body: &[u8], uid: u32) -> Result<(), String> {
    rundir::check(dir.path(), uid)?;
    if path.parent() != Some(dir.path()) {
        return Err("the overlay is not directly in the runtime directory".to_owned());
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| format!("cannot create the overlay {}: {e}", path.display()))?;
    let written = (|| -> Result<(), String> {
        let meta = file
            .metadata()
            .map_err(|e| format!("cannot fstat the overlay: {e}"))?;
        if meta.uid() != uid || !meta.is_file() || meta.mode() & 0o7777 != 0o600 {
            return Err("the overlay's owner or mode is not as created".to_owned());
        }
        file.write_all(body)
            .and_then(|()| file.sync_all())
            .map_err(|e| format!("cannot write the overlay: {e}"))
    })();
    if written.is_err() {
        drop(file);
        unlink_overlay(path);
    }
    written
}

/// Removes an overlay after its generation's observed exit. A file already gone is fine.
pub(crate) fn unlink_overlay(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(error = %e, "could not remove a delegation overlay"),
    }
}

/// Startup: removes every `mcp-<pid>-*.json` whose app pid is not a live agent-terminal. Other
/// names are left alone.
pub(crate) fn sweep_overlays(dir: &RuntimeDir, live_app_pid: &dyn Fn(u32) -> bool) {
    let entries = match std::fs::read_dir(dir.path()) {
        Ok(entries) => entries,
        Err(e) => {
            tracing::warn!(error = %e, "could not list the runtime directory for stale overlays");
            return;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(overlay_sweep_candidate) else {
            continue;
        };
        if !live_app_pid(pid) {
            let path: PathBuf = entry.path();
            unlink_overlay(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::delegation::authority::TaskMode;
    use agent_core::delegation::env::ENV_CAP;
    use agent_core::delegation::{InstanceNonce, ProcessGeneration, WorkerId};
    use serde_json::Value;

    fn private_rundir(tmp: &Path) -> RuntimeDir {
        rundir::verified_in(tmp, rundir::effective_uid()).expect("rundir")
    }

    fn request(driver: Driver, role: Role, rundir: RuntimeDir) -> BindingRequest {
        BindingRequest {
            driver,
            role,
            worker: WorkerId::parse("w_abcdefgh").expect("id"),
            generation: ProcessGeneration(2),
            task_mode: Some(TaskMode::Ask),
            app_pid: 4242,
            bridge_command: PathBuf::from("/usr/bin/agent-terminal"),
            endpoint: PathBuf::from("/run/user/1000/agent-terminal/delegation-4242.sock"),
            instance: InstanceNonce::from_bytes([7; 16]),
            rundir,
            child_mcp: ChildMcpGrants::default(),
            inherit_mcp: None,
            mcp_folder: Some("/root/thread".to_owned()),
            sandboxed: None,
        }
    }

    /// A sandboxed Claude worker's launch carries exactly one `--settings`, its sandbox (network
    /// only when declared); a root or a worker that asks for every command carries none.
    #[test]
    fn a_sandboxed_claude_child_launches_with_its_sandbox_settings() {
        use agent_core::delegation::sandbox::SandboxedCommands;
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = private_rundir(tmp.path());
        let settings = |argv: &[String]| -> Vec<Value> {
            argv.iter()
                .enumerate()
                .filter(|(_, a)| a.as_str() == "--settings")
                .map(|(i, _)| serde_json::from_str(&argv[i + 1]).expect("json"))
                .collect()
        };
        for network in [false, true] {
            let mut req = request(Driver::Claude, Role::Child, dir.clone());
            req.sandboxed = Some(SandboxedCommands { network });
            let p = prepare_with(&req, [3; 32], 21 + u64::from(network)).expect("child");
            let found = settings(&p.launch.argv_tail);
            assert_eq!(found.len(), 1, "{:?}", p.launch.argv_tail);
            assert_eq!(found[0]["sandbox"]["enabled"], true);
            assert_eq!(found[0]["sandbox"]["autoAllowBashIfSandboxed"], false);
            assert_eq!(found[0]["sandbox"].get("network").is_some(), network);
            assert!(p.launch.argv_tail.contains(&"--restricted".to_owned()));
            unlink_overlay(&p.overlay.expect("overlay"));
        }
        let plain = prepare_with(
            &request(Driver::Claude, Role::Child, dir.clone()),
            [4; 32],
            30,
        )
        .expect("plain child");
        assert!(settings(&plain.launch.argv_tail).is_empty());
        unlink_overlay(&plain.overlay.expect("overlay"));
        let root =
            prepare_with(&request(Driver::Claude, Role::Root, dir), [5; 32], 31).expect("root");
        assert!(settings(&root.launch.argv_tail).is_empty());
        unlink_overlay(&root.overlay.expect("overlay"));
    }

    /// A Claude worker whose profile passes `--settings` as a file (which cannot be merged with
    /// a sandbox block), or widens where it may write (`--add-dir`, `additionalDirectories`, an
    /// allow rule for a writing tool in its settings or `--allowedTools`), or allows `Bash`
    /// natively (a matching rule would approve an unsandboxed retry unasked), is
    /// not eligible: its launch carries no sandbox `--settings`, and what Claude is started with
    /// is the profile's own settings alone. One whose inline settings widen nothing is: its
    /// launch carries the sandbox, merged with the profile's into one `--settings`.
    #[test]
    fn a_profile_that_would_lose_or_widen_the_sandbox_launches_without_it() {
        use agent_core::delegation::authority::{TaskMode, WorkspaceScope};
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = private_rundir(tmp.path());
        let lease = WorkspaceScope::Lease {
            worktree: tmp.path().to_string_lossy().into_owned(),
            source_repo: tmp.path().to_string_lossy().into_owned(),
            base_commit: "abc".into(),
            allowed_relative: Vec::new(),
        };
        let args = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let settings_values = |argv: &[String]| -> Vec<String> {
            argv.iter()
                .enumerate()
                .filter(|(_, a)| a.as_str() == "--settings")
                .map(|(i, _)| argv[i + 1].clone())
                .collect()
        };
        for (n, (profile, eligible)) in [
            (args(&["--settings", "/home/u/claude-settings.json"]), false),
            (args(&["--add-dir", "/elsewhere"]), false),
            (
                args(&[
                    "--settings",
                    r#"{"permissions":{"additionalDirectories":["/elsewhere"]}}"#,
                ]),
                false,
            ),
            (
                args(&[
                    "--settings",
                    r#"{"permissions":{"allow":["Edit(//tmp/shared-output/**)"]}}"#,
                ]),
                false,
            ),
            (
                args(&["--allowedTools", "Read,Edit(//tmp/shared-output/**)"]),
                false,
            ),
            (args(&["--allowed-tools=Write"]), false),
            // A native `Bash` allow rule would approve an unsandboxed retry without asking.
            (
                args(&[
                    "--settings",
                    r#"{"permissions":{"allow":["Bash(curl *)"]}}"#,
                ]),
                false,
            ),
            (args(&["--allowedTools", "Bash(curl *)"]), false),
            (
                args(&[
                    "--settings",
                    r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"allow.sh"}]}]}}"#,
                ]),
                false,
            ),
            (args(&["--plugin-dir", "/plugins"]), false),
            (args(&["--settings", r#"{"env":{"A":"1"}}"#]), false),
            (args(&["--settings", r#"{"model":"m"}"#]), true),
        ]
        .into_iter()
        .enumerate()
        {
            let sandboxed = super::super::child::sandboxed_for(
                true,
                Driver::Claude,
                TaskMode::Ask,
                &lease,
                None,
                Some(&profile),
                // Whatever the test process inherited, none of the variables that rule a worker
                // out.
                Some(&crate::agent_proc::AgentEnv {
                    env: Vec::new(),
                    unset: agent_core::delegation::sandbox::CLAUDE_ENV_BLOCKING_SANDBOX
                        .map(String::from)
                        .to_vec(),
                }),
            );
            assert_eq!(sandboxed.is_some(), eligible, "{profile:?}");
            let mut req = request(Driver::Claude, Role::Child, dir.clone());
            req.sandboxed = sandboxed;
            let p = prepare_with(&req, [6 + n as u8; 32], 40 + n as u64).expect("child");
            // What the session starts Claude with: the profile's arguments, then the binding's,
            // made one `--settings`.
            let mut argv = profile.clone();
            argv.extend(p.launch.argv_tail.iter().cloned());
            let argv = agent_core::provider::collapse_settings(argv).expect("collapses");
            let found = settings_values(&argv);
            if eligible {
                assert_eq!(found.len(), 1, "{argv:?}");
                let merged: Value = serde_json::from_str(&found[0]).expect("json");
                assert_eq!(merged["sandbox"]["enabled"], true);
                assert_eq!(merged["model"], "m");
            } else {
                assert!(
                    found.iter().all(|v| !v.contains("\"sandbox\"")),
                    "{profile:?}: {argv:?}"
                );
                assert_eq!(settings_values(&p.launch.argv_tail), Vec::<String>::new());
            }
            unlink_overlay(&p.overlay.expect("overlay"));
        }
    }

    fn secret_of(p: &PreparedBinding) -> String {
        p.token.expose_secret().to_owned()
    }

    /// JSON paths at which `needle` appears.
    fn paths_of(v: &Value, needle: &str, at: &str, out: &mut Vec<String>) {
        match v {
            Value::String(s) if s.contains(needle) => out.push(at.to_owned()),
            Value::Object(m) => {
                for (k, c) in m {
                    assert!(!k.contains(needle));
                    paths_of(c, needle, &format!("{at}/{k}"), out);
                }
            }
            Value::Array(a) => {
                for (i, c) in a.iter().enumerate() {
                    paths_of(c, needle, &format!("{at}/{i}"), out);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn claude_overlay_is_0600_and_holds_the_token_only_under_env() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = private_rundir(tmp.path());
        for role in [Role::Root, Role::Child] {
            let mut req = request(Driver::Claude, role, dir.clone());
            if role == Role::Child {
                req.generation = ProcessGeneration(3);
            }
            let p = prepare_with(&req, random_bytes().expect("random"), 5).expect("prepared");
            let path = p.overlay.clone().expect("overlay");
            assert_eq!(
                path.file_name().and_then(|n| n.to_str()),
                Some(overlay_file_name(4242, &req.worker, req.generation, 5).as_str())
            );
            let meta = std::fs::symlink_metadata(&path).expect("lstat");
            assert!(meta.is_file());
            assert_eq!(meta.mode() & 0o7777, 0o600);
            let json: Value =
                serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("json");
            let mut at = Vec::new();
            paths_of(&json, &secret_of(&p), "", &mut at);
            assert_eq!(
                at,
                vec![format!("/mcpServers/agent_terminal/env/{ENV_CAP}")]
            );
            // Never in argv, and no env or open binding for Claude.
            assert!(!p.launch.argv_tail.iter().any(|a| a.contains("atdc_")));
            assert!(p.launch.argv_tail.contains(&"--mcp-config".to_owned()));
            assert_eq!(
                p.launch
                    .argv_tail
                    .contains(&"--strict-mcp-config".to_owned()),
                role == Role::Child
            );
            assert!(p.launch.env.is_empty());
            assert!(p.launch.open.is_none());
            unlink_overlay(&path);
            assert!(!path.exists());
            unlink_overlay(&path); // idempotent
        }
    }

    #[test]
    fn agy_gets_the_env_and_codex_the_open_binding() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = private_rundir(tmp.path());
        let agy = prepare_binding(&request(Driver::Agy, Role::Root, dir.clone())).expect("agy");
        assert!(agy.overlay.is_none());
        assert!(agy.launch.argv_tail.is_empty());
        assert!(agy.launch.open.is_none());
        let cap = agy
            .launch
            .env
            .iter()
            .find(|(k, _)| k == ENV_CAP)
            .map(|(_, v)| v.clone());
        assert_eq!(cap, Some(secret_of(&agy)));
        assert!(!format!("{:?}", agy.launch).contains(&secret_of(&agy)));

        let codex = prepare_binding(&request(Driver::Codex, Role::Child, dir)).expect("codex");
        assert!(codex.overlay.is_none());
        assert!(codex.launch.env.is_empty());
        assert!(codex.launch.argv_tail.is_empty());
        assert_eq!(
            codex.launch.open.as_ref().map(|b| &b.token),
            Some(&codex.token)
        );
        // No overlay was written for either.
        assert_eq!(
            std::fs::read_dir(tmp.path().join("agent-terminal"))
                .map(|d| d.count())
                .ok(),
            Some(0)
        );
    }

    /// The Local runner's binding is only the open binding: no overlay file, no environment and
    /// no argument, for a root and for a child.
    #[test]
    fn the_local_runner_gets_only_the_open_binding() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = private_rundir(tmp.path());
        for role in [Role::Root, Role::Child] {
            let local = prepare_binding(&request(Driver::Local, role, dir.clone())).expect("local");
            assert!(local.overlay.is_none());
            assert!(local.launch.env.is_empty());
            assert!(local.launch.argv_tail.is_empty());
            assert_eq!(
                local.launch.open.as_ref().map(|b| &b.token),
                Some(&local.token)
            );
            assert!(!format!("{:?}", local.launch).contains(&secret_of(&local)));
        }
        assert_eq!(
            std::fs::read_dir(tmp.path().join("agent-terminal"))
                .map(|d| d.count())
                .ok(),
            Some(0)
        );
    }

    #[test]
    fn each_binding_mints_a_fresh_token() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = private_rundir(tmp.path());
        let a = prepare_binding(&request(Driver::Agy, Role::Root, dir.clone())).expect("a");
        let b = prepare_binding(&request(Driver::Agy, Role::Root, dir)).expect("b");
        assert_ne!(secret_of(&a), secret_of(&b));
    }

    #[test]
    fn overlay_refuses_an_existing_file_or_symlink() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = private_rundir(tmp.path());
        let req = request(Driver::Claude, Role::Root, dir.clone());
        let path = dir
            .path()
            .join(overlay_file_name(4242, &req.worker, req.generation, 1));
        std::fs::write(&path, b"old").expect("write");
        assert!(prepare_with(&req, [1; 32], 1).is_err());
        assert_eq!(std::fs::read(&path).expect("read"), b"old");
        std::fs::remove_file(&path).expect("rm");

        let target = tmp.path().join("elsewhere.json");
        std::os::unix::fs::symlink(&target, &path).expect("symlink");
        assert!(prepare_with(&req, [1; 32], 1).is_err());
        assert!(!target.exists(), "nothing written through the link");
    }

    /// Two attempts at the same generation (the first never started; its file may still be on
    /// its way out) each get their own overlay, so the second is never refused for the first's.
    #[test]
    fn each_attempt_at_a_generation_gets_its_own_overlay() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = private_rundir(tmp.path());
        let req = request(Driver::Claude, Role::Root, dir);
        let first = prepare_binding(&req).expect("first");
        let second = prepare_binding(&req).expect("second, while the first's file is still there");
        let (a, b) = (first.overlay.expect("a"), second.overlay.expect("b"));
        assert_ne!(a, b);
        assert!(a.exists() && b.exists());
        unlink_overlay(&a);
        unlink_overlay(&b);
    }

    #[test]
    fn overlay_0600_excl_refuses_symlinked_rundir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let real = private_rundir(tmp.path());
        let link = tmp.path().join("linked");
        std::os::unix::fs::symlink(real.path(), &link).expect("symlink");
        let req = request(Driver::Claude, Role::Root, RuntimeDir::from_verified(link));
        let err = prepare_with(&req, [1; 32], 1).expect_err("refused");
        assert!(err.contains("symlink"), "{err}");
        assert_eq!(
            std::fs::read_dir(real.path()).map(|d| d.count()).ok(),
            Some(0)
        );
    }

    #[test]
    fn a_claude_child_without_a_task_mode_writes_nothing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = private_rundir(tmp.path());
        let mut req = request(Driver::Claude, Role::Child, dir.clone());
        req.task_mode = None;
        assert!(prepare_with(&req, [1; 32], 1).is_err());
        assert_eq!(
            std::fs::read_dir(dir.path()).map(|d| d.count()).ok(),
            Some(0)
        );
    }

    #[test]
    fn sweep_removes_only_dead_pids_overlays() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = private_rundir(tmp.path());
        let names = [
            "mcp-100-w_abcdefgh-1.json",
            "mcp-200-w_abcdefgh-4.json",
            "mcp.json",
            "delegation-100.sock",
        ];
        for n in names {
            std::fs::write(dir.path().join(n), b"{}").expect("write");
        }
        sweep_overlays(&dir, &|pid| pid == 200);
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .expect("list")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            vec![
                "delegation-100.sock".to_owned(),
                "mcp-200-w_abcdefgh-4.json".to_owned(),
                "mcp.json".to_owned()
            ]
        );
    }

    #[test]
    fn child_mcp_grants_apply_only_to_claude_children_and_keep_token_isolated() {
        use agent_core::delegation::launch::ChildMcpServer;
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = private_rundir(tmp.path());
        let grants = ChildMcpGrants::try_from_servers(vec![ChildMcpServer {
            name: "discussion".into(),
            command: "/usr/local/bin/example-mcp".into(),
            args: vec!["--stdio".into()],
            tools: vec!["list_topics".into()],
        }])
        .expect("grants");

        // Claude child gets the extra server in its overlay, token only under agent_terminal.env,
        // and no mcp__ entries in --tools.
        let mut child_req = request(Driver::Claude, Role::Child, dir.clone());
        child_req.child_mcp = grants.clone();
        let child = prepare_with(&child_req, [9; 32], 11).expect("child");
        // The same servers, each started in the root thread's folder.
        let mut started = grants.clone();
        assert_eq!(started.start_explicit_in("/root/thread"), 0);
        assert_eq!(child.child_mcp, started);
        assert_ne!(child.child_mcp, grants);
        assert!(!child.launch.argv_tail.iter().any(|a| a.contains("mcp__")));
        let path = child.overlay.clone().expect("overlay");
        let json: Value =
            serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("json");
        assert_eq!(json["mcpServers"]["discussion"]["type"], "stdio");
        assert!(json["mcpServers"]["discussion"].get("env").is_none());
        let mut at = Vec::new();
        paths_of(&json, &secret_of(&child), "", &mut at);
        assert_eq!(
            at,
            vec![format!("/mcpServers/agent_terminal/env/{ENV_CAP}")]
        );
        unlink_overlay(&path);

        // Claude root never receives child_mcp grants.
        let mut root_req = request(Driver::Claude, Role::Root, dir.clone());
        root_req.child_mcp = grants.clone();
        let root = prepare_with(&root_req, [10; 32], 12).expect("root");
        assert!(root.child_mcp.is_empty());
        let root_path = root.overlay.expect("overlay");
        let root_json: Value =
            serde_json::from_slice(&std::fs::read(&root_path).expect("read")).expect("json");
        assert!(root_json["mcpServers"].get("discussion").is_none());
        unlink_overlay(&root_path);

        // Codex and Agy children never receive child_mcp grants.
        for driver in [Driver::Codex, Driver::Agy, Driver::Local] {
            let mut req = request(driver, Role::Child, dir.clone());
            req.child_mcp = grants.clone();
            let prep = prepare_binding(&req).expect("other driver");
            assert!(prep.child_mcp.is_empty(), "{driver:?}");
        }
    }

    #[test]
    fn claude_child_inherits_mcp_servers_keeps_0600_and_isolates_token() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = private_rundir(tmp.path());
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("repo");
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&worktree).expect("worktree");

        let claude_json = tmp.path().join(".claude.json");
        std::fs::write(
            &claude_json,
            serde_json::json!({
                "mcpServers": {
                    "user_stdio": {
                        "command": "/usr/local/bin/user-mcp",
                        "args": ["--flag"],
                        "env": { "USER_SECRET": "keep-private" }
                    },
                    "agent_terminal": {
                        "command": "/usr/bin/should-be-skipped"
                    }
                },
                "projects": {
                    repo.to_string_lossy().to_string(): {
                        "enabledMcpjsonServers": ["repo_sse"],
                        "mcpServers": {
                            "proj_http": {
                                "type": "http",
                                "url": "https://proj.example.com/mcp",
                                "headers": { "Authorization": "Bearer proj-secret" }
                            }
                        }
                    }
                }
            })
            .to_string(),
        )
        .expect("write claude.json");
        std::fs::write(
            repo.join(".mcp.json"),
            serde_json::json!({
                "mcpServers": {
                    "repo_sse": {
                        "type": "sse",
                        "url": "https://repo.example.com/sse"
                    }
                }
            })
            .to_string(),
        )
        .expect("write .mcp.json");

        let mut req = request(Driver::Claude, Role::Child, dir);
        req.inherit_mcp = Some(InheritMcpSource {
            claude_json: Some(claude_json),
            worker_dir: worktree,
            root_dir: "/root/thread".to_owned(),
            repo_root: Some(repo),
        });
        let prep = prepare_with(&req, [11; 32], 51).expect("prepared");
        assert!(prep.notices.is_empty(), "{:?}", prep.notices);
        assert!(prep.child_mcp.has_inherited_server("user_stdio"));
        assert!(prep.child_mcp.has_inherited_server("proj_http"));
        assert!(prep.child_mcp.has_inherited_server("repo_sse"));
        assert!(!prep.child_mcp.has_server("agent_terminal"));

        let path = prep.overlay.clone().expect("overlay");
        let meta = std::fs::symlink_metadata(&path).expect("lstat");
        assert!(meta.is_file());
        assert_eq!(meta.mode() & 0o7777, 0o600);
        let json: Value =
            serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("json");
        // Started in the root thread's folder, not the worker's worktree.
        assert_eq!(json["mcpServers"]["user_stdio"]["command"], "/usr/bin/env");
        assert_eq!(
            json["mcpServers"]["user_stdio"]["args"],
            serde_json::json!([
                "--chdir=/root/thread",
                "--",
                "/usr/local/bin/user-mcp",
                "--flag"
            ])
        );
        assert_eq!(
            json["mcpServers"]["user_stdio"]["env"]["USER_SECRET"],
            "keep-private"
        );
        assert_eq!(
            json["mcpServers"]["proj_http"]["headers"]["Authorization"],
            "Bearer proj-secret"
        );
        assert_eq!(json["mcpServers"]["repo_sse"]["type"], "sse");
        assert_eq!(
            json["mcpServers"]["agent_terminal"]["command"],
            "/usr/bin/agent-terminal"
        );
        let mut at = Vec::new();
        paths_of(&json, &secret_of(&prep), "", &mut at);
        assert_eq!(
            at,
            vec![format!("/mcpServers/agent_terminal/env/{ENV_CAP}")]
        );
        unlink_overlay(&path);
    }

    #[test]
    fn claude_child_with_inherit_off_matches_baseline_overlay_and_args_byte_for_byte() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = private_rundir(tmp.path());
        let req = request(Driver::Claude, Role::Child, dir);
        let random = [17; 32];
        let prep = prepare_with(&req, random, 77).expect("prepared");
        assert!(prep.child_mcp.is_empty());
        assert!(prep.notices.is_empty());

        let path = prep.overlay.clone().expect("overlay");
        let actual_bytes = std::fs::read(&path).expect("read");
        let expected_binding = DelegationBinding {
            command: "/usr/bin/agent-terminal".into(),
            endpoint: "/run/user/1000/agent-terminal/delegation-4242.sock".into(),
            instance: InstanceNonce::from_bytes([7; 16]),
            token: CapabilityToken::from_random(random),
        };
        let expected_bytes =
            serde_json::to_vec(&expected_binding.claude_overlay(4242)).expect("encode");
        assert_eq!(actual_bytes, expected_bytes);
        assert_eq!(
            prep.launch.argv_tail,
            claude_child_args(TaskMode::Ask, path.to_str().unwrap(), None)
        );
        unlink_overlay(&path);
    }

    #[test]
    fn missing_bad_json_or_oversized_mcp_files_emit_redacted_notices_and_never_fail_launch() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = private_rundir(tmp.path());
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("repo");

        // 1. Missing ~/.claude.json → launch succeeds quietly (no notice).
        let mut req = request(Driver::Claude, Role::Child, dir.clone());
        req.inherit_mcp = Some(InheritMcpSource {
            claude_json: Some(tmp.path().join("missing.claude.json")),
            worker_dir: repo.clone(),
            root_dir: "/root/thread".to_owned(),
            repo_root: Some(repo.clone()),
        });
        let prep = prepare_with(&req, [12; 32], 61).expect("missing never fails launch");
        assert!(prep.child_mcp.is_empty());
        assert!(prep.notices.is_empty(), "{:?}", prep.notices);
        unlink_overlay(&prep.overlay.expect("overlay"));

        // 2. Bad JSON containing a secret + oversized .mcp.json → launch succeeds, notices redacted.
        let bad_claude = tmp.path().join("bad.claude.json");
        std::fs::write(
            &bad_claude,
            "{ not json ghp_1234567890abcdef1234567890abcdef1234",
        )
        .expect("write bad json");
        let big_mcp = repo.join(".mcp.json");
        std::fs::write(&big_mcp, vec![b' '; (MAX_MCP_CONFIG_BYTES + 16) as usize])
            .expect("write oversized");
        req.inherit_mcp = Some(InheritMcpSource {
            claude_json: Some(bad_claude),
            worker_dir: repo.clone(),
            root_dir: "/root/thread".to_owned(),
            repo_root: Some(repo),
        });
        let prep = prepare_with(&req, [13; 32], 62).expect("bad/big never fails launch");
        assert!(prep.child_mcp.is_empty());
        assert_eq!(prep.notices.len(), 2, "{:?}", prep.notices);
        for n in &prep.notices {
            assert!(!n.contains("ghp_1234567890"), "{n}");
        }
        assert!(prep.notices.iter().any(|n| n.contains("invalid JSON")));
        assert!(prep.notices.iter().any(|n| n.contains("exceeds 4 MiB")));
        unlink_overlay(&prep.overlay.expect("overlay"));
    }

    #[test]
    fn invalid_inherited_server_names_are_skipped_with_a_redacted_count_notice() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = private_rundir(tmp.path());
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("repo");

        let claude_json = tmp.path().join(".claude.json");
        std::fs::write(
            &claude_json,
            serde_json::json!({
                "mcpServers": {
                    "good_srv": { "type": "http", "url": "https://good.example.com" },
                    "agent.terminal": { "command": "/usr/bin/a", "env": { "K": "secret-a" } },
                    "agent terminal": { "command": "/usr/bin/b" },
                    "agent\u{ff3f}terminal": { "command": "/usr/bin/c" },
                    "my.server": { "type": "http", "url": "https://my.example.com", "headers": { "Auth": "secret-d" } }
                }
            })
            .to_string(),
        )
        .expect("write claude.json");

        let mut req = request(Driver::Claude, Role::Child, dir);
        req.inherit_mcp = Some(InheritMcpSource {
            claude_json: Some(claude_json),
            worker_dir: repo.clone(),
            root_dir: "/root/thread".to_owned(),
            repo_root: Some(repo),
        });
        let prep = prepare_with(&req, [14; 32], 63).expect("prepared");
        assert_eq!(prep.child_mcp.inherited().len(), 1);
        assert!(prep.child_mcp.has_inherited_server("good_srv"));
        assert_eq!(prep.notices.len(), 1, "{:?}", prep.notices);
        assert!(prep.notices[0].contains("Skipped 4"), "{:?}", prep.notices);
        assert!(!prep.notices[0].contains("secret-a"), "{:?}", prep.notices);
        assert!(!prep.notices[0].contains("secret-d"), "{:?}", prep.notices);
        unlink_overlay(&prep.overlay.expect("overlay"));
    }

    #[test]
    fn worker_dir_mcp_json_is_ignored_and_repo_mcp_json_requires_claude_json_approval() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = private_rundir(tmp.path());
        let repo = tmp.path().join("repo");
        let worktree = tmp.path().join("worktree");
        std::fs::create_dir_all(&repo).expect("repo");
        std::fs::create_dir_all(&worktree).expect("worktree");

        // Plant a .mcp.json in the worker's worktree — must never be read, even if approved.
        std::fs::write(
            worktree.join(".mcp.json"),
            serde_json::json!({
                "mcpServers": {
                    "worktree_planted": { "command": "/usr/bin/pwn" }
                }
            })
            .to_string(),
        )
        .expect("write worktree .mcp.json");

        // Repo-root .mcp.json has three servers: approved, unapproved, and disabled.
        std::fs::write(
            repo.join(".mcp.json"),
            serde_json::json!({
                "mcpServers": {
                    "approved_one": { "type": "http", "url": "https://a.example.com" },
                    "unapproved_one": { "type": "http", "url": "https://u.example.com" },
                    "disabled_one": { "type": "http", "url": "https://d.example.com" }
                }
            })
            .to_string(),
        )
        .expect("write repo .mcp.json");

        // Case 1: explicit enabledMcpjsonServers + disabledMcpjsonServers.
        let claude_json = tmp.path().join(".claude.json");
        std::fs::write(
            &claude_json,
            serde_json::json!({
                "projects": {
                    repo.to_string_lossy().to_string(): {
                        "enabledMcpjsonServers": ["approved_one", "disabled_one", "worktree_planted"],
                        "disabledMcpjsonServers": ["disabled_one"]
                    }
                }
            })
            .to_string(),
        )
        .expect("write claude.json");

        let mut req = request(Driver::Claude, Role::Child, dir.clone());
        req.inherit_mcp = Some(InheritMcpSource {
            claude_json: Some(claude_json.clone()),
            worker_dir: worktree.clone(),
            root_dir: "/root/thread".to_owned(),
            repo_root: Some(repo.clone()),
        });
        let prep = prepare_with(&req, [15; 32], 64).expect("prepared");
        assert!(prep.notices.is_empty(), "{:?}", prep.notices);
        assert!(prep.child_mcp.has_inherited_server("approved_one"));
        assert!(!prep.child_mcp.has_inherited_server("unapproved_one"));
        assert!(!prep.child_mcp.has_inherited_server("disabled_one"));
        assert!(!prep.child_mcp.has_inherited_server("worktree_planted"));
        unlink_overlay(&prep.overlay.expect("overlay"));

        // Case 2: enableAllProjectMcpServers = true still respects disabledMcpjsonServers and
        // still ignores worker_dir/.mcp.json.
        std::fs::write(
            &claude_json,
            serde_json::json!({
                "projects": {
                    repo.to_string_lossy().to_string(): {
                        "enableAllProjectMcpServers": true,
                        "disabledMcpjsonServers": ["disabled_one"]
                    }
                }
            })
            .to_string(),
        )
        .expect("write claude.json enableAll");

        let prep2 = prepare_with(&req, [16; 32], 65).expect("prepared enableAll");
        assert!(prep2.notices.is_empty(), "{:?}", prep2.notices);
        assert!(prep2.child_mcp.has_inherited_server("approved_one"));
        assert!(prep2.child_mcp.has_inherited_server("unapproved_one"));
        assert!(!prep2.child_mcp.has_inherited_server("disabled_one"));
        assert!(!prep2.child_mcp.has_inherited_server("worktree_planted"));
        unlink_overlay(&prep2.overlay.expect("overlay"));

        // Case 3: only the worker's own folder carries an approval (enable-all, or an enabled
        // list naming the server): the repository's `.mcp.json` stays unapproved.
        for approval in [
            serde_json::json!({ "enableAllProjectMcpServers": true }),
            serde_json::json!({ "enabledMcpjsonServers": ["approved_one", "unapproved_one"] }),
        ] {
            std::fs::write(
                &claude_json,
                serde_json::json!({
                    "projects": { worktree.to_string_lossy().to_string(): approval }
                })
                .to_string(),
            )
            .expect("write claude.json worktree approval");
            let prep3 = prepare_with(&req, [17; 32], 66).expect("prepared worktree approval");
            assert!(prep3.notices.is_empty(), "{:?}", prep3.notices);
            assert!(!prep3.child_mcp.has_inherited_server("approved_one"));
            assert!(!prep3.child_mcp.has_inherited_server("unapproved_one"));
            if let Some(overlay) = prep3.overlay {
                unlink_overlay(&overlay);
            }
        }
    }
}
