use super::super::lock::{LockGuard, ASKS_NOTICE, ASKS_REFUSES_MODE, LOCKED_NOTICE};
use super::*;
use agent_core::claude::ClaudeAdapter;
use agent_core::event::ResponseCapability;

const HELPER: &str = "#!/bin/sh\ncheck=\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    \
    --check) check=1;;\n    --) shift; break;;\n  esac\n  shift\ndone\n\
    if [ -n \"$check\" ]; then echo 'the agent lock holds'; exit 0; fi\n\
    exec env --default-signal=TERM \"$@\"\n";

/// A home folder with a project whose agent is a script.
struct Place {
    tmp: tempfile::TempDir,
    home: std::path::PathBuf,
    project: std::path::PathBuf,
}

impl Place {
    fn new() -> Self {
        let tmp = tempfile::tempdir().expect("tmp");
        let home = std::fs::canonicalize(tmp.path()).expect("real").join("u");
        let project = home.join("app");
        std::fs::create_dir_all(&project).expect("project");
        std::fs::create_dir_all(home.join(".claude")).expect("config");
        std::fs::write(home.join(".claude.json"), "{}").expect("state");
        crate::agent_proc::TEST_KEY_ROOT
            .with(|r| *r.borrow_mut() = Some(Ok(tmp.path().join("run/keys"))));
        std::fs::create_dir(tmp.path().join("run")).expect("run");
        Self { tmp, home, project }
    }

    fn helper(&self, text: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = self.tmp.path().join("helper");
        std::fs::write(&path, text).expect("helper");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        path
    }

    fn start(&self, body: &str, mode: Mode) -> (Rc<ChatSession>, Seen) {
        self.start_with(body, mode, &[])
    }

    fn start_with(
        &self,
        body: &str,
        mode: Mode,
        variables: &[(&str, &str)],
    ) -> (Rc<ChatSession>, Seen) {
        let open = scripted(&self.project, body);
        self.open(OpenSession { mode, ..open }, variables)
    }

    /// Writes a program that records how it was run beside itself.
    fn program(&self, dir: &std::path::Path) -> String {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).expect("dir");
        let path = dir.join("claude");
        let text = "#!/bin/sh\necho \"$1 $PATH\" >> \"$(dirname \"$0\")/ran\"\n";
        std::fs::write(&path, text).expect("program");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        path.to_string_lossy().into_owned()
    }

    /// Writes a sign-in that has run out.
    fn sign_in_ended(&self) {
        let text = r#"{"claudeAiOauth":{"accessToken":"a","expiresAt":1}}"#;
        std::fs::write(self.home.join(".claude/.credentials.json"), text).expect("file");
    }

    fn open(&self, open: OpenSession, variables: &[(&str, &str)]) -> (Rc<ChatSession>, Seen) {
        let given = variables
            .iter()
            .map(|(name, value)| ((*name).into(), (*value).into()));
        let store = Rc::new(Store::open_in_memory().expect("store"));
        let thread = fresh(&store, &self.project.to_string_lossy());
        let (sink, seen) = make_sink();
        let env = LaunchEnv {
            env: given
                .chain([("HOME".into(), self.home.to_string_lossy().into_owned())])
                .collect(),
            unset: vec!["CLAUDE_CONFIG_DIR".into()],
        };
        let session = ChatSession::with_env(
            Box::new(ClaudeAdapter::new()),
            open,
            store,
            thread,
            sink,
            env,
        );
        (session, seen)
    }

    /// The private copies now on disk.
    fn copies(&self) -> usize {
        std::fs::read_dir(self.tmp.path().join("run/keys"))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "key"))
            .count()
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        crate::agent_proc::TEST_KEY_ROOT.with(|r| *r.borrow_mut() = None);
    }
}

fn notices(seen: &Seen) -> Vec<String> {
    seen.borrow()
        .iter()
        .filter_map(|e| match &e.event {
            Event::Notice { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn running(session: &ChatSession) -> bool {
    session
        .inner
        .proc
        .borrow()
        .as_ref()
        .is_some_and(|p| p.is_alive())
}

fn command_card(request: &str) -> Envelope {
    Envelope::new(Event::ApprovalRequested {
        tool: "Bash".into(),
        title: None,
        input: serde_json::json!({"command": "cargo test"}),
        reason: None,
        options: vec![
            Decision::Allow,
            Decision::AllowForSession,
            Decision::AllowAlways,
            Decision::Deny,
        ],
        response: ResponseCapability::Live,
        remembers: None,
    })
    .request(request)
}

#[test]
fn a_lock_that_cannot_start_says_why_and_asks_before_every_command() {
    in_loop(|ctx| {
        let place = Place::new();
        let lock =
            LockGuard::on(place.helper("#!/bin/sh\necho 'the floor is missing' >&2\nexit 1\n"));
        let (session, seen) = place.start("cat > \"$D/stdin.log\"", Mode::AcceptEdits);
        assert!(pump_until(ctx, 20, || running(&session)), "never started");
        let told = notices(&seen);
        assert!(
            told.iter()
                .any(|t| t.starts_with("The system lock could not start: ")
                    && t.ends_with(ASKS_NOTICE)),
            "{told:?}"
        );
        assert_eq!(session.status().mode, Mode::Ask, "edits ask too");
        let args = place.project.join("args.log");
        assert!(pump_until(ctx, 5, || !lines(args.clone()).is_empty()));
        assert!(
            lines(args)[0].contains("--permission-mode default"),
            "the agent itself starts asking"
        );
        let stdin = place.project.join("stdin.log");
        assert!(
            pump_until(ctx, 5, || lines(stdin.clone())
                .iter()
                .any(|l| l.contains("Bash|Monitor|PowerShell"))),
            "every command reaches the app"
        );

        session.inner.state.borrow_mut().mode = Mode::Bypass;
        let (card, auto) = session.inner.gate_approval(command_card("r1"), None);
        assert!(!auto, "no mode answers for the user");
        assert!(
            matches!(&card.event, Event::ApprovalRequested { options, .. }
                if *options == [Decision::Allow, Decision::Deny]),
            "no rule is offered: {card:?}"
        );
        session.inner.state.borrow_mut().mode = Mode::Ask;

        for mode in [Mode::AcceptEdits, Mode::Bypass] {
            session.set_mode(mode);
            assert_eq!(session.status().mode, Mode::Ask, "{mode:?}");
        }
        assert!(notices(&seen).iter().any(|t| t == ASKS_REFUSES_MODE));

        lock.set(false);
        session.inner.stop_current();
        session.inner.start_process();
        assert!(pump_until(ctx, 20, || running(&session)));
        session.inner.state.borrow_mut().mode = Mode::Bypass;
        assert!(
            session.inner.gate_approval(command_card("r2"), None).1,
            "with the lock off the thread is as before"
        );
        session.shutdown(false);
    });
}

#[test]
fn a_thread_that_skips_approvals_asks_when_its_lock_cannot_start() {
    in_loop(|ctx| {
        let place = Place::new();
        let _lock = LockGuard::on(place.helper("#!/bin/sh\nexit 1\n"));
        let (session, _seen) = place.start("cat > \"$D/stdin.log\"", Mode::Bypass);
        let args = place.project.join("args.log");
        assert!(pump_until(ctx, 20, || !lines(args.clone()).is_empty()));
        assert_eq!(session.status().mode, Mode::Ask);
        let started = lines(args).remove(0);
        assert!(started.contains("--permission-mode default"), "{started}");
        assert!(!started.contains("bypassPermissions"), "{started}");
        assert!(!session.inner.gate_approval(command_card("r1"), None).1);
        session.shutdown(false);
    });
}

#[test]
fn a_file_that_cannot_be_copied_for_the_lock_is_a_failed_start() {
    in_loop(|ctx| {
        for (file, text) in [
            (".claude.json", "{"),
            (".claude.json", r#"{"primaryApiKey":"k"}"#),
            (".claude/settings.json", "{"),
            (".claude/settings.json", r#"{"apiKeyHelper":"sh"}"#),
        ] {
            let place = Place::new();
            let _lock = LockGuard::on(place.helper(HELPER));
            std::fs::write(place.home.join(file), text).expect("file");
            let (session, seen) = place.start("cat > \"$D/stdin.log\"", Mode::Ask);
            assert!(pump_until(ctx, 20, || running(&session)), "{file}: {text}");
            let told = notices(&seen);
            assert!(
                told.iter().any(|t| t.ends_with(ASKS_NOTICE)),
                "{file}: {told:?}"
            );
            assert_eq!(place.copies(), 0, "{file}");
            session.shutdown(false);
        }
    });
}

#[test]
fn with_the_lock_off_nothing_is_added_to_a_start() {
    in_loop(|ctx| {
        let place = Place::new();
        let (session, seen) = place.start("cat > \"$D/stdin.log\"", Mode::AcceptEdits);
        assert!(running(&session), "the process starts at once");
        let spec = session.inner.launch_spec();
        assert!(matches!(spec.lock, Lock::Off));
        assert_eq!(spec.argv[0], "/bin/sh");
        assert!(!spec.argv.iter().any(|a| a == "--settings"));
        assert!(notices(&seen).is_empty());
        let stdin = place.project.join("stdin.log");
        assert!(pump_until(ctx, 5, || !lines(stdin.clone()).is_empty()));
        assert!(!lines(stdin)[0].contains("Monitor"));
        assert_eq!(place.copies(), 0);
        session.shutdown(false);
    });
}

/// Returns whether this computer lets bubblewrap make a lock.
fn bubblewrap_works() -> bool {
    let works = std::process::Command::new("bwrap")
        .args(["--unshare-user", "--disable-userns", "--ro-bind", "/", "/"])
        .args(["--tmpfs", "/tmp", "true"])
        .output()
        .is_ok_and(|out| out.status.success());
    if !works {
        eprintln!("bubblewrap cannot make a lock here; skipping");
    }
    works
}

#[test]
fn a_program_a_locked_agent_can_change_is_never_started() {
    in_loop(|ctx| {
        let place = Place::new();
        let _lock = LockGuard::on(place.helper(HELPER));
        place.sign_in_ended();
        let real = place.program(&place.project.join("bin"));
        let link = place.home.join("claude");
        std::os::unix::fs::symlink(&real, &link).expect("link");
        for program in [real, link.to_string_lossy().into_owned()] {
            let dir = place.project.to_string_lossy().into_owned();
            let (session, seen) = place.open(open_session(&program, vec![], dir), &[]);
            let told = || {
                seen.borrow()
                    .iter()
                    .any(|e| format!("{:?}", e.event).contains("The agent was not started"))
            };
            assert!(pump_until(ctx, 20, told), "{program}");
            assert!(!pump_until(ctx, 1, || running(&session)));
            assert!(!place.project.join("bin/ran").exists(), "{program} ran");
            session.shutdown(false);
        }
    });
}

#[test]
fn a_sign_in_is_renewed_without_programs_from_the_project() {
    in_loop(|ctx| {
        let place = Place::new();
        let _lock = LockGuard::on(place.helper(HELPER));
        place.sign_in_ended();
        let tools = place.home.join("tools");
        let program = place.program(&tools);
        let inside = place.project.join("bin");
        let search = format!("{}:/usr/bin:/bin", inside.display());
        let dir = place.project.to_string_lossy().into_owned();
        let open = open_session(&program, vec![], dir);
        let (session, _seen) = place.open(open, &[("PATH", &search)]);
        let renewed = || {
            lines(tools.join("ran"))
                .into_iter()
                .find(|l| l.starts_with("--version "))
        };
        assert!(pump_until(ctx, 20, || renewed().is_some()), "never asked");
        assert_eq!(renewed().as_deref(), Some("--version /usr/bin:/bin"));
        session.shutdown(false);
    });
}

#[test]
fn a_locked_agent_is_given_one_sign_in() {
    if !bubblewrap_works() {
        return;
    }
    in_loop(|ctx| {
        let file = r#"{"claudeAiOauth":{"accessToken":"from-file","refreshToken":"renews"}}"#;
        let body = "echo \"$ANTHROPIC_API_KEY|$CLAUDE_CODE_OAUTH_TOKEN\" > seen; \
                    cat ~/.claude/.credentials.json >> seen; echo up > up; cat > /dev/null";
        let both = [
            ("CLAUDE_CODE_OAUTH_TOKEN", "second"),
            ("ANTHROPIC_API_KEY", "first"),
        ];
        for (given, wanted, copies) in [
            (&both[..], vec!["first|"], 2),
            (
                &[],
                vec!["|", r#"{"claudeAiOauth":{"accessToken":"from-file"}}"#],
                3,
            ),
        ] {
            let place = Place::new();
            let _lock = LockGuard::on(place.helper(HELPER));
            std::fs::write(place.home.join(".claude/.credentials.json"), file).expect("file");
            let (session, seen) = place.start_with(body, Mode::Ask, given);
            let up = place.project.join("up");
            assert!(pump_until(ctx, 20, || up.exists()), "{:?}", notices(&seen));
            assert_eq!(lines(place.project.join("seen")), wanted);
            assert_eq!(place.copies(), copies);
            session.shutdown(false);
        }
    });
}

#[test]
fn a_locked_agent_runs_in_the_project_and_cannot_write_beside_it() {
    if !bubblewrap_works() {
        return;
    }
    in_loop(|ctx| {
        let place = Place::new();
        let _lock = LockGuard::on(place.helper(HELPER));
        let body = "echo x > inside; echo x > ../beside || echo refused > result\n\
                    echo \"$DBUS_SESSION_BUS_ADDRESS$XDG_RUNTIME_DIR\" > env.log\n\
                    trap 'echo told > stopped; exit 0' TERM\n\
                    echo up > up\n\
                    while :; do sleep 0.05; done";
        let (session, seen) = place.start(body, Mode::Ask);
        let project = &place.project;
        assert!(
            pump_until(ctx, 20, || project.join("up").exists()),
            "never ran: {:?}",
            notices(&seen)
        );
        assert_eq!(notices(&seen), [LOCKED_NOTICE]);
        assert!(project.join("inside").exists());
        assert_eq!(lines(project.join("result")), ["refused"]);
        assert!(!place.home.join("beside").exists());
        assert_eq!(lines(project.join("env.log")), [""]);
        assert!(lines(project.join("args.log"))[0].contains(r#""sandbox":{"enabled":false}"#));
        assert_eq!(place.copies(), 2, "the state file's copy and an empty file");
        assert!(project.join("CLAUDE.md").is_dir(), "the name is held");
        session.inner.stop_current();
        assert!(
            pump_until(ctx, 10, || project.join("stopped").exists()),
            "the agent is asked to stop before it is killed"
        );
        assert!(
            pump_until(ctx, 10, || place.copies() == 0),
            "the copy outlived the agent"
        );
        for name in ["CLAUDE.md", "CLAUDE.local.md", ".claude", ".mcp.json"] {
            let gone = || !project.join(name).exists();
            assert!(pump_until(ctx, 10, gone), "{name} outlived the agent");
        }
        session.shutdown(false);
    });
}

/// Runs a command the user typed and returns its item's input and its output.
fn run_line(
    ctx: &glib::MainContext,
    session: &ChatSession,
    seen: &Seen,
    command: &str,
) -> (serde_json::Value, String) {
    let from = seen.borrow().len();
    session.run_shell_line(command).expect("started");
    assert!(pump_until(ctx, 20, || !session.shell_line_running()));
    let seen = seen.borrow();
    let input = seen[from..].iter().find_map(|e| match &e.event {
        Event::ItemStarted { input, .. } => input.clone(),
        _ => None,
    });
    let output = seen[from..].iter().find_map(|e| match &e.event {
        Event::ItemCompleted { output, .. } => output.clone(),
        _ => None,
    });
    (input.expect("input"), output.unwrap_or_default())
}

#[test]
fn a_line_beside_a_locked_agent_runs_outside_the_lock_and_says_so() {
    use agent_core::shell_line::ran_outside_lock;
    if !bubblewrap_works() {
        return;
    }
    in_loop(|ctx| {
        let place = Place::new();
        let lock = LockGuard::on(place.helper(HELPER));
        let body = "trap 'exit 0' TERM; echo up > up; while :; do sleep 0.05; done";
        let bin = place.project.join("bin");
        place.program(&bin);
        let path = format!("{}:/usr/bin:/bin", bin.display());
        let open = OpenSession {
            mode: Mode::Ask,
            ..scripted(&place.project, body)
        };
        let (session, seen) = place.open(open, &[("PATH", &path)]);
        let up = place.project.join("up");
        assert!(pump_until(ctx, 20, || up.exists()), "{:?}", notices(&seen));
        let line = "echo x > ../beside; command -v claude; echo \"$PATH\"";
        let (input, output) = run_line(ctx, &session, &seen, line);
        assert!(ran_outside_lock(Some(&input)), "{input}");
        assert!(place.home.join("beside").exists(), "the user's own command");
        assert_eq!(output, "/usr/bin:/bin");

        lock.set(false);
        let (input, _) = run_line(ctx, &session, &seen, "true");
        assert!(ran_outside_lock(Some(&input)), "this agent is still in it");
        session.inner.stop_current();
        let (input, output) = run_line(ctx, &session, &seen, "echo \"$PATH\"");
        assert!(!ran_outside_lock(Some(&input)), "the next one will not be");
        assert_eq!(output, path);
        session.shutdown(false);
    });
}

#[test]
fn a_line_in_a_thread_whose_lock_failed_does_not_speak_of_one() {
    use agent_core::shell_line::ran_outside_lock;
    in_loop(|ctx| {
        let place = Place::new();
        let _lock = LockGuard::on(place.helper("#!/bin/sh\nexit 1\n"));
        let agent = answering(r#""subtype":"success","response":{}"#);
        let (session, seen) = place.start(&agent, Mode::Ask);
        assert!(pump_until(ctx, 20, || running(&session)), "never started");
        let (input, _) = run_line(ctx, &session, &seen, "true");
        assert!(!ran_outside_lock(Some(&input)));
        session.shutdown(false);
    });
}

#[test]
fn a_thread_without_its_lock_starts_the_program_that_was_checked() {
    in_loop(|ctx| {
        let place = Place::new();
        let _lock = LockGuard::on(place.helper("#!/bin/sh\nexit 1\n"));
        let tools = place.home.join("tools");
        std::fs::rename(place.program(&tools), tools.join("sh")).expect("name");
        let inside = place.project.join("bin");
        let search = format!("{}:/usr/bin:/bin", tools.display());
        let given = format!("{}:{search}", inside.display());
        let dir = place.project.to_string_lossy().into_owned();
        let open = open_session("sh", vec!["first".into()], dir);
        let (session, seen) = place.open(open, &[("PATH", &given)]);
        let ran = || lines(tools.join("ran"));
        assert!(
            pump_until(ctx, 20, || !ran().is_empty()),
            "another program was started: {:?}",
            notices(&seen)
        );
        assert_eq!(ran()[0], format!("first {search}"));
        assert!(notices(&seen).iter().any(|t| t.ends_with(ASKS_NOTICE)));
        session.shutdown(false);
    });
}

/// Returns an agent that answers `initialize` with `reply` after noting what came before it.
fn answering(reply: &str) -> String {
    let script = r#"IFS= read -r first
id=$(printf '%s' "$first" | sed 's/.*"request_id":"\([^"]*\)".*/\1/')
timeout 1 cat > "$D/early.log"
echo '{"type":"control_response","response":{"request_id":"'$id'",REPLY}}'
cat > "$D/late.log""#;
    script.replace("REPLY", reply)
}

#[test]
fn a_prompt_waits_until_every_command_asks() {
    in_loop(|ctx| {
        let place = Place::new();
        let _lock = LockGuard::on(place.helper("#!/bin/sh\nexit 1\n"));
        let agent = answering(r#""subtype":"success","response":{}"#);
        let (session, _seen) = place.start(&agent, Mode::Ask);
        session.send_prompt("run the tests");
        assert!(pump_until(ctx, 20, || running(&session)), "never started");
        let late = place.project.join("late.log");
        let came = || {
            lines(late.clone())
                .iter()
                .any(|l| l.contains("run the tests"))
        };
        assert!(pump_until(ctx, 10, came), "the prompt never arrived");
        assert!(lines(place.project.join("early.log")).is_empty());
        assert!(running(&session));
        session.shutdown(false);
    });
}

#[test]
fn no_prompt_runs_when_the_agent_refuses_to_ask() {
    in_loop(|ctx| {
        for reply in [
            r#""subtype":"error","error":"hooks are switched off""#,
            r#""subtype":"unknown""#,
        ] {
            let place = Place::new();
            let _lock = LockGuard::on(place.helper("#!/bin/sh\nexit 1\n"));
            let (session, seen) = place.start(&answering(reply), Mode::Ask);
            session.send_prompt("run the tests");
            assert!(pump_until(ctx, 20, || running(&session)), "never started");
            let stopped = || !running(&session) && !session.status().alive;
            assert!(pump_until(ctx, 10, stopped), "it kept running: {reply}");
            let told = seen.borrow().iter().any(|e| {
                format!("{:?}", e.event).contains("did not agree to ask before every command")
            });
            assert!(told, "{:?}", seen.borrow());
            pump_until(ctx, 1, || false);
            for log in ["early.log", "late.log"] {
                assert!(lines(place.project.join(log)).is_empty(), "{log}: {reply}");
            }
            assert_eq!(session.inner.queued_prompts.borrow().len(), 1);
            assert_eq!(lines(place.project.join("args.log")).len(), 1);
            session.shutdown(false);
        }
    });
}

#[test]
fn an_agent_that_never_agrees_to_ask_is_stopped_and_the_prompt_kept() {
    in_loop(|ctx| {
        let place = Place::new();
        let _lock = LockGuard::on(place.helper("#!/bin/sh\nexit 1\n"));
        let silent = "IFS= read -r first; cat > \"$D/late.log\"";
        let (session, seen) = place.start(silent, Mode::Ask);
        session.inner.lock.set_patience(Duration::from_secs(2));
        session.send_prompt("run the tests");
        assert!(pump_until(ctx, 20, || running(&session)), "never started");
        let stopped = || !running(&session) && !session.status().alive;
        assert!(pump_until(ctx, 10, stopped), "it waits for ever");
        let told = seen
            .borrow()
            .iter()
            .any(|e| format!("{:?}", e.event).contains("did not agree within 2 seconds"));
        assert!(told, "{:?}", seen.borrow());
        assert!(lines(place.project.join("late.log")).is_empty());
        assert_eq!(session.inner.queued_prompts.borrow().len(), 1);
        session.shutdown(false);
    });
}

#[test]
fn an_agent_that_ended_by_itself_is_not_said_to_disagree() {
    in_loop(|ctx| {
        let place = Place::new();
        let _lock = LockGuard::on(place.helper("#!/bin/sh\nexit 1\n"));
        let (session, seen) = place.start("IFS= read -r first; echo up > \"$D/up\"", Mode::Ask);
        session.inner.lock.set_patience(Duration::from_secs(3));
        let up = place.project.join("up");
        assert!(pump_until(ctx, 20, || up.exists() && !running(&session)));
        let generation = session.inner.generation.get();
        pump_until(ctx, 5, || false);
        let told = seen
            .borrow()
            .iter()
            .any(|e| format!("{:?}", e.event).contains("did not agree"));
        assert!(!told, "{:?}", seen.borrow());
        assert_eq!(session.inner.generation.get(), generation);
        session.shutdown(false);
    });
}

#[test]
fn an_agent_that_agreed_to_ask_is_not_stopped_later() {
    in_loop(|ctx| {
        let place = Place::new();
        let _lock = LockGuard::on(place.helper("#!/bin/sh\nexit 1\n"));
        let agent = answering(r#""subtype":"success","response":{}"#);
        let (session, _seen) = place.start(&agent, Mode::Ask);
        session.inner.lock.set_patience(Duration::from_secs(3));
        assert!(pump_until(ctx, 20, || running(&session)), "never started");
        assert!(!pump_until(ctx, 5, || !running(&session)), "it was stopped");
        session.shutdown(false);
    });
}

#[test]
fn a_waiting_prompt_is_sent_once_after_a_refused_flag() {
    in_loop(|ctx| {
        let place = Place::new();
        let _lock = LockGuard::on(place.helper("#!/bin/sh\nexit 1\n"));
        let refuses = "case \"$*\" in *--thinking-display*) \
                       echo \"error: unknown option '--thinking-display'\" >&2; exit 1;; esac\n";
        let accepts = answering(r#""subtype":"success","response":{}"#);
        crate::claude_probe::note_version("/bin/sh", "2.1.293 (Claude Code)");
        let (session, _seen) = place.start(&format!("{refuses}{accepts}"), Mode::Ask);
        session.send_prompt("run the tests");
        let late = place.project.join("late.log");
        let came = || {
            let text = std::fs::read_to_string(&late).unwrap_or_default();
            text.matches("run the tests").count()
        };
        assert!(pump_until(ctx, 20, || came() > 0), "the prompt was lost");
        pump_until(ctx, 1, || false);
        assert_eq!(came(), 1);
        assert_eq!(lines(place.project.join("args.log")).len(), 2);
        assert!(session.inner.queued_prompts.borrow().is_empty());
        assert!(session.inner.starting.borrow().is_none());
        session.shutdown(false);
    });
}
