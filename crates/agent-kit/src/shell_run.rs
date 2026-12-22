use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use agent_core::terminal_excerpt::Earlier;
use tracing::warn;

pub const KEPT_BYTES: usize = 1024 * 1024;

const POLL_MS: i32 = 50;
const CLOSED_PIPE_POLL: Duration = Duration::from_millis(20);
const EXIT_DRAIN: Duration = Duration::from_millis(500);
const TERM_GRACE: Duration = Duration::from_secs(2);
const QUIT_GRACE: Duration = Duration::from_millis(500);

static LIVE: Mutex<Vec<Arc<Control>>> = Mutex::new(Vec::new());
static ENDED: Condvar = Condvar::new();

/// A command for bash, and where and with what environment to run it.
#[derive(Clone, Default)]
pub struct ShellSpec {
    pub command: String,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub unset: Vec<String>,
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
        ENDED.notify_all();
    }
}

/// Ends every run, for the app's shutdown.
pub fn stop_all() {
    let mut live = locked(&LIVE);
    if live.is_empty() {
        return;
    }
    live.iter().for_each(|c| c.stop());
    let deadline = Instant::now() + QUIT_GRACE;
    while !live.is_empty() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        live = ENDED
            .wait_timeout(live, left)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
    for control in live.iter() {
        warn!("a shell line ignored SIGTERM on quit; killing it");
        control.signal(libc::SIGKILL);
    }
}

/// The newest output, and how much came before it.
#[derive(Default)]
struct Tail {
    bytes: Vec<u8>,
    earlier: Earlier,
}

impl Tail {
    /// Adds a chunk, dropping whole old lines once twice the cap is held.
    fn push(&mut self, chunk: &[u8]) {
        self.bytes.extend_from_slice(chunk);
        if self.bytes.len() < KEPT_BYTES * 2 {
            return;
        }
        let cut = self.bytes.len() - KEPT_BYTES;
        let cut = match self.bytes[cut..].iter().position(|b| *b == b'\n') {
            Some(newline) => cut + newline + 1,
            None => cut,
        };
        for byte in self.bytes.drain(..cut) {
            self.earlier.lines += usize::from(byte == b'\n');
            self.earlier.chars += usize::from(byte & 0xC0 != 0x80);
        }
    }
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
    let mut command = Command::new("bash");
    command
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
    let app = std::process::id();
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            #[cfg(target_os = "linux")]
            {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong);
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
fn read_some(pipe: &mut std::io::PipeReader, tail: &mut Tail, wait_ms: i32) -> Seen {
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
    let mut tail = Tail::default();
    let end = match spawn(spec) {
        Ok((mut child, mut pipe)) => follow(&mut child, &mut pipe, &mut tail, control),
        Err(why) => ShellEnd::NotStarted(why),
    };
    ShellOutcome {
        output: String::from_utf8_lossy(&tail.bytes).into_owned(),
        earlier: tail.earlier,
        end,
    }
}

/// Reads the output until the leader exits, then ends its group.
fn follow(
    child: &mut Child,
    pipe: &mut std::io::PipeReader,
    tail: &mut Tail,
    control: &Control,
) -> ShellEnd {
    let Ok(pid) = libc::pid_t::try_from(child.id()) else {
        return ShellEnd::NotStarted("bash has no process id".to_owned());
    };
    locked(&control.0).group = Some(pid);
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

    #[test]
    fn a_signal_is_told_apart_from_an_exit() {
        let dir = tempfile::tempdir().unwrap();
        let out = finish(spec(dir.path(), "kill -9 $$"));
        assert_eq!(out.end, ShellEnd::Signalled(9));
    }

    #[test]
    fn long_output_keeps_the_newest_lines_and_counts_the_rest() {
        let mut tail = Tail::default();
        let line = format!("{}é\n", "x".repeat(97));
        let lines = KEPT_BYTES * 3 / line.len();
        for _ in 0..lines {
            tail.push(line.as_bytes());
        }
        tail.push(b"last");
        assert!(tail.bytes.len() < KEPT_BYTES * 2 && tail.bytes.len() >= KEPT_BYTES - line.len());
        assert!(tail.bytes.starts_with(b"xx") && tail.bytes.ends_with(b"\nlast"));
        let kept = tail.bytes.iter().filter(|b| **b == b'\n').count();
        assert_eq!(tail.earlier.lines + kept, lines);
        assert_eq!(tail.earlier.chars, tail.earlier.lines * 99);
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
    fn quitting_ends_every_run() {
        let dir = tempfile::tempdir().unwrap();
        let gate = fifo(dir.path());
        let (_run, rx) = begin(spec(dir.path(), "echo $$ > gate; exec sleep 600"));
        let leader: i32 = std::fs::read_to_string(gate)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        stop_all();
        assert_eq!(
            rx.recv_timeout(LONG).expect("stopped").end,
            ShellEnd::Stopped
        );
        assert!(gone(leader));
    }
}
