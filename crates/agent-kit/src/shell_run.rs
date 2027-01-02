use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use agent_core::terminal_excerpt::{Earlier, OutputTail};

pub const KEPT_BYTES: usize = 1024 * 1024;

const POLL_MS: i32 = 50;
const CLOSED_PIPE_POLL: Duration = Duration::from_millis(20);
const EXIT_DRAIN: Duration = Duration::from_millis(500);
const TERM_GRACE: Duration = Duration::from_secs(2);

static LIVE: Mutex<Vec<Arc<Control>>> = Mutex::new(Vec::new());

/// A command for bash, where and with what environment to run it, and a locked agent's records.
#[derive(Clone, Default)]
pub struct ShellSpec {
    pub command: String,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub unset: Vec<String>,
    pub locked_config: Option<PathBuf>,
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellEnd {
    Exited(i32),
    Signalled(i32),
    Stopped,
    NotStarted(String),
}

/// What a run printed and how it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellOutcome {
    pub output: String,
    pub earlier: Earlier,
    pub end: ShellEnd,
}

#[derive(Default)]
struct State {
    group: Option<libc::pid_t>,
    stop: bool,
    kill: bool,
}

#[derive(Default)]
struct Control(Mutex<State>);

/// Locks a mutex even after a panic elsewhere.
fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Control {
    /// Signals the group unless its leader was reaped.
    fn signal(&self, signal: libc::c_int) {
        if let Some(group) = locked(&self.0).group {
            unsafe { libc::killpg(group, signal) };
        }
    }

    /// Asks the group to stop.
    fn stop(&self) {
        locked(&self.0).stop = true;
        self.signal(libc::SIGTERM);
    }

    /// Kills the group now, or as soon as it has started.
    fn kill(&self) {
        let mut state = locked(&self.0);
        state.stop = true;
        state.kill = true;
        drop(state);
        self.signal(libc::SIGKILL);
    }

    /// Takes the started group, killing it when that was asked for already.
    fn started(&self, group: libc::pid_t) {
        let mut state = locked(&self.0);
        state.group = Some(group);
        let kill = state.kill;
        drop(state);
        if kill {
            self.signal(libc::SIGKILL);
        }
    }

    fn stopping(&self) -> bool {
        locked(&self.0).stop
    }

    /// Kills what is left of the group, then reaps the leader.
    fn reap(&self, child: &mut Child) -> std::io::Result<std::process::ExitStatus> {
        let mut state = locked(&self.0);
        if let Some(group) = state.group.take() {
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
        child.wait()
    }
}

/// A started run, stopped when this is dropped.
pub struct ShellRun(Arc<Control>);

impl ShellRun {
    /// Stops the whole process group: SIGTERM, then SIGKILL after a grace.
    pub fn stop(&self) {
        self.0.stop();
    }

    /// Returns a handle that can kill the run and outlives this value.
    pub fn killer(&self) -> ShellKiller {
        ShellKiller(self.0.clone())
    }
}

/// Kills a run whose [`ShellRun`] may be gone.
#[derive(Clone)]
pub struct ShellKiller(Arc<Control>);

impl ShellKiller {
    /// Kills the whole process group now.
    pub fn kill(&self) {
        self.0.kill();
    }
}

impl Drop for ShellRun {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Runs `spec` on a thread of its own, which calls `done` once at the end.
pub fn start(
    spec: ShellSpec,
    done: impl FnOnce(ShellOutcome) + Send + 'static,
) -> std::io::Result<ShellRun> {
    let control = Arc::new(Control::default());
    locked(&LIVE).push(control.clone());
    let run = ShellRun(control.clone());
    let spawned = std::thread::Builder::new()
        .name("shell-line".to_owned())
        .spawn(move || {
            let live = Registered(control);
            let outcome = run_to_end(&spec, &live.0);
            drop(live);
            done(outcome);
        });
    if let Err(e) = spawned {
        locked(&LIVE).retain(|c| !Arc::ptr_eq(c, &run.0));
        return Err(e);
    }
    Ok(run)
}

/// Takes a run off [`LIVE`] when its thread is through with it.
struct Registered(Arc<Control>);

impl Drop for Registered {
    fn drop(&mut self) {
        locked(&LIVE).retain(|c| !Arc::ptr_eq(c, &self.0));
    }
}

/// Kills every run at once without waiting, for the app's shutdown.
pub fn kill_all() {
    let live = locked(&LIVE).clone();
    live.iter().for_each(|control| control.kill());
}

/// Finds bash and a `PATH` for it, both out of the reach of the locked agent beside it.
#[cfg(target_os = "linux")]
fn beside_lock(spec: &ShellSpec) -> Result<Option<(String, String)>, String> {
    let Some(config) = &spec.locked_config else {
        return Ok(None);
    };
    let given = spec.env.iter().rev().find(|(name, _)| name == "PATH");
    let search = given
        .map(|(_, path)| path.clone())
        .or_else(|| std::env::var("PATH").ok());
    let found = crate::agent_lock::program_outside("bash", search.as_deref(), &spec.cwd, config)
        .map_err(|why| format!("bash was not started: {why}"))?;
    Ok(Some((found.path, found.search)))
}

/// Returns nothing to keep out of reach of, where there is no lock.
#[cfg(not(target_os = "linux"))]
fn beside_lock(_spec: &ShellSpec) -> Result<Option<(String, String)>, String> {
    Ok(None)
}

/// Returns whether a variable makes bash or the program loader run or load something by itself.
fn steers_bash(name: &str) -> bool {
    const NAMES: [&str; 6] = [
        "BASH_ENV",
        "ENV",
        "SHELLOPTS",
        "BASHOPTS",
        "PS4",
        "GCONV_PATH",
    ];
    NAMES.contains(&name) || name.starts_with("BASH_FUNC_") || name.starts_with("LD_")
}

/// Starts bash as the leader of a new session tied to this app.
fn spawn(spec: &ShellSpec) -> Result<(Child, std::io::PipeReader), String> {
    if !spec.cwd.is_dir() {
        return Err(format!(
            "the thread's folder {} is not there",
            spec.cwd.display()
        ));
    }
    let failed = |e: std::io::Error| format!("could not start bash: {e}");
    let (reader, writer) = std::io::pipe().map_err(failed)?;
    let checked = beside_lock(spec)?;
    let bash = checked.as_ref().map_or("bash", |(bash, _)| bash);
    let mut command = Command::new(bash);
    command
        .args(checked.is_some().then_some("-p"))
        .arg("-c")
        .arg(&spec.command)
        .current_dir(&spec.cwd)
        .stdin(Stdio::null())
        .stdout(writer.try_clone().map_err(failed)?)
        .stderr(writer);
    for (key, value) in &spec.env {
        command.env(key, value);
    }
    for key in &spec.unset {
        command.env_remove(key);
    }
    if let Some((_, search)) = &checked {
        command.env("PATH", search);
        let inherited = std::env::vars_os().map(|(name, _)| name);
        let given = spec.env.iter().map(|(name, _)| name.into());
        for name in inherited.chain(given) {
            if steers_bash(&name.to_string_lossy()) {
                command.env_remove(name);
            }
        }
    }
    let app = std::process::id();
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            #[cfg(target_os = "linux")]
            {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong);
                if u32::try_from(libc::getppid()) != Ok(app) {
                    libc::_exit(1);
                }
            }
            #[cfg(not(target_os = "linux"))]
            let _ = app;
            Ok(())
        });
    }
    let child = command.spawn().map_err(failed)?;
    Ok((child, reader))
}

/// Returns whether the leader has exited, leaving it unreaped.
fn leader_exited(pid: libc::pid_t) -> bool {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let waited = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if waited != 0 {
        return std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted;
    }
    unsafe { info.si_pid() == pid }
}

/// What one look at the output pipe found.
#[derive(PartialEq, Eq)]
enum Seen {
    Output,
    Nothing,
    Closed,
}

/// Waits up to `wait_ms` for output and reads one chunk of it.
fn read_some(pipe: &mut std::io::PipeReader, tail: &mut OutputTail, wait_ms: i32) -> Seen {
    let mut chunk = [0u8; 16 * 1024];
    let mut poll = libc::pollfd {
        fd: pipe.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let interrupted = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::Interrupted => Seen::Nothing,
        _ => Seen::Closed,
    };
    match unsafe { libc::poll(&mut poll, 1, wait_ms) } {
        0 => return Seen::Nothing,
        n if n < 0 => return interrupted(std::io::Error::last_os_error()),
        _ => {}
    }
    match pipe.read(&mut chunk) {
        Ok(0) => Seen::Closed,
        Ok(n) => {
            tail.push(&chunk[..n]);
            Seen::Output
        }
        Err(e) => interrupted(e),
    }
}

fn run_to_end(spec: &ShellSpec, control: &Control) -> ShellOutcome {
    let mut tail = OutputTail::new(KEPT_BYTES);
    let end = if control.stopping() {
        ShellEnd::Stopped
    } else {
        match spawn(spec) {
            Ok((mut child, mut pipe)) => follow(&mut child, &mut pipe, &mut tail, control),
            Err(why) => ShellEnd::NotStarted(why),
        }
    };
    let (output, earlier) = tail.finish();
    ShellOutcome {
        output,
        earlier,
        end,
    }
}

/// Reads the output until the leader exits, then ends its group.
fn follow(
    child: &mut Child,
    pipe: &mut std::io::PipeReader,
    tail: &mut OutputTail,
    control: &Control,
) -> ShellEnd {
    let Ok(pid) = libc::pid_t::try_from(child.id()) else {
        return ShellEnd::NotStarted("bash has no process id".to_owned());
    };
    control.started(pid);
    let mut open = true;
    let mut asked: Option<Instant> = None;
    let mut killed = false;
    while !leader_exited(pid) {
        if control.stopping() && !killed {
            match asked {
                None => {
                    control.signal(libc::SIGTERM);
                    asked = Some(Instant::now());
                }
                Some(at) if at.elapsed() >= TERM_GRACE => {
                    control.signal(libc::SIGKILL);
                    killed = true;
                }
                Some(_) => {}
            }
        }
        if open {
            open = read_some(pipe, tail, POLL_MS) != Seen::Closed;
        } else {
            std::thread::sleep(CLOSED_PIPE_POLL);
        }
    }
    let stopped = control.stopping();
    let drain_end = Instant::now() + EXIT_DRAIN;
    while open && Instant::now() < drain_end {
        open = read_some(pipe, tail, 0) == Seen::Output;
    }
    match control.reap(child) {
        _ if stopped => ShellEnd::Stopped,
        Ok(status) => match (status.code(), status.signal()) {
            (Some(code), _) => ShellEnd::Exited(code),
            (None, Some(signal)) => ShellEnd::Signalled(signal),
            (None, None) => ShellEnd::Exited(-1),
        },
        Err(e) => ShellEnd::NotStarted(format!("could not wait for bash: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    const LONG: Duration = Duration::from_secs(30);

    fn spec(dir: &std::path::Path, command: &str) -> ShellSpec {
        ShellSpec {
            command: command.to_owned(),
            cwd: dir.to_owned(),
            ..ShellSpec::default()
        }
    }

    fn begin(spec: ShellSpec) -> (ShellRun, mpsc::Receiver<ShellOutcome>) {
        let (tx, rx) = mpsc::channel();
        let run = start(spec, move |outcome| {
            let _ = tx.send(outcome);
        })
        .expect("a thread");
        (run, rx)
    }

    fn finish(spec: ShellSpec) -> ShellOutcome {
        let (_run, rx) = begin(spec);
        rx.recv_timeout(LONG).expect("the run ends")
    }

    /// A fifo that a test reads to learn that a command got somewhere.
    fn fifo(dir: &std::path::Path) -> PathBuf {
        let path = dir.join("gate");
        let c = std::ffi::CString::new(path.to_str().expect("utf-8")).expect("no NUL");
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        path
    }

    /// Returns whether a process is gone or a zombie, waiting for it.
    fn gone(pid: i32) -> bool {
        let deadline = Instant::now() + LONG;
        while Instant::now() < deadline {
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Err(_) => return true,
                Ok(stat) if stat.contains(") Z ") => return true,
                Ok(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        false
    }

    #[test]
    fn a_line_runs_in_the_folder_as_one_argument_with_both_outputs_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let out = finish(spec(
            dir.path(),
            "echo \"$PWD\"; echo \"two  words\" >&2; echo $# ; exit 3",
        ));
        let here = dir.path().canonicalize().unwrap();
        assert_eq!(out.output, format!("{}\ntwo  words\n0\n", here.display()));
        assert_eq!(out.end, ShellEnd::Exited(3));
        assert_eq!(out.earlier, Earlier::default());
    }

    #[test]
    fn stdin_is_empty_and_the_environment_is_the_one_given() {
        std::env::set_var("SHELL_RUN_TEST_GONE", "here");
        let dir = tempfile::tempdir().unwrap();
        let mut s = spec(
            dir.path(),
            "cat; echo \"${SHELL_RUN_TEST_SET-none} ${SHELL_RUN_TEST_GONE-none} ${SHELL_RUN_TEST_BOTH-none}\"",
        );
        s.env = vec![
            ("SHELL_RUN_TEST_SET".into(), "given".into()),
            ("SHELL_RUN_TEST_BOTH".into(), "secret".into()),
        ];
        s.unset = vec!["SHELL_RUN_TEST_GONE".into(), "SHELL_RUN_TEST_BOTH".into()];
        assert_eq!(finish(s).output, "given none none\n");
    }

    #[test]
    fn a_run_that_cannot_start_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let missing = finish(spec(&dir.path().join("no"), "true"));
        assert!(matches!(missing.end, ShellEnd::NotStarted(why) if why.contains("not there")));
        let nul = finish(spec(dir.path(), "echo \0"));
        assert!(matches!(nul.end, ShellEnd::NotStarted(_)));
    }

    /// Checks that a run beside a locked agent starts nothing the agent could have put in its way.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_run_beside_a_lock_finds_no_program_the_agent_could_write() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("app");
        let bin = project.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let plant = |name: &str| {
            let at = bin.join(name);
            std::fs::write(&at, "#!/bin/sh\necho planted\n").unwrap();
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        plant("ls");
        std::fs::write(project.join("env.sh"), "echo sourced\n").unwrap();
        let run = |locked: bool| {
            let mut s = spec(&project, "ls env.sh; echo \"$PATH\"");
            let path = format!("{}:bin:/usr/bin:/bin", bin.display());
            let sourced = project.join("env.sh").display().to_string();
            s.env = vec![("PATH".into(), path), ("BASH_ENV".into(), sourced)];
            s.locked_config = locked.then(|| dir.path().join("config"));
            finish(s)
        };
        assert!(run(false).output.starts_with("sourced\nplanted\n"));
        assert_eq!(run(true).output, "env.sh\n/usr/bin:/bin\n");
        let tools = dir.path().join("tools");
        std::fs::create_dir(&tools).unwrap();
        plant("tool");
        std::os::unix::fs::symlink(bin.join("tool"), tools.join("tool")).unwrap();
        let linked = |locked: bool| {
            let mut s = spec(&project, "tool");
            s.env = vec![("PATH".into(), format!("{}:/usr/bin:/bin", tools.display()))];
            s.locked_config = locked.then(|| dir.path().join("config"));
            finish(s)
        };
        assert_eq!(linked(false).output, "planted\n");
        assert_eq!(linked(true).end, ShellEnd::Exited(127));
        plant("bash");
        let refused = run(true);
        assert!(
            matches!(&refused.end, ShellEnd::NotStarted(why) if why.contains("a locked agent can write to")),
            "{refused:?}"
        );
    }

    /// Checks that beside a locked agent no variable puts something before or around the command.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_run_beside_a_lock_takes_no_functions_or_options_from_its_environment() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("app");
        std::fs::create_dir_all(&project).unwrap();
        let run = |locked: bool, command: &str| {
            let mut s = spec(&project, command);
            s.env = [
                ("PATH", "/usr/bin:/bin"),
                ("BASH_FUNC_id%%", "() { echo function; }"),
                ("SHELLOPTS", "xtrace"),
                ("BASHOPTS", "extdebug"),
                ("PS4", "$(echo traced >&2)+ "),
                ("ENV", "/nonexistent/env"),
                ("LD_LIBRARY_PATH", "/nonexistent/lib"),
                ("KEPT", "kept"),
            ]
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .to_vec();
            s.locked_config = locked.then(|| dir.path().join("config"));
            finish(s).output
        };
        let open = run(false, "id");
        assert!(
            open.contains("function") && open.contains("traced"),
            "{open}"
        );
        let names = "id -u >/dev/null; bash -c 'id -u' >/dev/null; \
                     env | grep -E '^(BASH_FUNC|SHELLOPTS|BASHOPTS|PS4|ENV|LD_|KEPT)'";
        assert_eq!(run(true, names), "KEPT=kept\n");
        let own = run(true, "set -x; true");
        assert!(own.contains("+ true") && !own.contains("traced"), "{own}");
    }

    #[test]
    fn a_signal_is_told_apart_from_an_exit() {
        let dir = tempfile::tempdir().unwrap();
        let out = finish(spec(dir.path(), "kill -9 $$"));
        assert_eq!(out.end, ShellEnd::Signalled(9));
    }

    #[test]
    fn a_key_longer_than_the_kept_output_never_shows_its_last_lines() {
        let dir = tempfile::tempdir().unwrap();
        let out = finish(spec(
            dir.path(),
            "printf -- '-----%s TEST KEY-----\\n' BEGIN; yes QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo | head -c 3000000",
        ));
        assert_eq!(out.end, ShellEnd::Exited(0));
        assert!(out.output.len() < KEPT_BYTES * 2 && out.earlier.lines > 1);
        let shown = agent_core::shell_line::shown_output(&out.output, out.earlier).unwrap();
        assert!(
            !shown.contains("QUJDREVG"),
            "the key's last lines are shown"
        );
        assert!(shown.contains("earlier"), "{shown}");
    }

    #[test]
    fn stopping_ends_the_whole_group_and_keeps_what_was_printed() {
        let dir = tempfile::tempdir().unwrap();
        let gate = fifo(dir.path());
        let (run, rx) = begin(spec(
            dir.path(),
            "sleep 600 & echo started; echo $! > gate; wait",
        ));
        let child: i32 = std::fs::read_to_string(gate)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(rx.try_recv().is_err(), "it still runs");
        run.stop();
        let out = rx.recv_timeout(LONG).expect("stopped");
        assert_eq!(out.end, ShellEnd::Stopped);
        assert_eq!(out.output, "started\n");
        assert!(gone(child));
        run.stop();
    }

    #[test]
    fn a_group_that_ignores_sigterm_is_killed_and_dropping_the_run_stops_it() {
        let dir = tempfile::tempdir().unwrap();
        let gate = fifo(dir.path());
        let (run, rx) = begin(spec(
            dir.path(),
            "trap '' TERM; echo $$ > gate; while :; do sleep 600; done",
        ));
        let leader: i32 = std::fs::read_to_string(gate)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        drop(run);
        assert_eq!(
            rx.recv_timeout(LONG).expect("killed").end,
            ShellEnd::Stopped
        );
        assert!(gone(leader));
    }

    #[test]
    fn what_a_line_leaves_in_the_background_ends_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let out = finish(spec(dir.path(), "sleep 600 & echo $!"));
        assert_eq!(out.end, ShellEnd::Exited(0));
        assert!(gone(out.output.trim().parse().unwrap()));
    }

    #[test]
    fn quitting_kills_a_run_that_ignores_sigterm_and_never_starts_a_late_one() {
        let dir = tempfile::tempdir().unwrap();
        let gate = fifo(dir.path());
        let (run, rx) = begin(spec(
            dir.path(),
            "trap '' TERM; sleep 600 & echo $! > gate; while :; do wait; done",
        ));
        let child: i32 = std::fs::read_to_string(gate)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        run.killer().kill();
        assert_eq!(
            rx.recv_timeout(LONG).expect("killed").end,
            ShellEnd::Stopped
        );
        assert!(gone(child));

        let control = Control::default();
        control.kill();
        let late = run_to_end(&spec(dir.path(), "touch ran"), &control);
        assert_eq!(late.end, ShellEnd::Stopped);
        assert!(!dir.path().join("ran").exists());

        let mut sleeper = Command::new("sleep")
            .arg("600")
            .process_group(0)
            .spawn()
            .unwrap();
        control.started(libc::pid_t::try_from(sleeper.id()).unwrap());
        assert_eq!(sleeper.wait().unwrap().signal(), Some(libc::SIGKILL));
    }
}
