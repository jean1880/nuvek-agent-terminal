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
    claude_child_args, claude_parent_args, overlay_file_name, overlay_sweep_candidate,
    ChildMcpGrants,
};
use agent_core::delegation::{CapabilityToken, DelegationBinding};

use super::rundir;
use super::seam::{BindingRequest, LaunchBinding, PreparedBinding, Role, RuntimeDir};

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
    let applied_child_mcp = if req.driver == Driver::Claude && req.role == Role::Child {
        req.child_mcp.clone()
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
        assert_eq!(child.child_mcp, grants);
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
}
