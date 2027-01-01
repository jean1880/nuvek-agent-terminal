use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;

use gtk4::glib;

use crate::agent_proc::{AgentProcess, ExitWatch, SpawnSpec};
use crate::always_allow::{Checked, HiddenCheck};

/// Ends once the time it was asked for has passed.
pub(super) type Wait = Pin<Box<dyn Future<Output = ()>>>;

/// Takes each line an agent prints.
pub(super) type OnLine = Box<dyn Fn(&str)>;

/// Takes an agent's exit code.
pub(super) type OnExit = Box<dyn FnOnce(Option<i32>)>;

/// The clock a session's waits and deadlines follow.
pub(super) trait Clock {
    /// Returns a wait of `span`.
    fn wait(&self, span: Duration) -> Wait;
    /// Calls `f` once, `span` from now, straight from the timer.
    fn call_after(&self, span: Duration, f: Box<dyn FnOnce()>);
}

/// A started agent as its session reaches it, stopped when dropped.
pub(super) trait AgentLink {
    fn is_alive(&self) -> bool;
    /// Whether a line written now is queued for the agent.
    fn can_write(&self) -> bool;
    /// The variables the agent was started with, and those it had without a profile.
    fn environs(&self) -> [Vec<(String, String)>; 2];
    /// Each settings value on the agent's command line.
    fn settings_given(&self) -> Vec<String>;
    fn pid(&self) -> Option<i32>;
    /// A watch on the agent's process, or none when no process is behind it.
    fn exit_watch(&self) -> Option<ExitWatch>;
    fn write_line(&self, line: &str);
    fn connect_write_failure(&self, f: Box<dyn FnOnce(String)>);
    fn connect_long_line(&self, f: Box<dyn Fn()>);
    /// Asks the agent to stop its turn.
    fn interrupt(&self);
}

/// Starts a session's agents.
pub(super) trait Launcher {
    fn launch(
        &self,
        spec: &SpawnSpec,
        on_stdout: OnLine,
        on_stderr: OnLine,
        on_exit: OnExit,
    ) -> Result<Box<dyn AgentLink>, String>;
}

/// Runs the checks a request is held for.
pub(super) trait Checker {
    fn check(&self, check: HiddenCheck) -> Pin<Box<dyn Future<Output = Checked>>>;
}

/// What a session reaches outside itself: its clock, its agents and its checks.
#[derive(Clone)]
pub(super) struct Surroundings {
    pub(super) clock: Rc<dyn Clock>,
    pub(super) launcher: Rc<dyn Launcher>,
    pub(super) checker: Rc<dyn Checker>,
}

impl Default for Surroundings {
    fn default() -> Self {
        Self {
            clock: Rc::new(MainLoopClock),
            launcher: Rc::new(ProcessLauncher),
            checker: Rc::new(WorkerThreadChecker),
        }
    }
}

/// Runs each check on a worker thread, for as long as a request may wait.
struct WorkerThreadChecker;

impl Checker for WorkerThreadChecker {
    fn check(&self, check: HiddenCheck) -> Pin<Box<dyn Future<Output = Checked>>> {
        Box::pin(check.in_background(HiddenCheck::WAIT))
    }
}

/// The main loop's own timers.
struct MainLoopClock;

impl Clock for MainLoopClock {
    fn wait(&self, span: Duration) -> Wait {
        Box::pin(glib::timeout_future(span))
    }

    fn call_after(&self, span: Duration, f: Box<dyn FnOnce()>) {
        glib::timeout_add_local_once(span, f);
    }
}

/// Starts agents as processes of this machine.
struct ProcessLauncher;

impl Launcher for ProcessLauncher {
    fn launch(
        &self,
        spec: &SpawnSpec,
        on_stdout: OnLine,
        on_stderr: OnLine,
        on_exit: OnExit,
    ) -> Result<Box<dyn AgentLink>, String> {
        let process = AgentProcess::spawn(spec, on_stdout, on_stderr, on_exit)?;
        Ok(Box::new(process))
    }
}

impl AgentLink for AgentProcess {
    fn is_alive(&self) -> bool {
        AgentProcess::is_alive(self)
    }

    fn can_write(&self) -> bool {
        AgentProcess::can_write(self)
    }

    fn environs(&self) -> [Vec<(String, String)>; 2] {
        AgentProcess::environs(self)
    }

    fn settings_given(&self) -> Vec<String> {
        AgentProcess::settings_given(self)
    }

    fn pid(&self) -> Option<i32> {
        AgentProcess::pid(self)
    }

    fn exit_watch(&self) -> Option<ExitWatch> {
        Some(AgentProcess::exit_watch(self))
    }

    fn write_line(&self, line: &str) {
        AgentProcess::write_line(self, line);
    }

    fn connect_write_failure(&self, f: Box<dyn FnOnce(String)>) {
        AgentProcess::connect_write_failure(self, f);
    }

    fn connect_long_line(&self, f: Box<dyn Fn()>) {
        AgentProcess::connect_long_line(self, f);
    }

    fn interrupt(&self) {
        AgentProcess::interrupt(self);
    }
}
