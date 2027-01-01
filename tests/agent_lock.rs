#![cfg(target_os = "linux")]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use agent_core::agent_lock::Plan;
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
    }

    fn plan(&self, folder: &Path) -> Plan {
        prepare(&Request {
            folder,
            home: &self.home,
            config: &self.home.join(".claude"),
            state_file: &self.home.join(".claude.json"),
            helper: Path::new(env!("CARGO_BIN_EXE_agent-terminal")),
            sign_in_copy: None,
            state_copy: None,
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
fn git_commits_in_a_locked_worktree_but_its_settings_and_hooks_stay() {
    let home = Home::new();
    if !lockable(&home) {
        return;
    }
    let commit = "git -c user.name=t -c user.email=t@example.com commit -qm";
    let setup = format!(
        "git init -q . && echo one > f && git add f && {commit} one && git worktree add -q ../side"
    );
    let out = home.free(&home.project, &setup);
    assert!(out.status.success(), "{}", said(&out));
    for folder in [home.project.clone(), home.home.join("git/side")] {
        let out = home.locked(
            &folder,
            &format!("echo two > f && git add f && {commit} two && git status --short"),
        );
        assert!(out.status.success(), "{}", said(&out));
        let log = home.free(&folder, "git log --format=%s");
        assert_eq!(String::from_utf8_lossy(&log.stdout), "two\none\n");
        for planted in [
            "git config core.pager sh",
            "echo x > \"$(git rev-parse --git-common-dir)/hooks/post-commit\"",
            "mv \"$(git rev-parse --git-common-dir)\" moved",
        ] {
            let out = home.locked(&folder, planted);
            assert!(!out.status.success(), "{planted}: {}", said(&out));
        }
    }
}
