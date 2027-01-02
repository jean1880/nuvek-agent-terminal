use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;

use agent_core::event::{Envelope, Event, ItemKind, ItemStatus, TurnState};
use agent_core::shell_line::{
    item_input, outside_lock_input, shown_command, shown_error, shown_output, ShellResult, CLOSED,
    STOPPED,
};
use agent_kit::shell_run::{ShellEnd, ShellKiller, ShellOutcome, ShellRun, ShellSpec};
use agent_kit::store::TranscriptMessage;
use gtk4::glib;
use tracing::warn;

use super::{ChatSession, Inner, QueuedPrompt};
use crate::agent_proc::StopPhase;

const TITLE: &str = "Shell";
pub(super) const STEER_TAG: &str = "shell-";
pub(crate) const REMOTE: &str =
    "This thread runs on another machine, and a line that starts with ! runs only \
     on this one. Nothing was run. Use the thread's terminal instead.";

/// A command that is still running.
struct Running {
    id: String,
    command: String,
    run: ShellRun,
    watch: ShellWatch,
}

struct Watched {
    killer: ShellKiller,
    killed: Cell<bool>,
    ended: Cell<bool>,
    followers: RefCell<Vec<Rc<dyn Fn()>>>,
}

/// Follows a shell line that is being stopped until nothing of it runs.
#[derive(Clone)]
pub(crate) struct ShellWatch(Rc<Watched>);

impl ShellWatch {
    fn new(run: &ShellRun) -> Self {
        Self(Rc::new(Watched {
            killer: run.killer(),
            killed: Cell::new(false),
            ended: Cell::new(false),
            followers: RefCell::default(),
        }))
    }

    pub(crate) fn phase(&self) -> StopPhase {
        match (self.0.ended.get(), self.0.killed.get()) {
            (true, _) => StopPhase::Exited,
            (false, true) => StopPhase::Killing,
            (false, false) => StopPhase::Stopping,
        }
    }

    /// Calls `f` on the main thread after every later change of phase.
    pub(crate) fn connect_changed(&self, f: impl Fn() + 'static) {
        self.0.followers.borrow_mut().push(Rc::new(f));
    }

    /// Kills the line's process group now.
    pub(crate) fn kill_now(&self) {
        if !self.0.ended.get() && !self.0.killed.replace(true) {
            self.0.killer.kill();
            self.notify();
        }
    }

    fn end(&self) {
        self.0.ended.set(true);
        self.notify();
    }

    fn notify(&self) {
        let followers = self.0.followers.borrow().clone();
        followers.iter().for_each(|f| f());
    }
}

/// The thread's shell lines, and where each finished one's result is.
#[derive(Default)]
pub(super) struct ShellLines {
    running: RefCell<Vec<Running>>,
    waiting: RefCell<Vec<ShellResult>>,
    pub(super) in_flight: RefCell<Vec<ShellResult>>,
    steered: RefCell<HashMap<String, Vec<ShellResult>>>,
}

/// Leaves the items named in `ids` out of a history.
pub(crate) fn without_items(
    mut messages: Vec<TranscriptMessage>,
    ids: &HashSet<String>,
) -> Vec<TranscriptMessage> {
    messages.retain(|m| !ids.contains(&m.item_id));
    messages
}

impl ChatSession {
    /// Takes up the stored results no prompt has carried yet.
    pub(crate) fn restore_shell_results(&self, results: Vec<ShellResult>) {
        self.inner.give_back_shell(results);
    }

    /// Returns whether a shell line runs, or its result still waits for a prompt.
    pub(crate) fn holds_shell_lines(&self) -> bool {
        !self.inner.unsent_shell_items().is_empty()
    }

    /// Returns a watch for each shell line that is still running.
    pub(crate) fn shell_watches(&self) -> Vec<ShellWatch> {
        let running = self.inner.shell.running.borrow();
        running.iter().map(|r| r.watch.clone()).collect()
    }

    /// Returns whether a shell line is still running.
    pub(crate) fn shell_line_running(&self) -> bool {
        !self.inner.shell.running.borrow().is_empty()
    }
}

impl Inner {
    /// Runs a command the user typed in the thread's folder, or says why not.
    pub(super) fn run_shell_line(self: &Rc<Self>, command: &str) -> Result<(), String> {
        if self.remote.is_some() {
            return Err(REMOTE.to_owned());
        }
        if self.child.is_some() || self.closing.get() {
            return Err("Commands cannot be run in this thread. Nothing was run.".to_owned());
        }
        let (cwd, model) = {
            let open = self.open.borrow();
            (open.cwd.clone(), open.model.clone())
        };
        if cwd.is_empty() {
            return Err("This thread has no folder to run a command in.".to_owned());
        }
        let server = self.launched_server.borrow().clone();
        let key_env = server.as_ref().and_then(|s| s.key_env().ok().flatten());
        let (env, config) = {
            let launch = self.launch_env.borrow();
            let config = launch.lookup("CLAUDE_CONFIG_DIR").map(PathBuf::from);
            let home = || PathBuf::from(launch.lookup("HOME").unwrap_or_default());
            (
                launch.for_user_shell(model.as_deref(), key_env),
                config.unwrap_or_else(|| home().join(".claude")),
            )
        };
        let beside_lock = self.beside_lock();
        let spec = ShellSpec {
            command: command.to_owned(),
            cwd: PathBuf::from(cwd),
            env: env.env,
            unset: env.unset,
            locked_config: beside_lock.then_some(config),
        };
        let (done, outcome) = tokio::sync::oneshot::channel();
        let run = agent_kit::shell_run::start(spec, move |outcome| drop(done.send(outcome)))
            .map_err(|e| format!("The command could not be started: {e}"))?;
        let id = glib::uuid_string_random().to_string();
        let command = shown_command(command);
        let input = if beside_lock {
            outside_lock_input(&command)
        } else {
            item_input(&command)
        };
        self.record_shell(Envelope::new(Event::ShellLine { sent: false }).item(id.clone()));
        self.record_shell(Envelope::item_started(
            &id,
            ItemKind::Command,
            TITLE,
            Some(input),
            None,
        ));
        let watch = ShellWatch::new(&run);
        self.shell.running.borrow_mut().push(Running {
            id: id.clone(),
            command,
            run,
            watch: watch.clone(),
        });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let outcome = outcome.await.ok();
            if let Some(inner) = weak.upgrade() {
                inner.finish_shell_line(&id, outcome);
            }
            watch.end();
        });
        Ok(())
    }

    /// Asks a running shell line to stop.
    pub(super) fn stop_shell_line(&self, id: &str) {
        if let Some(line) = self.shell.running.borrow().iter().find(|r| r.id == id) {
            line.run.stop();
        }
    }

    /// Records how a shell line ended, unless the thread closed it already.
    pub(super) fn finish_shell_line(&self, id: &str, outcome: Option<ShellOutcome>) {
        let line = {
            let mut running = self.shell.running.borrow_mut();
            let Some(at) = running.iter().position(|r| r.id == id) else {
                return;
            };
            running.remove(at)
        };
        let (status, error) = match outcome.as_ref().map(|o| &o.end) {
            Some(ShellEnd::Exited(0)) => (ItemStatus::Completed, None),
            Some(ShellEnd::Exited(code)) => (ItemStatus::Failed, Some(format!("exit code {code}"))),
            Some(ShellEnd::Signalled(signal)) => (
                ItemStatus::Failed,
                Some(format!("ended by signal {signal}")),
            ),
            Some(ShellEnd::Stopped) => (ItemStatus::Interrupted, Some(STOPPED.to_owned())),
            Some(ShellEnd::NotStarted(why)) => (ItemStatus::Failed, Some(why.clone())),
            None => (
                ItemStatus::Failed,
                Some("the command's result was lost".to_owned()),
            ),
        };
        let error = error.map(|why| shown_error(&why));
        let output = outcome.and_then(|o| shown_output(&o.output, o.earlier));
        self.record_shell(Envelope::item_completed(
            id,
            status,
            output.as_deref(),
            error.as_deref(),
        ));
        self.shell.waiting.borrow_mut().push(ShellResult {
            id: line.id.clone(),
            command: line.command.clone(),
            output,
            error,
        });
    }

    /// Stops every running shell line as the thread closes, and returns whether there was one.
    pub(super) fn close_shell_lines(&self) -> bool {
        let running = self.shell.running.take();
        let any = !running.is_empty();
        for line in running {
            self.record_shell(Envelope::item_completed(
                &line.id,
                ItemStatus::Interrupted,
                None,
                Some(CLOSED),
            ));
        }
        any
    }

    /// Stores and shows an event of a shell line.
    fn record_shell(&self, env: Envelope) {
        let pt = self.provider_thread.borrow().clone();
        let provider = (!pt.is_empty()).then_some(pt.as_str());
        if let Err(e) = self.store.append_event(&self.thread, provider, &env) {
            warn!(error = %e, "could not persist a shell line");
        }
        (self.sink)(&crate::tool_policy::masked_for_view(env));
    }

    /// Takes the waiting results for a message the user typed.
    pub(super) fn take_shell(&self, typed: bool, text: &str) -> Vec<ShellResult> {
        if !typed || Self::is_slash_command(text) {
            return Vec::new();
        }
        self.shell.waiting.take()
    }

    /// Puts results no agent got back in front of the waiting ones.
    pub(super) fn give_back_shell(&self, results: Vec<ShellResult>) {
        self.shell.waiting.borrow_mut().splice(0..0, results);
    }

    /// Gives back what dropped messages held.
    pub(super) fn give_back_prompts_shell(&self, prompts: Vec<QueuedPrompt>) {
        self.give_back_shell(prompts.into_iter().flat_map(|q| q.shell).collect());
    }

    /// Notes results written to a live agent, owed until its answer to their steer or its turn.
    pub(super) fn prompts_delivered(&self, prompts: Vec<QueuedPrompt>) {
        for prompt in prompts {
            match prompt.steer {
                Some(tag) => drop(self.shell.steered.borrow_mut().insert(tag, prompt.shell)),
                None => self.shell.in_flight.borrow_mut().extend(prompt.shell),
            }
        }
    }

    /// Settles the results a steer carried, or returns false when `tag` is no such steer.
    pub(super) fn settle_steered_shell(&self, tag: &str, taken: bool) -> bool {
        let Some(results) = self.shell.steered.borrow_mut().remove(tag) else {
            return tag.starts_with(STEER_TAG);
        };
        if taken {
            self.mark_shell_sent(results);
        } else {
            self.give_back_shell(results);
        }
        true
    }

    /// Records that a prompt carried these results.
    pub(super) fn mark_shell_sent(&self, results: Vec<ShellResult>) {
        for result in results {
            self.record_shell(Envelope::new(Event::ShellLine { sent: true }).item(result.id));
        }
    }

    pub(super) fn shell_turn_started(&self) {
        let results = self.shell.in_flight.take();
        self.mark_shell_sent(results);
    }

    /// Settles what the turn was given after its start, or without reporting one.
    pub(super) fn shell_turn_ended(&self, state: TurnState) {
        let results = self.shell.in_flight.take();
        if state == TurnState::Completed {
            self.mark_shell_sent(results);
        } else {
            self.give_back_shell(results);
        }
    }

    pub(super) fn shell_process_ended(&self) {
        let mut results = self.shell.in_flight.take();
        results.extend(self.shell.steered.take().into_values().flatten());
        self.give_back_shell(results);
    }

    /// Returns the items whose results an agent is still to be told of.
    pub(super) fn unsent_shell_items(&self) -> HashSet<String> {
        let mut ids: HashSet<String> = HashSet::new();
        ids.extend(self.shell.running.borrow().iter().map(|r| r.id.clone()));
        ids.extend(self.shell.waiting.borrow().iter().map(|r| r.id.clone()));
        ids.extend(self.shell.in_flight.borrow().iter().map(|r| r.id.clone()));
        let steered = self.shell.steered.borrow();
        ids.extend(steered.values().flatten().map(|r| r.id.clone()));
        let mut held = |prompts: &mut dyn Iterator<Item = &QueuedPrompt>| {
            ids.extend(prompts.flat_map(|q| &q.shell).map(|r| r.id.clone()));
        };
        held(&mut self.queued_prompts.borrow().iter());
        held(&mut self.carried_unsent.borrow().iter());
        held(&mut self.unwritten.borrow().iter());
        if let Some(starting) = self.starting.borrow().as_ref() {
            held(&mut starting.prompts.iter());
        }
        ids
    }
}
