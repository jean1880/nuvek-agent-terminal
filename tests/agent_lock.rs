#![cfg(target_os = "linux")]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use agent_core::agent_lock::{Plan, Step, SET_VARIABLES};
use agent_kit::agent_lock::{check, prepare, Names, Request};

/// A home folder with a project, a key and a socket in it.
struct Home {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    project: PathBuf,
    names: std::sync::Mutex<Vec<Names>>,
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
            names: Default::default(),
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
        let (plan, names) = self.prepared(folder).unwrap();
        self.names.lock().unwrap().push(names);
        plan
    }

    fn prepared(&self, folder: &Path) -> Result<(Plan, Names), String> {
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
fn a_bare_repository_is_not_locked() {
    let home = Home::new();
    if !lockable(&home) {
        return;
    }
    let out = home.free(&home.project, "git init -q --bare ../bare");
    assert!(out.status.success(), "{}", said(&out));
    let why = home.prepared(&home.home.join("git/bare")).map(|_| ());
    assert!(why.unwrap_err().contains("bare repository"));
}

#[test]
fn a_locked_command_makes_and_changes_nothing_claude_loads_by_itself() {
    let home = Home::new();
    if !lockable(&home) {
        return;
    }
    let out = home.free(&home.project, "git init -q .");
    assert!(out.status.success(), "{}", said(&out));
    let scripts = [
        "echo x > CLAUDE.md",
        "echo x > CLAUDE.local.md",
        "mkdir -p .claude && echo '{}' > .claude/settings.json",
        "echo '{}' > .claude/settings.local.json",
        "echo '{}' > .mcp.json",
        "rm -rf .claude; mkdir new && mv -T new .claude",
        "rm -rf CLAUDE.md; echo x > new.md && mv -T new.md CLAUDE.md",
        "ln -sfn /etc .mcp.json && [ -L .mcp.json ]",
    ];
    for there in [false, true] {
        for script in scripts {
            let out = home.locked(&home.project, script);
            assert!(!out.status.success(), "{there} {script}: {}", said(&out));
        }
        let out = home.free(&home.project, "rm -rf new new.md; git status --short");
        let made = [" CLAUDE.md", " CLAUDE.local.md", " .claude", " .mcp.json"];
        if !there {
            assert!(!made.iter().any(|name| said(&out).contains(name)));
        }
        home.names.lock().unwrap().clear();
        for name in ["CLAUDE.md", "CLAUDE.local.md", ".claude", ".mcp.json"] {
            let now = home.project.join(name).exists();
            assert_eq!(now, there, "{name}");
        }
        for script in &scripts[..5] {
            let out = home.free(&home.project, script);
            assert!(out.status.success(), "the control: {}", said(&out));
        }
    }
}

#[test]
fn a_locked_command_types_nothing_into_a_terminal_it_was_given() {
    let home = Home::new();
    if !lockable(&home) {
        return;
    }
    let push = "import fcntl\nfd = open('/dev/tty', 'rb', 0)\ntry:\n    \
        fcntl.ioctl(fd, 0x5412, b'x')\n    print('pushed')\nexcept OSError as e:\n    \
        print('errno', e.errno)\n";
    std::fs::write(home.project.join("push.py"), push).unwrap();
    let command = ["python3", "push.py"].map(str::to_owned);
    let quoted = |argv: &[String]| {
        let words = argv
            .iter()
            .map(|word| format!("'{}'", word.replace('\'', r"'\''")));
        words.collect::<Vec<_>>().join(" ")
    };
    let in_terminal = |argv: &[String]| {
        Command::new("script")
            .args(["-qec", &quoted(argv), "/dev/null"])
            .current_dir(&home.project)
            .env_clear()
            .envs(home.environ())
            .stdin(std::process::Stdio::null())
            .output()
            .ok()
    };
    let Some(free) = in_terminal(&command)
        .filter(|out| said(out).contains("pushed\r\n") || said(out).contains("errno 5\r\n"))
    else {
        eprintln!("script or python3 is not installed; skipping the terminal");
        return;
    };
    let out = in_terminal(&home.plan(&home.project).argv(&command, false)).unwrap();
    assert!(
        said(&out).contains("errno 1\r\n"),
        "{} {}",
        said(&out),
        said(&free)
    );
}

#[test]
fn a_locked_command_makes_no_namespace_and_changes_no_mount() {
    let home = Home::new();
    if !lockable(&home) {
        return;
    }
    let nested = "bwrap --ro-bind / / true";
    assert!(home.free(&home.project, nested).status.success());
    for script in [
        nested,
        "unshare --user --map-root-user true",
        "unshare --mount true",
        "mount -o remount,rw /",
        "mount -t tmpfs none /home",
        "umount ~/.ssh",
    ] {
        let out = home.locked(&home.project, script);
        assert!(!out.status.success(), "{script}: {}", said(&out));
    }
    let limits = "cat /proc/sys/user/max_user_namespaces; grep CapEff /proc/self/status";
    let text = said(&home.locked(&home.project, limits));
    assert!(text.contains("CapEff:\t0000000000000000"), "{text}");
}

#[test]
fn a_locked_command_inherits_no_open_file() {
    let home = Home::new();
    if !lockable(&home) {
        return;
    }
    let script = "cat <&7 && echo x >&8";
    let held = |argv: &[String]| {
        Command::new("bash")
            .args([
                "-c",
                "exec 7<\"$HOME/.ssh/id_test\" 8>>\"$HOME/notes\"; exec \"$@\"",
                "-",
            ])
            .args(argv)
            .current_dir(&home.project)
            .env_clear()
            .envs(home.environ())
            .output()
            .unwrap()
    };
    let command = ["bash", "-c", script].map(str::to_owned);
    assert!(said(&held(&command)).contains("key"), "the control reads");
    let out = held(&home.plan(&home.project).argv(&command, false));
    assert!(said(&out).contains("Bad file descriptor"), "{}", said(&out));
}

/// Makes one system call fail for this thread and what it starts, as on a kernel without it.
fn without_call(call: libc::c_long, first: Option<u32>) {
    let step = |code: u32, k: u32, jt: u8, jf: u8| libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    let equal = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    let load = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    let compare = first.map_or_else(
        || step(libc::BPF_JMP | libc::BPF_JA, 0, 0, 0),
        |first| step(equal, first, 0, 1),
    );
    let mut filter = [
        step(load, 0, 0, 0),
        step(equal, call as u32, 0, 3),
        step(load, 16, 0, 0),
        compare,
        step(
            libc::BPF_RET | libc::BPF_K,
            libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32,
            0,
            0,
        ),
        step(libc::BPF_RET | libc::BPF_K, libc::SECCOMP_RET_ALLOW, 0, 0),
    ];
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    let done = unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
            && libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER,
                std::ptr::from_ref(&program),
            ) == 0
    };
    assert!(done, "{}", std::io::Error::last_os_error());
}

#[test]
fn a_lock_with_a_part_missing_is_a_failed_start_that_runs_nothing() {
    let home = Home::new();
    if !lockable(&home) {
        return;
    }
    let command = ["bash", "-c", "echo x > ran"].map(str::to_owned);
    let refuses = |plan: &Plan, wanted: &str| {
        let why = check(plan, &command, &home.environ()).unwrap_err();
        assert!(why.contains(wanted), "{wanted:?} in {why:?}");
        let argv = plan.argv(&command, false);
        let out = Command::new(&argv[0])
            .args(&argv[1..])
            .env_clear()
            .envs(home.environ())
            .output()
            .unwrap();
        assert!(!out.status.success(), "{}", said(&out));
        assert!(!home.project.join("ran").exists(), "{wanted}");
    };
    let plan = home.plan(&home.project);
    let helper = env!("CARGO_BIN_EXE_agent-terminal");
    for (other, wanted) in [
        ("/nonexistent/helper", "nonexistent"),
        ("/usr/bin/false", ""),
    ] {
        let mut broken = plan.clone();
        for step in &mut broken.steps {
            if let Step::Show { from, .. } = step {
                if from == helper {
                    *from = other.to_owned();
                }
            }
        }
        assert_ne!(broken, plan);
        refuses(&broken, wanted);
    }
    for (call, first, wanted) in [
        (libc::SYS_landlock_create_ruleset, None, "Landlock"),
        (
            libc::SYS_prctl,
            Some(libc::PR_SET_SECCOMP as u32),
            "the call filter",
        ),
    ] {
        std::thread::scope(|scope| {
            scope.spawn(|| {
                without_call(call, first);
                refuses(&plan, wanted);
            });
        });
    }
    check(&plan, &command, &home.environ()).unwrap();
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
