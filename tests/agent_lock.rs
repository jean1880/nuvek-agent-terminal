#![cfg(target_os = "linux")]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use agent_core::agent_lock::{Plan, SET_VARIABLES};
use agent_kit::agent_lock::{check, prepare, Request};

/// A home folder with a project, a key and a socket in it.
struct Home {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    project: PathBuf,
}

impl Home {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(tmp.path()).unwrap().join("u");
        let project = home.join("git/app");
        for dir in [".claude", ".ssh", "git/app"] {
            std::fs::create_dir_all(home.join(dir)).unwrap();
        }
        std::fs::write(home.join(".ssh/id_test"), "key").unwrap();
        std::fs::write(home.join("notes"), "notes").unwrap();
        let copies = tmp.path().join("copies");
        std::fs::create_dir(&copies).unwrap();
        for (copy, text) in [("empty", ""), ("settings", "{}"), ("state", "{}")] {
            std::fs::write(copies.join(copy), text).unwrap();
        }
        Self {
            _tmp: tmp,
            home,
            project,
        }
    }

    fn environ(&self) -> Vec<(OsString, OsString)> {
        vec![
            ("HOME".into(), self.home.clone().into()),
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
        ]
        .into_iter()
        .chain(SET_VARIABLES.map(|(name, value)| (name.into(), value.into())))
        .collect()
    }

    fn plan(&self, folder: &Path) -> Plan {
        let copies = self._tmp.path().join("copies");
        prepare(&Request {
            folder,
            home: &self.home,
            config: &self.home.join(".claude"),
            state_file: &self.home.join(".claude.json"),
            helper: Path::new(env!("CARGO_BIN_EXE_agent-terminal")),
            empty: &copies.join("empty"),
            sign_in_copy: None,
            settings_copy: Some(&copies.join("settings")),
            state_copy: &copies.join("state"),
        })
        .unwrap()
    }

    fn free(&self, folder: &Path, script: &str) -> Output {
        Command::new("bash")
            .args(["-c", script])
            .current_dir(folder)
            .env_clear()
            .envs(self.environ())
            .output()
            .unwrap()
    }

    fn locked(&self, folder: &Path, script: &str) -> Output {
        let command = ["bash", "-c", script].map(str::to_owned);
        let argv = self.plan(folder).argv(&command, false);
        Command::new(&argv[0])
            .args(&argv[1..])
            .env_clear()
            .envs(self.environ())
            .output()
            .unwrap()
    }
}

/// Returns whether the lock can hold on this computer.
fn lockable(home: &Home) -> bool {
    if !["/usr/bin/bwrap", "/usr/local/bin/bwrap"]
        .iter()
        .any(|p| Path::new(p).is_file())
    {
        eprintln!("bubblewrap is not installed; skipping");
        return false;
    }
    let bare = Command::new("bwrap")
        .args(["--unshare-user", "--disable-userns", "--ro-bind", "/", "/"])
        .args(["--tmpfs", "/tmp", "true"])
        .output();
    if !bare.is_ok_and(|out| out.status.success()) {
        eprintln!("bubblewrap cannot make a lock here; skipping");
        return false;
    }
    let held = check(
        &home.plan(&home.project),
        &["true".to_owned()],
        &home.environ(),
    );
    if let Err(why) = &held {
        assert!(
            why.contains("Landlock"),
            "the lock does not hold although bubblewrap works: {why}"
        );
        eprintln!("this kernel has no Landlock; skipping");
    }
    held.is_ok()
}

fn said(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn a_locked_command_writes_in_the_project_only_and_reads_no_key() {
    let home = Home::new();
    if !lockable(&home) {
        return;
    }
    let out = home.locked(&home.project, "echo x > inside && cat inside ~/notes");
    assert!(out.status.success(), "{}", said(&out));
    assert!(home.project.join("inside").is_file());
    let escape = "echo x > ~/escape";
    let out = home.locked(&home.project, escape);
    assert!(
        said(&out).contains("Read-only file system"),
        "{}",
        said(&out)
    );
    assert!(!home.home.join("escape").exists());
    assert!(home.free(&home.project, escape).status.success());
    assert!(home.home.join("escape").exists(), "the control writes");
    let key = "cat ~/.ssh/id_test";
    assert!(!home.locked(&home.project, key).status.success());
    assert!(home.free(&home.project, key).status.success());
}

#[test]
fn a_locked_command_reaches_no_other_port_and_no_socket() {
    let home = Home::new();
    if !lockable(&home) {
        return;
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let connect = format!("exec 3<>/dev/tcp/127.0.0.1/{port}");
    assert!(home.free(&home.project, &connect).status.success());
    let out = home.locked(&home.project, &connect);
    assert!(said(&out).contains("Permission denied"), "{}", said(&out));

    let sockets = [home.home.join("s"), home.project.join("s")];
    let _bound = sockets
        .each_ref()
        .map(|at| std::os::unix::net::UnixListener::bind(at).unwrap());
    for at in &sockets {
        let script = format!(
            "python3 -c 'import socket; socket.socket(socket.AF_UNIX).connect(\"{}\")'",
            at.display()
        );
        if !home.free(&home.project, &script).status.success() {
            eprintln!("python3 is not installed; skipping the sockets");
            return;
        }
        assert!(
            !home.locked(&home.project, &script).status.success(),
            "{}",
            at.display()
        );
    }
}

#[test]
fn a_socket_made_after_the_start_is_closed_where_the_kernel_can_close_it() {
    let home = Home::new();
    if !lockable(&home) {
        return;
    }
    let connect = "python3 -c 'import socket; \
        socket.socket(socket.AF_UNIX).connect(\"late\")'";
    let script = format!("echo > up; until [ -S late ]; do sleep 0.05; done; {connect}");
    let command = ["bash", "-c", &script].map(str::to_owned);
    let argv = home.plan(&home.project).argv(&command, false);
    let child = Command::new(&argv[0])
        .args(&argv[1..])
        .env_clear()
        .envs(home.environ())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    while !home.project.join("up").exists() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let _bound = std::os::unix::net::UnixListener::bind(home.project.join("late")).unwrap();
    let out = child.wait_with_output().unwrap();
    if !home.free(&home.project, connect).status.success() {
        eprintln!("python3 is not installed; skipping the socket");
        return;
    }
    if out.status.success() {
        eprintln!("this kernel's Landlock has no rule for sockets");
    } else {
        assert!(said(&out).contains("Permission denied"), "{}", said(&out));
    }
}

#[test]
fn a_locked_command_sees_of_claudes_files_only_what_its_thread_needs() {
    let home = Home::new();
    if !lockable(&home) {
        return;
    }
    let text = "private-words";
    for file in [
        ".claude/projects/-other/session.jsonl",
        ".claude/backups/state",
        ".claude/history.jsonl",
        ".claude/settings.json",
        ".claude/.credentials.json",
        ".claude.json",
        ".claude.json.backup",
        ".secrets/token",
    ] {
        let at = home.home.join(file);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(at, text).unwrap();
        let look = format!("grep -q {text} ~/{file}");
        assert!(
            home.free(&home.project, &look).status.success(),
            "{file}: the control reads"
        );
        assert!(
            !home.locked(&home.project, &look).status.success(),
            "{file}"
        );
    }
    std::fs::create_dir_all(home.home.join(".claude/skills/s")).unwrap();
    std::fs::write(home.home.join(".claude/skills/s/SKILL.md"), text).unwrap();
    let wanted = format!("grep -q {text} ~/.claude/skills/s/SKILL.md && echo x > ~/.claude/new");
    let out = home.locked(&home.project, &wanted);
    assert!(out.status.success(), "{}", said(&out));
    assert!(!home.home.join(".claude/new").exists(), "kept in memory");
}

const COMMIT: &str = "git -c user.name=t -c user.email=t@example.com commit -qm";

/// Makes a repository with a linked worktree, a nested repository and a folder of hooks.
fn repository(home: &Home) -> [PathBuf; 2] {
    let setup = format!(
        "git init -q . && mkdir -p .husky a/inner && echo one > f && echo one > .husky/pre-commit \
         && echo > shared.cfg && git add . && {COMMIT} one \
         && git config core.hooksPath .husky && git config include.path ../shared.cfg \
         && git worktree add -q ../side && git init -q a/inner && mkdir -p ../side/a/inner \
         && git init -q ../side/a/inner"
    );
    let out = home.free(&home.project, &setup);
    assert!(out.status.success(), "{}", said(&out));
    [home.project.clone(), home.home.join("git/side")]
}

#[test]
fn a_locked_command_reads_the_repository_and_sees_a_commit_made_outside() {
    let home = Home::new();
    if !lockable(&home) {
        return;
    }
    for folder in repository(&home) {
        let script = "echo changed > f && git status --short f && git diff --stat && git log \
             --format=%s -1 && echo > up && until [ -e go ]; do sleep 0.05; done; git log \
             --format=%s -1; cat .husky/pre-commit";
        let command = ["bash", "-c", script].map(str::to_owned);
        let argv = home.plan(&folder).argv(&command, false);
        let child = Command::new(&argv[0])
            .args(&argv[1..])
            .env_clear()
            .envs(home.environ())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !folder.join("up").exists() && std::time::Instant::now() < limit {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let commit = home.free(
            &folder,
            &format!("git -c core.hooksPath=/dev/null add f && {COMMIT} outside --no-verify"),
        );
        std::fs::write(folder.join("go"), "").unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(commit.status.success(), "{}", said(&commit));
        let text = said(&out);
        for wanted in [" M f\n", "1 file changed", "\none\n", "\noutside\none\n"] {
            assert!(text.contains(wanted), "{wanted:?} in {text}");
        }
    }
}

#[test]
fn a_locked_command_changes_nothing_git_would_run_or_read_as_settings() {
    let home = Home::new();
    if !lockable(&home) {
        return;
    }
    for folder in repository(&home) {
        for script in [
            format!("echo two > f && git add f && {COMMIT} two --no-verify"),
            "git config core.pager sh".to_owned(),
            "echo x > \"$(git rev-parse --git-common-dir)/hooks/post-commit\"".to_owned(),
            "echo x > \"$(git rev-parse --git-common-dir)/info/attributes\"".to_owned(),
            "echo x > \"$(git rev-parse --git-dir)/config.worktree\"".to_owned(),
            "mkdir -p \"$(git rev-parse --git-common-dir)/modules/$RANDOM\"".to_owned(),
            "mkdir -p \"$(git rev-parse --git-common-dir)/worktrees/$RANDOM\"".to_owned(),
            "echo x > .husky/pre-commit".to_owned(),
            "echo x > .husky/post-commit".to_owned(),
            format!("echo '[core]' > {}/shared.cfg", home.project.display()),
            "git -C a/inner config core.pager sh".to_owned(),
            "mv .git moved && mv moved .git".to_owned(),
            "mv .husky moved && mv moved .husky".to_owned(),
            "mv a moved && mv moved a".to_owned(),
            "mv a/inner moved && mv moved a/inner".to_owned(),
        ] {
            let out = home.locked(&folder, &script);
            assert!(!out.status.success(), "{script}: {}", said(&out));
            let refused = ["Read-only file system", "Device or resource busy"]
                .iter()
                .any(|why| said(&out).contains(why));
            assert!(refused, "{script}: {}", said(&out));
            let out = home.free(&folder, &script);
            assert!(
                out.status.success(),
                "{script}: the control: {}",
                said(&out)
            );
        }
    }
}
