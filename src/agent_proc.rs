use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use agent_core::line_split::{Line, LineSplitter, MAX_AGENT_LINE_BYTES};
use gtk4::gio::{self, prelude::*};
use gtk4::glib;
use tracing::{debug, info, warn};

const IO_PRIORITY: glib::Priority = glib::Priority::DEFAULT;
const READ_CHUNK: usize = 64 * 1024;
const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;
const SIGKILL: i32 = 9;
const TERM_GRACE: Duration = Duration::from_secs(3);
const EXIT_DRAIN: Duration = Duration::from_secs(2);
const WRITE_FAILURE_GRACE: Duration = Duration::from_secs(1);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
#[cfg(test)]
pub(crate) const STOP_WORST_CASE: Duration =
    Duration::from_secs(TERM_GRACE.as_secs() + EXIT_DRAIN.as_secs());

thread_local! {
    static LIVE: RefCell<Vec<i32>> = const { RefCell::new(Vec::new()) };
}

/// What to run.
#[derive(Debug, Clone, Default)]
pub struct SpawnSpec {
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub env: Vec<(String, String)>,
    pub unset: Vec<String>,
    pub key_file: KeyFileHold,
    pub lock: Lock,
}

/// Whether a process runs in the agent lock, and what is kept for it there.
#[derive(Debug, Clone, Default)]
pub enum Lock {
    #[default]
    Off,
    Wanted,
    Held(Holds),
}

/// What a locked process needs kept until it has ended.
#[derive(Debug, Clone, Default)]
pub struct Holds {
    pub copies: Vec<KeyFileHold>,
    #[cfg(target_os = "linux")]
    pub names: Option<std::sync::Arc<agent_kit::agent_lock::Names>>,
}

impl Holds {
    /// Lets go of everything, once the process has ended.
    fn release(self) {
        drop(self.copies);
        #[cfg(target_os = "linux")]
        drop(self.names);
    }
}

type ExitCallback = Box<dyn FnOnce(Option<i32>)>;
type PhaseCallback = Rc<dyn Fn(StopPhase)>;
type WriteFailureCallback = Box<dyn FnOnce(String)>;
type LongLineCallback = Rc<dyn Fn()>;

/// How far an agent process is through being stopped, for a caller watching it leave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopPhase {
    Running,
    Stopping,
    Killing,
    Exited,
}

struct Shared {
    subprocess: gio::Subprocess,
    pid: Option<i32>,
    stdin: Option<gio::OutputStream>,
    queue: RefCell<VecDeque<String>>,
    pumping: Cell<bool>,
    stdin_dead: Cell<bool>,
    exited: Cell<bool>,
    readers_open: Cell<u8>,
    readers: RefCell<Vec<glib::JoinHandle<()>>>,
    exit_code: Cell<Option<Option<i32>>>,
    on_exit: RefCell<Option<ExitCallback>>,
    on_write_failure: RefCell<Option<WriteFailureCallback>>,
    on_long_line: RefCell<Option<LongLineCallback>>,
    name: String,
    stopping: Cell<bool>,
    killed: Cell<bool>,
    watchers: RefCell<Vec<PhaseCallback>>,
    key_file: RefCell<KeyFileHold>,
    holds: RefCell<Holds>,
    environs: [Environ; 2],
    argv: Vec<String>,
}

impl Shared {
    fn phase(&self) -> StopPhase {
        if self.exited.get() {
            StopPhase::Exited
        } else if self.killed.get() {
            StopPhase::Killing
        } else if self.stopping.get() {
            StopPhase::Stopping
        } else {
            StopPhase::Running
        }
    }

    /// Tells the watchers the current phase.
    fn notify(&self) {
        let phase = self.phase();
        let watchers: Vec<PhaseCallback> = if phase == StopPhase::Exited {
            std::mem::take(&mut *self.watchers.borrow_mut())
        } else {
            self.watchers.borrow().clone()
        };
        for watcher in watchers {
            watcher(phase);
        }
    }

    /// SIGKILL to the group now, once.
    fn kill(&self) {
        if self.exited.get() || self.killed.replace(true) {
            return;
        }
        self.signal(SIGKILL);
        self.notify();
    }

    /// Signals the agent's whole process group.
    fn signal(&self, signal: i32) {
        if let Some(pid) = self.pid {
            if unsafe { libc::kill(-pid, signal) } == 0 {
                return;
            }
        }
        self.subprocess.send_signal(signal);
    }

    fn reader_done(&self) {
        self.readers_open
            .set(self.readers_open.get().saturating_sub(1));
        if self.readers_open.get() == 0 {
            self.finish();
        }
    }

    /// Reports the exit once, when the process is reaped.
    fn finish(&self) {
        let Some(code) = self.exit_code.get() else {
            return;
        };
        let callback = self.on_exit.borrow_mut().take();
        if let Some(callback) = callback {
            callback(code);
        }
    }
}

/// This process's id, read before forking for [`die_with_app`].
fn app_pid() -> libc::pid_t {
    libc::pid_t::try_from(std::process::id()).unwrap_or(0)
}

/// Runs in the forked child, before exec.
fn die_with_app(parent: libc::pid_t, signal: libc::c_int) {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, signal as libc::c_ulong);
        if libc::getppid() != parent {
            libc::_exit(1);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (parent, signal);
}

/// Whether anything [`AgentProcess::spawn`] hands gio holds a NUL.
fn nul_in_spec(spec: &SpawnSpec) -> bool {
    spec.argv.iter().any(|a| a.contains('\0'))
        || spec.cwd.as_deref().is_some_and(|c| c.contains('\0'))
        || spec
            .env
            .iter()
            .any(|(k, v)| k.contains('\0') || v.contains('\0'))
        || spec.unset.iter().any(|k| k.contains('\0'))
}

/// A running agent.
pub struct AgentProcess {
    shared: Rc<Shared>,
}

impl AgentProcess {
    /// Starts the process.
    pub fn spawn(
        spec: &SpawnSpec,
        on_stdout: impl Fn(&str) + 'static,
        on_stderr: impl Fn(&str) + 'static,
        on_exit: impl FnOnce(Option<i32>) + 'static,
    ) -> Result<Self, String> {
        let Some(program) = spec.argv.first() else {
            return Err("empty command line".to_owned());
        };
        if nul_in_spec(spec) {
            return Err("the command line holds a NUL character".to_owned());
        }
        if agent_core::provider::needs_key_file(&spec.argv) {
            return Err("the model server's key was not prepared for this start".to_owned());
        }
        let name = Path::new(program)
            .file_name()
            .map_or_else(|| program.clone(), |n| n.to_string_lossy().into_owned());
        let launcher = gio::SubprocessLauncher::new(
            gio::SubprocessFlags::STDIN_PIPE
                | gio::SubprocessFlags::STDOUT_PIPE
                | gio::SubprocessFlags::STDERR_PIPE,
        );
        if let Some(cwd) = &spec.cwd {
            launcher.set_cwd(cwd);
        }
        let parent = app_pid();
        let holds = match &spec.lock {
            Lock::Off => None,
            Lock::Wanted => return Err("the agent's lock was not prepared".to_owned()),
            Lock::Held(holds) => Some(holds.clone()),
        };
        let locked = holds.is_some();
        launcher.set_child_setup(move || {
            unsafe {
                libc::setsid();
                if locked {
                    libc::signal(SIGTERM, libc::SIG_IGN);
                }
            }
            die_with_app(parent, if locked { SIGKILL } else { SIGTERM });
        });
        let started = if locked {
            locked_environ(&spec.env, &spec.unset)
        } else {
            child_environ(&spec.env, &spec.unset)
        };
        launcher.set_environ(&lines(&started));
        let argv: Vec<&OsStr> = spec.argv.iter().map(|a| OsStr::new(a.as_str())).collect();
        let subprocess = launcher
            .spawn(&argv)
            .map_err(|e| format!("could not start {name}: {}", e.message()))?;
        let (Some(stdout), Some(stderr)) = (subprocess.stdout_pipe(), subprocess.stderr_pipe())
        else {
            subprocess.force_exit();
            return Err(format!("{name} started without its output pipes"));
        };
        info!(
            program = %name,
            pid = subprocess.identifier().as_deref().unwrap_or("?"),
            "agent process started"
        );

        let pid = subprocess
            .identifier()
            .and_then(|id| id.parse::<i32>().ok())
            .filter(|p| *p > 1);
        if let Some(pid) = pid {
            LIVE.with(|l| l.borrow_mut().push(pid));
        }
        let shared = Rc::new(Shared {
            pid,
            stdin: subprocess.stdin_pipe(),
            subprocess,
            queue: RefCell::new(VecDeque::new()),
            pumping: Cell::new(false),
            stdin_dead: Cell::new(false),
            exited: Cell::new(false),
            readers_open: Cell::new(2),
            readers: RefCell::new(Vec::new()),
            exit_code: Cell::new(None),
            on_exit: RefCell::new(Some(Box::new(on_exit))),
            on_write_failure: RefCell::new(None),
            on_long_line: RefCell::new(None),
            name,
            stopping: Cell::new(false),
            killed: Cell::new(false),
            watchers: RefCell::new(Vec::new()),
            key_file: RefCell::new(spec.key_file.clone()),
            holds: RefCell::new(holds.unwrap_or_default()),
            environs: [started, child_environ(&[], &[])],
            argv: spec.argv.clone(),
        });
        spawn_reader(shared.clone(), stdout, Box::new(on_stdout), "stdout");
        spawn_reader(shared.clone(), stderr, Box::new(on_stderr), "stderr");
        spawn_waiter(shared.clone());
        Ok(Self { shared })
    }

    pub fn is_alive(&self) -> bool {
        !self.shared.exited.get()
    }

    /// Whether a line written now is queued for the agent.
    pub fn can_write(&self) -> bool {
        !self.shared.exited.get() && !self.shared.stdin_dead.get()
    }

    /// The variables this process was started with, and those it had without a profile.
    pub fn environs(&self) -> [Vec<(String, String)>; 2] {
        self.shared.environs.each_ref().map(|env| {
            let text = |s: &OsString| s.to_string_lossy().into_owned();
            env.iter().map(|(k, v)| (text(k), text(v))).collect()
        })
    }

    /// Each settings value on this process's command line.
    pub fn settings_given(&self) -> Vec<String> {
        let mut words = self.shared.argv.iter();
        let mut given = Vec::new();
        while let Some(word) = words.next() {
            if word == "--settings" {
                given.extend(words.next().cloned());
            } else if let Some(value) = word.strip_prefix("--settings=") {
                given.push(value.to_owned());
            }
        }
        given
    }

    /// The process id (also its process group id), when the spawn reported one.
    pub fn pid(&self) -> Option<i32> {
        self.shared.pid
    }

    /// Queues one line for stdin.
    pub fn write_line(&self, line: &str) {
        let shared = &self.shared;
        if shared.exited.get() || shared.stdin_dead.get() {
            debug!(program = %shared.name, "dropping a write to a dead agent");
            return;
        }
        let mut buf = String::with_capacity(line.len() + 1);
        buf.push_str(line);
        buf.push('\n');
        shared.queue.borrow_mut().push_back(buf);
        pump(shared);
    }

    /// Calls `f` once when a write to stdin fails while the process carries on running.
    pub fn connect_write_failure(&self, f: impl FnOnce(String) + 'static) {
        *self.shared.on_write_failure.borrow_mut() = Some(Box::new(f));
    }

    /// Sets `f` as the callback for a stdout line that is too long.
    pub fn connect_long_line(&self, f: impl Fn() + 'static) {
        *self.shared.on_long_line.borrow_mut() = Some(Rc::new(f));
    }

    /// SIGINT, which agy treats as "stop this turn".
    pub fn interrupt(&self) {
        if self.is_alive() {
            self.shared.signal(SIGINT);
        }
    }

    /// SIGTERM, then SIGKILL if it is still there after a short grace.
    pub fn terminate(&self) {
        terminate(&self.shared);
    }

    /// A handle that follows this process to its exit, and outlives this value.
    pub fn exit_watch(&self) -> ExitWatch {
        ExitWatch {
            shared: self.shared.clone(),
        }
    }
}

/// Follows one agent process until it has exited.
#[derive(Clone)]
pub struct ExitWatch {
    shared: Rc<Shared>,
}

impl ExitWatch {
    pub fn phase(&self) -> StopPhase {
        self.shared.phase()
    }

    /// Calls `f` on the main thread with every later phase, ending with [`StopPhase::Exited`].
    pub fn connect_phase(&self, f: impl Fn(StopPhase) + 'static) {
        if !self.shared.exited.get() {
            self.shared.watchers.borrow_mut().push(Rc::new(f));
        }
    }

    /// SIGKILL to the process group now.
    pub fn kill_now(&self) {
        if !self.shared.exited.get() {
            warn!(program = %self.shared.name, "killing an agent without waiting for it");
        }
        self.shared.kill();
    }
}

impl Drop for AgentProcess {
    fn drop(&mut self) {
        terminate(&self.shared);
    }
}

fn terminate(shared: &Rc<Shared>) {
    if shared.exited.get() || shared.stopping.get() || shared.killed.get() {
        return;
    }
    shared.stopping.set(true);
    shared.signal(SIGTERM);
    shared.notify();
    let shared = shared.clone();
    glib::spawn_future_local(async move {
        glib::timeout_future(TERM_GRACE).await;
        if !shared.exited.get() && !shared.killed.get() {
            warn!(program = %shared.name, "agent ignored SIGTERM; killing it");
            shared.kill();
        }
    });
}

/// Stops every agent this app started, for its shutdown.
pub fn terminate_all() {
    let groups = LIVE.with(|l| std::mem::take(&mut *l.borrow_mut()));
    let signal_group = |pid: i32, signal: i32| {
        unsafe { libc::kill(-pid, signal) };
    };
    let groups: Vec<i32> = groups
        .into_iter()
        .filter(|pid| leader_state(*pid).is_some())
        .collect();
    if groups.is_empty() {
        return;
    }
    info!(count = groups.len(), "stopping agents on quit");
    for pid in &groups {
        signal_group(*pid, SIGTERM);
    }
    let deadline = std::time::Instant::now() + SHUTDOWN_GRACE;
    let running = |pid: &i32| leader_state(*pid).is_some_and(|s| s != 'Z');
    while groups.iter().any(running) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    for pid in &groups {
        match leader_state(*pid) {
            None => {}
            Some(state) => {
                if state != 'Z' {
                    warn!(pid, "agent ignored SIGTERM on quit; killing it");
                }
                signal_group(*pid, SIGKILL);
            }
        }
    }
}

/// How many agents [`terminate_all`] would still have to stop.
#[cfg(test)]
pub(crate) fn live_agents() -> usize {
    LIVE.with(|l| l.borrow().len())
}

/// Returns the process's state letter.
pub(crate) fn leader_state(pid: i32) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit(')').next()?.trim_start().chars().next()
}

fn spawn_reader(
    shared: Rc<Shared>,
    stream: gio::InputStream,
    on_line: Box<dyn Fn(&str)>,
    label: &'static str,
) {
    let readers = shared.clone();
    let reader = glib::spawn_future_local(async move {
        let mut splitter = LineSplitter::new(MAX_AGENT_LINE_BYTES);
        let deliver = |line: &[u8]| {
            on_line(String::from_utf8_lossy(line).trim_end_matches('\r'));
        };
        loop {
            let bytes = match stream.read_bytes_future(READ_CHUNK, IO_PRIORITY).await {
                Ok(bytes) if !bytes.is_empty() => bytes,
                Ok(_) => break,
                Err(e) => {
                    warn!(program = %shared.name, pipe = label, error = %e.message(), "read failed");
                    break;
                }
            };
            let mut chunk: &[u8] = &bytes;
            while let Some(line) = splitter.next_line(&mut chunk) {
                match line {
                    Line::Text(line) => deliver(&line),
                    Line::TooLong => {
                        warn!(program = %shared.name, pipe = label, "skipped an oversize line");
                        let callback = shared
                            .on_long_line
                            .borrow()
                            .clone()
                            .filter(|_| label == "stdout");
                        if let Some(callback) = callback {
                            callback();
                        }
                    }
                }
                if !chunk.is_empty() {
                    glib::timeout_future_with_priority(IO_PRIORITY, Duration::ZERO).await;
                }
            }
        }
        if let Some(line) = splitter.finish() {
            deliver(&line);
        }
        shared.reader_done();
    });
    readers.readers.borrow_mut().push(reader);
}

fn spawn_waiter(shared: Rc<Shared>) {
    glib::spawn_future_local(async move {
        let code = match shared.subprocess.wait_future().await {
            Ok(()) if shared.subprocess.has_exited() => Some(shared.subprocess.exit_status()),
            Ok(()) => None,
            Err(e) => {
                warn!(program = %shared.name, error = %e.message(), "wait failed");
                None
            }
        };
        info!(program = %shared.name, code = ?code, "agent process exited");
        if let Some(pid) = shared.pid {
            LIVE.with(|l| l.borrow_mut().retain(|p| *p != pid));
        }
        shared.exited.set(true);
        drop(shared.key_file.take());
        shared.holds.take().release();
        shared.queue.borrow_mut().clear();
        shared.exit_code.set(Some(code));
        shared.notify();
        if shared.readers_open.get() == 0 {
            shared.finish();
        } else {
            glib::timeout_future(EXIT_DRAIN).await;
            for reader in shared.readers.take() {
                reader.abort();
            }
            shared.finish();
        }
    });
}

fn pump(shared: &Rc<Shared>) {
    if shared.pumping.replace(true) {
        return;
    }
    let shared = shared.clone();
    glib::spawn_future_local(async move {
        loop {
            let next = shared.queue.borrow_mut().pop_front();
            let (Some(buf), Some(stdin)) = (next, shared.stdin.clone()) else {
                break;
            };
            let failure = match stdin.write_all_future(buf.into_bytes(), IO_PRIORITY).await {
                Ok((_, _, None)) => None,
                Ok((_, _, Some(e))) | Err((_, e)) => Some(e),
            };
            if let Some(e) = failure {
                warn!(program = %shared.name, error = %e.message(), "write to the agent failed");
                shared.stdin_dead.set(true);
                shared.queue.borrow_mut().clear();
                report_write_failure(shared.clone(), e.message().to_owned());
                break;
            }
        }
        shared.pumping.set(false);
    });
}

/// Tells [`AgentProcess::connect_write_failure`] the process has had time to be seen exiting.
fn report_write_failure(shared: Rc<Shared>, why: String) {
    glib::spawn_future_local(async move {
        glib::timeout_future(WRITE_FAILURE_GRACE).await;
        if shared.phase() != StopPhase::Running {
            return;
        }
        let callback = shared.on_write_failure.borrow_mut().take();
        if let Some(callback) = callback {
            callback(why);
        }
    });
}

pub const AGY_TIMEOUT: Duration = Duration::from_secs(20);

/// The environment an agent's processes get beyond the user's own.
#[derive(Clone, Default, PartialEq)]
pub struct AgentEnv {
    pub env: Vec<(String, String)>,
    pub unset: Vec<String>,
}

impl std::fmt::Debug for AgentEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentEnv")
            .field(
                "env",
                &self.env.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            )
            .field("unset", &self.unset)
            .finish()
    }
}

pub type Environ = Vec<(OsString, OsString)>;

pub const KEEPS_FOLDER: (&str, &str) = ("CLAUDE_BASH_MAINTAIN_PROJECT_WORKING_DIR", "1");

/// Returns every variable of a process started now with `env` and without `unset`.
fn child_environ(env: &[(String, String)], unset: &[String]) -> Environ {
    child_environ_from(
        std::env::vars_os(),
        crate::utils::known_shell_path(),
        env,
        unset,
    )
}

/// Returns every variable of a process started now in the agent lock.
pub fn locked_environ(env: &[(String, String)], unset: &[String]) -> Environ {
    let kept = |name: &OsString| {
        name.to_str()
            .is_some_and(agent_core::agent_lock::keeps_variable)
    };
    child_environ_from(
        std::env::vars_os().filter(|(name, _)| kept(name)),
        crate::utils::known_shell_path(),
        env,
        unset,
    )
}

/// Returns `inherited` without `unset`, then the shell's `PATH`, `env` and [`KEEPS_FOLDER`] on top.
fn child_environ_from(
    inherited: impl Iterator<Item = (OsString, OsString)>,
    shell_path: Option<&str>,
    env: &[(String, String)],
    unset: &[String],
) -> Environ {
    let mut all: Environ = inherited
        .filter(|(name, _)| !unset.iter().any(|gone| name == gone.as_str()))
        .collect();
    let path = shell_path.map(|path| ("PATH", path));
    let given = exported(env).map(|(name, value)| (name.as_str(), value.as_str()));
    for (name, value) in path.into_iter().chain(given).chain([KEEPS_FOLDER]) {
        all.retain(|(old, _)| old != name);
        all.push((name.into(), value.into()));
    }
    all
}

/// Writes variables the way a launcher takes them.
fn lines(environ: &Environ) -> Vec<OsString> {
    let line = |(name, value): &(OsString, OsString)| {
        let mut line = name.clone();
        line.push("=");
        line.push(value);
        line
    };
    environ.iter().map(line).collect()
}

impl AgentEnv {
    /// The value of `name` a process launched with this environment sees.
    pub fn lookup(&self, name: &str) -> Option<String> {
        if let Some((_, value)) = self.env.iter().rev().find(|(k, _)| k == name) {
            return Some(value.clone());
        }
        if self.unset.iter().any(|u| u == name) {
            return None;
        }
        std::env::var(name).ok()
    }

    /// The environment for a command the user runs, without the app's and the model server's secrets.
    pub fn for_user_shell(&self, model: Option<&str>, key_env: Option<&str>) -> Self {
        use agent_core::provider::{bind_thread_model, CLAUDE_KEY_VAR};
        let mut forced: std::collections::BTreeSet<String> =
            agent_core::delegation::env::STRIP_ON_SPAWN
                .into_iter()
                .chain([CLAUDE_KEY_VAR])
                .chain(key_env)
                .map(str::to_owned)
                .collect();
        let named = |name: &str| name == CLAUDE_KEY_VAR || Some(name) == key_env;
        let keys: Vec<String> = self
            .env
            .iter()
            .filter(|(name, _)| named(name))
            .map(|(_, value)| value.clone())
            .chain(key_env.and_then(|name| std::env::var(name).ok()))
            .filter(|key| !key.trim().is_empty())
            .collect();
        let inherited = std::env::vars_os().filter_map(|(name, value)| {
            Some((name.into_string().ok()?, value.into_string().ok()?))
        });
        forced.extend(
            inherited
                .filter(|(_, value)| keys.contains(value))
                .map(|(name, _)| name),
        );
        let mut env = self.env.clone();
        bind_thread_model(&mut env, model);
        let path = crate::utils::known_shell_path().map(|p| ("PATH".to_owned(), p.to_owned()));
        let env: Vec<(String, String)> = path
            .into_iter()
            .chain(exported(&env).map(|(k, v)| (k.clone(), v.clone())))
            .filter(|(name, value)| !forced.contains(name) && !keys.contains(value))
            .collect();
        let unset = self
            .unset
            .iter()
            .filter(|name| !env.iter().any(|(set, _)| set == *name))
            .cloned()
            .chain(forced)
            .collect();
        Self { env, unset }
    }

    fn apply(&self, launcher: &gio::SubprocessLauncher) {
        launcher.set_environ(&lines(&child_environ(&self.env, &self.unset)));
    }
}

/// The entries of `env` a child is given.
fn exported(env: &[(String, String)]) -> impl Iterator<Item = (&String, &String)> {
    env.iter()
        .filter(|(k, v)| {
            v != agent_core::provider::THREAD_MODEL && k != agent_core::provider::CLAUDE_KEY_VAR
        })
        .map(|(k, v)| (k, v))
}

/// Takes a model server's key out of `spec`'s environment.
pub fn take_provider_key(spec: &mut SpawnSpec) -> Option<String> {
    let key = spec
        .env
        .iter()
        .rev()
        .find(|(k, _)| k == agent_core::provider::CLAUDE_KEY_VAR)
        .map(|(_, v)| v.clone());
    spec.env
        .retain(|(k, _)| k != agent_core::provider::CLAUDE_KEY_VAR);
    key
}

/// Writes `key` to a new key file for one agent process and binds the settings overlay to it.
pub async fn write_key_file(argv: &mut [String], key: String) -> Result<KeyFileHold, String> {
    write_key_file_in(&key_root()?, argv, key).await
}

/// Writes a key file under `root`.
pub async fn write_key_file_in(
    root: &std::path::Path,
    argv: &mut [String],
    key: String,
) -> Result<KeyFileHold, String> {
    let root = root.to_path_buf();
    let file = gtk4::gio::spawn_blocking(move || {
        let instance = instance_in(&root)?;
        agent_kit::provider_key::KeyFile::write_new(&instance, &key)
    })
    .await
    .map_err(|_| "Writing the model server's key panicked".to_owned())?
    .map_err(|e| format!("Could not keep the model server's key privately: {e}"))?;
    let Some(path) = file.path().to_str().map(str::to_owned) else {
        release_key_file(file);
        return Err("The runtime directory's path is not valid UTF-8".to_owned());
    };
    if !agent_core::provider::bind_key_file_args(argv, &path) {
        release_key_file(file);
        return Err("The model server's settings had no key helper to bind".to_owned());
    }
    Ok(KeyFileHold(Some(std::sync::Arc::new(file))))
}

/// Writes `text` to a new private file kept for one agent process, blocking.
pub fn write_private_copy(root: &std::path::Path, text: &str) -> Result<KeyFileHold, String> {
    instance_in(root)
        .and_then(|instance| agent_kit::provider_key::KeyFile::write_new(&instance, text))
        .map(|file| KeyFileHold(Some(std::sync::Arc::new(file))))
        .map_err(|e| format!("a private copy could not be written: {e}"))
}

#[cfg(test)]
thread_local! {
    pub static TEST_KEY_ROOT: RefCell<Option<Result<std::path::PathBuf, String>>> =
        const { RefCell::new(None) };
}

/// Returns the folder key files go in.
pub fn key_root() -> Result<std::path::PathBuf, String> {
    #[cfg(test)]
    if let Some(root) = TEST_KEY_ROOT.with(|r| r.borrow().clone()) {
        return root;
    }
    agent_kit::provider_key::key_root(std::env::var("XDG_RUNTIME_DIR").ok().as_deref()).ok_or_else(
        || {
            "There is no runtime directory ($XDG_RUNTIME_DIR) to keep the model server's key in"
                .to_owned()
        },
    )
}

static INSTANCES: std::sync::Mutex<
    Vec<(
        std::path::PathBuf,
        std::sync::Arc<agent_kit::provider_key::Instance>,
    )>,
> = std::sync::Mutex::new(Vec::new());

/// This instance's claim on `root`, taken the first time it is needed.
fn instance_in(
    root: &std::path::Path,
) -> std::io::Result<std::sync::Arc<agent_kit::provider_key::Instance>> {
    let mut claims = INSTANCES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, instance)) = claims.iter().find(|(r, _)| r == root) {
        return Ok(instance.clone());
    }
    let instance = std::sync::Arc::new(agent_kit::provider_key::Instance::claim(root)?);
    claims.push((root.to_path_buf(), instance.clone()));
    Ok(instance)
}

/// Start-up housekeeping, off the main thread.
pub fn sweep_stale_key_files() {
    let Ok(root) = key_root() else {
        return;
    };
    drop(gtk4::gio::spawn_blocking(move || {
        let mine = instance_in(&root).ok();
        let n = agent_kit::provider_key::sweep_stale(&root, mine.as_ref().map(|i| i.id()));
        if n > 0 {
            info!(removed = n, "removed stale model server key files");
        }
    }));
}

/// Exit housekeeping, once the agents are gone.
pub fn remove_own_key_files() {
    let claims = INSTANCES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (_, instance) in claims.iter() {
        instance.remove_own_keys();
    }
}

/// Removes a key file off the main thread.
pub fn release_key_file(file: agent_kit::provider_key::KeyFile) {
    drop(gtk4::gio::spawn_blocking(move || drop(file)));
}

/// A model server's key file, kept by the one process that reads it.
#[derive(Debug, Clone, Default)]
pub struct KeyFileHold(Option<std::sync::Arc<agent_kit::provider_key::KeyFile>>);

impl KeyFileHold {
    /// The file's path, if it holds one.
    pub fn path(&self) -> Option<&std::path::Path> {
        self.0
            .as_deref()
            .map(agent_kit::provider_key::KeyFile::path)
    }
}

impl Drop for KeyFileHold {
    fn drop(&mut self) {
        if let Some(file) = self.0.take().and_then(std::sync::Arc::into_inner) {
            release_key_file(file);
        }
    }
}

/// Runs a one-shot side process.
pub async fn run_side(
    argv: Vec<String>,
    cwd: Option<String>,
    env: &AgentEnv,
    timeout: Duration,
) -> (String, bool) {
    let out = run_side_full(argv, cwd, env, timeout).await;
    if out.timed_out && out.stdout.trim().is_empty() {
        return ("timed out".to_owned(), false);
    }
    (out.stdout, out.ok)
}

/// What a side process printed, and how it ended.
#[derive(Debug, Default)]
pub struct SideOutput {
    pub stdout: String,
    pub stderr: String,
    pub ok: bool,
    pub timed_out: bool,
}

const PIPE_GRACE: Duration = Duration::from_secs(1);
const SIDE_OUTPUT_CAP: usize = 1 << 20;

/// Runs [`run_side`] and returns both streams, read as they arrive.
pub async fn run_side_full(
    argv: Vec<String>,
    cwd: Option<String>,
    env: &AgentEnv,
    timeout: Duration,
) -> SideOutput {
    let Some(program) = argv.first() else {
        return SideOutput {
            stdout: "empty command line".to_owned(),
            ..SideOutput::default()
        };
    };
    let name = Path::new(program)
        .file_name()
        .map_or_else(|| program.clone(), |n| n.to_string_lossy().into_owned());
    let launcher = gio::SubprocessLauncher::new(
        gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE,
    );
    let parent = app_pid();
    launcher.set_child_setup(move || die_with_app(parent, SIGTERM));
    if let Some(cwd) = &cwd {
        launcher.set_cwd(cwd);
    }
    env.apply(&launcher);
    let args: Vec<&OsStr> = argv.iter().map(|a| OsStr::new(a.as_str())).collect();
    let subprocess = match launcher.spawn(&args) {
        Ok(s) => s,
        Err(e) => {
            warn!(program = %name, error = %e.message(), "side process did not start");
            return SideOutput {
                stdout: format!("could not start {name}: {}", e.message()),
                ..SideOutput::default()
            };
        }
    };
    let read = |pipe: Option<gio::InputStream>| {
        let buf = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&buf);
        let handle = glib::spawn_future_local(async move {
            let Some(pipe) = pipe else { return };
            while let Ok(chunk) = pipe.read_bytes_future(8192, glib::Priority::DEFAULT).await {
                if chunk.is_empty() {
                    break;
                }
                let mut sink = sink.borrow_mut();
                let room = SIDE_OUTPUT_CAP.saturating_sub(sink.len());
                sink.extend_from_slice(&chunk[..chunk.len().min(room)]);
            }
        });
        (handle, buf)
    };
    let stdout = read(subprocess.stdout_pipe());
    let stderr = read(subprocess.stderr_pipe());
    let timed_out = match glib::future_with_timeout(timeout, subprocess.wait_future()).await {
        Err(_) => true,
        Ok(Err(e)) => {
            warn!(program = %name, error = %e.message(), "waiting for a side process failed");
            false
        }
        Ok(Ok(())) => false,
    };
    if timed_out {
        warn!(program = %name, "side process timed out; killing it");
        subprocess.force_exit();
    }
    let collect = |(mut handle, buf): (glib::JoinHandle<()>, Rc<RefCell<Vec<u8>>>)| async move {
        if glib::future_with_timeout(PIPE_GRACE, &mut handle)
            .await
            .is_err()
        {
            handle.abort();
        }
        let text = String::from_utf8_lossy(&buf.borrow()).into_owned();
        text
    };
    let (stdout, stderr) = (collect(stdout).await, collect(stderr).await);
    SideOutput {
        stdout,
        stderr,
        ok: !timed_out && subprocess.is_successful(),
        timed_out,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{in_loop, pump_until};

    fn sh(script: &str) -> SpawnSpec {
        SpawnSpec {
            argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
            ..SpawnSpec::default()
        }
    }

    type Lines = Rc<RefCell<Vec<String>>>;
    type Exit = Rc<Cell<Option<Option<i32>>>>;

    fn start(spec: &SpawnSpec) -> (AgentProcess, Lines, Lines, Exit) {
        let out: Lines = Rc::default();
        let err: Lines = Rc::default();
        let exit: Exit = Rc::default();
        let (o, e, x) = (out.clone(), err.clone(), exit.clone());
        let proc = AgentProcess::spawn(
            spec,
            move |l| o.borrow_mut().push(l.to_owned()),
            move |l| e.borrow_mut().push(l.to_owned()),
            move |c| x.set(Some(c)),
        )
        .expect("spawn");
        (proc, out, err, exit)
    }

    /// A process gets the shell's `PATH` unless its profile sets one, and reports what it got.
    #[test]
    fn a_process_reports_the_variables_it_was_started_with() {
        let inherited = || {
            [("PATH", "/app"), ("GONE", "1"), ("KEPT", "2")]
                .map(|(k, v)| (OsString::from(k), OsString::from(v)))
                .into_iter()
        };
        let path = |shell: Option<&str>, env: &[(String, String)]| {
            let all = child_environ_from(inherited(), shell, env, &["GONE".to_owned()]);
            assert!(!all.iter().any(|(name, _)| name == "GONE"));
            assert_eq!(all.iter().filter(|(name, _)| name == "PATH").count(), 1);
            let found = all.into_iter().find(|(name, _)| name == "PATH");
            found.expect("path").1
        };
        let own = [("PATH".to_owned(), "/own".to_owned())];
        assert_eq!(path(None, &[]), "/app");
        assert_eq!(path(Some("/shell"), &[]), "/shell");
        assert_eq!(path(Some("/shell"), &own), "/own");

        let mut spec = sh("echo \"$PATH\"; echo \"$MARK\"");
        spec.env = vec![
            ("PATH".into(), "/own".into()),
            ("MARK".into(), "a=b".into()),
        ];
        in_loop(|ctx| {
            let (proc, out, _err, exit) = start(&spec);
            assert!(pump_until(ctx, 10, || exit.get().is_some()));
            assert_eq!(*out.borrow(), ["/own", "a=b"]);
            let [started, plain] = proc.environs();
            let value = |env: &[(String, String)], name: &str| {
                let found = env.iter().find(|(n, _)| n == name);
                found.map(|(_, v)| v.clone())
            };
            assert_eq!(value(&started, "PATH").as_deref(), Some("/own"));
            assert_eq!(value(&started, "MARK").as_deref(), Some("a=b"));
            assert_eq!(value(&plain, "MARK"), None);
        });
    }

    /// No profile takes away the variable that keeps Claude's commands in one folder.
    #[test]
    fn every_process_keeps_claude_in_its_folder() {
        let name = "CLAUDE_BASH_MAINTAIN_PROJECT_WORKING_DIR";
        let mut spec = sh(&format!("echo \"${name}\""));
        spec.env = vec![(name.into(), "0".into())];
        spec.unset = vec![name.into()];
        in_loop(|ctx| {
            let (_proc, out, _err, exit) = start(&spec);
            assert!(pump_until(ctx, 10, || exit.get().is_some()));
            assert_eq!(*out.borrow(), ["1"]);
            let env = AgentEnv {
                env: spec.env.clone(),
                unset: spec.unset.clone(),
            };
            let side = run_side(
                spec.argv.clone(),
                None,
                &env,
                std::time::Duration::from_secs(10),
            );
            let (said, ok) = ctx.block_on(side);
            assert!(ok);
            assert_eq!(said.trim(), "1");
        });
    }

    /// A model server's key reaches its process only through a private key file.
    #[test]
    fn a_model_servers_key_is_a_private_file_gone_with_its_process() {
        use std::os::unix::fs::PermissionsExt;
        let runtime = tempfile::tempdir().unwrap();
        let root = agent_kit::provider_key::key_root(runtime.path().to_str()).unwrap();
        let launch = agent_core::provider::ModelProvider {
            kind: agent_core::provider::ProviderKind::LiteLlm,
            base_url: Some("http://127.0.0.1:9".into()),
            api_key_env: Some("GW_KEY".into()),
        }
        .launch(agent_core::adapter::Driver::Claude, Some("k-secret-1"))
        .unwrap();
        let mut spec = sh("env; read l");
        spec.argv.extend(launch.args);
        spec.env = launch.env;
        spec.unset = launch.unset;
        in_loop(|_| assert!(AgentProcess::spawn(&spec, |_| {}, |_| {}, |_| {}).is_err()));
        let key = take_provider_key(&mut spec).expect("the launch carries the key");
        assert_eq!(key, "k-secret-1");
        assert!(!spec.env.iter().any(|(_, v)| v.contains("k-secret-1")));
        in_loop(|ctx| {
            let written = Rc::new(RefCell::new(None));
            let mut argv = spec.argv.clone();
            let w = written.clone();
            let into = root.clone();
            glib::spawn_future_local(async move {
                let hold = write_key_file_in(&into, &mut argv, key).await;
                *w.borrow_mut() = Some((hold, argv));
            });
            assert!(pump_until(ctx, 10, || written.borrow().is_some()));
            let (hold, argv) = written.borrow_mut().take().unwrap();
            let hold = hold.expect("the key file is written");
            let path = hold.path().unwrap().to_path_buf();
            assert!(path.starts_with(&root));
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let at = argv.iter().position(|a| a == "--settings").unwrap();
            let overlay: serde_json::Value = serde_json::from_str(&argv[at + 1]).unwrap();
            let helper = overlay["apiKeyHelper"].as_str().unwrap().to_owned();
            let printed = std::process::Command::new("/bin/sh")
                .args(["-c", &helper])
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&printed.stdout), "k-secret-1");
            assert!(!argv.iter().any(|a| a.contains("k-secret-1")));
            spec.argv = argv;
            spec.key_file = hold;
            let (proc, out, _err, exit) = start(&spec);
            drop(std::mem::take(&mut spec.key_file));
            assert!(pump_until(ctx, 10, || !out.borrow().is_empty()));
            proc.write_line("done");
            assert!(pump_until(ctx, 10, || exit.get().is_some()));
            let env = out.borrow().join("\n");
            assert!(!env.contains("k-secret-1"), "the key is in the environment");
            assert!(!env.contains(agent_core::provider::CLAUDE_KEY_VAR));
            assert!(
                !env.contains("GW_KEY="),
                "nor under the variable it was read from"
            );
            assert!(
                pump_until(ctx, 10, || !path.exists()),
                "the key file outlived it"
            );
        });
    }

    #[test]
    fn lines_round_trip_in_order_and_exit_reports_the_code() {
        in_loop(|ctx| {
            let (proc, out, err, exit) = start(&sh(
                "while read l; do echo \"out:$l\"; echo \"err:$l\" >&2; [ \"$l\" = bye ] && exit 3; done",
            ));
            for l in ["one", "two", "bye"] {
                proc.write_line(l);
            }
            assert!(pump_until(ctx, 10, || exit.get().is_some()), "no exit");
            assert_eq!(exit.get(), Some(Some(3)));
            assert_eq!(*out.borrow(), ["out:one", "out:two", "out:bye"]);
            assert_eq!(*err.borrow(), ["err:one", "err:two", "err:bye"]);
            assert!(!proc.is_alive());
            proc.write_line("late");
        });
    }

    #[test]
    fn a_failed_write_to_a_running_process_is_reported_once() {
        in_loop(|ctx| {
            let (proc, out, _, exit) = start(&sh("exec 0<&-; echo ready; exec sleep 30"));
            let failures: Rc<RefCell<Vec<String>>> = Rc::default();
            let f = failures.clone();
            proc.connect_write_failure(move |why| f.borrow_mut().push(why));
            assert!(pump_until(ctx, 10, || !out.borrow().is_empty()));
            proc.write_line("lost");
            assert!(pump_until(ctx, 10, || !failures.borrow().is_empty()));
            assert!(!proc.can_write());
            proc.write_line("also lost");
            assert_eq!(failures.borrow().len(), 1);
            assert!(exit.get().is_none(), "the process is still running");
        });
    }

    #[test]
    fn nothing_is_read_after_the_exit_is_reported() {
        in_loop(|ctx| {
            let (_proc, out, err, exit) = start(&sh(
                "(sleep 3; echo late; echo late >&2) & echo early; exit 0",
            ));
            assert!(pump_until(ctx, 10, || exit.get().is_some()), "no exit");
            assert_eq!(*out.borrow(), ["early"]);
            assert!(!pump_until(ctx, 3, || out.borrow().len() > 1
                || !err.borrow().is_empty()));
        });
    }

    #[test]
    fn an_oversize_line_is_skipped_once_and_the_next_one_arrives() {
        in_loop(|ctx| {
            let script = format!(
                "read go; head -c {} /dev/zero | tr '\\0' a; echo; echo after; printf tail",
                MAX_AGENT_LINE_BYTES + 1
            );
            let (proc, out, _, exit) = start(&sh(&script));
            let skipped = Rc::new(Cell::new(0));
            let count = skipped.clone();
            proc.connect_long_line(move || count.set(count.get() + 1));
            proc.write_line("go");
            assert!(pump_until(ctx, 120, || exit.get().is_some()), "no exit");
            assert_eq!(*out.borrow(), ["after", "tail"]);
            assert_eq!(skipped.get(), 1);
        });
    }

    #[test]
    fn interrupt_and_terminate_stop_the_process() {
        in_loop(|ctx| {
            let sigint_ignored = std::fs::read_to_string("/proc/self/status")
                .ok()
                .and_then(|s| {
                    s.lines()
                        .find_map(|l| l.strip_prefix("SigIgn:"))
                        .and_then(|h| u64::from_str_radix(h.trim(), 16).ok())
                })
                .is_some_and(|mask| mask & 0x2 != 0);
            if !sigint_ignored {
                let (proc, _, _, exit) = start(&sh("exec sleep 30"));
                proc.interrupt();
                assert!(pump_until(ctx, 10, || exit.get().is_some()));
                assert_eq!(exit.get(), Some(None));
            }

            let (proc, _, _, exit) = start(&sh("exec sleep 30"));
            proc.terminate();
            assert!(pump_until(ctx, 10, || exit.get().is_some()));
            assert_eq!(exit.get(), Some(None));
        });
    }

    /// Returns whether `pid` is gone.
    fn is_gone(pid: i32) -> bool {
        leader_state(pid).is_none_or(|s| s == 'Z')
    }

    #[test]
    fn quitting_stops_every_agent_even_one_that_ignores_sigterm() {
        in_loop(|ctx| {
            let (polite, out, _, _) = start(&sh("echo $$; exec sleep 30"));
            let (stubborn, out2, _, _) =
                start(&sh("trap '' TERM; echo $$; while :; do sleep 1; done"));
            assert!(pump_until(ctx, 10, || !out.borrow().is_empty()
                && !out2.borrow().is_empty()));
            let pids: Vec<i32> = [&out, &out2]
                .iter()
                .map(|o| o.borrow()[0].parse().expect("pid"))
                .collect();
            let started = std::time::Instant::now();
            terminate_all();
            assert!(started.elapsed() < SHUTDOWN_GRACE + Duration::from_secs(1));
            for pid in pids {
                assert!(
                    pump_until(ctx, 10, || is_gone(pid)),
                    "agent {pid} outlived quit"
                );
            }
            assert!(LIVE.with(|l| l.borrow().is_empty()));
            drop((polite, stubborn));
        });
    }

    /// Closing the window waits on these watches.
    #[test]
    fn an_exit_watch_follows_a_stubborn_agent_through_the_kill_to_its_exit() {
        in_loop(|ctx| {
            let (proc, out, _, _) = start(&sh("trap '' TERM; echo ready; exec sleep 30"));
            assert!(pump_until(ctx, 10, || !out.borrow().is_empty()));
            let watch = proc.exit_watch();
            assert_eq!(watch.phase(), StopPhase::Running);
            let seen: Rc<RefCell<Vec<StopPhase>>> = Rc::default();
            let s = seen.clone();
            watch.connect_phase(move |p| s.borrow_mut().push(p));
            let started = std::time::Instant::now();
            drop(proc);
            assert_eq!(watch.phase(), StopPhase::Stopping);
            assert!(pump_until(ctx, 10, || watch.phase() == StopPhase::Exited));
            assert!(
                started.elapsed() >= TERM_GRACE,
                "killed before the grace: {:?}",
                started.elapsed()
            );
            assert_eq!(
                *seen.borrow(),
                [StopPhase::Stopping, StopPhase::Killing, StopPhase::Exited]
            );
            assert_eq!(live_agents(), 0);
            let quit = std::time::Instant::now();
            terminate_all();
            assert!(quit.elapsed() < Duration::from_millis(500));
        });
    }

    #[test]
    fn kill_now_does_not_wait_out_the_grace() {
        in_loop(|ctx| {
            let (proc, out, _, _) = start(&sh("trap '' TERM; echo ready; exec sleep 30"));
            assert!(pump_until(ctx, 10, || !out.borrow().is_empty()));
            let watch = proc.exit_watch();
            let started = std::time::Instant::now();
            drop(proc);
            watch.kill_now();
            assert_eq!(watch.phase(), StopPhase::Killing);
            assert!(pump_until(ctx, 10, || watch.phase() == StopPhase::Exited));
            assert!(started.elapsed() < TERM_GRACE, "{:?}", started.elapsed());
            watch.kill_now();
            assert_eq!(watch.phase(), StopPhase::Exited);
        });
    }

    #[test]
    fn terminate_all_returns_at_once_when_nothing_is_alive() {
        in_loop(|ctx| {
            let (proc, _, _, exit) = start(&sh("exit 0"));
            assert!(pump_until(ctx, 10, || exit.get().is_some()));
            assert_eq!(live_agents(), 0, "an exited agent is not waited on");
            let started = std::time::Instant::now();
            terminate_all();
            assert!(started.elapsed() < Duration::from_millis(500));
            drop(proc);
        });
    }

    #[test]
    fn terminate_takes_the_agents_tool_children_with_it() {
        in_loop(|ctx| {
            let (proc, out, _, exit) = start(&sh("sleep 60 & echo $!; wait"));
            assert!(pump_until(ctx, 10, || !out.borrow().is_empty()));
            let child: i32 = out.borrow()[0].parse().expect("child pid");
            assert!(!is_gone(child), "child should be running");
            proc.terminate();
            assert!(pump_until(ctx, 10, || exit.get().is_some()));
            assert!(
                pump_until(ctx, 10, || is_gone(child)),
                "the tool child outlived the agent"
            );
        });
    }

    #[test]
    fn extra_env_and_cwd_apply_and_the_rest_is_inherited() {
        in_loop(|ctx| {
            let tmp = tempfile::tempdir().expect("tmp");
            let mut spec =
                sh("echo \"$AT_TEST_VAR\"; pwd; [ -n \"$PATH\" ] && echo path-inherited");
            spec.cwd = Some(tmp.path().to_string_lossy().into_owned());
            spec.env = vec![("AT_TEST_VAR".into(), "hello".into())];
            let (_proc, out, _, exit) = start(&spec);
            assert!(pump_until(ctx, 10, || exit.get().is_some()));
            let want_dir = std::fs::canonicalize(tmp.path()).expect("canon");
            let got = out.borrow().clone();
            assert_eq!(got[0], "hello");
            assert_eq!(
                std::fs::canonicalize(&got[1]).expect("canon"),
                want_dir,
                "{got:?}"
            );
            assert_eq!(got[2], "path-inherited");
        });
    }

    #[test]
    fn a_missing_program_is_an_error_not_a_panic() {
        in_loop(|_| {
            let spec = SpawnSpec {
                argv: vec!["/nonexistent/agent".into()],
                ..SpawnSpec::default()
            };
            assert!(AgentProcess::spawn(&spec, |_| {}, |_| {}, |_| {}).is_err());
            assert!(AgentProcess::spawn(&SpawnSpec::default(), |_| {}, |_| {}, |_| {}).is_err());
        });
    }

    /// Checks that a NUL in the command line is an error, not a panic.
    #[test]
    fn a_nul_in_the_command_line_is_an_error_not_a_panic() {
        in_loop(|_| {
            let specs = [
                SpawnSpec {
                    argv: vec!["true".into(), "--resume=se\0ssion".into()],
                    ..SpawnSpec::default()
                },
                SpawnSpec {
                    argv: vec!["true".into()],
                    env: vec![("X".into(), "a\0b".into())],
                    ..SpawnSpec::default()
                },
                SpawnSpec {
                    argv: vec!["true".into()],
                    cwd: Some("/tmp\0x".into()),
                    ..SpawnSpec::default()
                },
            ];
            for spec in &specs {
                let refused = AgentProcess::spawn(spec, |_| {}, |_| {}, |_| {});
                assert!(
                    refused.as_ref().is_err_and(|why| why.contains("NUL")),
                    "{:?}",
                    spec.argv
                );
            }
        });
    }

    fn side(script: &str, env: AgentEnv, timeout: Duration) -> (String, bool) {
        let script = script.to_owned();
        in_loop(|ctx| {
            let out: Rc<RefCell<Option<(String, bool)>>> = Rc::default();
            let o = out.clone();
            glib::spawn_future_local(async move {
                let got = run_side(
                    vec!["/bin/sh".into(), "-c".into(), script],
                    None,
                    &env,
                    timeout,
                )
                .await;
                *o.borrow_mut() = Some(got);
            });
            assert!(pump_until(ctx, 15, || out.borrow().is_some()), "no result");
            let got = out.borrow_mut().take().expect("result");
            got
        })
    }

    #[test]
    fn a_side_process_that_outlives_its_timeout_is_killed() {
        let dir = tempfile::tempdir().expect("tmp");
        let pidfile = dir.path().join("pid");
        let script = format!("echo $$ > '{}'; exec sleep 60", pidfile.display());
        let started = std::time::Instant::now();
        let (text, ok) = side(&script, AgentEnv::default(), Duration::from_millis(400));
        assert!(!ok);
        assert_eq!(text, "timed out");
        assert!(started.elapsed() < Duration::from_secs(10));
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .expect("pid file")
            .trim()
            .parse()
            .expect("pid");
        let mut gone = false;
        for _ in 0..50 {
            if is_gone(pid) {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(gone, "the timed-out child kept running");
    }

    #[test]
    fn a_side_process_reads_end_of_file_not_the_apps_stdin_and_gets_the_agent_env() {
        let env = AgentEnv {
            env: vec![("AT_SIDE_VAR".into(), "set".into())],
            unset: vec!["HOME".into()],
        };
        let (out, ok) = side(
            "read x; echo \"eof:$AT_SIDE_VAR:${HOME-unset}\"",
            env,
            Duration::from_secs(10),
        );
        assert!(ok, "{out}");
        assert_eq!(out.trim(), "eof:set:unset");
    }

    /// A variable `clear_env` names is unset for an agent.
    #[test]
    fn an_env_file_puts_back_a_cleared_variable_even_at_its_inherited_value() {
        std::env::set_var("AT_CLEARED_REEXPORT", "same");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("agent.env");
        std::fs::write(&file, "export AT_CLEARED_REEXPORT=same\n").unwrap();
        let clear = vec!["AT_CLEARED_*".to_owned()];
        let env = AgentEnv {
            env: crate::utils::load_env_file_for_profile(file.to_str().unwrap(), &clear).unwrap(),
            unset: vec!["AT_CLEARED_REEXPORT".into()],
        };
        let (out, ok) = side(
            "read x; echo \"${AT_CLEARED_REEXPORT-unset}\"",
            env,
            Duration::from_secs(10),
        );
        assert!(ok, "{out}");
        assert_eq!(out.trim(), "same");
    }

    #[test]
    fn a_users_shell_gets_the_profile_but_no_server_key_by_name_or_value() {
        use agent_core::provider::{CLAUDE_KEY_VAR, THREAD_MODEL};
        std::env::set_var("AT_SHELL_SERVER_KEY", "k-123");
        std::env::set_var("AT_SHELL_SAME_KEY", "k-123");
        let pair = |k: &str, v: &str| (k.to_owned(), v.to_owned());
        let env = AgentEnv {
            env: vec![
                pair("AT_SHELL_PROFILE", "yes"),
                pair("AT_SHELL_MODEL", THREAD_MODEL),
                pair(CLAUDE_KEY_VAR, "k-456"),
                pair("AT_SHELL_COPY", "k-456"),
                pair("AT_SHELL_RESET", "again"),
                pair("AGENT_TERMINAL_APPROVAL_SOCKET", "/run/s"),
            ],
            unset: vec!["AT_SHELL_CLEARED".into(), "AT_SHELL_RESET".into()],
        }
        .for_user_shell(Some("m1"), Some("AT_SHELL_SERVER_KEY"));
        let set = |name: &str| {
            let found = env.env.iter().find(|(k, _)| k == name);
            found.map(|(_, v)| v.as_str())
        };
        assert_eq!(set("AT_SHELL_PROFILE"), Some("yes"));
        assert_eq!(set("AT_SHELL_MODEL"), Some("m1"));
        assert_eq!(set("AT_SHELL_RESET"), Some("again"));
        assert!(!env.unset.contains(&"AT_SHELL_RESET".to_owned()));
        for name in [
            CLAUDE_KEY_VAR,
            "AT_SHELL_COPY",
            "AGENT_TERMINAL_APPROVAL_SOCKET",
        ] {
            assert_eq!(set(name), None, "{name}");
        }
        let stripped = agent_core::delegation::env::STRIP_ON_SPAWN.into_iter();
        for name in stripped.chain([
            "AT_SHELL_SERVER_KEY",
            "AT_SHELL_SAME_KEY",
            "AT_SHELL_CLEARED",
            CLAUDE_KEY_VAR,
        ]) {
            assert!(env.unset.contains(&name.to_owned()), "{name}");
        }
    }

    /// Checks that an unbound thread-model placeholder is never exported.
    #[test]
    fn an_unbound_thread_model_is_never_exported() {
        let env = AgentEnv {
            env: vec![
                (
                    "ANTHROPIC_DEFAULT_HAIKU_MODEL".into(),
                    agent_core::provider::THREAD_MODEL.into(),
                ),
                ("AT_KEPT".into(), "kept".into()),
            ],
            unset: vec!["ANTHROPIC_DEFAULT_HAIKU_MODEL".into()],
        };
        let (out, ok) = side(
            "read x; echo \"${ANTHROPIC_DEFAULT_HAIKU_MODEL-unset}:$AT_KEPT\"",
            env,
            Duration::from_secs(10),
        );
        assert!(ok, "{out}");
        assert_eq!(out.trim(), "unset:kept");
    }

    /// Checks that a timed-out side process keeps what it printed.
    #[test]
    fn a_timed_out_side_process_keeps_what_it_printed() {
        in_loop(|ctx| {
            let got: Rc<RefCell<Option<SideOutput>>> = Rc::default();
            let g = got.clone();
            glib::spawn_future_local(async move {
                let out = run_side_full(
                    vec![
                        "/bin/sh".into(),
                        "-c".into(),
                        "echo 'Authentication required.' >&2; echo partial; exec sleep 30".into(),
                    ],
                    None,
                    &AgentEnv::default(),
                    Duration::from_millis(800),
                )
                .await;
                *g.borrow_mut() = Some(out);
            });
            assert!(pump_until(ctx, 10, || got.borrow().is_some()));
            let out = got.borrow_mut().take().unwrap();
            assert!(out.timed_out && !out.ok);
            assert_eq!(out.stderr.trim(), "Authentication required.");
            assert_eq!(out.stdout.trim(), "partial");
        });
    }

    /// The browser agy opens to sign in inherits its pipes and outlives it.
    #[test]
    fn a_helper_holding_the_pipes_neither_hides_the_output_nor_holds_the_result() {
        in_loop(|ctx| {
            let got: Rc<RefCell<Option<SideOutput>>> = Rc::default();
            let g = got.clone();
            let started = std::time::Instant::now();
            glib::spawn_future_local(async move {
                let out = run_side_full(
                    vec![
                        "/bin/sh".into(),
                        "-c".into(),
                        "echo 'Authentication required.' >&2; echo partial; sleep 6 & exec sleep 30"
                            .into(),
                    ],
                    None,
                    &AgentEnv::default(),
                    Duration::from_millis(500),
                )
                .await;
                *g.borrow_mut() = Some(out);
            });
            assert!(pump_until(ctx, 10, || got.borrow().is_some()));
            assert!(
                started.elapsed() < Duration::from_secs(4),
                "waited for the helper"
            );
            let out = got.borrow_mut().take().unwrap();
            assert!(out.timed_out && !out.ok);
            assert_eq!(out.stderr.trim(), "Authentication required.");
            assert_eq!(out.stdout.trim(), "partial");
        });
    }

    #[test]
    fn run_side_captures_stdout_and_success() {
        in_loop(|ctx| {
            let result: Rc<RefCell<Vec<(String, bool)>>> = Rc::default();
            for script in ["echo hi; exit 0", "echo oops; exit 2"] {
                let r = result.clone();
                glib::spawn_future_local(async move {
                    let got = run_side(
                        vec!["/bin/sh".into(), "-c".into(), script.into()],
                        None,
                        &AgentEnv::default(),
                        Duration::from_secs(10),
                    )
                    .await;
                    r.borrow_mut().push(got);
                });
            }
            let r = result.clone();
            glib::spawn_future_local(async move {
                let got = run_side(
                    vec!["/nonexistent/x".into()],
                    None,
                    &AgentEnv::default(),
                    Duration::from_secs(10),
                )
                .await;
                r.borrow_mut().push(got);
            });
            assert!(pump_until(ctx, 10, || result.borrow().len() == 3));
            let mut got = result.borrow().clone();
            got.sort();
            assert!(got.contains(&("hi\n".to_owned(), true)), "{got:?}");
            assert!(got.contains(&("oops\n".to_owned(), false)), "{got:?}");
            assert!(got
                .iter()
                .any(|(s, ok)| !ok && s.contains("could not start")));
        });
    }
}
